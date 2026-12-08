//! The device body around the panel: proportions and colors shared by the window's drawing
//! and by screenshots that show the frame.

use crate::Frame;

/// Paper and ink colours used to render darkness 0..=255.
pub const PAPER: [u8; 3] = [0xe8, 0xe6, 0xdf];
pub const INK: [u8; 3] = [0x1d, 0x1d, 0x1b];

/// Bezel border as a fraction of the screen width.
pub const BEZEL_RATIO: f32 = 0.03;
/// Bezel below the screen as a fraction of the screen height (TRMNL OG / BWRY).
pub const CHIN_RATIO: f32 = 0.13;
/// The same for the TRMNL X.
pub const CHIN_RATIO_X: f32 = 0.12;

/// The color of the device body.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Bezel {
    #[default]
    Black,
    White,
    /// Wooden picture frames (the TRMNL Frame's), the grain running along each mitred side.
    Oak,
    Walnut,
}

impl Bezel {
    pub const ALL: [Bezel; 4] = [Bezel::Black, Bezel::White, Bezel::Oak, Bezel::Walnut];

    pub fn name(self) -> &'static str {
        match self {
            Bezel::Black => "black",
            Bezel::White => "white",
            Bezel::Oak => "oak",
            Bezel::Walnut => "walnut",
        }
    }

    /// Light and dark tones of the wood's grain.
    fn grain(self) -> Option<[[u8; 3]; 2]> {
        match self {
            Bezel::Oak => Some([[0xd4, 0xab, 0x7b], [0xa2, 0x74, 0x46]]),
            Bezel::Walnut => Some([[0x7c, 0x56, 0x3a], [0x42, 0x2a, 0x1b]]),
            Bezel::Black | Bezel::White => None,
        }
    }
}

impl std::str::FromStr for Bezel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        Bezel::ALL
            .into_iter()
            .find(|b| b.name() == s)
            .ok_or_else(|| format!("frame must be black, white, oak or walnut, not {s:?}"))
    }
}

impl Bezel {
    /// Body fill, body edge and the lip around the glass (for wood, the fill is the grain's
    /// mean tone; `paint_body` draws the grain).
    pub fn body_colors(self) -> [[u8; 3]; 3] {
        match self {
            Bezel::White => [[0xf3, 0xf2, 0xee], [0xc9, 0xc7, 0xc0], [0xd6, 0xd4, 0xcd]],
            Bezel::Black => [[0x23, 0x23, 0x24], [0x3c, 0x3c, 0x3e], [0x12, 0x12, 0x13]],
            Bezel::Oak => [[0xc0, 0x94, 0x63], [0x92, 0x68, 0x3f], [0x5c, 0x40, 0x27]],
            Bezel::Walnut => [[0x60, 0x42, 0x2b], [0x3c, 0x27, 0x19], [0x24, 0x18, 0x10]],
        }
    }

    /// Touch bar strip, its edge and its zone glyphs.
    pub fn touchbar_colors(self) -> [[u8; 3]; 3] {
        match self {
            Bezel::White => [[0xe7, 0xe6, 0xe1], [0xcc, 0xca, 0xc3], [0x9a, 0x98, 0x92]],
            Bezel::Black => [[0x2c, 0x2c, 0x2e], [0x3a, 0x3a, 0x3d], [0x7a, 0x7a, 0x80]],
            Bezel::Oak => [[0xa8, 0x7c, 0x4f], [0x92, 0x68, 0x3f], [0xf0, 0xe0, 0xc8]],
            Bezel::Walnut => [[0x50, 0x36, 0x23], [0x3c, 0x27, 0x19], [0xc8, 0xb0, 0x96]],
        }
    }
}

/// How the body sits around the panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BodyShape {
    /// A wider bezel below the screen (TRMNL OG / BWRY and the other button boards).
    #[default]
    Chin,
    /// A thin bezel with the touch bar in a chin (TRMNL X).
    TouchBar,
    /// The same bezel on all four sides, like a picture frame (TRMNL Frame).
    Even,
}

/// Bezel border and the extra bezel below the screen, in panel pixels.
pub fn border_and_chin(width: f32, height: f32, shape: BodyShape) -> (f32, f32) {
    let touchbar = shape == BodyShape::TouchBar;
    let border = if touchbar { width * 0.018 } else { width * BEZEL_RATIO };
    if shape == BodyShape::Even {
        return (border, 0.0);
    }
    // Measured on product photos: below the screen, the body is about 13% of the screen
    // height on the OG/BWRY and 12% on the X, against a thinner bezel elsewhere.
    let bottom = height * if touchbar { CHIN_RATIO_X } else { CHIN_RATIO };
    (border, (bottom - border).max(0.0))
}

/// Corner radius of a body whose bezel border is `border` wide.
pub fn corner_radius(border: f32, shape: BodyShape) -> f32 {
    match shape {
        BodyShape::TouchBar => (border * 0.8).clamp(3.0, 40.0),
        BodyShape::Chin => (border * 0.55).clamp(3.0, 40.0),
        // A picture frame's mitred corners are barely eased.
        BodyShape::Even => (border * 0.08).clamp(2.0, 8.0),
    }
}

/// Width of the recessed lip around the glass.
pub fn lip_width(border: f32) -> f32 {
    (border * 0.12).clamp(1.0, 3.0)
}

/// The wood grain at a point of a frame side: `along` the side and `across` it from the
/// outer edge, in units of the bezel border; `side` (0..4) seeds each mitred piece apart.
fn wood_tone([light, dark]: [[u8; 3]; 2], along: f32, across: f32, side: u32) -> [u8; 3] {
    let seed = side as f32 * 1.7;
    // Growth rings cut at a shallow angle: long bands that drift slowly along the piece, with
    // their spacing varying from ring to ring (value noise on the ring phase).
    let drift = 0.45 * (along * 0.11 + seed).sin()
        + 0.2 * (along * 0.37 + seed * 2.3).sin()
        + 0.06 * (along * 1.9 + seed * 0.7).sin();
    let phase = across * 6.5 + drift + along * 0.03;
    let rings = (phase + 0.35 * value_noise(phase * 0.5, side)).fract();
    let band = (rings * std::f32::consts::TAU).cos() * 0.5 + 0.5;
    let late = band.powf(10.0); // the dark, narrow latewood of each ring
    // Fine fibres: a per-line brightness, constant along the grain.
    let fibre = value_noise(across * 90.0, side + 7) - 0.5;
    // The moulding's profile: a rounded face catching the light, falling into a shadow at
    // the rebate next to the glass.
    let shade =
        0.97 + 0.07 * (across.min(1.0) * std::f32::consts::PI).sin() - 0.1 * ((across - 0.85) / 0.15).clamp(0.0, 1.0);
    std::array::from_fn(|i| {
        let c = light[i] as f32 + (dark[i] as f32 - light[i] as f32) * (0.2 * band + 0.65 * late);
        (c * shade * (1.0 + fibre * 0.08)).round().clamp(0.0, 255.0) as u8
    })
}

/// Smooth 1-D noise in 0..1 with a lattice step of 1, seeded.
fn value_noise(x: f32, seed: u32) -> f32 {
    let hash = |i: i32| {
        let h = (i as u32).wrapping_mul(0x9e37_79b9) ^ seed.wrapping_mul(0x85eb_ca6b);
        let h = (h ^ h >> 15).wrapping_mul(0x2c1b_3c6d);
        (h >> 8) as f32 / (1 << 24) as f32
    };
    let (i, f) = (x.floor() as i32, x - x.floor());
    let t = f * f * (3.0 - 2.0 * f);
    hash(i) + (hash(i + 1) - hash(i)) * t
}

/// Fill the device body, `[x0, y0, x1, y1]` with rounded corners, into `image` (RGBA, `width`
/// pixels per row): flat for black and white, the grain for the woods. `border` is the bezel
/// width in the same pixels (it scales the grain and places the mitres).
pub fn paint_body(image: &mut [u8], width: usize, rect: [f32; 4], radius: f32, border: f32, bezel: Bezel) {
    let [fill, ..] = bezel.body_colors();
    let Some(grain) = bezel.grain() else {
        fill_rounded_rect(image, width, rect, radius, fill);
        return;
    };
    let [x0, y0, x1, y1] = rect;
    let unit = border.max(1.0);
    fill_rounded_rect_with(image, width, rect, radius, |x, y| {
        // The nearest outer edge decides the piece: the diagonals between them are the mitres.
        let d = [x - x0, x1 - x, y - y0, y1 - y];
        let side = (0..4).min_by(|&a, &b| d[a].total_cmp(&d[b])).unwrap_or(0);
        let along = if side < 2 { y } else { x };
        let tone = wood_tone(grain, along / unit, d[side] / unit, side as u32);
        // A hairline where two pieces meet.
        let mut nearest = d;
        nearest.sort_by(f32::total_cmp);
        if nearest[1] - nearest[0] < 0.6 && nearest[0] < border {
            return tone.map(|c| (c as f32 * 0.8) as u8);
        }
        tone
    });
}

impl Frame {
    /// The frame inside the device body: one image pixel per panel pixel, RGBA, transparent
    /// outside the body's rounded corners. Returns (width, height, data).
    pub fn framed(&self, shape: BodyShape, bezel: Bezel) -> (usize, usize, Vec<u8>) {
        let (scr_w, scr_h) = (self.width as f32, self.height as f32);
        let (border, chin) = border_and_chin(scr_w, scr_h, shape);
        let border = border.round();
        let (body_w, body_h) = ((scr_w + 2.0 * border).round(), (scr_h + 2.0 * border + chin).round());
        let width = body_w as usize;
        let mut image = vec![0u8; width * body_h as usize * 4];
        let [_, _, lip] = bezel.body_colors();
        paint_body(&mut image, width, [0.0, 0.0, body_w, body_h], corner_radius(border, shape), border, bezel);
        let l = lip_width(border);
        fill_rounded_rect(
            &mut image,
            width,
            [border - l, border - l, border + scr_w + l, border + scr_h + l],
            1.0,
            lip,
        );
        if shape == BodyShape::TouchBar {
            // The strip the window draws in the chin (sim-ui's `Geometry::zone_rects`).
            let chin_top = border + scr_h;
            let chin_h = (body_h - border * 0.5 - chin_top).max(1.0);
            let (w, h) = (scr_w * 0.62, (chin_h * 0.42).max(6.0));
            let (x, y) = (border + (scr_w - w) / 2.0, chin_top + (chin_h - h) / 2.0);
            fill_rounded_rect(&mut image, width, [x, y, x + w, y + h], h / 2.0, bezel.touchbar_colors()[0]);
        }
        // Paper and ink tones as in the window, so the screen stands out from a white bezel.
        let (_, _, channels, seen) = self.viewer(None);
        let tone =
            |i: usize, v: u8| (INK[i] as f32 + (PAPER[i] as f32 - INK[i] as f32) * v as f32 / 255.0).round() as u8;
        for (n, px) in seen.chunks(channels).enumerate() {
            let at = ((border as usize + n / self.width) * width + border as usize + n % self.width) * 4;
            for i in 0..3 {
                image[at + i] = tone(i, px[i % channels]);
            }
        }
        (width, body_h as usize, image)
    }
}

/// Blend an anti-aliased rounded rectangle `[x0, y0, x1, y1]` over `image` (RGBA, `width`
/// pixels per row).
fn fill_rounded_rect(image: &mut [u8], width: usize, rect: [f32; 4], radius: f32, color: [u8; 3]) {
    fill_rounded_rect_with(image, width, rect, radius, |_, _| color);
}

/// The same with the color of each pixel (at its center) from `color`.
fn fill_rounded_rect_with(
    image: &mut [u8],
    width: usize,
    [x0, y0, x1, y1]: [f32; 4],
    radius: f32,
    color: impl Fn(f32, f32) -> [u8; 3],
) {
    let height = image.len() / 4 / width;
    for y in (y0.floor().max(0.0) as usize)..(y1.ceil() as usize).min(height) {
        for x in (x0.floor().max(0.0) as usize)..(x1.ceil() as usize).min(width) {
            let (cx, cy) = (x as f32 + 0.5, y as f32 + 0.5);
            let dx = (x0 + radius - cx).max(cx - (x1 - radius)).max(0.0);
            let dy = (y0 + radius - cy).max(cy - (y1 - radius)).max(0.0);
            let cover = (radius - dx.hypot(dy) + 0.5).clamp(0.0, 1.0);
            let px = &mut image[(y * width + x) * 4..][..4];
            let under = px[3] as f32 / 255.0 * (1.0 - cover);
            let alpha = cover + under;
            if alpha > 0.0 {
                for (i, c) in color(cx, cy).into_iter().enumerate() {
                    px[i] = ((c as f32 * cover + px[i] as f32 * under) / alpha).round() as u8;
                }
                px[3] = (alpha * 255.0).round() as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framed_puts_the_panel_inside_the_bezel() {
        let mut frame = Frame::new(800, 480);
        frame.pixels[0] = 255;
        let (width, height, image) = frame.framed(BodyShape::Chin, Bezel::Black);
        let px = |x: usize, y: usize| image[(y * width + x) * 4..][..4].to_vec();
        assert_eq!((width, height), (848, 566));
        assert_eq!(px(0, 0)[3], 0, "outside the rounded corner");
        assert_eq!(px(424, 2), [0x23, 0x23, 0x24, 255], "bezel");
        assert_eq!(px(24, 24), [INK[0], INK[1], INK[2], 255]);
        assert_eq!(px(823, 503), [PAPER[0], PAPER[1], PAPER[2], 255]);
        assert_eq!(px(424, 530), [0x23, 0x23, 0x24, 255], "chin");
    }

    #[test]
    fn an_even_wooden_frame_has_no_chin_and_mitred_grain() {
        let frame = Frame::new(800, 480);
        let (width, height, image) = frame.framed(BodyShape::Even, Bezel::Oak);
        assert_eq!((width, height), (848, 528), "24 px all around");
        let px = |x: usize, y: usize| image[(y * width + x) * 4..][..4].to_vec();
        assert!(px(0, 0)[3] < 255, "the corner is eased");
        assert_eq!(px(24, 24), [PAPER[0], PAPER[1], PAPER[2], 255]);
        // Brown, and not flat: the grain runs along the top rail and down the left stile.
        let top: Vec<_> = (0..20).map(|y| px(424, y + 2)).collect();
        assert!(top.iter().all(|p| p[0] > p[1] && p[1] > p[2] && p[3] == 255), "{top:?}");
        assert!(top.windows(2).any(|w| w[0] != w[1]), "grain across the rail");
        let left: Vec<_> = (0..20).map(|x| px(x + 2, 264)).collect();
        assert!(left.windows(2).any(|w| w[0] != w[1]), "grain across the stile");
        assert_eq!("walnut".parse::<Bezel>(), Ok(Bezel::Walnut));
        let (_, _, walnut) = frame.framed(BodyShape::Even, Bezel::Walnut);
        assert!(walnut[(2 * width + 424) * 4] < top[0][0], "walnut is darker than oak");
    }
}
