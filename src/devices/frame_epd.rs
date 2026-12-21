//! The TRMNL Frame's 31.5" E Ink Spectra 6 panel (2560x1440 in landscape): eight E Ink E2803
//! controllers on one SPI bus, each driving a band of the glass (lib/frame/src/epd.cpp).
//!
//! The serial interface has no D/C line: the first byte after a controller's chip select
//! falls is the command, the rest are its data, and read commands answer on MISO while the
//! host clocks dummy bytes (`spiReceive`). The chip selects are outputs of an I/O expander
//! (see `board::trmnl_frame`), so a board tells the panel which controllers are selected.
//! The firmware sends the setup to all eight at once and reads status from one at a time.
//!
//! Each controller's RAM is 800x720 pixels at 4 bits (`TRES`): 720 lines of 400 bytes. The
//! firmware writes the landscape image with each byte holding two vertically adjacent
//! pixels, the high nibble on top (`epdWriteImage`): byte `b` of line `l` is the pixels at
//! (x0 + b, 2l) and (x0 + b, 2l + 1) of the controller's band (see [`BANDS`]). Pixel codes
//! are Spectra 6's: 0 black, 1 white, 2 yellow, 3 red, 5 blue, 6 green.
//!
//! A refresh (`DRF`) plays the built-in (OTP) waveform, a Spectra 6 color refresh, unless a
//! waveform was loaded with command 0x20 since the last reset: the firmware's fast mode
//! (`uc3SecLUT`), see `epd_waveform`. Either way the glass only changes if the controller was
//! powered on (`PON`) and the board's high-voltage rails are up (`set_rails`).

use std::sync::Arc;

use parking_lot::Mutex;
use sim_api::{Frame, SharedFrame};

use super::epd_waveform::{DEFAULT_RAILS, FrameClock, Response, Waveform, WaveformRefresh, darkness};
use crate::savepoint::{StateReader, StateWriter};

pub const WIDTH: usize = 2560;
pub const HEIGHT: usize = 1440;
pub const CONTROLLERS: usize = 8;
/// Bytes of one controller's RAM line: 800 pixels, or 400 landscape columns of 2 rows.
const LINE: usize = 400;
const LINES: usize = 720;
const RAM_LEN: usize = LINE * LINES;
/// Each controller's band of the landscape image: (left column, visible columns). The
/// fourth and eighth only show their first 80 columns (`pix_offs` in `epdWriteImage`).
pub const BANDS: [(usize, usize); CONTROLLERS] =
    [(0, 400), (400, 400), (800, 400), (1200, 80), (1280, 400), (1680, 400), (2080, 400), (2480, 80)];

const MS: u64 = 1_000_000;
/// A loaded waveform's frame rate, which the firmware leaves alone (its fast table: 200
/// frames = 4 s).
const CLOCK: FrameClock = FrameClock([20_000; 8]);
/// Power on/off (`PON`, `POF`): BUSY while the controller's charge pumps settle.
const POWER_NS: u64 = 20 * MS;

const BLACK: u8 = 0;
const WHITE: u8 = 1;
const YELLOW: u8 = 2;
const RED: u8 = 3;
const BLUE: u8 = 5;
const GREEN: u8 = 6;

/// The built-in color refresh, as on the 7.3" Spectra 6 panels (`uc8179`): flashes through
/// the inks every `FLASH_MS` until `OTP_IMAGE_MS`, then the image settles; BUSY ends at
/// `OTP_REFRESH_MS` (the firmware waits up to 60 s).
const FLASH_MS: u64 = 100;
const OTP_IMAGE_MS: u64 = 12_000;
const OTP_REFRESH_MS: u64 = 19_000;
const OTP_FLASHES: &[u8] = &[BLACK, WHITE, RED, YELLOW, BLUE, GREEN, WHITE];
/// What a refresh in progress plays.
enum Play {
    /// The built-in waveform; the stages shown so far.
    BuiltIn {
        shown: usize,
    },
    Loaded(WaveformRefresh),
}

/// A refresh in progress on one controller.
struct Refresh {
    start: u64,
    play: Play,
    /// The glass changes (PON sent and the rails up).
    drives: bool,
}

impl Refresh {
    fn duration_ns(&self) -> u64 {
        match &self.play {
            Play::BuiltIn { .. } => OTP_REFRESH_MS * MS,
            Play::Loaded(r) => r.duration_ns(),
        }
    }

    /// When the glass next changes, from the start of the refresh.
    fn next_ns(&self) -> u64 {
        match &self.play {
            Play::BuiltIn { shown } => otp_stage(*shown).map_or(OTP_REFRESH_MS, |s| s.0) * MS,
            Play::Loaded(r) => r.next_ns(),
        }
    }
}

/// Stage `i` of the built-in refresh: (start ms, a solid flash code or `None` for the image).
fn otp_stage(i: usize) -> Option<(u64, Option<u8>)> {
    let flashes = (OTP_IMAGE_MS / FLASH_MS) as usize;
    match i {
        _ if i < flashes => Some((i as u64 * FLASH_MS, Some(OTP_FLASHES[i % OTP_FLASHES.len()]))),
        _ if i == flashes => Some((OTP_IMAGE_MS, None)),
        _ => None,
    }
}

/// The pixels of controller `k`'s band: (index in the frame, pixel code in its RAM).
fn band(k: usize, ram: &[u8]) -> impl Iterator<Item = (usize, u8)> {
    let (x0, w) = BANDS[k];
    (0..HEIGHT).flat_map(move |y| {
        let line = &ram[y / 2 * LINE..][..w];
        line.iter().enumerate().map(move |(b, &v)| (y * WIDTH + x0 + b, if y % 2 == 0 { v >> 4 } else { v & 0x0f }))
    })
}

struct Controller {
    /// The command being received (`None`: the next byte is one).
    cmd: Option<u8>,
    ram: Vec<u8>,
    ptr: usize,
    /// Waveform bytes loaded with 0x20.
    lut: Vec<u8>,
    /// What a read command answers, and how much of it was clocked out.
    reply: Vec<u8>,
    reply_pos: usize,
    /// `PON` sent (and no `POF` since).
    on: bool,
    busy_until: u64,
    refresh: Option<Refresh>,
}

impl Controller {
    fn new() -> Self {
        Controller {
            cmd: None,
            ram: vec![0x11; RAM_LEN],
            ptr: 0,
            lut: Vec::new(),
            reply: Vec::new(),
            reply_pos: 0,
            on: false,
            busy_until: 0,
            refresh: None,
        }
    }

    /// Hardware reset: registers and the loaded waveform; the RAM keeps its image.
    fn reset(&mut self) {
        let ram = std::mem::take(&mut self.ram);
        *self = Controller { ram, ..Controller::new() };
    }
}

pub struct FrameEpd {
    ctrl: Vec<Controller>,
    /// Bit n: controller n's chip select is low.
    selected: u8,
    /// The controllers' logic supply is on.
    powered: bool,
    /// RST is asserted.
    in_reset: bool,
    /// The PMIC's rails are up (refreshes change the glass).
    rails: bool,
    pub temperature_c: i8,
    pub flashing: bool,
    pub busy_stuck: bool,
    pub frame: SharedFrame,
    pub refresh_count: u64,
}

impl Default for FrameEpd {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameEpd {
    pub fn new() -> Self {
        let mut frame = Frame::new(WIDTH, HEIGHT);
        frame.rgb = Some(vec![255; WIDTH * HEIGHT * 3]);
        FrameEpd {
            ctrl: (0..CONTROLLERS).map(|_| Controller::new()).collect(),
            selected: 0,
            powered: false,
            in_reset: false,
            rails: false,
            temperature_c: 22,
            flashing: true,
            busy_stuck: false,
            frame: Arc::new(Mutex::new(frame)),
            refresh_count: 0,
        }
    }

    pub fn frame(&self) -> SharedFrame {
        self.frame.clone()
    }

    /// The logic supply. Off, the controllers lose their registers and RAM (a refresh in
    /// progress stops where it is) and answer nothing; the glass keeps its image.
    pub fn set_power(&mut self, now: u64, on: bool) {
        if on == self.powered {
            return;
        }
        self.update(now);
        self.powered = on;
        self.ctrl = (0..CONTROLLERS).map(|_| Controller::new()).collect();
    }

    /// The shared RST line (asserted = low).
    pub fn set_reset(&mut self, now: u64, asserted: bool) {
        if asserted && !self.in_reset {
            self.update(now);
            self.ctrl.iter_mut().for_each(Controller::reset);
        }
        self.in_reset = asserted;
    }

    /// The chip selects (bit n: controller n selected). A select falling starts a command.
    pub fn set_selected(&mut self, mask: u8) {
        let fell = mask & !self.selected;
        for (i, c) in self.ctrl.iter_mut().enumerate() {
            if fell >> i & 1 != 0 {
                c.cmd = None;
            }
        }
        self.selected = mask;
    }

    /// The PMIC's power good: the high voltages a refresh needs to move the particles.
    pub fn set_rails(&mut self, good: bool) {
        self.rails = good;
    }

    fn live(&self) -> bool {
        self.powered && !self.in_reset
    }

    /// A controller is selected and powered, so drives MISO.
    pub fn driving_miso(&self) -> bool {
        self.live() && self.selected != 0
    }

    /// Bytes on the bus (MOSI), returning MISO: what the one selected controller answers
    /// (several answer wired-AND, none leaves MISO low).
    pub fn spi(&mut self, now: u64, mosi: &[u8], miso_len: usize) -> Vec<u8> {
        let n = mosi.len().max(miso_len);
        let mut miso = vec![0u8; miso_len];
        if !self.live() || self.selected == 0 {
            return miso;
        }
        for i in 0..n {
            let b = mosi.get(i).copied().unwrap_or(0);
            let mut out = 0xffu8;
            let mut refreshed = false;
            for k in 0..CONTROLLERS {
                if self.selected >> k & 1 != 0 {
                    let (o, drf) = self.byte(now, k, b);
                    out &= o;
                    refreshed |= drf;
                }
            }
            if refreshed {
                self.refresh_count += 1;
            }
            if let Some(m) = miso.get_mut(i) {
                *m = out;
            }
        }
        miso
    }

    /// One byte to controller `k`: (what it drives on MISO, a refresh started).
    fn byte(&mut self, now: u64, k: usize, b: u8) -> (u8, bool) {
        let temp = self.temperature_c as u8;
        let rails = self.rails;
        let c = &mut self.ctrl[k];
        let Some(cmd) = c.cmd else {
            c.cmd = Some(b);
            c.reply.clear();
            c.reply_pos = 0;
            match b {
                0x10 => c.ptr = 0,
                0x20 => c.lut.clear(),
                0x04 => {
                    c.on = true;
                    c.busy_until = now + POWER_NS;
                }
                0x02 => {
                    c.on = false;
                    c.busy_until = now + POWER_NS;
                }
                0x12 => {
                    let drives = c.on && rails;
                    if !drives {
                        log::debug!("frame epd: controller {k} refresh without PON or the PMIC's rails");
                    }
                    let play = match Waveform::spectra6(&c.lut) {
                        Some(w) => {
                            let start = match &self.frame.lock().rgb {
                                Some(rgb) => band(k, &c.ram).map(|(i, _)| rgb.as_chunks().0[i]).collect(),
                                None => Vec::new(),
                            };
                            // The weak rails are the PMIC's; the firmware's fast mode was tuned on them
                            Play::Loaded(WaveformRefresh::new(w, &Response::SPECTRA, CLOCK, 0, DEFAULT_RAILS, start))
                        }
                        None => Play::BuiltIn { shown: 0 },
                    };
                    let r = Refresh { start: now, play, drives };
                    c.busy_until = now + r.duration_ns();
                    log::debug!("frame epd: controller {k} refresh, {} ms", r.duration_ns() / MS);
                    c.refresh = Some(r);
                    return (0, true);
                }
                // Temperature (TSC): integer degrees, then fraction
                0x40 => c.reply = vec![temp, 0],
                // Power data the firmware hands to the PMIC (each must be <= 120; epdSetPower):
                // what the board's own PMIC defaults correspond to (pmic.cpp initPmicData)
                0x9b => c.reply = vec![44, 74, 54, 34],
                // VCOM (nonzero; the firmware takes 128 off it)
                0x8a => c.reply = vec![158],
                // Status: bit 0 = the controller is ready (epdCheckDriverICStatus)
                0xf2 => c.reply = vec![0x01, 0x00, 0x00],
                _ => {}
            }
            return (0, false);
        };
        match cmd {
            0x10 => {
                if let Some(m) = c.ram.get_mut(c.ptr) {
                    *m = b;
                }
                c.ptr += 1;
            }
            0x20 if c.lut.len() < 1024 => c.lut.push(b),
            _ => {}
        }
        let out = c.reply.get(c.reply_pos).copied().unwrap_or(0);
        c.reply_pos += 1;
        (out, false)
    }

    /// BUSY (any controller): what the BUSY_N lines say, before the board inverts them.
    pub fn busy(&self, now: u64) -> bool {
        self.busy_stuck || self.ctrl.iter().any(|c| now < c.busy_until)
    }

    pub fn next_event(&self, now: u64) -> Option<u64> {
        self.ctrl
            .iter()
            .flat_map(|c| {
                let stage = c.refresh.as_ref().map(|r| r.start + r.next_ns());
                stage.into_iter().chain(Some(c.busy_until))
            })
            .filter(|&t| t > now)
            .min()
    }

    /// Advance the refreshes in progress to `now`.
    pub fn update(&mut self, now: u64) {
        for k in 0..CONTROLLERS {
            let Some(mut r) = self.ctrl[k].refresh.take() else { continue };
            let elapsed = now.saturating_sub(r.start);
            let done = elapsed >= r.duration_ns();
            match &mut r.play {
                Play::BuiltIn { shown } => {
                    let mut stage = None;
                    while let Some((at, what)) = otp_stage(*shown)
                        && at * MS <= elapsed
                    {
                        stage = Some(what);
                        *shown += 1;
                    }
                    if let Some(what) = stage
                        && r.drives
                        && (what.is_none() || self.flashing)
                    {
                        self.show(k, what);
                    }
                }
                Play::Loaded(w) if elapsed >= w.next_ns() => {
                    w.advance(elapsed);
                    if r.drives && (done || self.flashing) {
                        w.paint(&mut self.frame.lock(), band(k, &self.ctrl[k].ram));
                    }
                }
                Play::Loaded(_) => {}
            }
            if !done {
                self.ctrl[k].refresh = Some(r);
            }
        }
    }

    /// Show a solid flash color, or (`None`) the controller's image, on its band.
    fn show(&mut self, k: usize, solid: Option<u8>) {
        let mut frame = self.frame.lock();
        let frame = &mut *frame;
        let rgb = frame.rgb.get_or_insert_with(|| vec![255; WIDTH * HEIGHT * 3]);
        for (i, code) in band(k, &self.ctrl[k].ram) {
            let c = rgb_of(solid.unwrap_or(code));
            rgb[i * 3..i * 3 + 3].copy_from_slice(&c);
            frame.pixels[i] = darkness(c);
        }
        frame.generation += 1;
    }

    /// Save point state: the glass, and with `powered` the controllers (a refresh in
    /// progress is not saved: the caller waits for BUSY to end).
    pub fn save_state(&self, w: &mut StateWriter, powered: bool) {
        {
            let frame = self.frame.lock();
            w.bytes(&frame.pixels);
            w.opt_bytes(frame.rgb.as_deref());
        }
        w.u64(self.refresh_count);
        if !powered {
            return;
        }
        for v in [self.powered, self.in_reset, self.rails] {
            w.bool(v);
        }
        w.u8(self.selected);
        for c in &self.ctrl {
            w.opt_u64(c.cmd.map(u64::from));
            w.bytes(&c.ram);
            w.u64(c.ptr as u64);
            w.bytes(&c.lut);
            w.bytes(&c.reply);
            w.u64(c.reply_pos as u64);
            w.bool(c.on);
            w.u64(c.busy_until);
        }
    }

    /// Load `save_state` output. Without `powered` the controllers come back unpowered,
    /// the glass showing the saved image.
    pub fn restore_state(&mut self, r: &mut StateReader, powered: bool) -> anyhow::Result<()> {
        {
            let mut frame = self.frame.lock();
            r.fill_u8(&mut frame.pixels)?;
            match (frame.rgb.as_mut(), r.opt_bytes()?) {
                (Some(dst), Some(src)) if dst.len() == src.len() => dst.copy_from_slice(src),
                _ => anyhow::bail!("save point display is of a different panel type"),
            }
            frame.generation += 1;
        }
        self.refresh_count = r.u64()?;
        self.ctrl = (0..CONTROLLERS).map(|_| Controller::new()).collect();
        (self.powered, self.in_reset, self.rails, self.selected) = (false, false, false, 0);
        if !powered {
            return Ok(());
        }
        for v in [&mut self.powered, &mut self.in_reset, &mut self.rails] {
            *v = r.bool()?;
        }
        self.selected = r.u8()?;
        for c in &mut self.ctrl {
            c.cmd = r.opt_u64()?.map(|v| v as u8);
            r.fill_u8(&mut c.ram)?;
            c.ptr = r.u64()? as usize;
            c.lut = r.bytes()?.to_vec();
            c.reply = r.bytes()?.to_vec();
            c.reply_pos = r.u64()? as usize;
            c.on = r.bool()?;
            c.busy_until = r.u64()?;
        }
        Ok(())
    }

    pub fn diagnostics(&self, now: u64) -> String {
        let busy: Vec<bool> = self.ctrl.iter().map(|c| now < c.busy_until).collect();
        format!(
            "frame epd: powered={} reset={} rails={} selected={:#04x} busy={busy:?} refreshes={}",
            self.powered, self.in_reset, self.rails, self.selected, self.refresh_count
        )
    }
}

/// What a viewer sees for a pixel code (codes 4 and 7 leave the particles white).
fn rgb_of(code: u8) -> [u8; 3] {
    match code {
        BLACK => [0, 0, 0],
        YELLOW => [255, 255, 0],
        RED => [255, 0, 0],
        BLUE => [0, 0, 255],
        GREEN => [0, 255, 0],
        _ => [255, 255, 255],
    }
}

#[cfg(test)]
mod tests {
    use super::super::epd_waveform::tables::*;
    use super::*;

    /// A fast waveform with a long shake and a short last push for black.
    fn fast_lut() -> Vec<u8> {
        let timeline = [(1, ([LV_0; 3], [4, 4, 0], 24), idle(8)), END];
        let black = [(1, pump(4, LV_S, 4, 24), k(8)), END];
        let white = [(1, pump(4, LV_S, 4, 6), pump(3, LV_W, 16, 8)), END];
        build(timeline, [black, white, white, white, white, white, white, white])
    }

    /// The firmware's `uc3SecLUT` (lib/frame/src/epd.cpp): black gets its 24 frames of K in
    /// the pauses of white's pump.
    fn firmware_lut() -> Vec<u8> {
        let row = |a, b| (1, pump(4, a, 4, 6), pump(3, b, 16, 8));
        let timeline = [(1, ([LV_0; 3], [4, 4, 0], 6), ([LV_0; 3], [3, 16, 0], 8)), END];
        let mut tracks = [[row(LV_S, LV_W), END]; 8];
        tracks[0] = [row(LV_S, LV_0), END];
        build(timeline, tracks)
    }

    #[test]
    fn decodes_the_firmwares_fast_waveform() {
        // The start of its blocks 0..2, as in the firmware
        let lut = firmware_lut();
        assert_eq!(lut[7..18], [0xef, 0xff, 0xff, 0xbf, 0xbf, 0xff, 0x3f, 0x6f, 0xfe, 0xff, 0xfd]);
        assert_eq!(lut[96..106], [0xf5, 0xf7, 0xbf, 0xbf, 0xff, 0x3f, 0x6f, 0xfe, 0xff, 0xfd]);
        assert_eq!(lut[184..194], [0xf5, 0xf6, 0xbf, 0xbf, 0xff, 0x3f, 0x6f, 0xfe, 0xff, 0xfd]);
        // Block 0 alone, also 200 frames
        let mut old = vec![0xffu8; 800];
        old[7] = 0xef;
        old[8..19].copy_from_slice(&[0xff, 0xff, 0xbf, 0xbf, 0xff, 0xfc, 0xfd, 0xff, 0xff, 0xef, 0xff]);
        for t in [lut, fast_lut(), old] {
            assert_eq!(Waveform::spectra6(&t).unwrap().frames(), 200, "4 seconds");
        }
    }

    /// The firmware's sequence: select all, a command, deselect.
    fn cmd(p: &mut FrameEpd, now: u64, mask: u8, bytes: &[u8]) -> Vec<u8> {
        p.set_selected(mask);
        let mut miso = Vec::new();
        for &b in bytes {
            miso.extend(p.spi(now, &[b], 1));
        }
        p.set_selected(0);
        miso
    }

    fn pixel(p: &FrameEpd, x: usize, y: usize) -> [u8; 3] {
        let f = p.frame.lock();
        let i = (y * WIDTH + x) * 3;
        f.rgb.as_ref().unwrap()[i..i + 3].try_into().unwrap()
    }

    #[test]
    fn status_reads_need_power_and_a_select() {
        let mut p = FrameEpd::new();
        assert_eq!(cmd(&mut p, 0, 1, &[0xf2, 0, 0, 0]), [0; 4], "unpowered");
        p.set_power(0, true);
        assert_eq!(cmd(&mut p, 0, 1 << 3, &[0xf2, 0, 0, 0]), [0, 1, 0, 0]);
        assert_eq!(cmd(&mut p, 0, 0, &[0xf2, 0, 0, 0]), [0; 4], "nothing selected");
        assert_eq!(cmd(&mut p, 0, 1, &[0x8a, 0])[1], 158);
    }

    /// The image as `epdWriteImage` sends it: a red pixel at (1300, 7) in band 4, a blue
    /// one at (2559, 1439) in band 7; then a refresh with the built-in waveform.
    #[test]
    fn image_bands_and_color_refresh() {
        let mut p = FrameEpd::new();
        p.set_power(0, true);
        p.set_rails(true);
        for k in 0..CONTROLLERS {
            let mut data = vec![0x10];
            let mut ram = vec![0x11u8; RAM_LEN];
            if k == 4 {
                ram[3 * LINE + 20] = 0x13; // line 3 = rows 6/7, column 1280 + 20
            }
            if k == 7 {
                ram[719 * LINE + 79] = 0x15;
            }
            data.extend(ram);
            cmd(&mut p, 0, 1 << k, &data);
        }
        cmd(&mut p, 0, 0xff, &[0x04]);
        cmd(&mut p, 30 * MS, 0xff, &[0x12, 0x01]);
        assert_eq!(p.refresh_count, 1, "one refresh, eight controllers");
        assert!(p.busy(31 * MS));
        p.update(30 * MS + OTP_IMAGE_MS * MS);
        assert_eq!(pixel(&p, 1300, 7), [255, 0, 0]);
        assert_eq!(pixel(&p, 1300, 6), [255, 255, 255]);
        assert_eq!(pixel(&p, 2559, 1439), [0, 0, 255]);
        assert!(p.busy(30 * MS + OTP_IMAGE_MS * MS));
        assert!(!p.busy(30 * MS + OTP_REFRESH_MS * MS));
    }

    /// Fast mode: the loaded waveform is 4 s and turns every code but black white.
    #[test]
    fn fast_refresh_with_the_loaded_waveform() {
        for lut in [fast_lut(), firmware_lut()] {
            fast_refresh(&lut);
        }
    }

    fn fast_refresh(table: &[u8]) {
        let mut p = FrameEpd::new();
        p.set_power(0, true);
        p.set_rails(true);
        let mut data = vec![0x10, 0x02, 0x33];
        data.resize(1 + RAM_LEN, 0x11);
        cmd(&mut p, 0, 1, &data);
        cmd(&mut p, 0, 0xff, &[0x04]);
        let mut lut = vec![0x20];
        lut.extend(table);
        cmd(&mut p, 0, 0xff, &lut);
        cmd(&mut p, 0, 0xff, &[0x12, 0x01]);
        p.update(4000 * MS);
        assert!(!p.busy(4000 * MS));
        assert_eq!(pixel(&p, 0, 0), [0, 0, 0], "black stays black");
        assert_eq!(pixel(&p, 0, 1), [255, 255, 255], "yellow comes out white");
        assert_eq!(pixel(&p, 1, 0), [255, 255, 255], "red comes out white");
        // A reset drops the loaded waveform: the next refresh is the built-in one.
        p.set_reset(5000 * MS, true);
        p.set_reset(5001 * MS, false);
        cmd(&mut p, 5002 * MS, 0xff, &[0x04]);
        cmd(&mut p, 5002 * MS, 0xff, &[0x12, 0x01]);
        assert!(p.busy(5002 * MS + 10_000 * MS));
    }

    #[test]
    fn no_change_without_the_rails() {
        let mut p = FrameEpd::new();
        p.set_power(0, true);
        let mut data = vec![0x10];
        data.resize(1 + RAM_LEN, 0x00);
        cmd(&mut p, 0, 1, &data);
        cmd(&mut p, 0, 0xff, &[0x04]);
        cmd(&mut p, 0, 0xff, &[0x12, 0x01]);
        p.update(OTP_REFRESH_MS * MS);
        assert_eq!(pixel(&p, 0, 0), [255, 255, 255]);
    }
}
