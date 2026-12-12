// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! What Gemini sees in a video (`analysis.json`): the spoken segments, the
//! on-screen text and the product. [`schema`] is the Gemini `responseSchema`
//! the reply must follow; [`parse`] turns the reply into something the
//! later steps can trust.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Boxes smaller than this share of the frame (0.1%, in per-mille squared)
/// are noise, not text a viewer can read.
const MIN_BOX_AREA: u32 = 1_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
/// Gemini's reading of one video.
pub struct Analysis {
    /// The language the video speaks and writes in.
    pub language_source: String,
    /// The product the video sells.
    pub product: String,
    /// Every offer the video makes, word for word in meaning.
    pub offers: Vec<String>,
    /// The spoken segments, in order.
    pub voice: Vec<VoiceSeg>,
    /// The on-screen text, one entry per continuous appearance.
    pub texts: Vec<ScreenText>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
/// One spoken segment.
pub struct VoiceSeg {
    /// Start, in seconds.
    pub start: f64,
    /// End, in seconds.
    pub end: f64,
    /// What is said, in the original language.
    pub text_original: String,
    /// The same in plain English.
    pub meaning: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
/// One piece of on-screen text at one position.
pub struct ScreenText {
    /// `t1`, `t2`, ... in the order Gemini listed them.
    pub id: String,
    /// First second it is visible.
    pub start: f64,
    /// Last second it is visible.
    pub end: f64,
    /// `[x, y, w, h]`, each 0..=1000 of the frame width or height, origin
    /// top-left.
    pub box_permille: [u16; 4],
    /// Background behind the text, `#rrggbb`.
    pub bg_color: String,
    /// Colour of the letters, `#rrggbb`.
    pub text_color: String,
    /// The text as shown.
    pub text_original: String,
    /// What kind of text it is.
    pub kind: TextKind,
    /// Leave it as it is: no cover, no translation.
    pub keep: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
/// What a piece of on-screen text is.
pub enum TextKind {
    /// A caption or subtitle.
    Caption,
    /// Text in a graphic, sticker or banner.
    Graphic,
    /// Printed on the product or its box; never covered.
    Packaging,
    /// A number, price or percentage.
    Number,
}

/// The reply as Gemini sends it: ids are ours, boxes may be out of range.
#[derive(Deserialize)]
struct RawAnalysis {
    #[serde(default)]
    language_source: String,
    #[serde(default)]
    product: String,
    #[serde(default)]
    offers: Vec<String>,
    #[serde(default)]
    voice: Vec<VoiceSeg>,
    #[serde(default)]
    texts: Vec<RawText>,
}

#[derive(Deserialize)]
struct RawText {
    start: f64,
    end: f64,
    box_permille: [i64; 4],
    #[serde(default)]
    bg_color: String,
    #[serde(default)]
    text_color: String,
    text_original: String,
    kind: TextKind,
    #[serde(default)]
    keep: bool,
}

/// The Gemini schema of one `texts` entry, shared with the verify step.
fn text_schema() -> Value {
    json!({
        "type": "OBJECT",
        "properties": {
            "start": {"type": "NUMBER", "description": "First second the text is visible."},
            "end": {"type": "NUMBER", "description": "Last second the text is visible."},
            "box_permille": {
                "type": "ARRAY",
                "description": "[x, y, w, h] of a tight box around the text, each 0..1000 of the frame width or height, origin top-left.",
                "items": {"type": "INTEGER"},
                "minItems": 4,
                "maxItems": 4
            },
            "bg_color": {"type": "STRING", "description": "Solid background colour behind the text, #rrggbb."},
            "text_color": {"type": "STRING", "description": "Colour of the letters, #rrggbb."},
            "text_original": {"type": "STRING", "description": "The text exactly as shown."},
            "kind": {"type": "STRING", "enum": ["caption", "graphic", "packaging", "number"]},
            "keep": {"type": "BOOLEAN", "description": "True when the text must be left as it is."}
        },
        "required": ["start", "end", "box_permille", "bg_color", "text_color", "text_original", "kind", "keep"],
        "propertyOrdering": ["start", "end", "box_permille", "bg_color", "text_color", "text_original", "kind", "keep"]
    })
}

/// The Gemini `responseSchema` of the analysis reply.
pub fn schema() -> Value {
    json!({
        "type": "OBJECT",
        "properties": {
            "language_source": {"type": "STRING", "description": "Language the video speaks and writes in."},
            "product": {"type": "STRING", "description": "Name of the product being sold."},
            "offers": {"type": "ARRAY", "items": {"type": "STRING"}, "description": "Every offer, discount or promise of the video."},
            "voice": {
                "type": "ARRAY",
                "items": {
                    "type": "OBJECT",
                    "properties": {
                        "start": {"type": "NUMBER"},
                        "end": {"type": "NUMBER"},
                        "text_original": {"type": "STRING"},
                        "meaning": {"type": "STRING"}
                    },
                    "required": ["start", "end", "text_original", "meaning"],
                    "propertyOrdering": ["start", "end", "text_original", "meaning"]
                }
            },
            "texts": {"type": "ARRAY", "items": text_schema()}
        },
        "required": ["language_source", "product", "offers", "voice", "texts"],
        "propertyOrdering": ["language_source", "product", "offers", "voice", "texts"]
    })
}

/// The Gemini `responseSchema` of the verify reply: `{"texts": [...]}`, the
/// same entries as [`schema`]. [`parse`] reads it, leaving the other fields
/// empty.
pub fn texts_schema() -> Value {
    json!({
        "type": "OBJECT",
        "properties": {"texts": {"type": "ARRAY", "items": text_schema()}},
        "required": ["texts"]
    })
}

/// Reads Gemini's reply for a video `duration` seconds long. Times are
/// clamped into the video and boxes into the frame; segments that end
/// before they start and boxes under 0.1% of the frame are dropped (each
/// logged). Texts get ids `t1..` and packaging is always kept.
pub fn parse(v: Value, duration: f64) -> Result<Analysis, String> {
    let raw: RawAnalysis = serde_json::from_value(v).map_err(|e| format!("analysis reply: {e}"))?;
    let duration = duration.max(0.0);
    let clamp_t = |t: f64| t.clamp(0.0, duration);

    let mut voice = Vec::with_capacity(raw.voice.len());
    for mut seg in raw.voice {
        seg.start = clamp_t(seg.start);
        seg.end = clamp_t(seg.end);
        if seg.end <= seg.start {
            log::warn!(
                "dropping voice segment {:.2}..{:.2}: it has no length",
                seg.start,
                seg.end
            );
            continue;
        }
        voice.push(seg);
    }

    let mut texts = Vec::with_capacity(raw.texts.len());
    for t in raw.texts {
        let (start, end) = (clamp_t(t.start), clamp_t(t.end));
        if end <= start {
            log::warn!(
                "dropping text {:?} at {start:.2}..{end:.2}: it has no length",
                t.text_original
            );
            continue;
        }
        let b = clamp_box(t.box_permille);
        if u32::from(b[2]) * u32::from(b[3]) < MIN_BOX_AREA {
            log::warn!(
                "dropping text {:?} at {start:.2}: box {b:?} is too small",
                t.text_original
            );
            continue;
        }
        let keep = t.keep || t.kind == TextKind::Packaging;
        texts.push(ScreenText {
            id: format!("t{}", texts.len() + 1),
            start,
            end,
            box_permille: b,
            bg_color: t.bg_color,
            text_color: t.text_color,
            text_original: t.text_original,
            kind: t.kind,
            keep,
        });
    }

    Ok(Analysis {
        language_source: raw.language_source,
        product: raw.product,
        offers: raw.offers,
        voice,
        texts,
    })
}

/// Clamps `[x, y, w, h]` into 0..=1000 and trims the size so the box ends
/// inside the frame.
fn clamp_box(b: [i64; 4]) -> [u16; 4] {
    let c = |n: i64| n.clamp(0, 1000) as u16;
    let (x, y) = (c(b[0]), c(b[1]));
    [x, y, c(b[2]).min(1000 - x), c(b[3]).min(1000 - y)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text(b: [i64; 4], kind: &str, keep: bool) -> Value {
        json!({"start": 1.0, "end": 3.0, "box_permille": b, "bg_color": "#ffffff",
               "text_color": "#000000", "text_original": "Сайн", "kind": kind, "keep": keep})
    }

    #[test]
    fn analysis_clamps_and_drops_bad_boxes() {
        let v = json!({"language_source": "Mongolian", "product": "X", "offers": [],
            "voice": [], "texts": [text([1200, -5, 10, 10], "caption", false),
                                   text([100, 700, 800, 80], "caption", false)]});
        assert_eq!(clamp_box([1200, -5, 10, 10])[..2], [1000, 0]);
        let a = parse(v, 10.0).unwrap();
        assert_eq!(a.texts.len(), 1);
        assert_eq!(a.texts[0].id, "t1");
        assert_eq!(a.texts[0].box_permille, [100, 700, 800, 80]);
    }

    #[test]
    fn packaging_is_always_kept() {
        let v = json!({"language_source": "Mongolian", "product": "X", "offers": [],
            "voice": [], "texts": [text([100, 100, 300, 300], "packaging", false)]});
        let a = parse(v, 10.0).unwrap();
        assert!(a.texts[0].keep);
    }

    #[test]
    fn times_are_clamped_and_empty_segments_dropped() {
        let v = json!({"voice": [
                {"start": -1.0, "end": 2.0, "text_original": "a", "meaning": "a"},
                {"start": 9.0, "end": 12.0, "text_original": "b", "meaning": "b"},
                {"start": 11.0, "end": 13.0, "text_original": "c", "meaning": "c"}],
            "texts": [text([100, 700, 800, 80], "caption", false)]});
        let a = parse(v, 10.0).unwrap();
        assert_eq!(a.voice.len(), 2);
        assert_eq!((a.voice[0].start, a.voice[1].end), (0.0, 10.0));
        assert!(a.language_source.is_empty());
    }
}
