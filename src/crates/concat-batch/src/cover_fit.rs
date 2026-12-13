// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! How a cover's new words fit its box, measured by the painter that draws
//! them (`concat-text`), so the size found is the size shown.
//!
//! A box never leaves the frame: it is held [`MARGIN`] inside every edge,
//! shrunk to the frame less those margins, and moved rather than cut. The
//! words are wrapped, at most one line more than the old words had, and
//! sized down from 60 % of the box's height until they fit inside the box
//! less its air ([`PAD`]) on every side, but never below [`FONT_MIN`]. When
//! they still do not fit, the box grows: wider first, up to the frame less
//! its margins, then taller, and the caller is told so a person can look.
//!
//! The lines are set as the content's own line breaks, so the painter,
//! whose box is wider than every line, sets them exactly as measured.

use std::collections::HashMap;
use std::sync::OnceLock;

use concat_text::{Align, Fonts, TitleStyle};

/// The least room left between a box and the frame's edge, as a share of
/// the frame's width; the same pixels above and below.
pub const MARGIN: f64 = 0.02;
/// The air between the words and the box's edge on every side, as a share
/// of the box's own height (before any growth).
const PAD: f64 = 0.12;
/// The words' starting size as a share of the box's height.
const FONT_START: f64 = 0.6;
/// Each step down in size keeps this much of the last.
const FONT_STEP: f64 = 0.9;
/// The smallest size a cover's words are set at, as a fraction of frame
/// height: below it a caption cannot be read on a phone.
pub const FONT_MIN: f64 = 0.032;
/// How much wider a box grows each try, as a share of the frame's width.
const GROW_STEP: f64 = 0.05;
/// The canvas lines are measured on, and the size they are measured at: a
/// line wider than the canvas wraps there and counts as too wide.
const PROBE_W: u32 = 2400;
const PROBE_H: u32 = 120;
const PROBE_SIZE: f64 = 0.4;
/// What a line measured at the probe's size is taken to grow by at another
/// size: the painter places glyphs on whole pixels, so widths do not scale
/// exactly.
const SLACK: f64 = 1.03;
/// What stands in for no words: a cover with nothing to say still paints
/// its plate, which an empty title does not.
pub const NO_WORDS: &str = "\u{a0}";

/// The words as laid out and the box they sit in.
#[derive(Clone, Debug, PartialEq)]
pub struct Fitted {
    /// The words, one line of the layout per line.
    pub content: String,
    /// Their size, a fraction of frame height.
    pub font_size: f64,
    /// The box's width, a fraction of frame width.
    pub width: f64,
    /// Its height, a fraction of frame height.
    pub height: f64,
    /// Whether the box had to grow for the words.
    pub grew: bool,
}

/// The faces the words are measured in: the ones PAO carries, which hold
/// the face a title is drawn in by default. Loaded once.
pub fn fonts() -> &'static Fonts {
    static FONTS: OnceLock<Fonts> = OnceLock::new();
    FONTS.get_or_init(Fonts::bundled)
}

/// The vertical margin as a fraction of frame height: [`MARGIN`]'s pixels.
fn margin_y(frame_w: u32, frame_h: u32) -> f64 {
    MARGIN * f64::from(frame_w) / f64::from(frame_h.max(1))
}

/// The widest and tallest a box may be, frame fractions.
fn largest(frame_w: u32, frame_h: u32) -> (f64, f64) {
    (1.0 - 2.0 * MARGIN, 1.0 - 2.0 * margin_y(frame_w, frame_h))
}

/// A box `width` by `height` centred `(offset_x, offset_y)` from the
/// frame's centre, moved the least that keeps it [`MARGIN`] inside every
/// edge.
pub fn inside(
    (offset_x, offset_y): (f64, f64),
    width: f64,
    height: f64,
    frame_w: u32,
    frame_h: u32,
) -> (f64, f64) {
    let room_x = (0.5 - MARGIN - width / 2.0).max(0.0);
    let room_y = (0.5 - margin_y(frame_w, frame_h) - height / 2.0).max(0.0);
    (
        offset_x.clamp(-room_x, room_x),
        offset_y.clamp(-room_y, room_y),
    )
}

/// `text` fitted to a box `width` by `height` (frame fractions) in a
/// `frame_w` by `frame_h` frame, in `look`'s face, weight and line pitch,
/// on at most `max_lines` lines unless the box has to grow taller.
pub fn fit(
    look: &TitleStyle,
    text: &str,
    max_lines: usize,
    (width, height): (f64, f64),
    (frame_w, frame_h): (u32, u32),
) -> Fitted {
    let (most_w, most_h) = largest(frame_w, frame_h);
    let (width, height) = (width.min(most_w), height.min(most_h));
    let (fw, fh) = (f64::from(frame_w), f64::from(frame_h));
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() {
        return Fitted {
            content: NO_WORDS.to_owned(),
            font_size: (0.5 * height).max(0.01),
            width,
            height,
            grew: false,
        };
    }
    let pad = PAD * height * fh;
    let max_lines = max_lines.max(1);
    let Some(mut measure) = Measure::new(look, words) else {
        log::warn!("cannot measure a cover's words; setting them at the box's size");
        return Fitted {
            content: text.to_owned(),
            font_size: FONT_START * height,
            width,
            height,
            grew: false,
        };
    };
    let min_em = FONT_MIN * fh;
    let inner_h = height * fh - 2.0 * pad;

    // Smaller until the words fit the box.
    let mut em = (FONT_START * height * fh).max(min_em);
    loop {
        if let Some(lines) = measure.fits(em, width * fw - 2.0 * pad, inner_h, max_lines) {
            return measure.done(&lines, em, (width, height), pad, false, (frame_w, frame_h));
        }
        if em <= min_em {
            break;
        }
        em = (em * FONT_STEP).max(min_em);
    }
    // At the smallest size, a wider box.
    let mut wider = width;
    while wider < most_w {
        wider = (wider + GROW_STEP).min(most_w);
        if let Some(lines) = measure.fits(min_em, wider * fw - 2.0 * pad, inner_h, max_lines) {
            return measure.done(
                &lines,
                min_em,
                (wider, height),
                pad,
                true,
                (frame_w, frame_h),
            );
        }
    }
    // The widest box, as tall as its lines need.
    let lines = measure.wrap(min_em, most_w * fw - 2.0 * pad);
    let need = (measure.height(lines.len()) * min_em + 2.0 * pad) / fh;
    if need > most_h {
        log::warn!(
            "cover words do not fit the frame even at the smallest size ({} lines)",
            lines.len()
        );
    }
    let taller = need.max(height).min(most_h);
    measure.done(
        &lines,
        min_em,
        (most_w, taller),
        pad,
        true,
        (frame_w, frame_h),
    )
}

/// A cover's words, measured by the painter line by line.
struct Measure<'a> {
    look: TitleStyle,
    words: Vec<&'a str>,
    /// The width of words `i..j` set on one line, in ems; infinite for a
    /// line the probe canvas cannot hold.
    widths: HashMap<(usize, usize), f64>,
    /// One line's height, in ems.
    line: f64,
    /// Each further line's, in ems.
    pitch: f64,
}

impl<'a> Measure<'a> {
    fn new(look: &TitleStyle, words: Vec<&'a str>) -> Option<Measure<'a>> {
        let look = TitleStyle {
            font_size: PROBE_SIZE,
            align: Align::Center,
            shadow: false,
            stroke_width: 0.0,
            background: String::new(),
            max_width: 0.0,
            max_height: 0.0,
            runs: Vec::new(),
            ..look.clone()
        };
        let probe_em = PROBE_SIZE * f64::from(PROBE_H);
        let one = painted(&look, "Hg", PROBE_W, PROBE_H)?;
        let two = painted(&look, "Hg\nHg", PROBE_W, PROBE_H)?;
        let line = f64::from(one.1) / probe_em;
        let pitch = f64::from(two.1.saturating_sub(one.1)) / probe_em;
        Some(Measure {
            look,
            words,
            widths: HashMap::new(),
            line,
            pitch,
        })
    }

    /// Words `from..to` on one line, in ems.
    fn width(&mut self, from: usize, to: usize) -> f64 {
        if let Some(&w) = self.widths.get(&(from, to)) {
            return w;
        }
        let probe_em = PROBE_SIZE * f64::from(PROBE_H);
        let text = self.words[from..to].join(" ");
        let w = match painted(&self.look, &text, PROBE_W, PROBE_H) {
            // Taller than one line: it wrapped on the probe canvas.
            Some((w, h)) if f64::from(h) <= self.line * probe_em * 1.5 => f64::from(w) / probe_em,
            _ => f64::INFINITY,
        };
        self.widths.insert((from, to), w);
        w
    }

    /// `lines` lines' height, in ems.
    fn height(&self, lines: usize) -> f64 {
        self.line + self.pitch * lines.saturating_sub(1) as f64
    }

    /// The words wrapped at `room` pixels at an em of `em` pixels: as many
    /// on each line as fit, and a word wider than `room` on a line alone.
    fn wrap(&mut self, em: f64, room: f64) -> Vec<(usize, usize)> {
        let mut lines = Vec::new();
        let mut from = 0;
        while from < self.words.len() {
            let mut to = from + 1;
            while to < self.words.len() && self.width(from, to + 1) * em * SLACK <= room {
                to += 1;
            }
            lines.push((from, to));
            from = to;
        }
        lines
    }

    /// The lines, when the words wrapped at `room_w` fit in `room_w` by
    /// `room_h` pixels on at most `max_lines` lines.
    fn fits(
        &mut self,
        em: f64,
        room_w: f64,
        room_h: f64,
        max_lines: usize,
    ) -> Option<Vec<(usize, usize)>> {
        let lines = self.wrap(em, room_w);
        let widest = lines
            .iter()
            .map(|&(from, to)| self.width(from, to))
            .fold(0.0, f64::max);
        (lines.len() <= max_lines
            && widest * em * SLACK <= room_w
            && self.height(lines.len()) * em * SLACK <= room_h)
            .then_some(lines)
    }

    /// The fitted words, checked once at the frame's own size: when the
    /// painter sets them a hair larger than measured, they are made that
    /// much smaller, or, already at the smallest size, the box that much
    /// larger.
    fn done(
        &self,
        lines: &[(usize, usize)],
        em: f64,
        (width, height): (f64, f64),
        pad: f64,
        grew: bool,
        (frame_w, frame_h): (u32, u32),
    ) -> Fitted {
        let content = lines
            .iter()
            .map(|&(from, to)| self.words[from..to].join(" "))
            .collect::<Vec<_>>()
            .join("\n");
        let fh = f64::from(frame_h);
        let fw = f64::from(frame_w);
        let mut font_size = em / fh;
        let (mut width, mut height, mut grew) = (width, height, grew);
        let room = (width * fw - 2.0 * pad, height * fh - 2.0 * pad);
        let look = TitleStyle {
            font_size,
            ..self.look.clone()
        };
        if let Some((w, h)) = painted(&look, &content, frame_w, frame_h) {
            let (w, h) = (f64::from(w), f64::from(h));
            let over = (w / room.0.max(1.0)).max(h / room.1.max(1.0));
            if over > 1.0 || room.0 < 1.0 || room.1 < 1.0 {
                if font_size / over >= FONT_MIN {
                    font_size /= over;
                } else {
                    let (most_w, most_h) = largest(frame_w, frame_h);
                    width = width.max((w + 2.0 * pad) / fw).min(most_w);
                    height = height.max((h + 2.0 * pad) / fh).min(most_h);
                    grew = true;
                }
            }
        }
        Fitted {
            content,
            font_size,
            width,
            height,
            grew,
        }
    }
}

/// The painted size of `content` in `look`, unboxed and plate-less, on a
/// `width` by `height` canvas: what the words themselves take, in pixels.
fn painted(look: &TitleStyle, content: &str, width: u32, height: u32) -> Option<(u32, u32)> {
    let style = TitleStyle {
        content: content.to_owned(),
        ..look.clone()
    };
    match concat_text::render_frame(fonts(), &style, width, height) {
        Ok(painted) => Some((painted.block_width, painted.block_height)),
        Err(error) => {
            log::warn!("cannot measure a cover's words: {error}");
            None
        }
    }
}
