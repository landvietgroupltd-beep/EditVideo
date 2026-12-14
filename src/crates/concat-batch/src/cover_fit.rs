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
//! they still do not fit, the box grows taller first while keeping its width
//! near the original, widening only when the words do not fit the width, and
//! never overlapping another cover on screen at the same time; the caller is
//! told when it grew or had no room so a person can look.
//!
//! The lines are set as the content's own line breaks, so the painter,
//! whose box is wider than every line, sets them exactly as measured.

use std::collections::HashMap;
use std::sync::OnceLock;

use concat_text::{Align, Fonts, TitleStyle};

/// The least room left between a box and the frame's edge, as a share of
/// the frame's width; 0.0 allows full-width subtitle bands to reach both
/// edges cleanly without leaving strips of the original band visible.
pub const MARGIN: f64 = 0.0;
/// The air between the words and the box's edge on every side, as a share
/// of the box's own height (before any growth).
const PAD: f64 = 0.10;
/// The words' starting size as a share of the box's height: scales up
/// proportionally when the cover box is tall.
const FONT_START: f64 = 0.68;
/// Each step down in size keeps this much of the last.
const FONT_STEP: f64 = 0.94;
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

/// A cover's box and when it is on screen, so another cover does not grow
/// onto it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpanBox {
    /// Timeline second the box appears.
    pub start: f64,
    /// Timeline second it goes.
    pub end: f64,
    /// Horizontal offset of the box's centre from the frame's, a fraction of
    /// frame width.
    pub offset_x: f64,
    /// Vertical offset of the box's centre from the frame's, a fraction of
    /// frame height, positive down.
    pub offset_y: f64,
    /// The box's width, a fraction of frame width.
    pub width: f64,
    /// Its height, a fraction of frame height.
    pub height: f64,
}

/// Why a fitted cover needs a person to look even if it did not grow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FitIssue {
    /// Growing the box would overlap another cover on screen at the same time.
    NoRoom,
    /// The painter could not measure the words.
    Unmeasured,
}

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
    /// Any problem that needs a person to look.
    pub issue: Option<FitIssue>,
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

/// Whether `at` grown to `(width, height)` (and held inside the frame)
/// overlaps any box in `others` whose time span overlaps `at`'s.
fn overlaps_any(
    at: SpanBox,
    (width, height): (f64, f64),
    others: &[SpanBox],
    (frame_w, frame_h): (u32, u32),
) -> bool {
    let (ox, oy) = inside((at.offset_x, at.offset_y), width, height, frame_w, frame_h);
    others.iter().any(|other| {
        at.start < other.end
            && other.start < at.end
            && (ox - other.offset_x).abs() < (width + other.width) / 2.0 - 1e-9
            && (oy - other.offset_y).abs() < (height + other.height) / 2.0 - 1e-9
    })
}

/// `text` fitted to `box_at` in a `frame_w` by `frame_h` frame, in `look`'s
/// face, weight and line pitch, on at most `max_lines` lines unless the box
/// has to grow taller, never growing onto any concurrent box in `others`.
pub fn fit(
    look: &TitleStyle,
    text: &str,
    max_lines: usize,
    box_at: SpanBox,
    others: &[SpanBox],
    (frame_w, frame_h): (u32, u32),
) -> Fitted {
    fit_with_probe(
        look,
        text,
        max_lines,
        box_at,
        others,
        (frame_w, frame_h),
        (PROBE_W, PROBE_H),
    )
}

fn fit_with_probe(
    look: &TitleStyle,
    text: &str,
    max_lines: usize,
    box_at: SpanBox,
    others: &[SpanBox],
    (frame_w, frame_h): (u32, u32),
    probe: (u32, u32),
) -> Fitted {
    let (most_w, most_h) = largest(frame_w, frame_h);
    let (width, height) = (box_at.width.min(most_w), box_at.height.min(most_h));
    let (fw, fh) = (f64::from(frame_w), f64::from(frame_h));
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() {
        return Fitted {
            content: NO_WORDS.to_owned(),
            font_size: (0.5 * height).max(0.01),
            width,
            height,
            grew: false,
            issue: None,
        };
    }
    let pad = PAD * height * fh;
    let max_lines = max_lines.max(1);
    let Some(mut measure) = Measure::new(look, words, probe) else {
        log::warn!("cannot measure a cover's words; setting them at the box's size");
        return Fitted {
            content: text.to_owned(),
            font_size: FONT_START * height,
            width,
            height,
            grew: false,
            issue: Some(FitIssue::Unmeasured),
        };
    };
    if frame_w == 0 || frame_h == 0 {
        let lines = vec![(0, measure.words.len())];
        return measure.done(
            &lines,
            0.0,
            (width, height),
            0.0,
            false,
            None,
            box_at,
            others,
            (frame_w, frame_h),
        );
    }
    let min_em = FONT_MIN * fh;
    let inner_h = height * fh - 2.0 * pad;

    // Smaller until the words fit the box.
    let mut em = (FONT_START * height * fh).max(min_em);
    loop {
        if let Some(lines) = measure.fits(em, width * fw - 2.0 * pad, inner_h, max_lines) {
            return measure.done(
                &lines,
                em,
                (width, height),
                pad,
                false,
                None,
                box_at,
                others,
                (frame_w, frame_h),
            );
        }
        if em <= min_em {
            break;
        }
        em = (em * FONT_STEP).max(min_em);
    }
    // At the smallest size, grow height first while keeping width at the
    // original: a short label whose words fit its width should not blow up
    // to full frame width.
    if let Some((lines, _)) = measure.fits_width(min_em, width * fw - 2.0 * pad, max_lines) {
        let need_h = ((measure.height(lines.len()) * min_em * SLACK + 2.0 * pad) / fh).max(height);
        if need_h <= most_h && !overlaps_any(box_at, (width, need_h), others, (frame_w, frame_h)) {
            return measure.done(
                &lines,
                min_em,
                (width, need_h),
                pad,
                true,
                None,
                box_at,
                others,
                (frame_w, frame_h),
            );
        }
    }
    // Widen only when the words do not fit the width (or height growth was
    // blocked): try keeping original height first, then allow height growth,
    // tightening the box to the width the lines actually take.
    let step = (width * 0.25).clamp(0.01, GROW_STEP);
    for allow_taller in [false, true] {
        let mut wider = width;
        while wider < most_w {
            wider = (wider + step).min(most_w);
            let Some((lines, widest)) =
                measure.fits_width(min_em, wider * fw - 2.0 * pad, max_lines)
            else {
                continue;
            };
            let need_h = if allow_taller {
                ((measure.height(lines.len()) * min_em * SLACK + 2.0 * pad) / fh).max(height)
            } else {
                if measure.height(lines.len()) * min_em * SLACK > inner_h {
                    continue;
                }
                height
            };
            if need_h > most_h {
                continue;
            }
            let tight_w = ((widest * min_em * SLACK + 2.0 * pad) / fw)
                .max(width)
                .min(wider);
            if !overlaps_any(box_at, (tight_w, need_h), others, (frame_w, frame_h)) {
                return measure.done(
                    &lines,
                    min_em,
                    (tight_w, need_h),
                    pad,
                    true,
                    None,
                    box_at,
                    others,
                    (frame_w, frame_h),
                );
            }
        }
    }
    // Still more lines than `max_lines`: try growing taller (starting from
    // the original width up to the frame width) without overlapping others.
    type Lines = Vec<(usize, usize)>;
    type Candidate = (Lines, f64, f64);
    let mut best: Option<Candidate> = None;
    let mut try_w = width;
    loop {
        let lines = measure.wrap(min_em, try_w * fw - 2.0 * pad);
        let widest = measure.widest(&lines);
        let tight_w = ((widest * min_em * SLACK + 2.0 * pad) / fw)
            .max(width)
            .min(most_w);
        let raw_h = (measure.height(lines.len()) * min_em * SLACK + 2.0 * pad) / fh;
        let need_h = raw_h.max(height).min(most_h);
        if !overlaps_any(box_at, (tight_w, need_h), others, (frame_w, frame_h)) {
            best = Some((lines, tight_w, need_h));
            if raw_h <= most_h {
                break;
            }
        }
        if try_w >= most_w {
            break;
        }
        try_w = (try_w + GROW_STEP).min(most_w);
    }
    if let Some((lines, w, h)) = best {
        let need = (measure.height(lines.len()) * min_em + 2.0 * pad) / fh;
        if need > most_h {
            log::warn!(
                "cover words do not fit the frame even at the smallest size ({} lines)",
                lines.len()
            );
        }
        return measure.done(
            &lines,
            min_em,
            (w, h),
            pad,
            true,
            None,
            box_at,
            others,
            (frame_w, frame_h),
        );
    }
    // No room to grow without overlapping another cover: keep the minimum
    // size and tell the caller so a person can look.
    log::warn!("cover cannot grow without overlapping another cover; keeping its box");
    let lines = measure.wrap(min_em, width * fw - 2.0 * pad);
    measure.done(
        &lines,
        min_em,
        (width, height),
        pad,
        false,
        Some(FitIssue::NoRoom),
        box_at,
        others,
        (frame_w, frame_h),
    )
}

/// A cover's words, measured by the painter line by line.
struct Measure<'a> {
    look: TitleStyle,
    words: Vec<&'a str>,
    probe: (u32, u32),
    /// The width of words `i..j` set on one line, in ems; infinite for a
    /// line the probe canvas cannot hold.
    widths: HashMap<(usize, usize), f64>,
    /// One line's height, in ems.
    line: f64,
    /// Each further line's, in ems.
    pitch: f64,
}

impl<'a> Measure<'a> {
    fn new(look: &TitleStyle, words: Vec<&'a str>, probe: (u32, u32)) -> Option<Measure<'a>> {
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
        let probe_em = PROBE_SIZE * f64::from(probe.1);
        let one = painted(&look, "Hg", probe.0, probe.1)?;
        let two = painted(&look, "Hg\nHg", probe.0, probe.1)?;
        let line = f64::from(one.1) / probe_em;
        let pitch = f64::from(two.1.saturating_sub(one.1)) / probe_em;
        Some(Measure {
            look,
            words,
            probe,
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
        let probe_em = PROBE_SIZE * f64::from(self.probe.1);
        let text = self.words[from..to].join(" ");
        let w = match painted(&self.look, &text, self.probe.0, self.probe.1) {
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

    /// The widest line among `lines`, in ems.
    fn widest(&mut self, lines: &[(usize, usize)]) -> f64 {
        lines
            .iter()
            .map(|&(from, to)| self.width(from, to))
            .fold(0.0, f64::max)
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

    /// The lines and widest line (in ems), when the words wrapped at
    /// `room_w` fit within `room_w` pixels on at most `max_lines` lines.
    fn fits_width(
        &mut self,
        em: f64,
        room_w: f64,
        max_lines: usize,
    ) -> Option<(Vec<(usize, usize)>, f64)> {
        let lines = self.wrap(em, room_w);
        let widest = self.widest(&lines);
        (lines.len() <= max_lines && widest * em * SLACK <= room_w).then_some((lines, widest))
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
        let (lines, _) = self.fits_width(em, room_w, max_lines)?;
        (self.height(lines.len()) * em * SLACK <= room_h).then_some(lines)
    }

    /// The fitted words, checked once at the frame's own size: when the
    /// painter sets them a hair larger than measured, they are made that
    /// much smaller, or, already at the smallest size, the box that much
    /// larger (unless doing so would overlap another concurrent cover).
    fn done(
        &self,
        lines: &[(usize, usize)],
        em: f64,
        (width, height): (f64, f64),
        pad: f64,
        grew: bool,
        mut issue: Option<FitIssue>,
        box_at: SpanBox,
        others: &[SpanBox],
        (frame_w, frame_h): (u32, u32),
    ) -> Fitted {
        let content = lines
            .iter()
            .map(|&(from, to)| self.words[from..to].join(" "))
            .collect::<Vec<_>>()
            .join("\n");
        let fh = f64::from(frame_h);
        let fw = f64::from(frame_w);
        let mut font_size = if fh > 0.0 { em / fh } else { FONT_MIN };
        let (mut width, mut height, mut grew) = (width, height, grew);
        let room = (width * fw - 2.0 * pad, height * fh - 2.0 * pad);
        let look = TitleStyle {
            font_size,
            ..self.look.clone()
        };
        match painted(&look, &content, frame_w, frame_h) {
            Some((w, h)) => {
                let (w, h) = (f64::from(w), f64::from(h));
                let over = (w / room.0.max(1.0)).max(h / room.1.max(1.0));
                if over > 1.0 || room.0 < 1.0 || room.1 < 1.0 {
                    if over > 1.0 && font_size / over >= FONT_MIN {
                        font_size /= over;
                    } else {
                        let (most_w, most_h) = largest(frame_w, frame_h);
                        let cand_w = width.max((w + 2.0 * pad) / fw).min(most_w);
                        let cand_h = height.max((h + 2.0 * pad) / fh).min(most_h);
                        if (cand_w > width || cand_h > height)
                            && overlaps_any(box_at, (cand_w, cand_h), others, (frame_w, frame_h))
                        {
                            font_size = font_size.min(FONT_MIN);
                            issue = Some(FitIssue::NoRoom);
                        } else {
                            width = cand_w;
                            height = cand_h;
                            grew = true;
                            if issue == Some(FitIssue::NoRoom) {
                                issue = None;
                            }
                        }
                    }
                }
            }
            None => {
                issue = Some(FitIssue::Unmeasured);
            }
        }
        Fitted {
            content,
            font_size,
            width,
            height,
            grew,
            issue,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn style() -> TitleStyle {
        TitleStyle {
            content: String::new(),
            font_family: String::new(),
            font_size: 0.05,
            font_weight: 400.0,
            italic: false,
            underline: false,
            strikethrough: false,
            color: "#111111".to_owned(),
            align: Align::Center,
            stroke_width: 0.0,
            stroke_color: String::new(),
            shadow: false,
            background: "#ffd400".to_owned(),
            background_radius: 0.0,
            background_padding_x: 0.0,
            background_padding_y: 0.0,
            line_height: 1.2,
            tracking: 0.0,
            max_width: 0.0,
            max_height: 0.0,
            runs: Vec::new(),
        }
    }

    fn span_of(b: [u16; 4], start: f64, end: f64) -> SpanBox {
        let [x, y, w, h] = b.map(|v| f64::from(v) / 1000.0);
        SpanBox {
            start,
            end,
            offset_x: x + w / 2.0 - 0.5,
            offset_y: y + h / 2.0 - 0.5,
            width: w,
            height: h,
        }
    }

    #[test]
    fn short_small_label_grows_height_before_width() {
        // Real shape from finding 1: small label [930, 0, 70, 40] at 720x1280.
        // One FONT_MIN line is taller than the 40-permille box, so height must
        // grow first instead of blowing width out to the full frame.
        let label = span_of([930, 0, 70, 40], 0.0, 2.0);
        let one_char = fit(&style(), "1", 2, label, &[], (720, 1280));
        assert!(one_char.grew);
        assert_eq!(one_char.issue, None);
        assert!(
            one_char.width <= label.width + 1e-9,
            "width grew unnecessarily: {} vs {}",
            one_char.width,
            label.width
        );
        assert!(one_char.height > label.height);

        let short = fit(&style(), "#1", 2, label, &[], (720, 1280));
        assert!(short.grew);
        assert_eq!(short.issue, None);
        assert!(
            short.width <= label.width * 1.5,
            "small label widened past 1.5x: {} vs {}",
            short.width,
            label.width
        );
        assert!(short.font_size >= FONT_MIN - 1e-9);
    }

    #[test]
    fn grown_box_does_not_overlap_concurrent_cover() {
        let target = span_of([300, 700, 400, 50], 5.0, 9.0);
        let text = "burns fat, penetrates deep at the cellular level";
        let hemmed_in = [
            span_of([300, 645, 400, 50], 6.0, 10.0),
            span_of([300, 755, 400, 50], 6.0, 10.0),
            span_of([100, 700, 195, 50], 6.0, 10.0),
            span_of([705, 700, 195, 50], 6.0, 10.0),
        ];
        let blocked = fit(&style(), text, 2, target, &hemmed_in, (720, 1280));
        assert!(!blocked.grew, "should keep minimum size: {blocked:?}");
        assert_eq!(blocked.issue, Some(FitIssue::NoRoom));
        assert!((blocked.width - target.width).abs() < 1e-9);
        assert!((blocked.height - target.height).abs() < 1e-9);
        assert!(!overlaps_any(
            target,
            (blocked.width, blocked.height),
            &hemmed_in,
            (720, 1280),
        ));

        // The same boxes at a non-overlapping time do not block growth.
        let earlier: Vec<SpanBox> = hemmed_in
            .iter()
            .map(|b| SpanBox {
                start: 0.0,
                end: 4.0,
                ..*b
            })
            .collect();
        let free = fit(&style(), text, 2, target, &earlier, (720, 1280));
        assert!(free.grew);
        assert_eq!(free.issue, None);

        // When neighbours block only vertical growth, widening at original
        // height still fits without overlapping them.
        let narrow = span_of([300, 700, 200, 65], 5.0, 9.0);
        let above_below = [
            span_of([100, 630, 800, 65], 5.0, 9.0),
            span_of([100, 770, 800, 65], 5.0, 9.0),
        ];
        let widened = fit(
            &style(),
            "Buy one get one",
            2,
            narrow,
            &above_below,
            (720, 1280),
        );
        assert!(widened.grew);
        assert_eq!(widened.issue, None);
        assert!(!overlaps_any(
            narrow,
            (widened.width, widened.height),
            &above_below,
            (720, 1280),
        ));
    }

    #[test]
    fn unmeasured_words_flag_review() {
        let box_at = span_of([100, 700, 800, 80], 1.0, 3.0);
        // Measure::new returns None on a zero-sized probe canvas.
        let no_measure = fit_with_probe(&style(), "Hello", 2, box_at, &[], (720, 1280), (0, 0));
        assert_eq!(no_measure.issue, Some(FitIssue::Unmeasured));

        // Measure::done gets None from painted() on a zero-sized frame.
        let no_done = fit(&style(), "Hello", 2, box_at, &[], (0, 0));
        assert_eq!(no_done.issue, Some(FitIssue::Unmeasured));
    }
}
