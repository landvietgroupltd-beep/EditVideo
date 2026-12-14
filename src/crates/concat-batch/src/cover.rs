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

use concat_project::commands::Command;
use concat_project::model::{KeyEase, KeyProperty, TextAlign, TextStyle};
use concat_text::{Align, TitleStyle};

use crate::cover_fit;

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

/// Growth of the box on each side, as a share of its own size: 12% each
/// side so old letters and band borders never peek out at the edges.
const GROW: f64 = 0.12;
/// Minimum extra margin on each side as a fraction of frame width/height,
/// so even narrow or short boxes comfortably cover the old text.
const MIN_PAD_X: f64 = 0.020;
const MIN_PAD_Y: f64 = 0.020;
/// Subtle corner radius as a share of the box's height: small clean
/// rounding so the old band's sharp corners never peek out behind it.
const RADIUS: f64 = 0.08;
/// Pieces of one caption whose times are this close, in seconds (two
/// frames at 30 fps), are one moving caption.
pub(crate) const TOUCH: f64 = 0.07;
/// How long before the next piece's start a moving cover holds the last
/// piece's place, in seconds: a frame at 60 fps, under one at 30, so the
/// box jumps with the words instead of sliding off them.
const HOLD: f64 = 1.0 / 60.0;

/// The grown box as frame fractions: centre x, centre y, width, height.
/// Wide subtitle bands (`w >= 0.78`) snap to full frame width (`1.0`) so
/// the old edge-to-edge band never peeks out on the left or right.
fn grown(box_permille: [u16; 4]) -> (f64, f64, f64, f64) {
    let [x, y, w, h] = box_permille.map(|v| f64::from(v) / 1000.0);
    let pad_x = (w * GROW).max(MIN_PAD_X);
    let pad_y = (h * GROW).max(MIN_PAD_Y);
    let (cx, gw) = if w >= 0.78 {
        (0.5, 1.0)
    } else {
        (x + w / 2.0, (w + 2.0 * pad_x).min(1.0))
    };
    (cx, y + h / 2.0, gw, (h + 2.0 * pad_y).min(1.0))
}

/// `cover`'s look: a rounded plate the grown box's size, held inside the
/// frame, in the box's colour, the words centred on it at the largest size
/// that fits (see [`cover_fit`]); whether the box had to grow for them; and
/// any fit issue that needs a person to look.
fn layout(
    cover: &Cover,
    others: &[cover_fit::SpanBox],
    frame_w: u32,
    frame_h: u32,
) -> (TextStyle, bool, Option<cover_fit::FitIssue>) {
    let (cx, cy, w, h) = grown(cover.box_permille);
    let mut style = TextStyle {
        content: cover.text.clone(),
        color: cover.fg.clone(),
        align: TextAlign::Center,
        shadow: false,
        background: cover.bg.clone(),
        ..TextStyle::default()
    };
    let max_lines = cover.text_original.lines().count().max(1) + 1;
    let box_at = cover_fit::SpanBox {
        start: cover.start,
        end: cover.end,
        offset_x: cx - 0.5,
        offset_y: cy - 0.5,
        width: w,
        height: h,
    };
    let fitted = cover_fit::fit(
        &title_of(&style),
        &cover.text,
        max_lines,
        box_at,
        others,
        (frame_w, frame_h),
    );
    style.content = fitted.content;
    style.font_size = fitted.font_size;
    style.max_width = fitted.width;
    style.max_height = fitted.height;
    style.background_radius = RADIUS * fitted.height.min(h);
    (style, fitted.grew, fitted.issue)
}

/// `style`'s box centred `(offset_x, offset_y)` from the frame's centre,
/// moved inside the frame.
fn inside(offset: (f64, f64), style: &TextStyle, frame_w: u32, frame_h: u32) -> (f64, f64) {
    cover_fit::inside(offset, style.max_width, style.max_height, frame_w, frame_h)
}

/// `style` as the painter takes it.
fn title_of(style: &TextStyle) -> TitleStyle {
    TitleStyle {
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
    }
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
/// a closure that turns the clip's new id into its placement, the box held
/// inside the frame.
pub fn commands(
    cover: &Cover,
    frame_w: u32,
    frame_h: u32,
) -> (Command, Box<dyn Fn(String) -> Command>) {
    let (cx, cy, _, _) = grown(cover.box_permille);
    let (style, _, _) = layout(cover, &[], frame_w, frame_h);
    let (offset_x, offset_y) = inside((cx - 0.5, cy - 0.5), &style, frame_w, frame_h);
    (
        add(cover, style, offset_y),
        Box::new(move |clip_id| place(clip_id, offset_x, offset_y)),
    )
}

/// The boxes `moving` occupies on screen, held inside the frame, using
/// `size` (`(width, height)` in frame fractions) when known or its own
/// grown box otherwise.
pub fn span_boxes(
    moving: &MovingCover,
    size: Option<(f64, f64)>,
    frame_w: u32,
    frame_h: u32,
) -> Vec<cover_fit::SpanBox> {
    let (cx, cy, gw, gh) = grown(moving.cover.box_permille);
    let (w, h) = size.unwrap_or((gw, gh));
    if moving.keys.len() <= 1 {
        let raw = moving
            .keys
            .first()
            .map_or((cx - 0.5, cy - 0.5), |k| (k.offset_x, k.offset_y));
        let (offset_x, offset_y) = cover_fit::inside(raw, w, h, frame_w, frame_h);
        return vec![cover_fit::SpanBox {
            start: moving.cover.start,
            end: moving.cover.end,
            offset_x,
            offset_y,
            width: w,
            height: h,
        }];
    }
    let mut out = Vec::with_capacity(moving.keys.len());
    for (i, key) in moving.keys.iter().enumerate() {
        let end = moving
            .keys
            .get(i + 1)
            .map_or(moving.cover.end, |next| next.time);
        if end <= key.time {
            continue;
        }
        let (offset_x, offset_y) =
            cover_fit::inside((key.offset_x, key.offset_y), w, h, frame_w, frame_h);
        out.push(cover_fit::SpanBox {
            start: key.time,
            end,
            offset_x,
            offset_y,
            width: w,
            height: h,
        });
    }
    out
}

/// What places one [`MovingCover`].
pub struct Placement {
    /// The title clip, sized for the largest piece.
    pub add: Command,
    /// Turns the clip's new id into its placement at the first piece and,
    /// when it moves, a key on `offset_x` and `offset_y` for each of
    /// [`MovingCover::keys`]; every place held inside the frame.
    pub then: Box<dyn Fn(String) -> Vec<Command>>,
    /// Whether the box had to grow past the old words' for the new ones to
    /// fit at a readable size: a person should look.
    pub grew: bool,
    /// Any fit issue that needs a person to look (no room to grow without
    /// overlapping another cover, or words could not be measured).
    pub issue: Option<cover_fit::FitIssue>,
    /// The placed box's final `(width, height)` in frame fractions.
    pub size: (f64, f64),
}

impl MovingCover {
    /// The commands that place this cover; see [`Placement`].
    pub fn commands(&self, frame_w: u32, frame_h: u32) -> Placement {
        self.commands_avoiding(&[], frame_w, frame_h)
    }

    /// The commands that place this cover while avoiding concurrent boxes in
    /// `others`; see [`Placement`].
    pub fn commands_avoiding(
        &self,
        others: &[cover_fit::SpanBox],
        frame_w: u32,
        frame_h: u32,
    ) -> Placement {
        let (cx, cy, _, _) = grown(self.cover.box_permille);
        let (style, grew, issue) = layout(&self.cover, others, frame_w, frame_h);
        let size = (style.max_width, style.max_height);
        let held = |key: CoverKey| {
            let (offset_x, offset_y) =
                inside((key.offset_x, key.offset_y), &style, frame_w, frame_h);
            CoverKey {
                offset_x,
                offset_y,
                ..key
            }
        };
        let first = held(self.keys.first().copied().unwrap_or(CoverKey {
            time: self.cover.start,
            offset_x: cx - 0.5,
            offset_y: cy - 0.5,
        }));
        let span = self.cover.end - self.cover.start;
        let start = self.cover.start;
        let keys: Vec<CoverKey> = if self.keys.len() > 1 {
            self.keys.iter().copied().map(held).collect()
        } else {
            Vec::new()
        };
        let add = add(&self.cover, style, first.offset_y);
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
        Placement {
            add,
            then: Box::new(then),
            grew,
            issue,
            size,
        }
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
        assert!(style.max_width >= 0.95, "{}", style.max_width);
        let expected_h = 0.08 + 2.0 * (0.08 * GROW).max(MIN_PAD_Y);
        assert!((style.max_height - expected_h).abs() < 1e-9);
        assert_eq!(style.background, "#ffd400");
        assert!((style.background_radius - RADIUS * expected_h).abs() < 1e-9);
        assert_eq!(style.color, "#111111");
        assert_eq!(style.content, "Order now");
        assert!(!style.shadow);
        assert_eq!(style.align, TextAlign::Center);
        assert!(style.font_size <= 0.6 * expected_h + 1e-12);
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
        let (short, _, _) = layout(
            &cover("Sale", 0.0, 1.0, [300, 450, 400, 100]),
            &[],
            1080,
            1920,
        );
        // One word starts at 60 % of the box's height and steps down at
        // most once for the air around it.
        let h = 0.1 + 2.0 * (0.1 * GROW).max(MIN_PAD_Y);
        assert!(
            short.font_size <= 0.6 * h + 1e-12 && short.font_size > 0.5 * h,
            "{}",
            short.font_size
        );
        let (long, _, _) = layout(
            &cover(
                "Order now and get free shipping on every bottle today",
                0.0,
                1.0,
                [300, 450, 400, 100],
            ),
            &[],
            1080,
            1920,
        );
        assert!(long.font_size < short.font_size * 0.9, "{}", long.font_size);
        let (words_w, words_h) = words_size(&long, 1080, 1920);
        assert!(f64::from(words_w) <= long.max_width * 1080.0);
        assert!(f64::from(words_h) <= long.max_height * 1920.0);
    }

    /// The words of `style` as the painter lays them out, plate-less and
    /// unboxed, at a `frame_w` by `frame_h` frame: their width and height
    /// in pixels.
    fn words_size(style: &TextStyle, frame_w: u32, frame_h: u32) -> (u32, u32) {
        let mut bare = style.clone();
        bare.background = String::new();
        bare.max_width = 0.0;
        bare.max_height = 0.0;
        let title = title_of(&bare);
        let painted =
            concat_text::render_frame(cover_fit::fonts(), &title, frame_w, frame_h).unwrap();
        (painted.block_width, painted.block_height)
    }

    /// The text clip `commands` adds for `c` and where it puts its centre.
    fn placed(c: &Cover, frame_w: u32, frame_h: u32) -> (TextStyle, f64, f64) {
        let (add, place) = commands(c, frame_w, frame_h);
        let Command::AddTextClip {
            style: Some(style), ..
        } = add
        else {
            panic!("not a text clip: {add:?}");
        };
        let Command::SetClipTransform {
            offset_x: Some(x),
            offset_y: Some(y),
            ..
        } = place("c1".to_owned())
        else {
            panic!("not a placement");
        };
        (style, x, y)
    }

    /// Whether a box `w` by `h` (frame fractions) centred at `(x, y)` from
    /// the frame's centre keeps 2 % of the frame's width clear of every
    /// edge.
    fn inside(x: f64, y: f64, w: f64, h: f64, frame_w: u32, frame_h: u32) -> bool {
        let margin_y = cover_fit::MARGIN * f64::from(frame_w) / f64::from(frame_h);
        x.abs() + w / 2.0 <= 0.5 - cover_fit::MARGIN + 1e-9
            && y.abs() + h / 2.0 <= 0.5 - margin_y + 1e-9
    }

    #[test]
    fn a_box_at_the_frames_edge_moves_inside_it() {
        // 29e9: a full-width plate, and one that grows past the left edge.
        for b in [[0, 701, 1000, 121], [25, 767, 950, 104], [930, 0, 70, 40]] {
            let c = cover("Lose 3 kg in 7 days", 0.0, 1.9, b);
            let (style, x, y) = placed(&c, 720, 1280);
            assert!(
                inside(x, y, style.max_width, style.max_height, 720, 1280),
                "{b:?}: {x},{y} {}x{}",
                style.max_width,
                style.max_height
            );
        }
    }

    #[test]
    fn a_long_sentence_fits_a_narrow_box_at_a_readable_size() {
        let text = "burns fat, penetrates deep at the cellular level";
        for b in [[300, 700, 400, 60], [0, 701, 1000, 121]] {
            let c = cover(text, 21.8, 25.8, b);
            let (style, x, y) = placed(&c, 720, 1280);
            assert!(
                style.font_size >= 0.032 - 1e-9,
                "{b:?}: {}",
                style.font_size
            );
            assert!(
                style.content.lines().count() <= 2,
                "{b:?}: {:?}",
                style.content
            );
            assert!(inside(x, y, style.max_width, style.max_height, 720, 1280));
            // The words leave air inside the plate on every side.
            let (words_w, words_h) = words_size(&style, 720, 1280);
            let air = 0.1 * f64::from(b[3]) / 1000.0 * 1280.0;
            assert!(
                f64::from(words_w) + 2.0 * air <= style.max_width * 720.0,
                "{b:?}: {words_w} px of words in {}",
                style.max_width * 720.0
            );
            assert!(
                f64::from(words_h) + 2.0 * air <= style.max_height * 1280.0,
                "{b:?}: {words_h} px of words in {}",
                style.max_height * 1280.0
            );
        }
    }

    #[test]
    fn a_wordless_cover_still_paints_its_plate() {
        let c = cover("", 3.0, 4.0, [400, 400, 200, 100]);
        let (style, _, _) = placed(&c, 1080, 1920);
        assert_eq!(style.background, "#ffd400");
        let title = title_of(&style);
        let painted = concat_text::render_frame(cover_fit::fonts(), &title, 1080, 1920).unwrap();
        let centre = ((painted.height / 2 * painted.width + painted.width / 2) * 4) as usize;
        assert_eq!(&painted.rgba[centre..centre + 4], &[0xff, 0xd4, 0x00, 0xff]);
        assert!(style.content.trim().is_empty(), "{:?}", style.content);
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

        let placed = (one.commands(1080, 1920).then)("c3".to_owned());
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
        let place = moving[0].commands(1080, 1920).then;
        assert_eq!(place("c1".to_owned()).len(), 1, "no keys for one piece");
    }

    #[test]
    fn moving_cover_commands_avoiding_blocks_overlap_and_flags_issue() {
        let moving = merge_moving(vec![
            cover(
                "burns fat, penetrates deep at the cellular level",
                5.0,
                9.0,
                [300, 700, 400, 50],
            ),
            cover("Top", 6.0, 10.0, [300, 640, 400, 50]),
            cover("Bottom", 6.0, 10.0, [300, 760, 400, 50]),
            cover("Left", 6.0, 10.0, [80, 700, 185, 50]),
            cover("Right", 6.0, 10.0, [735, 700, 185, 50]),
        ]);
        let others: Vec<cover_fit::SpanBox> = moving[1..]
            .iter()
            .flat_map(|m| span_boxes(m, None, 720, 1280))
            .collect();
        let placed = moving[0].commands_avoiding(&others, 720, 1280);
        assert!(!placed.grew);
        assert_eq!(placed.issue, Some(cover_fit::FitIssue::NoRoom));
        let (_, _, gw, gh) = grown([300, 700, 400, 50]);
        assert!((placed.size.0 - gw).abs() < 1e-9);
        assert!((placed.size.1 - gh).abs() < 1e-9);
    }
}
