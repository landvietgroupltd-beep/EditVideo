// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! A translated caption as PAO text clips.
//!
//! The old words are hidden under a rounded box in their own background
//! colour, with the new words on it: one title clip whose plate is the
//! box. The box is the old words' plate as the source frame shows it
//! (Gemini's box when no plate is found), grown 4 % of its size on each
//! side so the old letters' edges do not peek out, and the words are sized
//! down until the painter says they fit in it.
//!
//! Units, as the document stores them: `max_width` and `offset_x` are
//! fractions of the frame's width; `max_height`, `offset_y`, `font_size`
//! and `background_radius` are fractions of its height. A centred title's
//! clip position is its block's middle, and offsets are measured from the
//! frame's centre, positive right and down.

use std::sync::OnceLock;

use concat_project::commands::Command;
use concat_project::model::{KeyEase, KeyProperty, TextAlign, TextStyle};
use concat_text::{Align, Fonts, TitleStyle};

/// One translated caption to cover.
#[derive(Clone, Debug, PartialEq)]
pub struct Cover {
    /// Timeline second the cover appears.
    pub start: f64,
    /// Timeline second it goes.
    pub end: f64,
    /// `[x, y, w, h]`, 0..=1000 of the frame's width or height, origin
    /// top-left: the old words' box.
    pub box_permille: [u16; 4],
    /// The box's colour, `#rrggbb`.
    pub bg: String,
    /// The new words' colour, `#rrggbb`.
    pub fg: String,
    /// The new words.
    pub text: String,
    /// The old words, as Gemini read them: what tells the pieces of one
    /// moving caption apart from another caption (see [`merge_moving`]).
    pub text_original: String,
}

/// Where a moving cover is at one moment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CoverKey {
    /// Timeline second.
    pub time: f64,
    /// Horizontal offset from the frame's centre, a fraction of its width.
    pub offset_x: f64,
    /// Vertical offset from the frame's centre, a fraction of its height,
    /// positive down.
    pub offset_y: f64,
}

/// One caption that moves: one clip whose position is keyed at the start
/// of each piece Gemini reported, so the box follows the words.
#[derive(Clone, Debug, PartialEq)]
pub struct MovingCover {
    /// The whole span, the first piece's colours and words, and a box the
    /// size of the largest piece, centred on the first piece.
    pub cover: Cover,
    /// In time order: each piece's start, and before every piece after the
    /// first a key holding the last piece's place until just before it. A
    /// caption that never moved has one key, and its clip gets no keys.
    pub keys: Vec<CoverKey>,
}

/// Growth of the box on each side, as a share of its own size.
const GROW: f64 = 0.04;
/// The words' starting size as a share of the grown box's height.
const FONT_START: f64 = 0.6;
/// Each step down in size keeps this much of the last.
const FONT_STEP: f64 = 0.9;
/// The smallest size tried, a fraction of frame height (what the document
/// clamps a title to anyway).
const FONT_MIN: f64 = 0.01;
/// The corner radius as a share of the box's height.
const RADIUS: f64 = 0.2;
/// Pieces of one caption whose times are this close, in seconds (two
/// frames at 30 fps), are one moving caption.
const TOUCH: f64 = 0.07;
/// How long before the next piece's start a moving cover holds the last
/// piece's place, in seconds: a frame at 60 fps, under one at 30, so the
/// box jumps with the words instead of sliding off them.
const HOLD: f64 = 1.0 / 60.0;

/// The grown box as frame fractions: centre x, centre y, width, height.
fn grown(box_permille: [u16; 4]) -> (f64, f64, f64, f64) {
    let [x, y, w, h] = box_permille.map(|v| f64::from(v) / 1000.0);
    (
        x + w / 2.0,
        y + h / 2.0,
        w * (1.0 + 2.0 * GROW),
        h * (1.0 + 2.0 * GROW),
    )
}

/// `cover`'s look: a rounded plate the grown box's size in the box's
/// colour, the words centred on it at the largest size that fits.
fn style(cover: &Cover, frame_w: u32, frame_h: u32) -> TextStyle {
    let (_, _, w, h) = grown(cover.box_permille);
    let mut style = TextStyle {
        content: cover.text.clone(),
        color: cover.fg.clone(),
        align: TextAlign::Center,
        shadow: false,
        background: cover.bg.clone(),
        background_radius: RADIUS * h,
        max_width: w,
        max_height: h,
        font_size: FONT_START * h,
        ..TextStyle::default()
    };
    while !fits(&style, frame_w, frame_h) {
        if style.font_size * FONT_STEP < FONT_MIN {
            log::warn!(
                "cover words do not fit their box even at the smallest size ({} chars)",
                cover.text.chars().count()
            );
            break;
        }
        style.font_size *= FONT_STEP;
    }
    style
}

/// The faces the cover's words are measured in: the ones PAO carries,
/// which hold the face a title is drawn in by default. Loaded once.
fn fonts() -> &'static Fonts {
    static FONTS: OnceLock<Fonts> = OnceLock::new();
    FONTS.get_or_init(Fonts::bundled)
}

/// Whether `style`'s words fit its box at `frame_w` by `frame_h`: the
/// painter, which the stage's box grips also go by, makes a sized box
/// exactly its size unless the words are bigger. A style the painter
/// cannot paint counts as fitting, so the size search ends.
fn fits(style: &TextStyle, frame_w: u32, frame_h: u32) -> bool {
    let title = TitleStyle {
        content: style.display_content(),
        font_family: style.font_family.clone(),
        font_size: style.font_size,
        font_weight: style.font_weight,
        italic: style.italic,
        underline: style.underline,
        strikethrough: style.strikethrough,
        color: style.color.clone(),
        align: match style.align {
            TextAlign::Left => Align::Left,
            TextAlign::Center => Align::Center,
            TextAlign::Right => Align::Right,
        },
        stroke_width: style.stroke_width,
        stroke_color: style.stroke_color.clone(),
        shadow: style.shadow,
        background: style.background.clone(),
        background_radius: style.background_radius,
        background_padding_x: style.background_padding_x,
        background_padding_y: style.background_padding_y,
        line_height: style.line_height,
        tracking: style.tracking,
        max_width: style.max_width,
        max_height: style.max_height,
        runs: Vec::new(),
    };
    let painted = match concat_text::render_frame(fonts(), &title, frame_w, frame_h) {
        Ok(painted) => painted,
        Err(error) => {
            log::warn!("cannot measure a cover's words, keeping this size: {error}");
            return true;
        }
    };
    let room_w = (style.max_width * f64::from(frame_w)).ceil() + 1.0;
    let room_h = (style.max_height * f64::from(frame_h)).ceil() + 1.0;
    f64::from(painted.block_width) <= room_w && f64::from(painted.block_height) <= room_h
}

/// The title clip for `cover` with `style`, its centre at `offset_y`.
fn add(cover: &Cover, style: TextStyle, offset_y: f64) -> Command {
    Command::AddTextClip {
        track_id: None,
        above: true,
        start: cover.start,
        style: Some(style),
        duration: Some((cover.end - cover.start).max(0.0)),
        offset_y: Some(offset_y),
    }
}

/// Puts clip `clip_id`'s centre at `(offset_x, offset_y)` from the frame's.
fn place(clip_id: String, offset_x: f64, offset_y: f64) -> Command {
    Command::SetClipTransform {
        clip_id,
        scale: None,
        offset_x: Some(offset_x),
        offset_y: Some(offset_y),
        rotation: None,
        stretch_x: None,
        stretch_y: None,
    }
}

/// The commands that place `cover`: the title clip, above the picture, and
/// a closure that turns the clip's new id into its placement.
pub fn commands(
    cover: &Cover,
    frame_w: u32,
    frame_h: u32,
) -> (Command, Box<dyn Fn(String) -> Command>) {
    let (cx, cy, _, _) = grown(cover.box_permille);
    let (offset_x, offset_y) = (cx - 0.5, cy - 0.5);
    (
        add(cover, style(cover, frame_w, frame_h), offset_y),
        Box::new(move |clip_id| place(clip_id, offset_x, offset_y)),
    )
}

impl MovingCover {
    /// The commands that place this cover: the title clip, sized for the
    /// largest piece, and a closure that turns the clip's new id into its
    /// placement at the first piece and, when it moves, a key on
    /// `offset_x` and `offset_y` for each of [`MovingCover::keys`].
    pub fn commands(
        &self,
        frame_w: u32,
        frame_h: u32,
    ) -> (Command, Box<dyn Fn(String) -> Vec<Command>>) {
        let (cx, cy, _, _) = grown(self.cover.box_permille);
        let first = self.keys.first().copied().unwrap_or(CoverKey {
            time: self.cover.start,
            offset_x: cx - 0.5,
            offset_y: cy - 0.5,
        });
        let span = self.cover.end - self.cover.start;
        let start = self.cover.start;
        let keys = if self.keys.len() > 1 {
            self.keys.clone()
        } else {
            Vec::new()
        };
        let add = add(
            &self.cover,
            style(&self.cover, frame_w, frame_h),
            first.offset_y,
        );
        let then = move |clip_id: String| {
            let mut out = vec![place(clip_id.clone(), first.offset_x, first.offset_y)];
            for key in &keys {
                let at = if span > 0.0 {
                    ((key.time - start) / span).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                for (property, value) in [
                    (KeyProperty::OffsetX, key.offset_x),
                    (KeyProperty::OffsetY, key.offset_y),
                ] {
                    out.push(Command::SetClipKey {
                        clip_id: clip_id.clone(),
                        property,
                        at,
                        value,
                        ease: KeyEase::LINEAR,
                    });
                }
            }
            out
        };
        (add, Box::new(then))
    }
}

/// Joins the pieces of each moving caption: covers with the same
/// `text_original` whose times touch (one starts within two frames of the
/// last one's end) become one [`MovingCover`], with a key at each piece's
/// start and one holding each piece's place until just before the next
/// starts. Copies of a caption shown at the same time in two places do not
/// touch and stay apart. A caption in one piece is a `MovingCover` with
/// one key. In order of start.
pub fn merge_moving(mut covers: Vec<Cover>) -> Vec<MovingCover> {
    covers.sort_by(|a, b| a.start.total_cmp(&b.start));
    let mut out: Vec<MovingCover> = Vec::new();
    for cover in covers {
        let (cx, cy, _, _) = grown(cover.box_permille);
        let key = CoverKey {
            time: cover.start,
            offset_x: cx - 0.5,
            offset_y: cy - 0.5,
        };
        let joined = out.iter_mut().rev().find(|moving| {
            moving.cover.text_original == cover.text_original
                && (cover.start - moving.cover.end).abs() <= TOUCH
        });
        match joined {
            Some(moving) => {
                moving.cover.end = moving.cover.end.max(cover.end);
                // The last piece's place held until just before this one
                // starts, so the box jumps with the words rather than
                // sliding off them.
                if let Some(&held) = moving.keys.last()
                    && cover.start - HOLD > held.time
                {
                    moving.keys.push(CoverKey {
                        time: cover.start - HOLD,
                        ..held
                    });
                }
                moving.keys.push(key);
                // The box takes the largest piece's size, about the first
                // piece's centre, so the words fit wherever it goes.
                let [x, y, w, h] = moving.cover.box_permille;
                let (w2, h2) = (w.max(cover.box_permille[2]), h.max(cover.box_permille[3]));
                let centre = |at: u16, from: u16, to: u16| {
                    (i32::from(at) + (i32::from(from) - i32::from(to)) / 2).max(0) as u16
                };
                moving.cover.box_permille = [centre(x, w, w2), centre(y, h, h2), w2, h2];
            }
            None => out.push(MovingCover {
                cover,
                keys: vec![key],
            }),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cover(text: &str, start: f64, end: f64, box_permille: [u16; 4]) -> Cover {
        Cover {
            start,
            end,
            box_permille,
            bg: "#ffd400".to_owned(),
            fg: "#111111".to_owned(),
            text: text.to_owned(),
            text_original: text.to_owned(),
        }
    }

    #[test]
    fn cover_grows_box_and_centres_offset() {
        let c = cover("Order now", 1.0, 3.0, [100, 700, 800, 80]);
        let (add, place) = commands(&c, 1080, 1920);
        let Command::AddTextClip {
            above,
            start,
            duration,
            offset_y,
            style: Some(style),
            ..
        } = add
        else {
            panic!("not a text clip: {add:?}");
        };
        assert!(above);
        assert_eq!(start, 1.0);
        assert_eq!(duration, Some(2.0));
        assert!((offset_y.unwrap() - 0.24).abs() < 1e-9);
        assert!(style.max_width >= 0.83, "{}", style.max_width);
        assert!((style.max_height - 0.08 * 1.08).abs() < 1e-9);
        assert_eq!(style.background, "#ffd400");
        assert!((style.background_radius - 0.2 * 0.08 * 1.08).abs() < 1e-9);
        assert_eq!(style.color, "#111111");
        assert_eq!(style.content, "Order now");
        assert!(!style.shadow);
        assert_eq!(style.align, TextAlign::Center);
        assert!(style.font_size <= 0.6 * 0.08 * 1.08 + 1e-12);
        let Command::SetClipTransform {
            clip_id,
            offset_x,
            offset_y,
            scale,
            ..
        } = place("c7".to_owned())
        else {
            panic!("not a placement");
        };
        assert_eq!(clip_id, "c7");
        assert!(offset_x.unwrap().abs() < 1e-9);
        assert!((offset_y.unwrap() - 0.24).abs() < 1e-9);
        assert_eq!(scale, None);
    }

    #[test]
    fn long_words_shrink_until_they_fit() {
        let short = style(&cover("Sale", 0.0, 1.0, [300, 450, 400, 100]), 1080, 1920);
        assert!(
            (short.font_size - 0.6 * 0.1 * 1.08).abs() < 1e-9,
            "{}",
            short.font_size
        );
        let long = style(
            &cover(
                "Order now and get free shipping on every bottle today",
                0.0,
                1.0,
                [300, 450, 400, 100],
            ),
            1080,
            1920,
        );
        assert!(long.font_size < short.font_size * 0.9, "{}", long.font_size);
        assert!(fits(&long, 1080, 1920));
    }

    #[test]
    fn moving_text_becomes_one_keyed_cover() {
        let moving = merge_moving(vec![
            cover("Order", 2.0, 3.0, [500, 500, 200, 100]),
            cover("Order", 1.0, 2.0, [100, 100, 200, 100]),
        ]);
        assert_eq!(moving.len(), 1, "{moving:?}");
        let one = &moving[0];
        assert_eq!((one.cover.start, one.cover.end), (1.0, 3.0));
        // The first piece's start, its hold just before the jump, and the
        // second piece's start.
        assert_eq!(one.keys.len(), 3, "{:?}", one.keys);
        let (a, b) = ((0.2 - 0.5, 0.15 - 0.5), (0.6 - 0.5, 0.55 - 0.5));
        assert_eq!(one.keys[0].time, 1.0);
        assert!((one.keys[1].time - (2.0 - HOLD)).abs() < 1e-12);
        assert_eq!(one.keys[2].time, 2.0);
        for (key, (x, y)) in one.keys.iter().zip([a, a, b]) {
            assert!((key.offset_x - x).abs() < 1e-9, "{key:?}");
            assert!((key.offset_y - y).abs() < 1e-9, "{key:?}");
        }

        let (_, place) = one.commands(1080, 1920);
        let placed = place("c3".to_owned());
        assert!(matches!(placed[0], Command::SetClipTransform { .. }));
        let keys: Vec<(KeyProperty, f64, f64)> = placed[1..]
            .iter()
            .map(|command| match command {
                Command::SetClipKey {
                    property,
                    at,
                    value,
                    ..
                } => (*property, *at, *value),
                other => panic!("not a key: {other:?}"),
            })
            .collect();
        assert_eq!(keys.len(), 6);
        assert!(keys.contains(&(KeyProperty::OffsetX, 0.0, one.keys[0].offset_x)));
        assert!(keys.contains(&(KeyProperty::OffsetY, 0.5, one.keys[2].offset_y)));
    }

    /// The keyed value at timeline second `t`, straight between keys as
    /// `KeyEase::LINEAR` plays it.
    fn sample(keys: &[CoverKey], t: f64) -> (f64, f64) {
        let after = keys.iter().position(|key| key.time > t);
        match after {
            None => {
                let last = keys[keys.len() - 1];
                (last.offset_x, last.offset_y)
            }
            Some(0) => (keys[0].offset_x, keys[0].offset_y),
            Some(i) => {
                let (from, to) = (keys[i - 1], keys[i]);
                let k = (t - from.time) / (to.time - from.time);
                (
                    from.offset_x + (to.offset_x - from.offset_x) * k,
                    from.offset_y + (to.offset_y - from.offset_y) * k,
                )
            }
        }
    }

    #[test]
    fn moving_cover_holds_still_over_each_piece() {
        let moving = merge_moving(vec![
            cover("Order", 1.0, 2.0, [100, 100, 200, 100]),
            cover("Order", 2.0, 3.0, [500, 500, 200, 100]),
        ]);
        let keys = &moving[0].keys;
        let a = (0.2 - 0.5, 0.15 - 0.5);
        let b = (0.6 - 0.5, 0.55 - 0.5);
        for (t, want) in [(1.0, a), (1.5, a), (1.95, a), (2.0, b), (2.5, b)] {
            let (x, y) = sample(keys, t);
            assert!(
                (x - want.0).abs() < 1e-9 && (y - want.1).abs() < 1e-9,
                "at {t}: {x},{y}"
            );
        }
    }

    #[test]
    fn simultaneous_copies_stay_apart() {
        let moving = merge_moving(vec![
            cover("Order", 1.0, 3.0, [100, 100, 200, 100]),
            cover("Order", 1.0, 3.0, [100, 800, 200, 100]),
        ]);
        assert_eq!(moving.len(), 2, "{moving:?}");
        assert!(moving.iter().all(|m| m.keys.len() == 1));
    }

    #[test]
    fn other_words_or_a_gap_stay_apart() {
        let moving = merge_moving(vec![
            cover("Order", 1.0, 2.0, [100, 100, 200, 100]),
            cover("Buy", 2.0, 3.0, [100, 100, 200, 100]),
            cover("Order", 2.5, 3.0, [100, 100, 200, 100]),
        ]);
        assert_eq!(moving.len(), 3, "{moving:?}");
        assert!(moving.iter().all(|m| m.keys.len() == 1));
        let (_, place) = moving[0].commands(1080, 1920);
        assert_eq!(place("c1".to_owned()).len(), 1, "no keys for one piece");
    }
}
