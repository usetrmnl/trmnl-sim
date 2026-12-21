//! UltraChip UC8179 e-paper controller driving a 7.5" 800x480 B/W panel
//! (TRMNL OG). Commands arrive either as bytes from a SPI host or bit-banged
//! over GPIO. Refreshes are simulated by integrating the LUT waveform so
//! grayscale, fast/partial modes and flashing all look roughly like hardware.
//!
//! The same command set also drives color panels with one image plane (`DTM1`) and a
//! long built-in refresh ([`ColorPanel`]): the 4-color
//! black/white/yellow/red panel of the TRMNL BWRY (GDEM075F52, 2 bits/pixel) and the
//! 7.3" Spectra 6 panel of the Seeed reTerminal E1002 (GDEP073E01, 4 bits/pixel).
//! The Waveshare 7.5" black/white/red panel ([`ColorPanel::Bwr`]) instead has two 1-bit
//! planes: black/white in `DTM1`, red in `DTM2`. The one-plane panels play a waveform table
//! loaded into register 0x20 instead of their own if `PSR` selects it (their fast and partial
//! modes, see `epd_waveform`).
//!
//! Other black-and-white UC81xx panels (5.83" 648x480, 3.68" 792x528) are the same
//! controller at another size ([`Uc8179::with_size`]).
//!
//! Their waveforms are either the LUT registers 0x21..0x25 (`PSR` bit 5), played as written
//! at the frame rate `PLL` sets and the voltages `PWR` sets, or one of the panel's own, picked
//! by the forced temperature ([`OtpWaveform`]).

use std::sync::Arc;

use parking_lot::Mutex;
use sim_api::{Frame, SharedFrame};

use super::epd_waveform::{DEFAULT_RAILS, FrameClock, Rails, Response, Waveform, WaveformRefresh, darkness};
use crate::savepoint::{StateReader, StateWriter, read_f32s_into};

/// The TRMNL OG's 7.5" panel.
pub const WIDTH: usize = 800;
pub const HEIGHT: usize = 480;
const MS: u64 = 1_000_000;
/// Longest waveform table a color controller holds.
const TABLE_MAX: usize = 1024;

/// The levels of a black-and-white panel's LUT: the source at VCOM, or on one of the rails.
/// VDHR, the red pigment's rail on other panels, has VDH's sign: a weaker push to black.
const LV_VDH: u8 = 1;
const LV_VDL: u8 = 2;
const LV_VDHR: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Phase {
    level: u8,
    frames: u32,
}

fn to_black(frames: u32) -> Phase {
    Phase { level: LV_VDH, frames }
}

fn to_white(frames: u32) -> Phase {
    Phase { level: LV_VDL, frames }
}

/// A black-and-white panel's `PWR` after a reset: VDH and VDL at 14 V, VDHR at 3 V.
const KW_RAILS: Rails = [0x07, 0x17, 0x3a, 0x3a, 0x03, 0x00];
/// The VDH and VDL [`K_BLACK`] and [`K_WHITE`] hold for, which every register waveform
/// bb_epaper has for these panels sets (`PWR` 0x3f).
const RAIL_VOLTS: f32 = 15.0;

/// The frame rates of `PLL` FRS[3:0], in Hz (UC8179 datasheet, R30h).
const FRAME_HZ: [u64; 16] = [5, 10, 15, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 130, 150, 200];

/// The waveforms in the memory of a black-and-white 7.5" panel. A forced temperature (`CCSET`
/// TSFIX, then `TSSET`) no real panel reaches picks the ones after the first; the TRMNL OG uses
/// those with the server's temperature profile 1 (bb_epaper EP75_800x480_GEN2 and _4GRAY_GEN2).
/// Their real frames aren't known: these are made up to have the right effect and, for the last
/// two, the right length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OtpWaveform {
    Full,
    /// 0x5a: the full refresh with shorter flashes.
    Fast,
    /// 0x5f: 4 grays from both planes, in 1.5 s.
    FourGray,
    /// 0x6e: drives only the pixels whose OLD and NEW differ, without flashes, in 435 ms
    /// (GxEPD2's measurement for the GDEY075T7).
    Partial,
}

impl OtpWaveform {
    fn select(cascade: u8, forced_temp: u8) -> Self {
        match forced_temp {
            _ if cascade & 0x02 == 0 => OtpWaveform::Full,
            0x5f => OtpWaveform::FourGray,
            0x6e => OtpWaveform::Partial,
            0x5a.. => OtpWaveform::Fast,
            _ => OtpWaveform::Full,
        }
    }

    /// What a pixel goes through whose color goes from `old` to `new` (true = black).
    fn schedule(self, old: bool, new: bool) -> Vec<Phase> {
        let flash = |n| match new {
            true => vec![to_white(n), to_black(n), to_white(n), to_black(n * 2)],
            false => vec![to_black(n), to_white(n), to_black(n), to_white(n * 2)],
        };
        match self {
            OtpWaveform::Full => flash(18),
            OtpWaveform::Fast => flash(8),
            // The planes hold the gray as in bb_epaper's register waveforms for this panel; the
            // two middle grays end with those waveforms' last pushes, so they come out the same.
            OtpWaveform::FourGray => {
                let mut s = vec![to_black(16), to_white(16), to_black(16)];
                s.extend(match (old, new) {
                    (false, false) => vec![to_white(27)],
                    (false, true) => vec![to_white(10), to_black(6), to_white(8), to_black(3)],
                    (true, false) => vec![to_white(11), to_black(4), to_white(6), to_black(6)],
                    (true, true) => vec![to_black(27)],
                });
                s
            }
            OtpWaveform::Partial => match (old, new) {
                (false, true) => vec![to_black(22)],
                (true, false) => vec![to_white(22)],
                _ => vec![Phase { level: 0, frames: 22 }],
            },
        }
    }
}

/// How far one frame at each driven level moves a pixel: a fraction of the way to black
/// (`vdh`, `vdhr`) or to white (`vdl`).
#[derive(Clone, Copy)]
struct FrameResponse {
    vdh: f32,
    vdl: f32,
    vdhr: f32,
}

impl FrameResponse {
    /// `rails` is `PWR`, for a register waveform. A frame's effect grows with its length and its
    /// voltage: half as long, or at half the voltage, two frames do the work of one.
    fn new((k_black, k_white): (f32, f32), frame_ns: u64, rails: Option<&Rails>) -> Self {
        let volts = |byte: usize| rails.map_or(RAIL_VOLTS, |r| 2.4 + 0.2 * (r[byte] & 0x3f) as f32);
        let frames = frame_ns as f32 / (20 * MS) as f32;
        let moved = |k: f32, volts: f32| 1.0 - (1.0 - k).powf(frames * volts / RAIL_VOLTS);
        FrameResponse { vdh: moved(k_black, volts(2)), vdl: moved(k_white, volts(3)), vdhr: moved(k_black, volts(4)) }
    }
}

/// Pixel codes of the color panels, as the host sends them (Spectra 6 has no code 4).
const BWRY_BLACK: u8 = 0;
const BWRY_WHITE: u8 = 1;
const BWRY_YELLOW: u8 = 2;
const BWRY_RED: u8 = 3;
const SPECTRA_BLUE: u8 = 5;
const SPECTRA_GREEN: u8 = 6;

/// A color panel with a built-in (OTP) refresh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorPanel {
    /// Black/white/red, two 1-bit planes as the KWR mode of the UC8179 takes them with
    /// `CDI` DDX=01 (Waveshare 7.5" V2 B, bb_epaper EP75R_800x480): `DTM1` 1 = white,
    /// 0 = black; `DTM2` 1 = red (over either). Held in the controller's OLD/NEW planes.
    Bwr,
    /// Black/white/yellow/red, 2 bits per pixel (TRMNL BWRY).
    Bwry,
    /// E Ink Spectra 6: black/white/yellow/red/blue/green, 4 bits per pixel (reTerminal E1002).
    Spectra6,
}

/// The color panels' PLL after a reset. The E1004's fast mode sets none (bb_epaper
/// `epd133_spectra_fast`) and takes about 3.5 s, which is this rate code's 20 ms per frame.
const COLOR_PLL: u8 = 0x02;

/// The color refresh: the OTP waveform shakes the particles with rapid flashes (one
/// color every `COLOR_FLASH_MS`) until `image_ms`, then the image settles; BUSY ends at
/// `refresh_ms` (the firmware waits up to 30-35 s).
const COLOR_FLASH_MS: u64 = 100;

impl ColorPanel {
    fn bits(self) -> usize {
        match self {
            ColorPanel::Bwr => 1,
            ColorPanel::Bwry => 2,
            ColorPanel::Spectra6 => 4,
        }
    }

    fn ram_len(self, pixels: usize) -> usize {
        pixels * self.bits() / 8
    }

    /// Image RAM filled with white (none for BWR, which uses the OLD/NEW planes).
    fn white_ram(self, pixels: usize) -> Vec<u8> {
        if self == ColorPanel::Bwr {
            return Vec::new();
        }
        let per_byte = 8 / self.bits();
        let byte = (0..per_byte).fold(0u8, |b, _| b << self.bits() | BWRY_WHITE);
        vec![byte; self.ram_len(pixels)]
    }

    /// Pixel `i`'s code in image RAM (leftmost pixel in the high bits).
    fn code(self, ram: &[u8], i: usize) -> u8 {
        let bits = self.bits();
        let per_byte = 8 / bits;
        ram[i / per_byte] >> (8 - bits * (i % per_byte + 1)) & ((1 << bits) - 1) as u8
    }

    /// What a viewer sees for a code (undefined codes leave the particles white).
    fn rgb(self, code: u8) -> [u8; 3] {
        match (self, code) {
            (_, BWRY_BLACK) => [0, 0, 0],
            (_, BWRY_YELLOW) => [255, 255, 0],
            (_, BWRY_RED) => [255, 0, 0],
            (ColorPanel::Spectra6, SPECTRA_BLUE) => [0, 0, 255],
            (ColorPanel::Spectra6, SPECTRA_GREEN) => [0, 255, 0],
            _ => [255, 255, 255],
        }
    }

    /// The colors the refresh flashes through.
    fn flashes(self) -> &'static [u8] {
        match self {
            ColorPanel::Bwr => &[BWRY_BLACK, BWRY_WHITE, BWRY_RED, BWRY_WHITE],
            ColorPanel::Bwry => &[BWRY_BLACK, BWRY_WHITE],
            ColorPanel::Spectra6 => {
                &[BWRY_BLACK, BWRY_WHITE, BWRY_RED, BWRY_YELLOW, SPECTRA_BLUE, SPECTRA_GREEN, BWRY_WHITE]
            }
        }
    }

    /// The frame times of the panel's usual controller (see [`Uc8179::with_frame_clock`]).
    fn frame_clock(self) -> FrameClock {
        match self {
            ColorPanel::Spectra6 => FrameClock::SPECTRA,
            ColorPanel::Bwr | ColorPanel::Bwry => FrameClock::BWRY,
        }
    }

    /// Decode a waveform table from register 0x20.
    fn waveform(self, table: &[u8]) -> Option<(Waveform, &'static Response)> {
        match self {
            ColorPanel::Bwr => None,
            ColorPanel::Bwry => Waveform::bwry(table).map(|w| (w, &Response::BWRY)),
            ColorPanel::Spectra6 => Waveform::spectra6(table).map(|w| (w, &Response::SPECTRA)),
        }
    }

    fn image_ms(self) -> u64 {
        match self {
            ColorPanel::Bwr => 11_000,
            ColorPanel::Bwry => 9_000,
            ColorPanel::Spectra6 => 12_000,
        }
    }

    fn refresh_ms(self) -> u64 {
        match self {
            ColorPanel::Bwr => 16_000,
            ColorPanel::Bwry => 16_000,
            ColorPanel::Spectra6 => 19_000,
        }
    }

    /// Stage `i` of the refresh: (start ms, what the panel shows from then on, a solid
    /// color or `None` for the image).
    fn stage(self, i: usize) -> Option<(u64, Option<u8>)> {
        let flashes = (self.image_ms() / COLOR_FLASH_MS) as usize;
        let colors = self.flashes();
        match i {
            _ if i < flashes => Some((i as u64 * COLOR_FLASH_MS, Some(colors[i % colors.len()]))),
            _ if i == flashes => Some((self.image_ms(), None)),
            _ => None,
        }
    }
}

/// Particle response per 50 Hz frame of drive at 15 V: each frame towards black moves a pixel this
/// fraction of the way to full black, each frame towards white this fraction of the way
/// to white (white particles respond faster). With [`optical`], fitted so bb_epaper's
/// 4-gray waveforms for the 7.5" panel land on the intended 0/85/170/255 and the OTP
/// full refresh on solid black and white. Other panels respond differently (see
/// [`Uc8179::with_response`]).
const K_BLACK: f32 = 0.1425;
const K_WHITE: f32 = 0.3425;

/// The Xteink X3's 3.68" panel: much faster to black, slower to white, fitted the same way
/// to bb_epaper's epd368g_init (whose gray levels are 4 frames towards black, and 21
/// towards black then 4 towards white). They play at `PLL` 0x09, 80 Hz, where a frame moves a
/// pixel 0.214 of the way to black and 0.2126 to white.
pub const X3_RESPONSE: (f32, f32) = (0.3197, 0.3178);

/// How dark a pixel looks for a particle state (0 = white .. 1 = black): a mild S-curve,
/// as partly-driven particles scatter less light than their position suggests.
fn optical(d: f32) -> f32 {
    const S: f32 = 0.9;
    (d + S * d * (1.0 - d) * (2.0 * d - 1.0)).clamp(0.0, 1.0)
}

/// A refresh in progress: a per-pixel drive schedule played out over time.
struct Refresh {
    start: u64,
    /// Time per waveform frame.
    frame_ns: u64,
    /// Per LUT (index = old<<1 | new, in "color" space: 1=black), the flattened phases.
    schedules: [Vec<Phase>; 4],
    response: FrameResponse,
    total_frames: u32,
    /// Pixel-space region being refreshed (x0, y0, x1, y1) exclusive.
    region: (usize, usize, usize, usize),
    /// Per-pixel LUT selector for the region.
    sel: Vec<u8>,
    /// Darkness at start (0.0..1.0) for the region.
    start_state: Vec<f32>,
    frames_done: u32,
}

pub struct Uc8179 {
    /// Panel size in pixels (the source x gate lines).
    w: usize,
    h: usize,
    // Serial interface
    cs: bool,
    dc: bool,
    sck: bool,
    rst: bool,
    shift: u8,
    nbits: u8,
    /// Bits the panel drives on MOSI when answering a read command.
    read_bits: Vec<bool>,
    read_pos: usize,
    pub mosi_out: Option<bool>,

    cmd: u8,
    args: Vec<u8>,
    data_ptr: usize,
    old: Vec<u8>,
    new: Vec<u8>,
    luts: [[u8; 42]; 6], // 0x20..=0x25
    psr: u8,
    cdi: [u8; 2],
    pll: u8,
    partial_mode: bool,
    window: (usize, usize, usize, usize),
    cascade: u8,
    forced_temp: u8,
    powered: bool,
    asleep: bool,
    busy_until: u64,
    refresh: Option<Refresh>,
    pub rev: u32,
    pub temperature_c: i8,

    /// Physical particle state, 0.0 = white, 1.0 = black.
    state: Vec<f32>,
    /// Particle response per frame of drive towards black and white (see [`K_BLACK`]).
    k_black: f32,
    k_white: f32,
    /// Color panel: its kind and image RAM, and the refresh in progress
    /// (start, stages shown so far).
    color: Option<(ColorPanel, Vec<u8>)>,
    /// Show the flashes of a color refresh (else the old image stays up).
    pub flashing: bool,
    color_refresh: Option<(u64, usize)>,
    /// The rail voltages (PWR).
    rails: Rails,
    /// Color panel: the second PSR byte (bit 7 plays the table instead of the built-in
    /// waveform), and the waveform table loaded into register 0x20.
    psr2: u8,
    table: Vec<u8>,
    clock: FrameClock,
    /// The refresh in progress is a loaded waveform's: its start, and the waveform playing.
    waveform_refresh: Option<(u64, WaveformRefresh)>,
    pub frame: SharedFrame,
    pub refresh_count: u64,
    /// Fault: BUSY_N held low forever (the controller never finishes).
    pub busy_stuck: bool,
}

impl Uc8179 {
    pub fn new(rev: u32) -> Self {
        Self::with_size(rev, WIDTH, HEIGHT)
    }

    /// A black-and-white panel of another size (`w` a multiple of 8).
    pub fn with_size(rev: u32, w: usize, h: usize) -> Self {
        let frame = Frame::new(w, h);
        Uc8179 {
            w,
            h,
            cs: true,
            dc: true,
            sck: false,
            rst: true,
            shift: 0,
            nbits: 0,
            read_bits: Vec::new(),
            read_pos: 0,
            mosi_out: None,
            cmd: 0,
            args: Vec::new(),
            data_ptr: 0,
            old: vec![0; w / 8 * h],
            new: vec![0; w / 8 * h],
            luts: [[0; 42]; 6],
            psr: 0x1f,
            cdi: [0x11, 0x07],
            pll: 0x06,
            partial_mode: false,
            window: (0, 0, w, h),
            cascade: 0,
            forced_temp: 0,
            powered: false,
            asleep: false,
            busy_until: 0,
            refresh: None,
            rev,
            temperature_c: 22,
            state: vec![0.0; w * h],
            k_black: K_BLACK,
            k_white: K_WHITE,
            color: None,
            color_refresh: None,
            psr2: 0,
            rails: KW_RAILS,
            table: Vec::new(),
            clock: FrameClock::BWRY,
            waveform_refresh: None,
            flashing: true,
            frame: Arc::new(Mutex::new(frame)),
            refresh_count: 0,
            busy_stuck: false,
        }
    }

    /// A panel whose particles respond differently to the drive: per frame towards black
    /// they move `k_black` of the way to black, towards white `k_white` of the way to white.
    pub fn with_response(mut self, (k_black, k_white): (f32, f32)) -> Self {
        self.k_black = k_black;
        self.k_white = k_white;
        self
    }

    /// A color panel whose controller has other frame times than its kind's usual one.
    pub fn with_frame_clock(mut self, clock: FrameClock) -> Self {
        self.clock = clock;
        self
    }

    pub fn color_panel(&self) -> Option<ColorPanel> {
        self.color.as_ref().map(|c| c.0)
    }

    /// The 4-color (black/white/yellow/red) panel variant.
    pub fn new_bwry(rev: u32) -> Self {
        Self::new_color(rev, ColorPanel::Bwry)
    }

    /// A color panel variant.
    pub fn new_color(rev: u32, kind: ColorPanel) -> Self {
        Self::new_color_sized(rev, kind, WIDTH, HEIGHT)
    }

    /// A color panel of another size.
    pub fn new_color_sized(rev: u32, kind: ColorPanel, w: usize, h: usize) -> Self {
        let mut p = Self::with_size(rev, w, h);
        p.color = Some((kind, kind.white_ram(w * h)));
        p.clock = kind.frame_clock();
        p.pll = COLOR_PLL;
        p.rails = DEFAULT_RAILS;
        p.frame.lock().rgb = Some(vec![255; w * h * 3]);
        p
    }

    /// Save point state: the image on the glass, and with `powered` the controller's
    /// registers and image RAM (for later differential refreshes). A refresh in progress
    /// is not saved (the caller waits for BUSY to end).
    pub fn save_state(&self, w: &mut StateWriter, powered: bool) {
        w.f32s(&self.state);
        {
            let frame = self.frame.lock();
            w.bytes(&frame.pixels);
            w.opt_bytes(frame.rgb.as_deref());
        }
        w.u64(self.refresh_count);
        if !powered {
            return;
        }
        for v in [self.cs, self.dc, self.sck, self.rst, self.partial_mode, self.powered, self.asleep] {
            w.bool(v);
        }
        w.u8(self.shift);
        w.u8(self.nbits);
        w.u8(self.cmd);
        w.bytes(&self.args);
        w.u64(self.data_ptr as u64);
        w.bytes(&self.old);
        w.bytes(&self.new);
        w.bytes(self.luts.as_flattened());
        w.u8(self.psr);
        w.bytes(&self.cdi);
        w.u8(self.pll);
        let (x0, y0, x1, y1) = self.window;
        w.u32s(&[x0 as u32, y0 as u32, x1 as u32, y1 as u32]);
        w.u8(self.cascade);
        w.u8(self.forced_temp);
        w.u64(self.busy_until);
        w.u8(self.temperature_c as u8);
        w.opt_bytes(self.color.as_ref().map(|c| c.1.as_slice()));
        w.u8(self.psr2);
        w.bytes(&self.rails);
        w.bytes(&self.table);
    }

    /// Load `save_state` output. Without `powered` the controller comes back as after
    /// power-on, showing the saved image.
    pub fn restore_state(&mut self, r: &mut StateReader, powered: bool) -> anyhow::Result<()> {
        let mut fresh = match self.color_panel() {
            Some(kind) => Self::new_color_sized(self.rev, kind, self.w, self.h),
            None => Self::with_size(self.rev, self.w, self.h),
        };
        fresh.frame = self.frame.clone();
        fresh.flashing = self.flashing;
        (fresh.k_black, fresh.k_white) = (self.k_black, self.k_white);
        fresh.clock = self.clock;
        fresh.temperature_c = self.temperature_c;
        *self = fresh;
        read_f32s_into(r, &mut self.state)?;
        {
            let mut frame = self.frame.lock();
            r.fill_u8(&mut frame.pixels)?;
            let rgb = r.opt_bytes()?;
            if rgb.is_some() != frame.rgb.is_some() {
                anyhow::bail!("save point display is of a different panel type");
            }
            if let (Some(dst), Some(src)) = (frame.rgb.as_mut(), rgb) {
                if dst.len() != src.len() {
                    anyhow::bail!("save point display is of a different panel type");
                }
                dst.copy_from_slice(src);
            }
            frame.generation += 1;
        }
        self.refresh_count = r.u64()?;
        if !powered {
            return Ok(());
        }
        for v in [
            &mut self.cs,
            &mut self.dc,
            &mut self.sck,
            &mut self.rst,
            &mut self.partial_mode,
            &mut self.powered,
            &mut self.asleep,
        ] {
            *v = r.bool()?;
        }
        self.shift = r.u8()?;
        self.nbits = r.u8()?;
        self.cmd = r.u8()?;
        self.args = r.bytes()?.to_vec();
        self.data_ptr = r.u64()? as usize;
        r.fill_u8(&mut self.old)?;
        r.fill_u8(&mut self.new)?;
        r.fill_u8(self.luts.as_flattened_mut())?;
        self.psr = r.u8()?;
        self.cdi = r.array()?;
        self.pll = r.u8()?;
        let win = r.u32s()?;
        let [x0, y0, x1, y1] = win[..] else { anyhow::bail!("save point display window is corrupt") };
        self.window = (x0 as usize, y0 as usize, x1 as usize, y1 as usize);
        self.cascade = r.u8()?;
        self.forced_temp = r.u8()?;
        self.busy_until = r.u64()?;
        self.temperature_c = r.u8()? as i8;
        match (&mut self.color, r.opt_bytes()?) {
            (Some((_, dst)), Some(src)) if dst.len() == src.len() => dst.copy_from_slice(src),
            (None, None) => {}
            _ => anyhow::bail!("save point display is of a different panel type"),
        }
        self.psr2 = r.u8()?;
        self.rails = r.array()?;
        self.table = r.bytes()?.to_vec();
        Ok(())
    }

    /// Hardware reset (RST pin low). Display contents survive: it's e-paper.
    fn reset(&mut self) {
        self.psr = 0x1f;
        self.cdi = [0x11, 0x07];
        self.pll = if self.color.is_some() { COLOR_PLL } else { 0x06 };
        self.psr2 = 0;
        self.rails = if self.color.is_some() { DEFAULT_RAILS } else { KW_RAILS };
        self.table.clear();
        self.partial_mode = false;
        self.window = (0, 0, self.w, self.h);
        self.cascade = 0;
        self.forced_temp = 0;
        self.powered = false;
        self.asleep = false;
        self.busy_until = 0;
        self.nbits = 0;
        self.read_bits.clear();
        self.mosi_out = None;
    }

    /// BUSY_N output: low while busy.
    pub fn busy_n(&self, now: u64) -> bool {
        !self.busy_stuck && now >= self.busy_until
    }

    /// Next time the panel wants to be polled (for refresh animation / busy release).
    pub fn next_event(&self, now: u64) -> Option<u64> {
        if let Some((start, r)) = &self.waveform_refresh {
            return Some(start + r.next_ns());
        }
        if let (Some((start, shown)), Some(kind)) = (self.color_refresh, self.color_panel()) {
            let next = kind.stage(shown).map_or(kind.refresh_ms(), |s| s.0);
            return Some(start + next * MS);
        }
        if let Some(r) = &self.refresh {
            return Some(r.start + (r.frames_done as u64 + 1) * r.frame_ns);
        }
        (self.busy_until > now).then_some(self.busy_until)
    }

    // ---- pin interface -------------------------------------------------------------------

    pub fn set_pins(&mut self, now: u64, cs: bool, dc: bool, sck: bool, mosi: bool, rst: bool) {
        if !rst && self.rst {
            self.reset();
        }
        self.rst = rst;
        if !rst {
            self.cs = cs;
            self.dc = dc;
            self.sck = sck;
            return;
        }
        if cs && !self.cs {
            // CS released: byte framing restarts
            self.nbits = 0;
            self.mosi_out = None;
        }
        if dc != self.dc && !cs && !self.dc && !self.read_bits.is_empty() {
            // DC went high after a read command: the first bit is on MOSI before the first clock,
            // so a host that samples while SCK is high reads each byte whole
            self.mosi_out = Some(self.read_bits[0]);
            self.read_pos = 1;
        }
        let rising = sck && !self.sck;
        let falling = !sck && self.sck;
        self.cs = cs;
        self.dc = dc;
        self.sck = sck;
        if cs {
            return;
        }
        if self.dc && !self.read_bits.is_empty() && self.read_pos <= self.read_bits.len() {
            // Read phase, one clock per bit: each falling edge puts the next response bit out
            if falling {
                if let Some(&bit) = self.read_bits.get(self.read_pos) {
                    self.mosi_out = Some(bit);
                }
                self.read_pos += 1;
            }
            return;
        }
        if rising {
            self.shift = (self.shift << 1) | mosi as u8;
            self.nbits += 1;
            if self.nbits == 8 {
                self.nbits = 0;
                let b = self.shift;
                self.byte(now, b);
            }
        }
    }

    pub fn spi_bytes(&mut self, now: u64, data: &[u8]) {
        if self.cs || !self.rst {
            return;
        }
        if self.dc && (self.cmd == 0x10 || self.cmd == 0x13) && !self.asleep {
            // Fast path for bulk image data
            for &b in data {
                self.pixel_data(b);
            }
            return;
        }
        for &b in data {
            self.byte(now, b);
        }
    }

    fn byte(&mut self, now: u64, b: u8) {
        if self.asleep {
            return;
        }
        if !self.dc {
            self.command(now, b);
        } else {
            self.data(now, b);
        }
    }

    // ---- command processing --------------------------------------------------------------

    fn command(&mut self, now: u64, c: u8) {
        log::trace!(
            "uc8179: cmd {c:#04x} (previous {:#04x} took {} data bytes)",
            self.cmd,
            self.data_ptr + self.args.len()
        );
        self.cmd = c;
        self.args.clear();
        self.data_ptr = 0;
        self.read_bits.clear();
        match c {
            0x02 => {
                self.powered = false;
                self.busy_until = now + 20 * MS;
            }
            0x04 => {
                self.powered = true;
                self.busy_until = now + 60 * MS;
            }
            0x11 => {} // data stop
            0x12 if self.color.is_some() => self.start_color_refresh(now),
            0x12 => self.start_refresh(now),
            0x10 | 0x13 if self.partial_mode => {
                self.data_ptr = 0;
            }
            0x20 => self.table.clear(),
            0x40 => self.respond(&[(self.temperature_c as u8), 0]),
            0x70 => {
                let r = self.rev.to_be_bytes();
                self.respond(&[0xff, 0xff, 0xff, r[0], r[1], r[2], r[3]]);
            }
            0x71 => {
                let busy_n = self.busy_n(now) as u8;
                let pon = self.powered as u8;
                self.respond(&[busy_n | (pon << 2)]);
            }
            0x91 => self.partial_mode = true,
            0x92 => self.partial_mode = false,
            _ => {}
        }
    }

    fn respond(&mut self, bytes: &[u8]) {
        self.read_bits = bytes.iter().flat_map(|b| (0..8).rev().map(move |i| b >> i & 1 != 0)).collect();
        self.read_pos = 0;
    }

    fn data(&mut self, now: u64, b: u8) {
        match self.cmd {
            0x10 | 0x13 => self.pixel_data(b),
            _ => {
                self.args.push(b);
                self.apply_args(now);
            }
        }
    }

    fn apply_args(&mut self, _now: u64) {
        let a = &self.args;
        match self.cmd {
            0x00 if a.len() == 2 => self.psr2 = a[1],
            0x00 => self.psr = a[0],
            0x01 if a.len() <= self.rails.len() => self.rails[a.len() - 1] = a[a.len() - 1],
            0x07 if a[0] == 0xa5 => {
                self.asleep = true;
            }
            0x20 if self.color.is_some() && self.table.len() < TABLE_MAX => self.table.push(a[a.len() - 1]),
            0x20..=0x25 => {
                let i = (self.cmd - 0x20) as usize;
                if a.len() <= 42 {
                    self.luts[i][a.len() - 1] = a[a.len() - 1];
                }
            }
            0x30 => self.pll = a[0],
            0x50 if a.len() <= 2 => {
                self.cdi[a.len() - 1] = a[a.len() - 1];
            }
            0x90 if a.len() >= 8 => {
                let hs = ((a[0] as usize) << 8 | a[1] as usize) & !7;
                let he = ((a[2] as usize) << 8 | a[3] as usize) | 7;
                let vs = (a[4] as usize) << 8 | a[5] as usize;
                let ve = (a[6] as usize) << 8 | a[7] as usize;
                let (w, h) = (self.w, self.h);
                self.window = (hs.min(w), vs.min(h), (he + 1).min(w), (ve + 1).min(h));
            }
            0xe0 => self.cascade = a[0],
            0xe5 => self.forced_temp = a[0],
            _ => {}
        }
    }

    fn pixel_data(&mut self, b: u8) {
        if let Some((kind, ram)) = &mut self.color
            && *kind != ColorPanel::Bwr
        {
            // One full-screen plane; DTM2 isn't used by these panels.
            if self.cmd == 0x10 && self.data_ptr < ram.len() {
                ram[self.data_ptr] = b;
            }
            self.data_ptr += 1;
            return;
        }
        let (x0, y0, x1, y1) = if self.partial_mode { self.window } else { (0, 0, self.w, self.h) };
        let row_bytes = (x1 - x0) / 8;
        if row_bytes == 0 {
            return;
        }
        let row = self.data_ptr / row_bytes;
        let col = self.data_ptr % row_bytes;
        self.data_ptr += 1;
        if y0 + row >= y1 {
            return;
        }
        let idx = (y0 + row) * (self.w / 8) + x0 / 8 + col;
        if self.cmd == 0x10 {
            self.old[idx] = b;
        } else {
            self.new[idx] = b;
        }
    }

    // ---- refresh simulation --------------------------------------------------------------

    /// Is the pixel "black" in the given plane? Polarity follows CDI.DDX[0].
    fn bit(&self, plane: &[u8], x: usize, y: usize) -> bool {
        plane[y * (self.w / 8) + x / 8] & (0x80 >> (x & 7)) != 0
    }

    fn start_refresh(&mut self, now: u64) {
        let region = if self.partial_mode { self.window } else { (0, 0, self.w, self.h) };
        let use_reg_lut = self.psr & 0x20 != 0;
        let invert = self.cdi[0] & 1 != 0; // DDX[0]: 1 => data bit 1 means white
        let frame_ns = 1_000_000_000 / FRAME_HZ[(self.pll & 0x0f) as usize];

        let schedules: [Vec<Phase>; 4] = if use_reg_lut {
            // Selector index: old<<1 | new, in raw bit space (not color). Map to LUT registers:
            // WW=0x21, BW=0x22, WB=0x23, BB=0x24 where W/B are colors after polarity.
            let lut = |idx: usize| Self::expand_lut(&self.luts[idx]);
            let (w, b) = (0usize, 1usize);
            let mut s: [Vec<Phase>; 4] = Default::default();
            for old in 0..2 {
                for new in 0..2 {
                    let oc = if (old == 1) != invert { b } else { w };
                    let nc = if (new == 1) != invert { b } else { w };
                    let reg = match (oc, nc) {
                        (0, 0) => 1,
                        (1, 0) => 2,
                        (0, 1) => 3,
                        _ => 4,
                    };
                    s[old << 1 | new] = lut(reg);
                }
            }
            s
        } else {
            let otp = OtpWaveform::select(self.cascade, self.forced_temp);
            std::array::from_fn(|i| otp.schedule((i >> 1 == 1) != invert, (i & 1 == 1) != invert))
        };
        // The panel's own waveforms are made up to have the right effect whatever PWR says
        let rails = use_reg_lut.then_some(&self.rails);
        let response = FrameResponse::new((self.k_black, self.k_white), frame_ns, rails);
        let total_frames = schedules.iter().map(|s| s.iter().map(|p| p.frames).sum::<u32>()).max().unwrap_or(0);

        let (x0, y0, x1, y1) = region;
        let mut sel = Vec::with_capacity((x1 - x0) * (y1 - y0));
        let mut start_state = Vec::with_capacity(sel.capacity());
        for y in y0..y1 {
            for x in x0..x1 {
                let o = self.bit(&self.old, x, y) as u8;
                let n = self.bit(&self.new, x, y) as u8;
                sel.push(o << 1 | n);
                start_state.push(self.state[y * self.w + x]);
            }
        }
        self.busy_until = now + total_frames as u64 * frame_ns + 5 * MS;
        self.refresh = Some(Refresh {
            start: now,
            frame_ns,
            schedules,
            response,
            total_frames,
            region,
            sel,
            start_state,
            frames_done: 0,
        });
        self.refresh_count += 1;
        if self.cdi[0] & 0x08 != 0 {
            // N2OCP: copy NEW to OLD after refresh
            self.old.copy_from_slice(&self.new);
        }
        log::debug!("uc8179: refresh {:?} reg_lut={} frames={}", region, use_reg_lut, total_frames);
    }

    fn start_color_refresh(&mut self, now: u64) {
        let Some(kind) = self.color_panel() else { return };
        self.refresh_count += 1;
        let loaded = if self.psr2 & 0x80 != 0 { kind.waveform(&self.table) } else { None };
        // A refresh cut short by this one leaves the glass where it got to
        self.color_refresh = None;
        self.waveform_refresh = None;
        if let Some((waveform, response)) = loaded {
            let start = match &self.frame.lock().rgb {
                Some(rgb) => rgb.as_chunks().0.to_vec(),
                None => return,
            };
            let r = WaveformRefresh::new(waveform, response, self.clock, self.pll, self.rails, start);
            log::debug!("uc8179: {kind:?} refresh with the loaded waveform, {} ms", r.duration_ns() / MS);
            self.busy_until = now + r.duration_ns();
            self.waveform_refresh = Some((now, r));
            return;
        }
        self.busy_until = now + kind.refresh_ms() * MS;
        self.color_refresh = Some((now, 0));
        log::debug!("uc8179: {kind:?} refresh");
        self.update(now);
    }

    /// Show one stage of a color refresh: a solid color, or (None) the image.
    fn show_color(&mut self, solid: Option<u8>) {
        let Some((kind, ram)) = &self.color else { return };
        let mut frame = self.frame.lock();
        let frame = &mut *frame;
        let n = self.w * self.h;
        let rgb = frame.rgb.get_or_insert_with(|| vec![255; n * 3]);
        let plane_bit = |plane: &[u8], i: usize| plane[i / 8] & (0x80 >> (i % 8)) != 0;
        for i in 0..n {
            let code = || match kind {
                ColorPanel::Bwr if plane_bit(&self.new, i) => BWRY_RED,
                ColorPanel::Bwr if plane_bit(&self.old, i) => BWRY_WHITE,
                ColorPanel::Bwr => BWRY_BLACK,
                _ => kind.code(ram, i),
            };
            let c = kind.rgb(solid.unwrap_or_else(code));
            rgb[i * 3..i * 3 + 3].copy_from_slice(&c);
            frame.pixels[i] = darkness(c);
            self.state[i] = frame.pixels[i] as f32 / 255.0;
        }
        frame.generation += 1;
    }

    /// Advance a refresh that plays a loaded waveform.
    fn update_waveform(&mut self, now: u64) {
        let (Some((start, r)), Some((kind, ram))) = (&mut self.waveform_refresh, &self.color) else { return };
        let elapsed = now.saturating_sub(*start);
        if elapsed < r.next_ns() {
            return;
        }
        r.advance(elapsed);
        let done = elapsed >= r.duration_ns();
        if done || self.flashing {
            let mut frame = self.frame.lock();
            r.paint(&mut frame, (0..self.w * self.h).map(|i| (i, kind.code(ram, i))));
            for (s, &p) in self.state.iter_mut().zip(&frame.pixels) {
                *s = p as f32 / 255.0;
            }
        }
        if done {
            self.waveform_refresh = None;
        }
    }

    fn update_color(&mut self, now: u64) {
        self.update_waveform(now);
        let (Some((start, mut shown)), Some(kind)) = (self.color_refresh, self.color_panel()) else { return };
        let elapsed_ms = now.saturating_sub(start) / MS;
        // Only the latest stage that has started matters.
        let mut stage = None;
        while let Some((at, what)) = kind.stage(shown)
            && at <= elapsed_ms
        {
            stage = Some(what);
            shown += 1;
        }
        if let Some(solid) = stage
            && (solid.is_none() || self.flashing)
        {
            self.show_color(solid);
        }
        self.color_refresh = if elapsed_ms >= kind.refresh_ms() { None } else { Some((start, shown)) };
    }

    fn expand_lut(l: &[u8; 42]) -> Vec<Phase> {
        let mut v = Vec::new();
        for g in 0..7 {
            let b = &l[g * 6..g * 6 + 6];
            let rep = b[5].max(1) as u32;
            if b[1..5].iter().all(|&f| f == 0) {
                continue;
            }
            for _ in 0..rep {
                for p in 0..4 {
                    let level = (b[0] >> (6 - 2 * p)) & 3;
                    let frames = b[1 + p] as u32;
                    if frames > 0 {
                        v.push(Phase { level, frames });
                    }
                }
            }
        }
        v
    }

    /// What a schedule does to a pixel's darkness over frames [from, to), as an affine map
    /// `d -> a * d + b` (the per-frame particle response is affine, so frames compose).
    fn response(s: &[Phase], from: u32, to: u32, k: FrameResponse) -> (f32, f32) {
        let (mut a, mut b) = (1.0f32, 0.0f32);
        let mut t = 0u32;
        for ph in s {
            let n = ((t + ph.frames).min(to) as i32 - t.max(from) as i32).max(0);
            // One frame towards black: d += k * (1 - d); towards white: d -= k * d.
            let (fa, fb) = match ph.level {
                LV_VDH => (1.0 - k.vdh, k.vdh),
                LV_VDL => (1.0 - k.vdl, 0.0),
                LV_VDHR => (1.0 - k.vdhr, k.vdhr),
                _ => (1.0, 0.0),
            };
            for _ in 0..n {
                (a, b) = (fa * a, fa * b + fb);
            }
            t += ph.frames;
            if t >= to {
                break;
            }
        }
        (a, b)
    }

    /// Advance the refresh animation to `now`.
    pub fn update(&mut self, now: u64) {
        if self.color.is_some() {
            return self.update_color(now);
        }
        let Some(r) = &mut self.refresh else { return };
        let target = (((now.saturating_sub(r.start)) / r.frame_ns) as u32).min(r.total_frames);
        if target == r.frames_done {
            if target >= r.total_frames {
                self.refresh = None;
            }
            return;
        }
        let resp: [(f32, f32); 4] =
            std::array::from_fn(|i| Self::response(&r.schedules[i], r.frames_done, target, r.response));
        r.frames_done = target;
        let (x0, y0, x1, _) = r.region;
        let w = x1 - x0;
        let stride = self.w;
        let mut frame = self.frame.lock();
        for (i, (&sel, s)) in r.sel.iter().zip(r.start_state.iter_mut()).enumerate() {
            let (a, b) = resp[sel as usize];
            *s = a * *s + b;
            let k = (y0 + i / w) * stride + x0 + i % w;
            self.state[k] = *s;
            frame.pixels[k] = (optical(*s) * 255.0).round() as u8;
        }
        frame.generation += 1;
        drop(frame);
        if target >= r.total_frames {
            self.refresh = None;
        }
    }
}

impl crate::devices::epd::SpiEpd for Uc8179 {
    fn set_pins(&mut self, now: u64, cs: bool, dc: bool, sck: bool, mosi: bool, rst: bool) {
        Uc8179::set_pins(self, now, cs, dc, sck, mosi, rst);
    }
    fn spi_bytes(&mut self, now: u64, data: &[u8]) {
        Uc8179::spi_bytes(self, now, data);
    }
    fn mosi_out(&self) -> Option<bool> {
        self.mosi_out
    }
    fn busy(&self, now: u64) -> bool {
        !self.busy_n(now)
    }
    fn next_event(&self, now: u64) -> Option<u64> {
        Uc8179::next_event(self, now)
    }
    fn update(&mut self, now: u64) {
        Uc8179::update(self, now);
    }
    fn frame(&self) -> SharedFrame {
        self.frame.clone()
    }
    fn refresh_count(&self) -> u64 {
        self.refresh_count
    }
    fn is_color(&self) -> bool {
        self.color.is_some()
    }
    fn set_flashing(&mut self, on: bool) {
        self.flashing = on;
    }
    fn set_busy_stuck(&mut self, stuck: bool) {
        self.busy_stuck = stuck;
    }
    fn drive_settings(&self) -> Option<(u8, Rails)> {
        self.color.is_some().then_some((self.pll, self.rails))
    }
    fn set_drive_settings(&mut self, pll: u8, rails: Rails) {
        (self.pll, self.rails) = (pll, rails);
    }
    fn save_state(&self, w: &mut StateWriter, powered: bool) {
        Uc8179::save_state(self, w, powered);
    }
    fn restore_state(&mut self, r: &mut StateReader, powered: bool) -> anyhow::Result<()> {
        Uc8179::restore_state(self, r, powered)
    }
}

#[cfg(test)]
mod tests {
    use super::super::epd_waveform::tables;
    use super::*;

    fn cmd(p: &mut Uc8179, now: u64, c: u8, data: &[u8]) {
        p.set_pins(now, false, false, false, false, true); // CS low, DC low: command
        p.spi_bytes(now, &[c]);
        p.set_pins(now, false, true, false, false, true); // DC high: data
        p.spi_bytes(now, data);
    }

    // Bit-bangs the REV command as get_panel_rev() does, sampling MOSI while SCK is high or after it falls.
    fn read_rev(p: &mut Uc8179, sample_while_high: bool) -> [u8; 7] {
        p.set_pins(0, false, false, false, false, true);
        p.spi_bytes(0, &[0x70]);
        p.set_pins(0, false, true, false, false, true);
        let mut out = [0u8; 7];
        for byte in out.iter_mut() {
            for _ in 0..8 {
                p.set_pins(0, false, true, true, false, true);
                let high = p.mosi_out.unwrap_or(true);
                p.set_pins(0, false, true, false, false, true);
                let low = p.mosi_out.unwrap_or(true);
                *byte = (*byte << 1) | (if sample_while_high { high } else { low }) as u8;
            }
        }
        p.set_pins(0, true, true, false, false, true);
        out
    }

    #[test]
    fn rev_read_while_sck_is_high_returns_whole_bytes() {
        let mut p = Uc8179::new(0xfeffff0c);
        assert_eq!(read_rev(&mut p, true), [0xff, 0xff, 0xff, 0xfe, 0xff, 0xff, 0x0c]);
    }

    #[test]
    fn rev_read_after_sck_falls_shifts_each_byte_left_as_the_real_panel_does() {
        // A desk OG answered FD FF FE 18 this way (2026-11-10)
        let mut p = Uc8179::new(0xfeffff0c);
        assert_eq!(read_rev(&mut p, false)[3..], [0xfd, 0xff, 0xfe, 0x18]);
    }

    #[test]
    fn bwry_refresh_shows_the_four_colors() {
        let mut p = Uc8179::new_bwry(0);
        // Quarters of each row: black, white, yellow, red (4 pixels per byte).
        let q = WIDTH / 4 / 4;
        let row: Vec<u8> = [BWRY_BLACK, BWRY_WHITE, BWRY_YELLOW, BWRY_RED]
            .iter()
            .flat_map(|&c| std::iter::repeat_n(c * 0x55, q))
            .collect();
        let img: Vec<u8> = row.iter().copied().cycle().take(WIDTH * HEIGHT / 4).collect();
        cmd(&mut p, 0, 0x04, &[]);
        cmd(&mut p, 0, 0x10, &img);
        cmd(&mut p, 0, 0x12, &[0x00]);
        assert!(!p.busy_n(MS));
        // Rapid black/white flashes until the image appears.
        let first = |p: &Uc8179| p.frame.lock().rgb.as_ref().unwrap()[..3].to_vec();
        let mut flashes = 0;
        let mut last = None;
        let mut t = 0;
        while t < ColorPanel::Bwry.image_ms() {
            p.update(t * MS);
            let c = first(&p);
            assert!(c == [0, 0, 0] || c == [255, 255, 255], "{c:?} at {t} ms");
            if last.as_ref() != Some(&c) {
                flashes += 1;
            }
            last = Some(c);
            t += COLOR_FLASH_MS / 2;
        }
        assert!(flashes >= 60, "{flashes} flashes");
        let done = ColorPanel::Bwry.refresh_ms() * MS;
        p.update(9_500 * MS);
        assert_eq!(p.next_event(9_500 * MS), Some(done));
        p.update(done);
        assert!(p.busy_n(done));
        let f = p.frame.lock();
        let rgb = f.rgb.as_ref().unwrap();
        let at = |x: usize, y: usize| &rgb[(y * WIDTH + x) * 3..(y * WIDTH + x) * 3 + 3];
        let w4 = WIDTH / 4;
        assert_eq!(at(10, 5), &ColorPanel::Bwry.rgb(0));
        assert_eq!(at(w4 + 10, 100), &ColorPanel::Bwry.rgb(1));
        assert_eq!(at(2 * w4 + 10, 200), &[255, 255, 0]);
        assert_eq!(at(3 * w4 + 10, 479), &[255, 0, 0]);
        assert_eq!(p.refresh_count, 1);
    }

    #[test]
    fn bwry_refresh_without_flashing_keeps_the_old_image() {
        let mut p = Uc8179::new_bwry(0);
        p.flashing = false;
        let red = vec![BWRY_RED * 0x55; WIDTH * HEIGHT / 4];
        cmd(&mut p, 0, 0x04, &[]);
        cmd(&mut p, 0, 0x10, &red);
        cmd(&mut p, 0, 0x12, &[0x00]);
        let first = |p: &Uc8179| p.frame.lock().rgb.as_ref().map(|c| c[..3].to_vec());
        let before = first(&p);
        for t in (0..ColorPanel::Bwry.image_ms()).step_by(COLOR_FLASH_MS as usize / 2) {
            p.update(t * MS);
            assert_eq!(first(&p), before, "changed at {t} ms");
        }
        p.update(ColorPanel::Bwry.image_ms() * MS);
        assert_eq!(first(&p), Some(ColorPanel::Bwry.rgb(BWRY_RED).to_vec()));
        assert!(!p.busy_n(ColorPanel::Bwry.image_ms() * MS)); // timing unchanged
        assert!(p.busy_n(ColorPanel::Bwry.refresh_ms() * MS));
    }

    #[test]
    fn spectra6_refresh_shows_the_six_colors() {
        let kind = ColorPanel::Spectra6;
        let mut p = Uc8179::new_color(0, kind);
        // Eighths of each row, 2 pixels per byte (left pixel in the high nibble): the six
        // colors, the undefined code 4, and a white/black pair.
        let codes = [BWRY_BLACK, BWRY_WHITE, BWRY_YELLOW, BWRY_RED, SPECTRA_BLUE, SPECTRA_GREEN, 4, 0x10];
        let e = WIDTH / 2 / 8;
        let row: Vec<u8> =
            codes.iter().flat_map(|&c| std::iter::repeat_n(if c == 0x10 { 0x10 } else { c << 4 | c }, e)).collect();
        let img: Vec<u8> = row.iter().copied().cycle().take(kind.ram_len(WIDTH * HEIGHT)).collect();
        cmd(&mut p, 0, 0x04, &[]);
        cmd(&mut p, 0, 0x10, &img);
        cmd(&mut p, 0, 0x12, &[0x00]);
        // The refresh flashes through the colors before the image settles.
        let first = |p: &Uc8179| p.frame.lock().rgb.as_ref().unwrap()[..3].to_vec();
        let mut seen = std::collections::HashSet::new();
        for t in (0..kind.image_ms()).step_by(COLOR_FLASH_MS as usize) {
            p.update(t * MS);
            seen.insert(first(&p));
        }
        assert_eq!(seen.len(), 6, "{seen:?}");
        assert!(!p.busy_n(kind.image_ms() * MS));
        let done = kind.refresh_ms() * MS;
        p.update(done);
        assert!(p.busy_n(done));
        let f = p.frame.lock();
        let rgb = f.rgb.as_ref().unwrap();
        let at = |x: usize| rgb[(100 * WIDTH + x) * 3..(100 * WIDTH + x) * 3 + 3].to_vec();
        let w8 = WIDTH / 8;
        let expect: [[u8; 3]; 7] =
            [[0, 0, 0], [255; 3], [255, 255, 0], [255, 0, 0], [0, 0, 255], [0, 255, 0], [255; 3]];
        for (k, c) in expect.iter().enumerate() {
            assert_eq!(at(k * w8 + 10), c.to_vec(), "code {}", codes[k]);
        }
        assert_eq!(at(7 * w8 + 10), vec![255; 3]); // 0x10: white, then black
        assert_eq!(at(7 * w8 + 11), vec![0; 3]);
    }

    /// A fast refresh as bb_epaper does one: PSR selects the table loaded into 0x20.
    fn fast_refresh(p: &mut Uc8179, now: u64, psr: &[u8], table: &[u8], pll: u8, img: &[u8]) {
        cmd(p, now, 0x00, psr);
        cmd(p, now, 0x20, table);
        cmd(p, now, 0x30, &[pll]);
        cmd(p, now, 0x04, &[]);
        cmd(p, now, 0x10, img);
        cmd(p, now, 0x12, &[0x00]);
    }

    #[test]
    fn spectra6_plays_the_loaded_waveform_if_psr_selects_it() {
        let kind = ColorPanel::Spectra6;
        let first = |p: &Uc8179| -> [[u8; 3]; 4] {
            p.frame.lock().rgb.as_ref().unwrap().as_chunks().0[..4].try_into().unwrap()
        };
        // Black, white, yellow, red
        let img = [0x01, 0x23];
        let table = tables::bb_epaper_fast();
        for (psr2, plays) in [(0xe9, true), (0x69, false)] {
            let mut p = Uc8179::new_color_sized(0, kind, 8, 1);
            fast_refresh(&mut p, 0, &[0x5f, psr2], &table, 3, &img);
            let done = if plays { 171 * 20_210 * 1000 } else { kind.refresh_ms() * MS };
            assert!(!p.busy_n(done - 1) && p.busy_n(done), "{psr2:#x}");
            let (mut t, mut darkest) = (0, 255);
            while let Some(n) = p.next_event(t).filter(|&n| n <= done && n > t) {
                p.update(n);
                darkest = darkest.min(first(&p)[1][0]);
                t = n;
            }
            assert_eq!(t, done);
            let [black, white, yellow, red] = first(&p);
            if plays {
                assert!((30..90).contains(&black[0]), "10 frames of K leave grey: {black:?}");
                assert!(white[0] == 255 && white == yellow && white == red, "{white:?} {yellow:?} {red:?}");
                assert!(darkest < 200, "the shake shows: {darkest}");
            } else {
                assert_eq!([black, white, yellow, red], [[0; 3], [255; 3], [255, 255, 0], [255, 0, 0]]);
            }
        }
        // A reset forgets the table
        let mut p = Uc8179::new_color_sized(0, kind, 8, 1);
        cmd(&mut p, 0, 0x20, &table);
        p.set_pins(0, true, true, false, false, false);
        fast_refresh(&mut p, 0, &[0x5f, 0xe9], &[], 3, &img);
        assert!(!p.busy_n(10_000 * MS));
    }

    #[test]
    fn a_partial_table_adds_black_to_the_image() {
        let mut p = Uc8179::new_color_sized(0, ColorPanel::Spectra6, 8, 1);
        p.flashing = false;
        let at = |p: &Uc8179, i: usize| p.frame.lock().rgb.as_ref().unwrap()[i * 3..i * 3 + 3].to_vec();
        // Red, black, white, white; then the third pixel black and the others "white"
        cmd(&mut p, 0, 0x10, &[0x30, 0x11, 0x11, 0x11]);
        cmd(&mut p, 0, 0x12, &[0x00]);
        p.update(20_000 * MS);
        let start = 20_000 * MS;
        fast_refresh(&mut p, start, &[0x5f, 0xe9], &tables::bb_epaper_part(), 3, &[0x11, 0x01, 0x11, 0x11]);
        let done = start + 8 * 20_210 * 1000;
        p.update(done - 1);
        assert_eq!(at(&p, 2), [255; 3], "no flashing: nothing shows until the end");
        p.update(done);
        assert!(p.busy_n(done));
        assert_eq!((at(&p, 0), at(&p, 1), at(&p, 3)), (vec![255, 0, 0], vec![0; 3], vec![255; 3]));
        assert!(at(&p, 2)[0] < 128, "{:?}", at(&p, 2));
        assert_eq!(p.refresh_count, 2);
    }

    #[test]
    fn a_loaded_table_survives_a_save_point() {
        let mut p = Uc8179::new_color_sized(0, ColorPanel::Spectra6, 8, 1);
        cmd(&mut p, 0, 0x00, &[0x5f, 0xe9]);
        cmd(&mut p, 0, 0x01, &[0x3f, 0x00, 0x32, 0x2a, 0x0e, 0x2a]);
        cmd(&mut p, 0, 0x20, &tables::bb_epaper_fast());
        let mut w = StateWriter::new();
        p.save_state(&mut w, true);
        let saved = w.into_bytes();
        let mut q = Uc8179::new_color_sized(0, ColorPanel::Spectra6, 8, 1);
        let mut r = StateReader::new(&saved);
        q.restore_state(&mut r, true).unwrap();
        r.finish().unwrap();
        cmd(&mut q, 0, 0x12, &[0x00]);
        assert!(q.busy_n(5_000 * MS), "plays the table");
        assert_eq!(q.rails, p.rails);
    }

    #[test]
    fn bwr_refresh_combines_the_black_and_red_planes() {
        let kind = ColorPanel::Bwr;
        let mut p = Uc8179::new_color(0, kind);
        // bb_epaper's epd75r_init: KWR mode, CDI DDX=01.
        cmd(&mut p, 0, 0x04, &[]);
        cmd(&mut p, 0, 0x00, &[0x0f]);
        cmd(&mut p, 0, 0x50, &[0x11, 0x07]);
        // Quarters of each row: DTM1 black, white, black, white; DTM2 red over the right half.
        let q = WIDTH / 8 / 4;
        let bw: Vec<u8> = [0x00u8, 0xff, 0x00, 0xff].iter().flat_map(|&b| std::iter::repeat_n(b, q)).collect();
        let red: Vec<u8> = [0x00u8, 0x00, 0xff, 0xff].iter().flat_map(|&b| std::iter::repeat_n(b, q)).collect();
        cmd(&mut p, 0, 0x10, &bw.repeat(HEIGHT));
        cmd(&mut p, 0, 0x13, &red.repeat(HEIGHT));
        cmd(&mut p, 0, 0x92, &[]);
        cmd(&mut p, 0, 0x12, &[]);
        // It flashes black, white and red before the image settles.
        let first = |p: &Uc8179| p.frame.lock().rgb.as_ref().unwrap()[..3].to_vec();
        let mut seen = std::collections::HashSet::new();
        for t in (0..kind.image_ms()).step_by(COLOR_FLASH_MS as usize) {
            p.update(t * MS);
            seen.insert(first(&p));
        }
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert!(!p.busy_n(kind.image_ms() * MS));
        let done = kind.refresh_ms() * MS;
        p.update(done);
        assert!(p.busy_n(done));
        let f = p.frame.lock();
        let rgb = f.rgb.as_ref().unwrap();
        let at = |x: usize, y: usize| rgb[(y * WIDTH + x) * 3..(y * WIDTH + x) * 3 + 3].to_vec();
        let w4 = WIDTH / 4;
        assert_eq!(at(10, 7), vec![0, 0, 0]);
        assert_eq!(at(w4 + 10, 200), vec![255; 3]);
        assert_eq!(at(2 * w4 + 10, 300), vec![255, 0, 0]);
        assert_eq!(at(3 * w4 + 10, 479), vec![255, 0, 0]);
        assert_eq!(f.pixels[10], 255);
        assert_eq!(f.pixels[w4 + 10], 0);
        assert_eq!(p.refresh_count, 1);
    }

    #[test]
    fn other_sizes_lay_out_rows_by_their_width() {
        // 3.68" 792x528 (99 bytes per row), bb_epaper's epd368_init_full: register LUTs,
        // CDI 0xa9 (data bit 1 = white).
        let (w, h) = (792, 528);
        let mut p = Uc8179::with_size(0, w, h);
        cmd(&mut p, 0, 0x00, &[0x3b, 0x08]);
        cmd(&mut p, 0, 0x61, &[0x03, 0x18, 0x02, 0x58]);
        cmd(&mut p, 0, 0x50, &[0xa9, 0x07]);
        let full = |a: u8, b: u8| lut(&[[a, 0x1e, 0x1e, 0x01, 0x00, 0x02], [b, 0x01, 0x1e, 0x01, 0x00, 0x01]]);
        cmd(&mut p, 0, 0x20, &[0u8; 44]);
        cmd(&mut p, 0, 0x21, &full(0x60, 0x00));
        cmd(&mut p, 0, 0x22, &full(0x60, 0x00));
        cmd(&mut p, 0, 0x23, &full(0x60, 0x10));
        cmd(&mut p, 0, 0x24, &full(0x60, 0x10));
        cmd(&mut p, 0, 0x04, &[]);
        // Black left half, a black last row.
        let mut img = vec![0xffu8; w / 8 * h];
        for y in 0..h {
            for x in 0..w / 16 {
                img[y * w / 8 + x] = 0;
            }
        }
        img[(h - 1) * w / 8..].fill(0);
        cmd(&mut p, 0, 0x13, &img);
        cmd(&mut p, 0, 0x12, &[]);
        p.update(60_000 * MS);
        let f = p.frame.lock();
        assert_eq!((f.width, f.height), (w, h));
        let at = |x: usize, y: usize| f.pixels[y * w + x];
        assert!(at(0, 0) > 240 && at(w / 2 - 9, 300) > 240, "left half black");
        assert!(at(w / 2 + 8, 0) < 15 && at(w - 1, 300) < 15, "right half white");
        assert!(at(w - 1, h - 1) > 240, "last row black");
    }

    /// A LUT register: rows of (level patterns, 4 frame counts, repeat), zero-padded to 42 bytes.
    fn lut(rows: &[[u8; 6]]) -> Vec<u8> {
        let mut v: Vec<u8> = rows.iter().flatten().copied().collect();
        v.resize(42, 0);
        v
    }

    /// `PWR` as bb_epaper's epd75_old_gray_init sets it: VDH and VDL at 15 V, VDHR at 3 V.
    const PWR_15V: &[u8] = &[0x07, 0x07, 0x3f, 0x3f, 0x03];

    /// Pixels 0..3 of the first row get (old, new) = 00, 01, 10, 11.
    fn four_codes(p: &mut Uc8179, now: u64) -> [u8; 4] {
        let mut old = vec![0u8; WIDTH / 8 * HEIGHT];
        let mut new = old.clone();
        old[0] = 0b0011_0000;
        new[0] = 0b0101_0000;
        cmd(p, now, 0x04, &[]);
        cmd(p, now, 0x10, &old);
        cmd(p, now, 0x13, &new);
        cmd(p, now, 0x12, &[]);
        p.update(now + 60_000 * MS);
        *p.frame.lock().pixels.first_chunk().unwrap()
    }

    /// The four grays after a refresh with register LUTs (WW, BW, WB, BB).
    fn gray_refresh(settings: &[(u8, &[u8])], luts: [&[[u8; 6]]; 4]) -> [u8; 4] {
        let mut p = Uc8179::new(0);
        cmd(&mut p, 0, 0x00, &[0x3f]); // PSR: LUTs from registers
        cmd(&mut p, 0, 0x50, &[0x00, 0x07]);
        for (c, data) in settings {
            cmd(&mut p, 0, *c, data);
        }
        for (i, l) in luts.iter().enumerate() {
            cmd(&mut p, 0, 0x21 + i as u8, &lut(l));
        }
        four_codes(&mut p, 0)
    }

    #[test]
    fn a_register_waveform_shows_its_pushes_voltages_and_frame_rate() {
        // A flash to white, then a push of `n` frames at the given level
        let push = |settings: &[(u8, &[u8])], level: u8, n: u8| {
            let row = [[0x60, 20, 60, 0, 0, 1], [level << 6, n, 0, 0, 0, 1]];
            gray_refresh(settings, [&row; 4])[0]
        };
        let pwr: (u8, &[u8]) = (0x01, PWR_15V);
        let black = |n| push(&[pwr], LV_VDH, n);
        let levels = [0, 2, 4, 6, 9].map(black);
        assert!(levels[0] < 5 && levels.is_sorted_by(|a, b| a < b), "longer pushes: {levels:?}");
        // VDH at 9 V does the work of 15 V in 5/3 the frames
        let weak: (u8, &[u8]) = (0x01, &[0x07, 0x07, 0x21, 0x3f, 0x03]);
        assert!(push(&[weak], LV_VDH, 6) < black(6));
        assert_eq!(push(&[weak], LV_VDH, 10), black(6));
        // 100 Hz frames are half as long as 50 Hz ones; only FRS[3:0] counts
        assert_eq!(push(&[pwr, (0x30, &[0x0b])], LV_VDH, 12), black(6));
        assert_eq!(push(&[pwr, (0x30, &[0x3b])], LV_VDH, 12), black(6));
        // VDHR pushes to black too, weakly at its usual 3 V
        assert!((1..black(2)).contains(&push(&[pwr], LV_VDHR, 4)));
    }

    #[test]
    fn the_panels_own_four_gray_waveform_shows_the_same_levels() {
        // bb_epaper's epd75_gray_init, the OG's with temperature profile 1; the register
        // waveform maps the planes to the same grays (see the next test's LUTs).
        let mut p = Uc8179::new(0);
        cmd(&mut p, 0, 0x00, &[0x1f]);
        cmd(&mut p, 0, 0x50, &[0x90, 0x07]);
        cmd(&mut p, 0, 0xe0, &[0x02]);
        cmd(&mut p, 0, 0xe5, &[0x5f]);
        let levels = four_codes(&mut p, 0);
        for (got, want) in levels.iter().zip([0u8, 85, 170, 255]) {
            assert!(got.abs_diff(want) <= 3, "levels {levels:?}, want 0/85/170/255");
        }
        assert_eq!(p.busy_until / MS, 1505);
    }

    #[test]
    fn the_panels_own_partial_waveform_drives_only_changed_pixels() {
        // bb_epaper's epd75_init_partial_gen2, whose CDI has data bit 1 = white
        let mut p = Uc8179::new(0);
        cmd(&mut p, 0, 0x00, &[0x1f]);
        cmd(&mut p, 0, 0x50, &[0x29, 0x07]);
        cmd(&mut p, 0, 0xe0, &[0x02]);
        cmd(&mut p, 0, 0xe5, &[0x6e]);
        p.state.fill(0.5);
        let [kept_black, to_white, to_black, kept_white] = four_codes(&mut p, 0);
        assert_eq!([kept_black, kept_white], [128; 2], "undriven");
        assert!(to_white < 5 && to_black > 250, "{to_white} {to_black}");
        assert!(p.busy_until < 460 * MS);
        // No flashes on the way: a pixel only ever moves towards its new color
        p.state.fill(1.0);
        cmd(&mut p, 0, 0x10, &vec![0; WIDTH / 8 * HEIGHT]);
        cmd(&mut p, 0, 0x13, &vec![0xff; WIDTH / 8 * HEIGHT]);
        cmd(&mut p, 0, 0x12, &[]);
        let shades: Vec<u8> = (1..=22)
            .map(|i| {
                p.update(i * 20 * MS);
                p.frame.lock().pixels[0]
            })
            .collect();
        assert!(shades.is_sorted_by(|a, b| a >= b), "{shades:?}");
    }

    #[test]
    fn four_gray_waveform_gives_the_intended_levels() {
        // bb_epaper's epd75_old_gray_init (TRMNL OG 4-gray mode): WW, BW, WB, BB.
        let luts: [&[[u8; 6]]; 4] = [
            &[[0x40, 10, 0, 0, 0, 1], [0x90, 20, 20, 10, 0, 1], [0x20, 20, 10, 10, 0, 1], [0xa0, 19, 10, 4, 0, 1]],
            &[[0x40, 10, 0, 0, 0, 1], [0x90, 25, 25, 0, 0, 1], [0x10, 25, 15, 0, 0, 1], [0x99, 17, 4, 6, 6, 1]],
            &[[0x40, 10, 0, 0, 0, 1], [0x90, 25, 25, 0, 0, 1], [0x10, 25, 15, 0, 0, 1], [0x99, 16, 6, 8, 3, 1]],
            &[[0x40, 10, 0, 0, 0, 1], [0x00, 18, 18, 14, 0, 1], [0x40, 18, 22, 0, 0, 1], [0x50, 35, 1, 0, 0, 1]],
        ];
        let mut levels = gray_refresh(&[(0x01, PWR_15V)], luts);
        levels.sort();
        for (got, want) in levels.iter().zip([0u8, 85, 170, 255]) {
            assert!(got.abs_diff(want) <= 3, "levels {levels:?}, want 0/85/170/255");
        }
    }

    #[test]
    fn x3_four_gray_waveform_gives_the_intended_levels() {
        // bb_epaper's epd368g_init: register LUTs 0x21..0x24 (GRAY0 black .. GRAY3 white),
        // CDI 0xa9 (data bit 1 = white).
        let flip = [0x60, 0x10, 0x10, 0x01, 0x00, 0x01];
        let luts: [[u8; 6]; 4] = [
            [0x40, 0x15, 0x04, 0x01, 0x00, 0x01],
            [0x60, 0x15, 0x04, 0x01, 0x00, 0x01],
            [0x10, 0x15, 0x04, 0x01, 0x00, 0x01],
            [0x00, 0x15, 0x04, 0x01, 0x00, 0x01],
        ];
        let (w, h) = (792, 528);
        let mut p = Uc8179::with_size(0, w, h).with_response(X3_RESPONSE);
        cmd(&mut p, 0, 0x00, &[0x3b, 0x08]);
        cmd(&mut p, 0, 0x01, &[0x07, 0x17, 0x3f, 0x3f, 0x17]);
        cmd(&mut p, 0, 0x30, &[0x09]);
        for (i, l) in luts.iter().enumerate() {
            cmd(&mut p, 0, 0x21 + i as u8, &lut(&[flip, *l]));
        }
        cmd(&mut p, 0, 0x50, &[0xa9, 0x07]);
        cmd(&mut p, 0, 0x04, &[]);
        // Pixels 0..3 of the first row get (old, new) = 00, 01, 10, 11.
        let mut old = vec![0u8; w / 8 * h];
        let mut new = old.clone();
        old[0] = 0b0011_0000;
        new[0] = 0b0101_0000;
        cmd(&mut p, 0, 0x10, &old);
        cmd(&mut p, 0, 0x13, &new);
        cmd(&mut p, 0, 0x12, &[0x00]);
        p.update(60_000 * MS);
        let f = p.frame.lock();
        let mut levels: Vec<u8> = f.pixels[..4].to_vec();
        levels.sort();
        for (got, want) in levels.iter().zip([0u8, 85, 170, 255]) {
            assert!(got.abs_diff(want) <= 3, "levels {levels:?}, want 0/85/170/255");
        }
    }
}
