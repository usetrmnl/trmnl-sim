//! TRMNL Frame: ESP32-C5 (N8R4 module: 8 MB flash, 4 MB PSRAM); 31.5" 2560x1440 Spectra 6
//! panel with eight E2803 controllers on GPSPI2 (`devices::frame_epd`); two TCA9555 I/O
//! expanders (I2C 0x20, 0x21) for the controllers' chip selects, their reset and supply, the
//! panel's power rails, the charger's status and the RGB LED; an IST9201 PMIC (0x48) for the
//! panel's high voltages; a BQ27427 fuel gauge (0x55). The firmware drives all of it from
//! lib/frame (pins in lib/frame/include/pindefine.h).
//!
//! Its `device_list[]` row has no SPI pins (bb_epaper only draws into a virtual buffer, which
//! `FrameUpdate` sends to the controllers itself) and `BATT_NONE`, though the firmware logs
//! the gauge's readings.

use sim_api::BoardInfo;

use super::Board;
use crate::devices::frame_epd::FrameEpd;
use crate::devices::i2c::I2cBus;
use crate::devices::i2c::bq27427::Bq27427;
use crate::devices::i2c::ist9201::Ist9201;
use crate::devices::i2c::tca9535::Tca9535;
use crate::devices::sd_card::SdSlot;
use crate::savepoint::{StateReader, StateWriter};

/// The PlatformIO environment that builds the Frame firmware.
pub const ENV: &str = "trmnl_frame";
pub const NAME: &str = "TRMNL Frame";
/// The module's PSRAM.
pub const PSRAM_BYTES: usize = 4 << 20;

// ESP32-C5 GPIOs. Buttons are active low with pull-ups; BTN5 is the firmware's button
// (`interrupt_pin`), the other two only wake the device (frameDeepSleep).
const GPIO_BTN5: u8 = 0;
const GPIO_BTN4: u8 = 1;
const GPIO_BTN3: u8 = 4;
/// `BoardInfo::extra_buttons`, in order, and their pins.
const EXTRA_BUTTONS: [(&str, u8); 2] = [("BTN3", GPIO_BTN3), ("BTN4", GPIO_BTN4)];
const GPIO_GAUGE_INT: u8 = 5;
/// Supply of the two expanders (EXP_EN): off, they lose their registers and NACK.
const GPIO_EXP_EN: u8 = 24;
const GPIO_PMIC_EN: u8 = 25;
const GPIO_PMIC_PG: u8 = 26;
/// The controllers' BUSY_N through an inverting MOSFET: high while busy (and while the
/// controllers are unpowered and hold BUSY_N low).
const GPIO_EPD_BUSY: u8 = 27;

const EXP1: u8 = 0x20;
const EXP2: u8 = 0x21;
/// Expander 1: each controller's chip select (`spiCsPin[]` in epd.cpp), active low.
const EXP1_CS: [u8; 8] = [3, 2, 1, 0, 7, 6, 5, 4];
/// Expander 1: the BQ25616 charger's STAT (low = charging) and PG (low = USB power).
const EXP1_CHARGER_STAT: u8 = 14;
const EXP1_CHARGER_PG: u8 = 15;
/// Expander 1: the microSD card's chip select (EXP1_CS_SD_CARD), active low. It shares the
/// panel's SPI bus; FrameSDInit() drives it low and hands `SD.begin()` GPIO7, a QSPI data
/// line the card isn't on, so the card hears the bus for as long as the pin stays low.
const EXP1_CS_SD: u8 = 8;
/// Expander 2: the LED's cathodes (low = on; its anode is PWM on GPIO23).
const EXP2_LED: [(u8, &str); 3] = [(11, "red"), (7, "green"), (2, "blue")];
/// Expander 2: the controllers' 3.3 V supply and their shared RST (low = reset).
const EXP2_EN_VIN_SCREEN_3V3: u8 = 9;
const EXP2_EPD_RST: u8 = 15;

pub struct TrmnlFrame {
    pub panel: FrameEpd,
    i2c: I2cBus,
    out: u64,
    oe: u64,
    button_down: bool,
    /// `EXTRA_BUTTONS` held down (bit n = button n).
    extra_down: u8,
    usb: bool,
    battery_mv: u32,
    /// The expanders are powered (GPIO24 driven high).
    exp_powered: bool,
    led: u8,
    pub sd: SdSlot,
    sd_selected: bool,
    last_now: u64,
}

impl Default for TrmnlFrame {
    fn default() -> Self {
        Self::new()
    }
}

impl TrmnlFrame {
    pub fn new() -> Self {
        let mut b = TrmnlFrame {
            panel: FrameEpd::new(),
            i2c: Self::new_i2c(),
            out: 0,
            oe: 0,
            button_down: false,
            extra_down: 0,
            usb: false,
            battery_mv: 4000,
            exp_powered: false,
            led: 0,
            sd: SdSlot::default(),
            sd_selected: false,
            last_now: 0,
        };
        b.apply_inputs();
        b
    }

    fn new_i2c() -> I2cBus {
        let mut i2c = I2cBus::new();
        i2c.add(Box::new(Tca9535::tca9555(EXP1)));
        i2c.add(Box::new(Tca9535::tca9555(EXP2)));
        i2c.add(Box::new(Ist9201::new()));
        i2c.add(Box::new(Bq27427::new(1)));
        i2c
    }

    fn expander(&self, addr: u8) -> &Tca9535 {
        self.i2c.device_at::<Tca9535>(addr).expect("expander")
    }

    fn expander_mut(&mut self, addr: u8) -> &mut Tca9535 {
        self.i2c.device_at_mut::<Tca9535>(addr).expect("expander")
    }

    fn pmic(&mut self) -> &mut Ist9201 {
        self.i2c.device_mut::<Ist9201>().expect("ist9201")
    }

    fn driven_high(&self, pin: u8) -> bool {
        self.oe >> pin & 1 != 0 && self.out >> pin & 1 != 0
    }

    fn charging_now(&self) -> bool {
        self.usb && self.battery_mv < 4150
    }

    /// Host inputs onto the chips: the charger's status lines and the gauge.
    fn apply_inputs(&mut self) {
        let (usb, charging, mv) = (self.usb, self.charging_now(), self.battery_mv);
        let exp1 = self.expander_mut(EXP1);
        exp1.set_input(EXP1_CHARGER_STAT, !charging);
        exp1.set_input(EXP1_CHARGER_PG, !usb);
        let soc = ((mv.clamp(3300, 4200) - 3300) * 100 / 900) as u8;
        if let Some(g) = self.i2c.device_mut::<Bq27427>() {
            g.set_battery(mv as u16, charging, soc);
        }
    }

    /// Follow the pins and the expanders' outputs: expander power, the PMIC's EN, the
    /// controllers' supply, reset and chip selects.
    fn sync(&mut self, now: u64) {
        self.last_now = now;
        let exp_on = self.driven_high(GPIO_EXP_EN);
        if exp_on != self.exp_powered {
            self.exp_powered = exp_on;
            if exp_on {
                for addr in [EXP1, EXP2] {
                    self.expander_mut(addr).reset(now);
                }
            }
        }
        let pmic_en = self.driven_high(GPIO_PMIC_EN);
        self.pmic().set_en(now, pmic_en);
        let rails = self.i2c.device::<Ist9201>().is_some_and(|p| p.power_good(now));
        // Unpowered, the expanders drive nothing: the pins float (RST and the chip selects
        // are pulled up, the supply switch and the LED are off).
        let (exp1, exp2) = if self.exp_powered {
            (self.expander(EXP1).outputs(), self.expander(EXP2).outputs())
        } else {
            ((0, 0), (0, 0))
        };
        let low = |(lv, oe): (u16, u16), pin: u8| oe >> pin & 1 != 0 && lv >> pin & 1 == 0;
        let high = |(lv, oe): (u16, u16), pin: u8| oe >> pin & 1 != 0 && lv >> pin & 1 != 0;
        self.panel.set_power(now, high(exp2, EXP2_EN_VIN_SCREEN_3V3));
        self.panel.set_reset(now, low(exp2, EXP2_EPD_RST));
        let selected = EXP1_CS.iter().enumerate().filter(|&(_, &pin)| low(exp1, pin)).fold(0u8, |m, (k, _)| m | 1 << k);
        self.panel.set_selected(selected);
        let sd_selected = low(exp1, EXP1_CS_SD);
        if self.sd_selected
            && !sd_selected
            && let Some(card) = &mut self.sd.card
        {
            card.deselect();
        }
        self.sd_selected = sd_selected;
        self.panel.set_rails(rails);
        let led =
            EXP2_LED.iter().enumerate().filter(|&(_, &(pin, _))| low(exp2, pin)).fold(0u8, |m, (i, _)| m | 1 << i);
        if led != self.led {
            self.led = led;
            log::debug!("frame: LED {}", self.led_color());
        }
    }

    fn led_color(&self) -> String {
        let on: Vec<&str> =
            EXP2_LED.iter().enumerate().filter(|(i, _)| self.led >> i & 1 != 0).map(|(_, l)| l.1).collect();
        if on.is_empty() { "off".into() } else { on.join("+") }
    }
}

impl Board for TrmnlFrame {
    fn gpio_out(&mut self, now: u64, out: u64, oe: u64) {
        self.out = out;
        self.oe = oe;
        self.sync(now);
    }

    fn gpio_in(&mut self, now: u64) -> (u64, u64) {
        self.sync(now);
        let mask = 1u64 << GPIO_BTN5
            | 1 << GPIO_BTN4
            | 1 << GPIO_BTN3
            | 1 << GPIO_GAUGE_INT
            | 1 << GPIO_PMIC_PG
            | 1 << GPIO_EPD_BUSY;
        let mut lv = 1u64 << GPIO_GAUGE_INT;
        if !self.button_down {
            lv |= 1 << GPIO_BTN5;
        }
        for (i, &(_, pin)) in EXTRA_BUTTONS.iter().enumerate() {
            if self.extra_down >> i & 1 == 0 {
                lv |= 1 << pin;
            }
        }
        if self.i2c.device::<Ist9201>().is_some_and(|p| p.power_good(now)) {
            lv |= 1 << GPIO_PMIC_PG;
        }
        let screen_on = self.exp_powered && self.expander(EXP2).driven_high(EXP2_EN_VIN_SCREEN_3V3);
        if !screen_on || self.panel.busy(now) {
            lv |= 1 << GPIO_EPD_BUSY;
        }
        (lv, mask)
    }

    fn spi_transfer(&mut self, now: u64, host: u8, mosi: &[u8], miso_len: usize) -> Vec<u8> {
        if host != 2 {
            return vec![0xff; miso_len];
        }
        self.sync(now);
        let panel = self.panel.spi(now, mosi, miso_len);
        let card = match &mut self.sd.card {
            Some(card) if self.sd_selected => card.spi(mosi, miso_len),
            _ => return panel,
        };
        // MISO: the card alone, or wired-AND with controllers selected at the same time.
        if self.panel.driving_miso() { panel.iter().zip(card).map(|(p, c)| p & c).collect() } else { card }
    }

    fn i2c_start(&mut self, now: u64, bus: u8, addr: u8, read: bool) -> bool {
        self.last_now = now;
        if bus != 0 || (!self.exp_powered && (addr == EXP1 || addr == EXP2)) {
            return false;
        }
        self.i2c.start(now, addr, read)
    }

    fn i2c_write(&mut self, now: u64, _bus: u8, byte: u8) -> bool {
        self.i2c.write(now, byte)
    }

    fn i2c_read(&mut self, now: u64, _bus: u8, ack: bool) -> u8 {
        self.i2c.read(now, ack)
    }

    fn i2c_stop(&mut self, now: u64, _bus: u8) {
        self.i2c.stop(now);
        self.sync(now);
    }

    fn adc_millivolts(&mut self, _gpio: u8) -> u32 {
        0
    }

    fn next_event_ns(&self, now: u64) -> Option<u64> {
        [self.panel.next_event(now), self.i2c.next_event_ns(now)].into_iter().flatten().min()
    }

    fn update(&mut self, now: u64) {
        self.i2c.update(now);
        self.panel.update(now);
        self.sync(now);
    }

    fn diagnostics(&mut self, now: u64) -> String {
        let outs = |t: &Tca9535| {
            let (lv, oe) = t.outputs();
            format!("out={lv:#06x} oe={oe:#06x}")
        };
        format!(
            "{}\nexpanders powered={} 0x20 {} 0x21 {}\npmic en={} pg={}\nled: {}",
            self.panel.diagnostics(now),
            self.exp_powered,
            outs(self.expander(EXP1)),
            outs(self.expander(EXP2)),
            self.driven_high(GPIO_PMIC_EN),
            self.i2c.device::<Ist9201>().is_some_and(|p| p.power_good(now)),
            self.led_color(),
        )
    }

    fn info(&self) -> BoardInfo {
        BoardInfo {
            name: NAME.into(),
            has_button: true,
            has_dock: true,
            has_refresh_flashing: true,
            has_fuel_gauge: true,
            even_bezel: true,
            default_bezel: sim_api::Bezel::Oak,
            extra_buttons: EXTRA_BUTTONS.iter().map(|(name, _)| name.to_string()).collect(),
            has_led: true,
            has_sd_slot: true,
            ..Default::default()
        }
    }

    fn set_button(&mut self, down: bool) {
        self.button_down = down;
    }

    fn set_extra_button(&mut self, index: usize, down: bool) {
        if index < EXTRA_BUTTONS.len() {
            self.extra_down = self.extra_down & !(1 << index) | (down as u8) << index;
        }
    }

    /// Full on for each cathode the expander pulls low: the anode's PWM brightness (GPIO23,
    /// LEDC) isn't modelled.
    fn led(&self) -> [u8; 3] {
        std::array::from_fn(|i| if self.led >> i & 1 != 0 { 255 } else { 0 })
    }

    fn set_docked(&mut self, docked: bool) {
        self.usb = docked;
        self.apply_inputs();
    }

    fn set_refresh_flashing(&mut self, on: bool) {
        self.panel.flashing = on;
    }

    fn sd_slot(&mut self) -> Option<&mut SdSlot> {
        Some(&mut self.sd)
    }

    fn set_faults(&mut self, faults: &sim_api::Faults) {
        self.sd.set_faults(faults.sd_write_protected, faults.sd_unresponsive);
        self.i2c.absent = faults.i2c_absent.clone();
        self.panel.busy_stuck = faults.panel_busy_stuck;
        if faults.gauge_reset
            && let Some(bq) = self.i2c.device_mut::<Bq27427>()
        {
            bq.por();
        }
    }

    fn charging(&self) -> bool {
        self.charging_now()
    }

    fn set_battery_mv(&mut self, mv: u32) {
        self.battery_mv = mv;
        self.apply_inputs();
    }

    fn display_status(&self, now: u64) -> (bool, u64) {
        (self.panel.busy(now), self.panel.refresh_count)
    }

    fn save_state(&self, w: &mut StateWriter, powered: bool) {
        w.u32(self.battery_mv);
        w.bool(self.usb);
        w.u64(self.out);
        w.u64(self.oe);
        w.section(|w| self.panel.save_state(w, powered));
        w.section(|w| self.sd.save_state(w, powered));
        if powered {
            w.bool(self.exp_powered);
            w.section(|w| self.i2c.save_state(w));
        }
    }

    fn restore_state(&mut self, r: &mut StateReader, powered: bool) -> anyhow::Result<()> {
        self.battery_mv = r.u32()?;
        self.usb = r.bool()?;
        self.out = r.u64()?;
        self.oe = r.u64()?;
        r.section(|r| self.panel.restore_state(r, powered))?;
        r.section(|r| self.sd.restore_state(r, powered))?;
        self.sd_selected = false;
        self.i2c = Self::new_i2c();
        self.exp_powered = false;
        if powered {
            self.exp_powered = r.bool()?;
            r.section(|r| self.i2c.restore_state(r))?;
        }
        self.apply_inputs();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A register write to an expander (TCA9555 library `writeRegister`).
    fn write(b: &mut TrmnlFrame, addr: u8, reg: u8, v: u8) -> bool {
        let ack = b.i2c_start(0, 0, addr, false);
        if ack {
            b.i2c_write(0, 0, reg);
            b.i2c_write(0, 0, v);
        }
        b.i2c_stop(0, 0);
        ack
    }

    fn pin(b: &mut TrmnlFrame, now: u64, gpio: u8) -> bool {
        b.gpio_in(now).0 >> gpio & 1 != 0
    }

    #[test]
    fn controllers_answer_through_the_expanders() {
        let mut b = TrmnlFrame::new();
        assert!(!write(&mut b, EXP1, 0x06, 0xff), "expanders unpowered: NACK");
        b.gpio_out(0, 1 << GPIO_EXP_EN, 1 << GPIO_EXP_EN);
        assert!(pin(&mut b, 0, GPIO_EPD_BUSY), "controllers unpowered: BUSY_N low, the pin high");
        // frameInit: EN_VIN_SCREEN_3V3 (P1_1) and EPD_RST (P1_7) outputs, high
        assert!(write(&mut b, EXP2, 0x03, 0xff));
        assert!(write(&mut b, EXP2, 0x07, !(1 << 1 | 1 << 7)));
        assert!(!pin(&mut b, 0, GPIO_EPD_BUSY));
        // epdCheckDriverICStatus: controller 0's chip select (P0_3) low, read 0xF2
        assert!(write(&mut b, EXP1, 0x02, !(1 << 3)));
        assert!(write(&mut b, EXP1, 0x06, !(1 << 3)));
        let miso: Vec<u8> = [0xf2, 0, 0, 0].iter().flat_map(|&x| b.spi_transfer(0, 2, &[x], 1)).collect();
        assert_eq!(miso, [0, 1, 0, 0]);
        // PON: busy for a while
        assert!(write(&mut b, EXP1, 0x02, 0xff));
        assert!(write(&mut b, EXP1, 0x02, !(1 << 3)));
        b.spi_transfer(1_000_000, 2, &[0x04], 0);
        assert!(pin(&mut b, 2_000_000, GPIO_EPD_BUSY));
        assert!(!pin(&mut b, 100_000_000, GPIO_EPD_BUSY));
    }

    #[test]
    fn the_sd_card_answers_while_its_expander_pin_is_low() {
        use crate::devices::sd_card::{SdMedia, crc7};
        let mut b = TrmnlFrame::new();
        b.sd.insert(SdMedia::blank(8 << 20));
        b.gpio_out(0, 1 << GPIO_EXP_EN, 1 << GPIO_EXP_EN);
        let mut cmd0 = vec![0x40, 0, 0, 0, 0, 0];
        cmd0[5] = crc7(&cmd0[..5]) << 1 | 1;
        // Not selected: the bus is the panel's (nothing selected there either: MISO low).
        b.spi_transfer(0, 2, &cmd0, 0);
        assert_eq!(b.spi_transfer(0, 2, &[0xff; 2], 2), [0, 0]);
        // FrameSDInit: EXP1_CS_SD_CARD (P1_0) an output driven low
        assert!(write(&mut b, EXP1, 0x03, !1));
        assert!(write(&mut b, EXP1, 0x07, !1));
        b.spi_transfer(0, 2, &cmd0, 0);
        assert_eq!(b.spi_transfer(0, 2, &[0xff; 2], 2), [0xff, 0x01], "N_CR, then R1 idle");
        // Deselected again: the card lets go of MISO.
        assert!(write(&mut b, EXP1, 0x03, 0xff));
        assert_eq!(b.spi_transfer(0, 2, &[0xff], 1), [0]);
        assert!(b.sd_slot().is_some());
    }

    #[test]
    fn pmic_power_good_follows_its_enable() {
        let mut b = TrmnlFrame::new();
        let en = 1u64 << GPIO_PMIC_EN;
        b.gpio_out(0, en, en);
        assert!(!pin(&mut b, 1_000_000, GPIO_PMIC_PG));
        assert!(pin(&mut b, 100_000_000, GPIO_PMIC_PG));
        b.gpio_out(100_000_000, 0, en);
        assert!(!pin(&mut b, 100_000_000, GPIO_PMIC_PG), "disablePmic spins until PG drops");
    }

    #[test]
    fn charger_lines_and_buttons() {
        let mut b = TrmnlFrame::new();
        b.gpio_out(0, 1 << GPIO_EXP_EN, 1 << GPIO_EXP_EN);
        let charger = |b: &mut TrmnlFrame| {
            // pointer to input port 1, then read it (TCA9555 library readRegister)
            assert!(b.i2c_start(0, 0, EXP1, false));
            b.i2c_write(0, 0, 0x01);
            b.i2c_stop(0, 0);
            assert!(b.i2c_start(0, 0, EXP1, true));
            let v = b.i2c_read(0, 0, false);
            b.i2c_stop(0, 0);
            (v >> (EXP1_CHARGER_STAT - 8) & 1, v >> (EXP1_CHARGER_PG - 8) & 1)
        };
        assert_eq!(charger(&mut b), (1, 1));
        b.set_docked(true);
        b.set_battery_mv(3900);
        assert_eq!(charger(&mut b), (0, 0), "USB in and charging");
        for gpio in [GPIO_BTN3, GPIO_BTN4, GPIO_BTN5] {
            assert!(pin(&mut b, 0, gpio), "pulled up");
        }
        b.set_button(true);
        assert!(!pin(&mut b, 0, GPIO_BTN5));
        b.set_extra_button(1, true);
        assert!(!pin(&mut b, 0, GPIO_BTN4), "BTN4 held");
        assert!(pin(&mut b, 0, GPIO_BTN3));
        b.set_extra_button(1, false);
        assert!(pin(&mut b, 0, GPIO_BTN4), "released");
    }

    #[test]
    fn the_led_shows_the_cathodes_pulled_low() {
        let mut b = TrmnlFrame::new();
        b.gpio_out(0, 1 << GPIO_EXP_EN, 1 << GPIO_EXP_EN);
        assert_eq!(b.led(), [0; 3]);
        // FrameLEDSet(LED_BLUE): the blue cathode an output driven low, the others high
        let (r, g, bl) = (EXP2_LED[0].0, EXP2_LED[1].0, EXP2_LED[2].0);
        let level: u16 = 1 << r | 1 << g;
        let config = !(1u16 << r | 1 << g | 1 << bl);
        for (reg, v) in [(0x02, level), (0x06, config)] {
            assert!(b.i2c_start(0, 0, EXP2, false));
            for byte in [reg, v as u8, (v >> 8) as u8] {
                b.i2c_write(0, 0, byte);
            }
            b.i2c_stop(0, 0);
        }
        assert_eq!(b.led(), [0, 0, 255]);
        b.gpio_out(1, 0, 1 << GPIO_EXP_EN);
        assert_eq!(b.led(), [0; 3], "off with the expanders unpowered");
    }
}
