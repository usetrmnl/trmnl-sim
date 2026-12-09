//! The left panel's Faults tab: one-click versions of the common faults
//! (`Command::SetFaults`, `Command::SetWifiAvailable`); the control API has the full set.

use egui::Ui;
use sim_api::{BoardInfo, Command, CutPoint, DnsFault, Faults, FlashOp, PowerLoss, TouchBarDrift, TouchBarFault};

use crate::{Pending, SimApp, section};

/// BQ27427 fuel gauge (TRMNL X).
const FUEL_GAUGE: u8 = 0x55;
/// BMA530 accelerometer (TRMNL X).
const ACCELEROMETER: u8 = 0x18;
/// IQS323 touch controller (TRMNL X touch bar).
const TOUCH_BAR: u8 = 0x44;

impl SimApp {
    /// Whether any fault is on, including ones only the control API sets (the tab is starred).
    pub(crate) fn faults_on(&mut self) -> bool {
        let f = Pending::resolve(&mut self.faults_pending, self.status.faults.clone());
        let wifi = Pending::resolve(&mut self.wifi_pending, self.status.wifi_available);
        !wifi || !f.is_empty()
    }

    pub(crate) fn faults_tab(&mut self, ui: &mut Ui) {
        let board = self.board();
        let current = Pending::resolve(&mut self.faults_pending, self.status.faults.clone());
        let mut f = current.clone();
        let wifi_before = Pending::resolve(&mut self.wifi_pending, self.status.wifi_available);
        let mut wifi = wifi_before;

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            network(ui, &mut f, &mut wifi);
            self.nvs(ui, &mut f);
            panel(ui, &mut f, &board);
            if board.has_fuel_gauge {
                section(ui, "Fuel gauge");
                absent_chip(ui, &mut f, FUEL_GAUGE, "The BQ27427 NACKs every I2C transfer");
            }
            if board.has_touchbar {
                touch_bar(ui, &mut f);
            }
            if board.has_accelerometer {
                section(ui, "Accelerometer");
                absent_chip(ui, &mut f, ACCELEROMETER, "The BMA530 NACKs every I2C transfer");
            }
            if board.has_5ghz {
                section(ui, "Modem");
                ui.checkbox(&mut f.modem_unresponsive, "Unresponsive")
                    .on_hover_text("The 5 GHz modem stops answering AT commands");
            }
            if board.has_sd_slot {
                section(ui, "SD card");
                ui.checkbox(&mut f.sd_write_protected, "Write-protected")
                    .on_hover_text("The card refuses every write (WP_VIOLATION)");
                ui.checkbox(&mut f.sd_unresponsive, "Unresponsive")
                    .on_hover_text("The card never drives MISO, as if no card were there");
            }
            if (!f.is_empty() || !wifi) && ui.small_button("Clear all faults").clicked() {
                f = Faults::default();
                wifi = true;
            }
        });

        if wifi != wifi_before {
            self.send(Command::SetWifiAvailable(wifi));
            Pending::set(&mut self.wifi_pending, wifi);
        }
        if f != current {
            self.send(Command::SetFaults(f.clone()));
            Pending::set(&mut self.faults_pending, f);
        }
    }

    /// Cut power in the middle of the next NVS write.
    fn nvs(&self, ui: &mut Ui, f: &mut Faults) {
        section(ui, "NVS");
        ui.horizontal_wrapped(|ui| {
            if f.power_loss.is_some() {
                if ui.button("Cancel power loss").on_hover_text("Disarm the pending power-loss trigger").clicked() {
                    f.power_loss = None;
                }
                ui.weak("armed");
            } else if ui
                .button("⚡ Cut power on next NVS write")
                .on_hover_text("Cut power in the middle of the next NVS flash write (leaving it torn), then restore it")
                .clicked()
            {
                f.power_loss = Some(PowerLoss {
                    op: FlashOp::Any,
                    partition: Some("nvs".into()),
                    cut: CutPoint::Torn,
                    ..Default::default()
                });
            }
        });
        let power_losses = self.status.power_losses;
        if power_losses > 0 {
            ui.weak(format!("Power lost {power_losses} time(s) so far"));
        }
    }
}

/// The access point and the user-mode network.
fn network(ui: &mut Ui, f: &mut Faults, wifi: &mut bool) {
    section(ui, "Network");
    ui.checkbox(wifi, "Access point available")
        .on_hover_text("Off: the device's WiFi network disappears (out of range)");
    let n = &mut f.net;
    let mut offline = n.offline;
    if ui.checkbox(&mut offline, "Internet down").on_hover_text("Only the host (10.0.2.2) is reachable").changed() {
        n.offline = offline;
    }
    ui.checkbox(&mut n.no_internet, "No internet behind the AP")
        .on_hover_text("WiFi and DHCP work, but DNS and every connection time out");
    let mut slow = n.latency_ms > 0 || n.bandwidth_bps.is_some();
    if ui.checkbox(&mut slow, "Slow (300 ms, 16 kB/s)").on_hover_text("Added latency and a bandwidth limit").changed() {
        (n.latency_ms, n.bandwidth_bps) = if slow { (300, Some(16_000)) } else { (0, None) };
    }
    let mut lossy = n.loss > 0.0;
    if ui.checkbox(&mut lossy, "Lossy (10% packet loss)").changed() {
        n.loss = if lossy { 0.1 } else { 0.0 };
    }
    let mut dns = n.dns.is_some();
    if ui.checkbox(&mut dns, "DNS fails").on_hover_text("Every lookup answers SERVFAIL").changed() {
        n.dns = dns.then_some(DnsFault::ServFail);
    }
}

fn panel(ui: &mut Ui, f: &mut Faults, board: &BoardInfo) {
    section(ui, "Panel");
    let (label, hover) = if board.has_touchbar {
        ("Power fails", "The PMIC never reports power good (the X's panel has no BUSY line)")
    } else {
        ("BUSY stuck", "The panel controller holds BUSY low forever")
    };
    ui.checkbox(&mut f.panel_busy_stuck, label).on_hover_text(hover);
}

/// The X's IQS323: gone, misbehaving, or with a pad that taps itself.
fn touch_bar(ui: &mut Ui, f: &mut Faults) {
    section(ui, "Touch bar");
    absent_chip(ui, f, TOUCH_BAR, "The IQS323 NACKs every I2C transfer");
    ui.horizontal(|ui| {
        ui.label("Controller");
        let label = |t: Option<TouchBarFault>| match t {
            None => "OK",
            Some(TouchBarFault::Reset) => "Resets",
            Some(TouchBarFault::Lockup) => "Locks up",
            Some(TouchBarFault::AtiError) => "ATI error",
        };
        egui::ComboBox::from_id_salt("touch_bar").selected_text(label(f.touch_bar)).show_ui(ui, |ui| {
            for (t, hover) in [
                (None, "Works"),
                (Some(TouchBarFault::Reset), "Resets on its own, as after a brown-out (each time faults change)"),
                (Some(TouchBarFault::Lockup), "Its I2C interface locks up: 0xFE no longer reads 0xEE"),
                (Some(TouchBarFault::AtiError), "Auto-tuning fails: ATI_ERROR until the next re-ATI"),
            ] {
                ui.selectable_value(&mut f.touch_bar, t, label(t)).on_hover_text(hover);
            }
        });
    });
    ui.horizontal(|ui| {
        ui.label("Taps itself");
        const PADS: [&str; 3] = ["Left", "Center", "Right"];
        let selected = match f.touch_bar_drift {
            None => "Off".to_string(),
            Some(d) if d.every_ms == 500 => format!("{}, every 0.5 s", PADS[d.zone as usize]),
            Some(d) => format!("{}, every {} ms", PADS[d.zone as usize], d.every_ms),
        };
        egui::ComboBox::from_id_salt("touch_bar_drift").selected_text(selected).show_ui(ui, |ui| {
            ui.selectable_value(&mut f.touch_bar_drift, None, "Off");
            for (zone, pad) in PADS.iter().enumerate() {
                let drift = TouchBarDrift { zone: zone as u8, every_ms: 500, touch_ms: 100 };
                ui.selectable_value(&mut f.touch_bar_drift, Some(drift), format!("{pad}, every 0.5 s")).on_hover_text(
                    "The pad drifts off its baseline and taps itself until the IQS323 is reset or re-tuned \
                     (the firmware's full init); to bring it back, choose Off, then the pad again",
                );
            }
        });
    });
}

/// An "Absent" checkbox for the I2C chip at `addr` (`Faults::i2c_absent`).
fn absent_chip(ui: &mut Ui, f: &mut Faults, addr: u8, hover: &str) {
    let mut absent = f.i2c_absent.contains(&addr);
    if ui.checkbox(&mut absent, "Absent").on_hover_text(hover).changed() {
        f.i2c_absent.retain(|&a| a != addr);
        if absent {
            f.i2c_absent.push(addr);
        }
    }
}
