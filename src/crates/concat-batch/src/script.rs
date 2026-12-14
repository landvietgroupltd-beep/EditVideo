// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! The new script Gemini writes from an [`Analysis`] (`script.json`): one
//! voice line per spoken segment and one translation per on-screen text
//! that is not kept.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::analysis::{Analysis, TextKind};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
/// The new words for one video.
pub struct Script {
    /// One line per voice segment, in segment order.
    pub voice: Vec<VoiceLine>,
    /// One translation per text that is not kept.
    pub texts: Vec<TextLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
/// What the new voice says in one segment.
pub struct VoiceLine {
    /// Index into [`Analysis::voice`].
    pub seg: usize,
    /// The line to speak.
    pub text: String,
    /// Optional Vietnamese translation of `text` for editor review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vi: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
/// The new words for one on-screen text.
pub struct TextLine {
    /// A [`crate::analysis::ScreenText`] id.
    pub id: String,
    /// The words to show.
    pub text: String,
}

/// The Gemini `responseSchema` of the script reply.
pub fn schema() -> Value {
    json!({
        "type": "OBJECT",
        "properties": {
            "voice": {
                "type": "ARRAY",
                "items": {
                    "type": "OBJECT",
                    "properties": {
                        "seg": {"type": "INTEGER", "description": "The segment's index, as given."},
                        "text": {"type": "STRING", "description": "The line to speak."},
                        "vi": {"type": "STRING", "description": "Natural Vietnamese translation of text for the editor to review."}
                    },
                    "required": ["seg", "text", "vi"],
                    "propertyOrdering": ["seg", "text", "vi"]
                }
            },
            "texts": {
                "type": "ARRAY",
                "items": {
                    "type": "OBJECT",
                    "properties": {
                        "id": {"type": "STRING", "description": "The text's id, as given."},
                        "text": {"type": "STRING", "description": "The words to show."}
                    },
                    "required": ["id", "text"],
                    "propertyOrdering": ["id", "text"]
                }
            }
        },
        "required": ["voice", "texts"],
        "propertyOrdering": ["voice", "texts"]
    })
}

/// The `{{seconds}}` value for the script prompt: one line per segment,
/// `seg <index>: <seconds> s`.
pub fn segment_seconds(analysis: &Analysis) -> String {
    analysis
        .voice
        .iter()
        .enumerate()
        .map(|(i, s)| format!("seg {i}: {:.1} s", s.end - s.start))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Reads Gemini's script for `analysis`. Every voice segment and every
/// text that is not kept must be answered exactly once, with words; a kept
/// text that is answered anyway is ignored. Lines come back in segment
/// order and texts in analysis order.
pub fn parse(v: Value, analysis: &Analysis) -> Result<Script, String> {
    let mut unused = analysis.clone();
    parse_with(v, &mut unused, false)
}

/// Like [`parse`], for ad-safe mode: an answer for a `keep: true` text
/// whose kind is not [`TextKind::Packaging`] is accepted and flips that
/// text's `keep` to `false` in `analysis`, so Build covers it too.
pub fn parse_ad_safe(v: Value, analysis: &mut Analysis) -> Result<Script, String> {
    parse_with(v, analysis, true)
}

fn parse_with(v: Value, analysis: &mut Analysis, ad_safe: bool) -> Result<Script, String> {
    let raw: Script = serde_json::from_value(v).map_err(|e| format!("script reply: {e}"))?;

    let mut seen = HashSet::new();
    let mut voice = Vec::with_capacity(raw.voice.len());
    for line in raw.voice {
        if line.seg >= analysis.voice.len() {
            return Err(format!("script reply: no voice segment {}", line.seg));
        }
        if !seen.insert(line.seg) {
            return Err(format!("script reply: voice segment {} twice", line.seg));
        }
        if line.text.trim().is_empty() {
            return Err(format!("script reply: voice segment {} is empty", line.seg));
        }
        voice.push(line);
    }
    if let Some(missing) = (0..analysis.voice.len()).find(|i| !seen.contains(i)) {
        return Err(format!("script reply: voice segment {missing} is missing"));
    }
    voice.sort_by_key(|l| l.seg);

    let mut answered = HashSet::new();
    let mut texts = Vec::with_capacity(raw.texts.len());
    let mut flipped = Vec::new();
    for line in raw.texts {
        let Some(pos) = analysis.texts.iter().position(|t| t.id == line.id) else {
            return Err(format!("script reply: no text {}", line.id));
        };
        let t = &analysis.texts[pos];
        if t.keep {
            if !ad_safe || t.kind == TextKind::Packaging {
                log::info!("script reply translates kept text {}; ignoring it", line.id);
                continue;
            }
            flipped.push(pos);
        }
        if !answered.insert(line.id.clone()) {
            return Err(format!("script reply: text {} twice", line.id));
        }
        if line.text.trim().is_empty() {
            return Err(format!("script reply: text {} is empty", line.id));
        }
        texts.push(line);
    }
    for pos in flipped {
        analysis.texts[pos].keep = false;
    }
    if let Some(t) = analysis
        .texts
        .iter()
        .find(|t| !t.keep && !answered.contains(&t.id))
    {
        return Err(format!("script reply: text {} is missing", t.id));
    }
    let order = |id: &str| analysis.texts.iter().position(|t| t.id == id);
    texts.sort_by_key(|l| order(&l.id));

    Ok(Script { voice, texts })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn analysis() -> Analysis {
        let text = |b: [i64; 4], keep: bool| {
            let b2d = [b[1], b[0], b[1] + b[3], b[0] + b[2]];
            json!({"start": 1.0, "end": 3.0, "box_2d": b2d, "bg_color": "#ffffff",
                   "text_color": "#000000", "text_original": "a", "kind": "caption", "keep": keep})
        };
        crate::analysis::parse(
            json!({"language_source": "mn", "product": "X", "offers": [],
                "voice": [{"start": 0.0, "end": 2.0, "text_original": "a", "meaning": "a"},
                          {"start": 2.0, "end": 5.5, "text_original": "b", "meaning": "b"}],
                "texts": [text([100, 700, 800, 80], false), text([100, 100, 800, 80], false),
                          text([100, 400, 800, 80], true)]}),
            10.0,
        )
        .unwrap()
    }

    #[test]
    fn script_missing_text_id_is_error() {
        let v = json!({"voice": [{"seg": 0, "text": "Hello po"}, {"seg": 1, "text": "Order na"}],
                       "texts": [{"id": "t1", "text": "Hi"}]});
        let err = parse(v, &analysis()).unwrap_err();
        assert!(err.contains("t2"), "{err}");
    }

    #[test]
    fn complete_script_without_kept_text_parses() {
        let v = json!({"voice": [{"seg": 1, "text": "Order na"}, {"seg": 0, "text": "Hello po"}],
                       "texts": [{"id": "t2", "text": "Hey"}, {"id": "t1", "text": "Hi"}]});
        let s = parse(v, &analysis()).unwrap();
        assert_eq!(s.voice.iter().map(|l| l.seg).collect::<Vec<_>>(), [0, 1]);
        assert_eq!(
            s.texts.iter().map(|l| l.id.as_str()).collect::<Vec<_>>(),
            ["t1", "t2"]
        );
    }

    #[test]
    fn missing_duplicate_or_unknown_segments_are_errors() {
        let texts = json!([{"id": "t1", "text": "Hi"}, {"id": "t2", "text": "Hey"}]);
        for voice in [
            json!([{"seg": 0, "text": "a"}]),
            json!([{"seg": 0, "text": "a"}, {"seg": 0, "text": "b"}, {"seg": 1, "text": "c"}]),
            json!([{"seg": 0, "text": "a"}, {"seg": 1, "text": "b"}, {"seg": 2, "text": "c"}]),
        ] {
            assert!(parse(json!({"voice": voice, "texts": texts}), &analysis()).is_err());
        }
    }

    #[test]
    fn seconds_are_listed_per_segment() {
        assert_eq!(segment_seconds(&analysis()), "seg 0: 2.0 s\nseg 1: 3.5 s");
    }

    #[test]
    fn ad_safe_parse_flips_kept_captions_and_ignores_packaging() {
        let mut a = analysis();
        // Add a kept packaging text (t4); t3 is a kept caption.
        let mut pkg = a.texts[2].clone();
        pkg.id = "t4".into();
        pkg.kind = TextKind::Packaging;
        pkg.keep = true;
        a.texts.push(pkg);

        let v = json!({
            "voice": [{"seg": 0, "text": "Hello po"}, {"seg": 1, "text": "Order na"}],
            "texts": [
                {"id": "t1", "text": "Hi"},
                {"id": "t2", "text": "Hey"},
                {"id": "t3", "text": "Safe line"},
                {"id": "t4", "text": "Should be ignored"}
            ]
        });
        let s = parse_ad_safe(v, &mut a).unwrap();
        assert_eq!(
            s.texts.iter().map(|l| l.id.as_str()).collect::<Vec<_>>(),
            ["t1", "t2", "t3"]
        );
        assert!(!a.texts[2].keep, "t3 caption flipped to keep=false");
        assert!(a.texts[3].keep, "t4 packaging remains keep=true");
    }

    #[test]
    fn voice_line_vi_translation_round_trips_and_is_optional() {
        let with_vi = json!({
            "voice": [
                {"seg": 0, "text": "Hello po", "vi": "Xin chào ạ"},
                {"seg": 1, "text": "Order na"}
            ],
            "texts": [{"id": "t1", "text": "Hi"}, {"id": "t2", "text": "Hey"}]
        });
        let s = parse(with_vi, &analysis()).unwrap();
        assert_eq!(s.voice[0].vi.as_deref(), Some("Xin chào ạ"));
        assert_eq!(s.voice[1].vi, None);
    }
}
