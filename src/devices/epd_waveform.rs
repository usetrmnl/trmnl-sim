//! Waveform tables a host loads into a color e-paper controller (register 0x20), and what
//! they do to the glass: the fast and partial modes of the Spectra 6 and 4-color panels, for
//! which the firmware replaces the built-in (OTP) color refresh with a table of its own.
//!
//! Format, levels, rails and frame times are from <https://github.com/jonasniesner/epaper-lut-research>
//! (`docs/format-s6.md`, `docs/format-bwry.md`), measured on 7.3" and 7.09" Spectra 6 and 2.9"
//! 4-color panels.
//!
//! The optical response is not measured: see [`Response`]. It tells a weak waveform from a
//! strong one, but not what shade a real panel ends up at.

use sim_api::Frame;

const MS: u64 = 1_000_000;

/// What a pixel's source line is driven with during one frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// Grounded, or floating (all three level bits): the pixel keeps its color.
    Idle,
    /// +15 V: black.
    K,
    /// -15 V: bright, yellowish.
    S,
    /// A weak negative voltage: white without the yellow, slowly.
    W,
    /// The other weak negative rail (stock tables form blue with it).
    Sw,
    /// Weak positive voltages: dark, but they keep the pixel's tint.
    Sk,
    Wk,
}

/// `lutNum`'s bit order: count bit `i` is stored (inverted) in bit `COUNT_BITS[i]`.
const COUNT_BITS: [u8; 8] = [4, 7, 6, 1, 0, 3, 2, 5];

fn count(raw: u8) -> usize {
    (0..8).filter(|&i| raw >> COUNT_BITS[i] & 1 == 0).map(|i| 1 << i).sum()
}

/// Bytes before the first block, bytes of a block (8 rows of 11).
const HEADER: usize = 8;
const BLOCK: usize = 88;
/// Longest block kept (20 minutes at 20 ms): random bytes decode to millions of frames.
const MAX_FRAMES: usize = 60_000;

/// A decoded table: 7 header bytes the controller ignores, then blocks of 8 rows of 11 bytes,
/// the first the timeline (whose rows also pick the frame rate) and then one per pixel code.
/// Each row's repeat count is the byte before it. A row is two groups of three phases: byte
/// 0/1 hold group a/b's source levels, bytes 2..5 / 6..9 its three phase lengths and repeat
/// count. Level bits are active low.
#[derive(Clone, Debug, PartialEq)]
pub struct Waveform {
    /// Each pixel code's level, frame by frame.
    codes: Vec<Vec<Level>>,
    /// The timeline's 3-bit frame rate codes, frame by frame.
    rates: Vec<u8>,
}

impl Waveform {
    /// The 800-byte table of Spectra 6 controllers: pixel codes 0..7 (the last byte is unused).
    pub fn spectra6(t: &[u8]) -> Option<Waveform> {
        // Level bits of phases 0..2; phase 2's K is bit 5 of its length byte instead, which
        // leaves that length 7 bits.
        const S: [u8; 3] = [2, 1, 4];
        const W: [u8; 3] = [5, 0, 7];
        const K: [u8; 2] = [3, 6];
        Self::decode(t, 8, 0x7f, |levels, last_len, p| {
            let on = |byte: u8, bit: u8| byte >> bit & 1 == 0;
            let k = if p < 2 { on(levels, K[p]) } else { on(last_len, 5) };
            match (on(levels, S[p]), on(levels, W[p]), k) {
                (false, false, false) | (true, true, true) => Level::Idle,
                (true, false, false) => Level::S,
                (false, true, false) => Level::W,
                (true, true, false) => Level::Sw,
                (false, false, true) => Level::K,
                (true, false, true) => Level::Sk,
                (false, true, true) => Level::Wk,
            }
        })
    }

    /// The 535-byte table of 4-color (black/white/yellow/red) controllers: pixel codes 0..3.
    /// Its last block picks a weaker white rail per frame; bb_epaper's tables use that for
    /// every white pulse, so it isn't modeled.
    pub fn bwry(t: &[u8]) -> Option<Waveform> {
        const WHITE: [u8; 3] = [5, 3, 1];
        const BLACK: [u8; 3] = [2, 0, 6];
        Self::decode(t, 4, 0xff, |levels, _, p| match (levels >> WHITE[p] & 1 == 0, levels >> BLACK[p] & 1 == 0) {
            (false, false) => Level::Idle,
            (true, false) => Level::W,
            (false, true) => Level::K,
            (true, true) => Level::Sk, // weak black
        })
    }

    /// `level(level byte, third length byte, phase)`; `last_len_mask`: a third length's bits.
    fn decode(
        t: &[u8],
        codes: usize,
        last_len_mask: usize,
        level: impl Fn(u8, u8, usize) -> Level,
    ) -> Option<Waveform> {
        // The last row's 11th byte would be the next block's repeat count.
        if t.len() < HEADER + (codes + 1) * BLOCK - 1 {
            return None;
        }
        // The frames of one block, as (row, group, phase)
        let block = |b: usize| {
            let mut frames = Vec::new();
            for r in 0..8 {
                let at = HEADER + b * BLOCK + r * 11;
                let mut row = Vec::new();
                for g in 0..2 {
                    let times = &t[at + 2 + g * 4..][..4];
                    let group: Vec<_> = (0..3)
                        .flat_map(|p| {
                            let n = count(times[p]) & if p == 2 { last_len_mask } else { 0xff };
                            std::iter::repeat_n((r, g, p), n)
                        })
                        .collect();
                    row.extend(group.repeat(count(times[3])));
                }
                for _ in 0..count(t[at - 1]) {
                    frames.extend_from_slice(&row);
                    if frames.len() >= MAX_FRAMES {
                        frames.truncate(MAX_FRAMES);
                        return frames;
                    }
                }
            }
            frames
        };
        let row_at = |b: usize, r: usize| HEADER + b * BLOCK + r * 11;
        let rate = |(r, _, _)| {
            let (a, b) = (t[row_at(0, r)], t[row_at(0, r) + 1]);
            (!a >> 4 & 1) | (!a >> 7 & 1) << 1 | (!b >> 4 & 1) << 2
        };
        Some(Waveform {
            codes: (1..=codes)
                .map(|b| {
                    let level = |(r, g, p)| level(t[row_at(b, r) + g], t[row_at(b, r) + 4 + g * 4], p);
                    block(b).into_iter().map(level).collect()
                })
                .collect(),
            rates: block(0).into_iter().map(rate).collect(),
        })
    }

    /// The refresh is as long as the longest block, used or not.
    pub fn frames(&self) -> usize {
        self.codes.iter().map(Vec::len).chain([self.rates.len()]).max().unwrap_or(0)
    }
}

/// A controller's frame times in microseconds, by 3-bit rate code.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameClock(pub [u32; 8]);

impl FrameClock {
    /// 7.3" Spectra 6 (and the 4" one, which takes the same setup).
    pub const SPECTRA: Self = FrameClock([40_380, 31_440, 23_490, 20_210, 15_550, 13_440, 11_890, 10_120]);
    /// Spectra 6 panels with two controllers (measured on the 7.09").
    pub const SPECTRA_DUAL: Self = FrameClock([81_100, 40_550, 20_350, 15_680, 13_580, 12_000, 10_200, 8_530]);
    /// 4-color panels (measured on the 2.9").
    pub const BWRY: Self = FrameClock([79_900, 40_000, 20_100, 15_500, 13_600, 12_000, 10_100, 8_500]);

    /// Frame `i`'s time: with PLL (0x30) bit 3 clear its low bits are the rate code, else each
    /// frame takes the timeline's (0 past its end).
    fn frame_ns(&self, pll: u8, w: &Waveform, i: usize) -> u64 {
        let code = if pll & 8 == 0 { pll & 7 } else { w.rates.get(i).copied().unwrap_or(0) };
        self.0[code as usize] as u64 * 1000
    }
}

/// The PWR register (0x01), whose bytes 2..5 set the weak rails.
pub type Rails = [u8; 6];
/// The weak rails at 7.4 V, for a panel that got no PWR.
pub const DEFAULT_RAILS: Rails = [0x3f, 0x00, 0x2c, 0x2c, 0x2c, 0x2c];

/// How a drive level moves a pixel. A pixel's color is a lightness (0 black .. 1 bright)
/// times a tint (white, or the color that was there) and a yellow cast. Per 20 ms frame:
#[derive(Clone, Copy, Debug)]
struct Pull {
    /// The lightness moves by this fraction of the way to `light`, and stops at 0 or 1: a
    /// target beyond that range is reached after a finite push, as the particles are.
    light_rate: f32,
    light: f32,
    /// The tint fades to white in the same way (it aims at `NO_TINT`).
    tint_rate: f32,
    /// Yellow gained (or lost), up to `MAX_YELLOW`.
    yellow: f32,
    /// The voltage these are for; another one moves the particles in proportion.
    volts: f32,
}

const NO_TINT: f32 = 1.2;
/// The strongest yellow cast: how much of the blue it takes away.
const MAX_YELLOW: f32 = 0.5;

/// How a panel's particles respond to the drive levels.
///
/// **These numbers are estimates, not measurements**: tune them here. They reproduce how a
/// reTerminal E1004 ranked variants of bb_epaper's fast table by eye (2026-12-21; "4/16" is
/// a shake of 8 x 4 frames of K and 16 of S, "push" the last frames of K or W):
/// - black, 4/16: a push of 10 is grey, 16 clearly better, more adds little;
/// - black, 8/8: pushes of 10 to 20 are all blacker than 4/16 with 16;
/// - white, 4/16: the same clean white for pushes of 10 to 32;
/// - white, push 10: 4/12 is a little less white, 4/8, 6/10 and 8/8 are too yellow, and 8/16
///   still is after a push of 24. So yellow builds up under K, unseen in the black, and S and
///   W clear it: 4 frames of K take between 12 and 16 of S.
///
/// Not reproduced: differences between good blacks (8/8 was darkest with 20; here all are
/// fully black), and the ghosts of the image before.
///
/// The rest is inferred, for panels nobody compared:
/// - the TRMNL Frame's fast tables give full black and white (24 frames of K; 3 of K against
///   16 of W);
/// - S and W brighten several times slower than K darkens, as the tables that pair 3-6
///   frames of K with 16 of S or W imply;
/// - 4-color panels follow a strong level within about 5 frames (format-bwry.md section 2).
#[derive(Debug)]
pub struct Response {
    k: Pull,
    s: Pull,
    w: Pull,
}

impl Response {
    pub const SPECTRA: Response = Response {
        k: Pull { light_rate: 0.1, light: -0.2, tint_rate: 0.1, yellow: 0.022, volts: 15.0 },
        s: Pull { light_rate: 0.0215, light: 2.0, tint_rate: 0.1, yellow: -0.006, volts: 15.0 },
        w: Pull { light_rate: 0.03, light: 2.0, tint_rate: 0.1, yellow: -0.008, volts: 7.4 },
    };
    /// (4-color tables have no S, and their W is modeled as clean.)
    pub const BWRY: Response = Response {
        k: Pull { light_rate: 0.26, tint_rate: 0.26, yellow: 0.0, ..Self::SPECTRA.k },
        s: Self::SPECTRA.s,
        w: Pull { light_rate: 0.05, yellow: 0.0, ..Self::SPECTRA.w },
    };

    /// The pull of a level with the rails at `rails`, and by how much more it moves the
    /// particles than at the voltage it is given for.
    fn pull(&self, level: Level, rails: &Rails) -> Option<(Pull, f32)> {
        let weak = |byte: usize| 3.0 + 0.1 * rails[byte] as f32;
        let dark = Pull { tint_rate: 0.0, yellow: 0.0, ..self.k };
        let (pull, volts) = match level {
            Level::Idle => return None,
            Level::K => (self.k, self.k.volts),
            Level::S => (self.s, self.s.volts),
            Level::W => (self.w, weak(3)),
            Level::Sw => (self.w, weak(5)),
            Level::Sk => (dark, weak(2)),
            Level::Wk => (dark, weak(4)),
        };
        Some((pull, volts / pull.volts))
    }
}

/// `x -> clamp(a * x + b, lo, hi)`: what any sequence of pulls does to a value (they compose).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Move {
    a: f32,
    b: f32,
    lo: f32,
    hi: f32,
}

impl Move {
    const NONE: Move = Move { a: 1.0, b: 0.0, lo: 0.0, hi: 1.0 };

    /// This move, then a fraction `rate` of the way to `target`.
    fn then(self, rate: f32, target: f32) -> Move {
        let keep = 1.0 - rate;
        let end = |v: f32| (keep * v + rate * target).clamp(0.0, 1.0);
        Move { a: keep * self.a, b: keep * self.b + rate * target, lo: end(self.lo), hi: end(self.hi) }
    }

    fn apply(self, x: f32) -> f32 {
        (self.a * x + self.b).clamp(self.lo, self.hi)
    }
}

/// What the waveform has done so far to the pixels of one code.
#[derive(Clone, Copy, Debug)]
struct PixelMove {
    light: Move,
    tint: Move,
    /// Yellow built up since the refresh started (what was there before is part of the tint).
    yellow: f32,
}

impl PixelMove {
    const NONE: PixelMove = PixelMove { light: Move::NONE, tint: Move::NONE, yellow: 0.0 };

    fn apply(&self, c: [u8; 3]) -> [u8; 3] {
        let max = c.into_iter().max().unwrap_or(0) as f32;
        let light = self.light.apply(max / 255.0);
        std::array::from_fn(|i| {
            let tint = if max > 0.0 { c[i] as f32 / max } else { 1.0 };
            let cast = if i == 2 { 1.0 - self.yellow } else { 1.0 };
            (light * self.tint.apply(tint) * cast * 255.0).round() as u8
        })
    }
}

/// How often a refresh in progress is redrawn.
const REDRAW_NS: u64 = 100 * MS;

/// A refresh playing a loaded waveform, on the pixels of one controller.
pub struct WaveformRefresh {
    waveform: Waveform,
    response: &'static Response,
    rails: Rails,
    /// When each frame ends, from the refresh's start.
    ends: Vec<u64>,
    /// What the pixels showed when it started.
    start: Vec<[u8; 3]>,
    /// Frames played, and what they did to each pixel code.
    done: usize,
    moves: Vec<PixelMove>,
    redrawn: u64,
}

impl WaveformRefresh {
    /// `start`: the glass, in the order [`paint`](Self::paint) gets the pixels in.
    pub fn new(
        waveform: Waveform,
        response: &'static Response,
        clock: FrameClock,
        pll: u8,
        rails: Rails,
        start: Vec<[u8; 3]>,
    ) -> Self {
        let mut end = 0;
        let ends = (0..waveform.frames())
            .map(|i| {
                end += clock.frame_ns(pll, &waveform, i);
                end
            })
            .collect();
        let moves = vec![PixelMove::NONE; waveform.codes.len()];
        WaveformRefresh { waveform, response, rails, ends, start, done: 0, moves, redrawn: 0 }
    }

    pub fn duration_ns(&self) -> u64 {
        self.ends.last().copied().unwrap_or(0)
    }

    /// When the glass next wants a redraw, from the refresh's start.
    pub fn next_ns(&self) -> u64 {
        (self.redrawn + REDRAW_NS).min(self.duration_ns())
    }

    /// Play the frames that ended by `elapsed` ns into the refresh.
    pub fn advance(&mut self, elapsed: u64) {
        self.redrawn = elapsed;
        let target = self.ends.partition_point(|&t| t <= elapsed);
        for i in self.done..target {
            let frames = (self.ends[i] - if i > 0 { self.ends[i - 1] } else { 0 }) as f32 / (20 * MS) as f32;
            for (levels, m) in self.waveform.codes.iter().zip(&mut self.moves) {
                let Some((p, strength)) = levels.get(i).and_then(|&l| self.response.pull(l, &self.rails)) else {
                    continue;
                };
                let rate = |r: f32| 1.0 - (1.0 - r).powf(frames * strength);
                m.light = m.light.then(rate(p.light_rate), p.light);
                m.tint = m.tint.then(rate(p.tint_rate), NO_TINT);
                m.yellow = (m.yellow + p.yellow * frames * strength).clamp(0.0, MAX_YELLOW);
            }
        }
        self.done = target;
    }

    /// Draw the pixels as they are now: (index in the frame, pixel code) each, in the order
    /// of `start`.
    pub fn paint(&self, frame: &mut Frame, pixels: impl Iterator<Item = (usize, u8)>) {
        let Some(rgb) = frame.rgb.as_mut() else { return };
        // Neighbours mostly start from the same color
        let mut last: Vec<_> = self.moves.iter().map(|m| ([0; 3], m.apply([0; 3]))).collect();
        for ((i, code), &from) in pixels.zip(&self.start) {
            let Some(l) = last.get_mut(code as usize) else { continue };
            if l.0 != from {
                *l = (from, self.moves[code as usize].apply(from));
            }
            rgb[i * 3..i * 3 + 3].copy_from_slice(&l.1);
            frame.pixels[i] = darkness(l.1);
        }
        frame.generation += 1;
    }
}

/// A color's place on the display's gray scale (0 = white .. 255 = black).
pub fn darkness(c: [u8; 3]) -> u8 {
    255 - ((c[0] as u32 * 30 + c[1] as u32 * 59 + c[2] as u32 * 11) / 100) as u8
}

/// Builds tables as the firmware's libraries do, for the tests of the panels that take them.
#[cfg(test)]
pub mod tables {
    /// Level bits.
    pub const LV_0: u8 = 0;
    pub const LV_S: u8 = 1;
    pub const LV_W: u8 = 2;
    pub const LV_K: u8 = 4;
    /// (levels, frames, repeats)
    pub type Group = ([u8; 3], [u8; 3], u8);
    /// (repeats, group a, group b)
    pub type Row = (u8, Group, Group);
    pub const NONE: Group = ([0; 3], [0; 3], 0);
    pub const END: Row = (0, NONE, NONE);

    pub fn idle(n: u8) -> Group {
        ([LV_0; 3], [n, 0, 0], 1)
    }
    pub fn k(n: u8) -> Group {
        ([LV_K, LV_0, LV_0], [n, 0, 0], 1)
    }
    /// `n` times `a` frames of K, `b` of `level`.
    pub fn pump(a: u8, level: u8, b: u8, n: u8) -> Group {
        ([LV_K, level, LV_0], [a, b, 0], n)
    }

    fn lut_num(v: u8) -> u8 {
        const BIT: [u8; 8] = [4, 7, 6, 1, 0, 3, 2, 5];
        (0..8).filter(|&i| v & 1 << i != 0).fold(0xff, |raw, i| raw & !(1 << BIT[i]))
    }

    fn put_row(t: &mut [u8], at: usize, (m, a, b): Row) {
        const S: [u8; 3] = [2, 1, 4];
        const W: [u8; 3] = [5, 0, 7];
        const K: [u8; 2] = [3, 6];
        t[at - 1] = lut_num(m);
        for (g, (lv, fr, rpt)) in [a, b].into_iter().enumerate() {
            let times = at + 2 + g * 4;
            let mut levels = 0xffu8;
            for p in 0..3 {
                t[times + p] = lut_num(fr[p]);
                if lv[p] & LV_S != 0 {
                    levels &= !(1 << S[p]);
                }
                if lv[p] & LV_W != 0 {
                    levels &= !(1 << W[p]);
                }
                if lv[p] & LV_K != 0 {
                    if p < 2 {
                        levels &= !(1 << K[p]);
                    } else {
                        t[times + 2] &= !(1 << 5);
                    }
                }
            }
            t[times + 3] = lut_num(rpt);
            t[at + g] = levels;
        }
    }

    /// The Spectra 6 table for a timeline and the tracks of pixel codes 0..7.
    pub fn build(timeline: [Row; 2], tracks: [[Row; 2]; 8]) -> Vec<u8> {
        let mut t = vec![0xffu8; 800];
        for (block, track) in std::iter::once(timeline).chain(tracks).enumerate() {
            for (r, row) in track.into_iter().enumerate() {
                put_row(&mut t, 8 + block * 88 + r * 11, row);
            }
        }
        t
    }

    /// 8 x (`k` frames of K, `s` of S), then `push` of `level` and one grounded.
    fn shake_track(k: u8, s: u8, level: u8, push: u8) -> [Row; 2] {
        [(1, pump(k, LV_S, s, 8), ([level, LV_0, LV_0], [push, 1, 0], 1)), END]
    }

    /// That for every pixel code.
    pub fn shake(k: u8, s: u8, level: u8, push: u8) -> Vec<u8> {
        build([END; 2], [shake_track(k, s, level, push); 8])
    }

    /// bb_epaper's `epd133_spectra_fast` and `epd73_spectra_fast` (less their timeline).
    pub fn bb_epaper_fast() -> Vec<u8> {
        let mut tracks = [shake_track(4, 16, LV_W, 10); 8];
        tracks[0] = shake_track(4, 16, LV_K, 10);
        build([END; 2], tracks)
    }

    /// `epd133_spectra_part`, `epd73_spectra_part`: 8 frames of K for black, nothing else.
    pub fn bb_epaper_part() -> Vec<u8> {
        let mut tracks = [[(1, idle(8), NONE), END]; 8];
        tracks[0] = [(1, k(8), NONE), END];
        build([(1, idle(8), NONE), END], tracks)
    }

    /// A 4-color table with the given first rows (blocks 0..5, 11 bytes from the levels on).
    pub fn bwry(rows: [[u8; 11]; 6]) -> Vec<u8> {
        let mut t = vec![0xffu8; 536];
        for (b, row) in rows.into_iter().enumerate() {
            let at = 8 + b * 88;
            t[at - 1] = lut_num(1);
            t[at..at + 11].copy_from_slice(&row);
        }
        t.truncate(535);
        t
    }
}

#[cfg(test)]
mod tests {
    use super::tables::*;
    use super::*;

    const WHITE: [u8; 3] = [255; 3];
    const BLACK: [u8; 3] = [0; 3];

    /// A table's levels as (level, frames) runs.
    fn runs(levels: &[Level]) -> Vec<(Level, usize)> {
        levels.chunk_by(|a, b| a == b).map(|c| (c[0], c.len())).collect()
    }

    fn end_with(w: &Waveform, response: &'static Response, rails: Rails, code: u8, from: [u8; 3]) -> [u8; 3] {
        let mut r = WaveformRefresh::new(w.clone(), response, FrameClock::SPECTRA_DUAL, 2, rails, vec![from]);
        r.advance(r.duration_ns());
        let mut frame = Frame::new(1, 1);
        frame.rgb = Some(from.to_vec());
        r.paint(&mut frame, [(0, code)].into_iter());
        frame.rgb.unwrap().try_into().unwrap()
    }

    /// What a pixel of `code` ends as on a Spectra 6 panel.
    fn end(table: &[u8], code: u8, from: [u8; 3]) -> [u8; 3] {
        end_with(&Waveform::spectra6(table).unwrap(), &Response::SPECTRA, DEFAULT_RAILS, code, from)
    }

    #[test]
    fn decodes_bb_epapers_fast_table() {
        // epd133_spectra_fast (bb_epaper c392b4e): each block's first row and the byte before it
        let mut t = vec![0xffu8; 800];
        t[..8].copy_from_slice(&[0xff, 0x3c, 0xfc, 0x67, 0x34, 0x2d, 0x6f, 0xef]);
        for b in 0..9 {
            let levels = [[0xff, 0xff], [0xf5, 0xf7], [0xf5, 0xdf]][b.min(2)];
            t[8 + b * 88 - 1] = 0xef;
            t[8 + b * 88..][..2].copy_from_slice(&levels);
            t[8 + b * 88 + 2..][..8].copy_from_slice(&[0xbf, 0xfe, 0xff, 0xfd, 0x7d, 0xef, 0xff, 0xef]);
        }
        let w = Waveform::spectra6(&t).unwrap();
        assert_eq!(w.frames(), 171);
        let shake = [(Level::K, 4), (Level::S, 16)].repeat(8);
        for (code, last) in [(0, Level::K), (1, Level::W), (7, Level::W)] {
            let want: Vec<_> = shake.iter().copied().chain([(last, 10), (Level::Idle, 1)]).collect();
            assert_eq!(runs(&w.codes[code]), want, "code {code}");
        }
        assert_eq!(Waveform::spectra6(&bb_epaper_fast()).unwrap().codes, w.codes);
        assert!(Waveform::spectra6(&t[..799]).is_some(), "stock sets are 799 bytes");
        assert!(Waveform::spectra6(&t[..798]).is_none());
    }

    #[test]
    fn decodes_every_level_and_the_repeats() {
        // Phase levels in the first and third position (the third's K bit is in its length byte)
        let levels = [
            (LV_0, Level::Idle),
            (LV_S, Level::S),
            (LV_W, Level::W),
            (LV_K, Level::K),
            (LV_S | LV_W, Level::Sw),
            (LV_S | LV_K, Level::Sk),
            (LV_W | LV_K, Level::Wk),
            (LV_S | LV_W | LV_K, Level::Idle),
        ];
        let tracks = std::array::from_fn(|i| {
            let l = levels[i].0;
            [(2, ([l, LV_0, LV_0], [3, 1, 0], 2), NONE), (1, NONE, ([LV_0, LV_0, l], [0, 2, 127], 1))]
        });
        let w = Waveform::spectra6(&build([END; 2], tracks)).unwrap();
        assert_eq!(w.frames(), 2 * 2 * 4 + 129);
        for (code, (_, l)) in levels.into_iter().enumerate().filter(|(_, (_, l))| *l != Level::Idle) {
            let mut want = [(l, 3), (Level::Idle, 1)].repeat(4);
            want.last_mut().unwrap().1 += 2;
            want.push((l, 127));
            assert_eq!(runs(&w.codes[code]), want, "{l:?}");
        }
        assert_eq!(runs(&w.codes[7]), [(Level::Idle, 145)]);
    }

    /// epd75yr_init_fast's first rows: codes 0..3 and the white rail's block.
    fn bwry_fast() -> Vec<u8> {
        let row = |a, b| [a, b, 0x3f, 0xfe, 0xff, 0x3f, 0xfe, 0xff, 0xff, 0xef, 0xff];
        bwry([row(0xff, 0xff), row(0xf3, 0xfb), row(0xf3, 0xff), row(0xf3, 0xff), row(0xf3, 0xff), row(0xfe, 0xff)])
    }

    #[test]
    fn decodes_the_four_color_table() {
        let w = Waveform::bwry(&bwry_fast()).unwrap();
        assert_eq!((w.codes.len(), w.frames()), (4, 148));
        let shake = [(Level::K, 6), (Level::W, 16)].repeat(6);
        for (code, last) in [(0, Level::K), (1, Level::Idle), (3, Level::Idle)] {
            let want: Vec<_> = shake.iter().copied().chain([(last, 16)]).collect();
            assert_eq!(runs(&w.codes[code]), want, "code {code}");
        }
        for from in [WHITE, BLACK, [255, 0, 0]] {
            assert_eq!(end_with(&w, &Response::BWRY, DEFAULT_RAILS, 0, from), BLACK, "from {from:?}");
            assert_eq!(end_with(&w, &Response::BWRY, DEFAULT_RAILS, 3, from), WHITE, "from {from:?}");
        }
    }

    #[test]
    fn a_longer_last_push_is_darker() {
        let black: Vec<u8> = [4, 6, 8, 10, 13, 16].map(|n| end(&shake(4, 16, LV_K, n), 0, WHITE)[0]).to_vec();
        assert!(black.is_sorted_by(|a, b| a > b), "{black:?}");
        assert!((30..90).contains(&black[3]), "today's 10 frames leave a visible grey: {black:?}");
        assert!(black[5] < 15, "16 are much better: {black:?}");
        assert_eq!(end(&shake(4, 16, LV_K, 24), 0, WHITE), BLACK);
        // The shake hides most of what was there before, and a balanced one leaves less to do
        let from = |c| end(&shake(4, 16, LV_K, 10), 0, c)[0];
        assert!(from(WHITE).abs_diff(from(BLACK)) < 5);
        for push in [10, 12, 16, 20] {
            assert!(end(&shake(8, 8, LV_K, push), 0, WHITE)[0] < black[5], "push {push}");
        }
    }

    /// What the reTerminal E1004 showed (see [`Response`]).
    #[test]
    fn white_yellows_with_its_shake_not_its_push() {
        for push in [10, 16, 24, 32] {
            for from in [WHITE, BLACK, [255, 0, 0]] {
                assert_eq!(end(&shake(4, 16, LV_W, push), 1, from), WHITE, "push {push} from {from:?}");
            }
        }
        let yellow = |k, s, push| {
            let [r, g, b] = end(&shake(k, s, LV_W, push), 1, WHITE);
            assert_eq!(r, g);
            r - b
        };
        assert!((5..25).contains(&yellow(4, 12, 10)), "acceptable: {}", yellow(4, 12, 10));
        for (k, s, push) in [(4, 8, 10), (6, 10, 10), (8, 8, 10), (8, 16, 24)] {
            assert!(yellow(k, s, push) > 40, "{k}/{s}, push {push}: {}", yellow(k, s, push));
        }
    }

    #[test]
    fn a_weaker_rail_moves_the_pixels_less() {
        let w = Waveform::spectra6(&shake(8, 16, LV_W, 24)).unwrap();
        let mut weak = DEFAULT_RAILS;
        weak[3] = 0x0a; // W at 4 V instead of 7.4 V
        let blue = |rails| end_with(&w, &Response::SPECTRA, rails, 1, WHITE)[2];
        assert!(blue(weak) < blue(DEFAULT_RAILS));
    }

    #[test]
    fn a_partial_table_only_adds_black() {
        let t = bb_epaper_part();
        for from in [WHITE, BLACK, [255, 0, 0], [0, 0, 255], [97, 97, 97]] {
            assert_eq!(end(&t, 1, from), from);
        }
        assert_eq!(end(&t, 0, BLACK), BLACK);
        let once = end(&t, 0, WHITE);
        assert!(once[0] < 128, "{once:?}");
        assert!(end(&t, 0, once)[0] < once[0], "a second one adds to the first");
    }

    #[test]
    fn frame_rate_follows_the_pll_or_the_timeline() {
        let ms = |t: &[u8], clock, pll| {
            let w = Waveform::spectra6(t).unwrap();
            WaveformRefresh::new(w, &Response::SPECTRA, clock, pll, DEFAULT_RAILS, vec![]).duration_ns() / MS
        };
        let mut t = bb_epaper_fast();
        assert_eq!(ms(&t, FrameClock::SPECTRA, 3), 171 * 20_210 / 1000);
        assert_eq!(ms(&t, FrameClock::SPECTRA_DUAL, 2), 171 * 20_350 / 1000);
        // PLL bit 3: the timeline's rows pick it. 100 frames at rate code 3 (level byte 0's
        // bits 4 and 7), the rest past its end at code 0
        t[7] = 0xef;
        t[8..19].copy_from_slice(&[0x6f, 0xff, 0xb3, 0xff, 0xff, 0xef, 0xff, 0xff, 0xff, 0xff, 0xff]);
        assert_eq!(Waveform::spectra6(&t).unwrap().rates, [3; 100]);
        assert_eq!(ms(&t, FrameClock::SPECTRA, 8), (100 * 20_210 + 71 * 40_380) / 1000);
    }

    #[test]
    fn random_bytes_do_not_run_away() {
        let w = Waveform::spectra6(&[0; 800]).unwrap();
        assert_eq!(w.frames(), MAX_FRAMES);
    }
}
