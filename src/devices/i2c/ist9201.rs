//! iST IST9201 e-paper PMIC (I2C 0x48) on the TRMNL Frame, making the panel's source, gate
//! and VCOM rails. The firmware writes its rail settings (lib/frame/src/pmic.cpp `setPmic`:
//! 2-byte values at 0x01..0x0d, single bytes at 0x13..0x1c) and reads registers 0x1d/0x1e
//! back for its log; nothing it reads changes what it does. The rails come up while EN
//! (ESP32-C5 GPIO25) is high: PG (GPIO26) follows after the soft start, and drops as soon as
//! EN goes low (`disablePmic` spins until it does).
//!
//! Byte registers behind an auto-incrementing pointer (the first byte written); the pointer
//! latches across STOP for the following read.

use super::I2cDevice;
use crate::savepoint::{StateReader, StateWriter};

pub const ADDR: u8 = 0x48;

/// From EN rising to PG: the rails' soft start (the firmware samples PG every 100 ms).
const SOFT_START_NS: u64 = 5_000_000;

pub struct Ist9201 {
    regs: [u8; 64],
    ptr: u8,
    expect_ptr: bool,
    /// When EN last went high, while it stays high.
    en_since: Option<u64>,
}

impl Default for Ist9201 {
    fn default() -> Self {
        Self::new()
    }
}

impl Ist9201 {
    pub fn new() -> Self {
        Ist9201 { regs: [0; 64], ptr: 0, expect_ptr: false, en_since: None }
    }

    /// The EN pin's level.
    pub fn set_en(&mut self, now: u64, en: bool) {
        match (en, self.en_since) {
            (true, None) => self.en_since = Some(now),
            (false, Some(_)) => self.en_since = None,
            _ => {}
        }
    }

    /// The PG output: all rails in regulation.
    pub fn power_good(&self, now: u64) -> bool {
        self.en_since.is_some_and(|t| now >= t + SOFT_START_NS)
    }

    pub fn reg(&self, r: u8) -> u8 {
        self.regs[r as usize & 63]
    }
}

impl I2cDevice for Ist9201 {
    fn address(&self) -> u8 {
        ADDR
    }

    fn start(&mut self, _now: u64, read: bool) -> bool {
        self.expect_ptr = !read;
        true
    }

    fn write(&mut self, _now: u64, byte: u8) -> bool {
        if self.expect_ptr {
            self.ptr = byte & 63;
            self.expect_ptr = false;
        } else {
            self.regs[self.ptr as usize] = byte;
            self.ptr = (self.ptr + 1) & 63;
        }
        true
    }

    fn read(&mut self, _now: u64, _ack: bool) -> u8 {
        let v = self.regs[self.ptr as usize];
        self.ptr = (self.ptr + 1) & 63;
        v
    }

    fn stop(&mut self, _now: u64) {}

    fn next_event_ns(&self, now: u64) -> Option<u64> {
        self.en_since.map(|t| t + SOFT_START_NS).filter(|&t| t > now)
    }

    fn save_state(&self, w: &mut StateWriter) {
        w.bytes(&self.regs);
        w.u8(self.ptr);
        w.opt_u64(self.en_since);
    }

    fn restore_state(&mut self, r: &mut StateReader) -> anyhow::Result<()> {
        r.fill_u8(&mut self.regs)?;
        self.ptr = r.u8()? & 63;
        self.en_since = r.opt_u64()?;
        self.expect_ptr = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::i2c::I2cBus;

    #[test]
    fn rail_settings_read_back_and_pg_follows_en() {
        let mut bus = I2cBus::new();
        bus.add(Box::new(Ist9201::new()));
        // setPmic(): VPOS2 is a 2-byte value at 0x05
        assert!(bus.write_txn(0, ADDR, &[0x05, 0x01, 0x33]));
        // readPmicRegister(): write the pointer, STOP, then read
        assert!(bus.write_txn(0, ADDR, &[0x05]));
        assert_eq!(bus.read_txn(0, ADDR, 2), Some(vec![0x01, 0x33]));
        let pmic = bus.device_mut::<Ist9201>().unwrap();
        assert!(!pmic.power_good(0));
        pmic.set_en(0, true);
        assert!(!pmic.power_good(1_000_000), "still soft starting");
        assert!(pmic.power_good(SOFT_START_NS));
        pmic.set_en(SOFT_START_NS + 1, false);
        assert!(!pmic.power_good(SOFT_START_NS + 1), "PG drops with EN");
    }
}
