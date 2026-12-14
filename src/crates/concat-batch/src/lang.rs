// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! Language profiles: what to write on screen, what to say, and which
//! ElevenLabs voice says it. The user's copy lives in the config folder.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::job::Gender;

const DEFAULT: &str = include_str!("../assets/batch-languages.json");
const FILE: &str = "batch-languages.json";

/// The voice-language instruction used when a preset chooses pure English.
pub const ENGLISH_VOICE_LANGUAGE: &str = "Natural English (pure English only — no Tagalog or Taglish words such as na, po, lang, kasi, may)";

/// Whether a voice preset speaks natural English or Taglish.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VoiceStyle {
    /// Natural English voiceover.
    English,
    /// Taglish (Filipino mixed with English) voiceover.
    Taglish,
}

/// One selectable voice preset (voice + gender + spoken style + bundled sample).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoicePreset {
    /// Stable preset key stored in `JobSpec.voice` and Preferences.
    pub key: String,
    /// Display name by locale code (`en`, `vi`, ...).
    #[serde(default)]
    pub label: BTreeMap<String, String>,
    /// ElevenLabs voice id.
    pub voice_id: String,
    /// Gender of this voice.
    pub gender: Gender,
    /// Spoken language style.
    pub voice_style: VoiceStyle,
    /// Bundled sample file name under `assets/voice-samples/`.
    #[serde(default)]
    pub sample: String,
}

impl VoicePreset {
    /// The label for `locale`, falling back to language prefix, `"en"`, then `key`.
    pub fn display_name(&self, locale: &str) -> &str {
        if let Some(name) = self.label.get(locale) {
            return name;
        }
        if let Some((prefix, _)) = locale.split_once(['-', '_'])
            && let Some(name) = self.label.get(prefix)
        {
            return name;
        }
        self.label
            .get("en")
            .map(String::as_str)
            .unwrap_or(&self.key)
    }
}

/// The resolved voice parameters for a job after applying `JobSpec.voice` (if any).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedVoice {
    /// ElevenLabs voice id.
    pub voice_id: String,
    /// Field name used in error messages if `voice_id` is blank or `TODO`.
    pub field_name: String,
    /// `{{voice_language}}` passed into Script and long-line Rewrite prompts.
    pub voice_language: String,
    /// ElevenLabs `language_code` (`en` for English, profile default for Taglish).
    pub elevenlabs_language_code: String,
    /// Effective voice style.
    pub style: VoiceStyle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
/// One output language.
pub struct LanguageProfile {
    /// Short id a job refers to.
    pub id: String,
    /// Name shown in the picker.
    pub label: String,
    /// Language of the on-screen text.
    pub gemini_text_language: String,
    /// Language of the voice script.
    pub gemini_voice_language: String,
    /// ElevenLabs language code.
    pub elevenlabs_language_code: String,
    /// ElevenLabs model id.
    pub elevenlabs_model: String,
    /// ElevenLabs voice id for a male voice.
    pub voice_male: String,
    /// ElevenLabs voice id for a female voice.
    pub voice_female: String,
    /// Selectable voice presets for this language.
    #[serde(default)]
    pub voices: Vec<VoicePreset>,
}

impl LanguageProfile {
    /// Resolves `preset_key` (from `JobSpec.voice`) or falls back to `gender`
    /// with the profile's default voice language (exact legacy behaviour when
    /// `preset_key` is `None`).
    pub fn resolve_voice(&self, preset_key: Option<&str>, gender: Gender) -> ResolvedVoice {
        if let Some(key) = preset_key.map(str::trim).filter(|k| !k.is_empty())
            && let Some(preset) = self.voices.iter().find(|v| v.key == key)
        {
            let (voice_language, elevenlabs_language_code) = match preset.voice_style {
                VoiceStyle::English => (ENGLISH_VOICE_LANGUAGE.to_owned(), "en".to_owned()),
                VoiceStyle::Taglish => (
                    self.gemini_voice_language.clone(),
                    self.elevenlabs_language_code.clone(),
                ),
            };
            return ResolvedVoice {
                voice_id: preset.voice_id.clone(),
                field_name: format!("voices[{key}]"),
                voice_language,
                elevenlabs_language_code,
                style: preset.voice_style,
            };
        }
        let (voice_id, field_name) = match gender {
            Gender::Male => (self.voice_male.clone(), "voice_male".to_owned()),
            Gender::Female => (self.voice_female.clone(), "voice_female".to_owned()),
        };
        ResolvedVoice {
            voice_id,
            field_name,
            voice_language: self.gemini_voice_language.clone(),
            elevenlabs_language_code: self.elevenlabs_language_code.clone(),
            style: VoiceStyle::Taglish,
        }
    }
}

/// Bundled preview audio bytes for `sample` (no network request).
pub fn sample_bytes(sample: &str) -> Option<&'static [u8]> {
    match sample {
        "lyn-en.mp3" => Some(include_bytes!("../assets/voice-samples/lyn-en.mp3")),
        "lyn-taglish.mp3" => Some(include_bytes!("../assets/voice-samples/lyn-taglish.mp3")),
        "boy-en.mp3" => Some(include_bytes!("../assets/voice-samples/boy-en.mp3")),
        "boy-taglish.mp3" => Some(include_bytes!("../assets/voice-samples/boy-taglish.mp3")),
        _ => None,
    }
}

/// The bundled default language profiles.
pub fn bundled_defaults() -> Vec<LanguageProfile> {
    serde_json::from_str(DEFAULT).expect("bundled batch-languages.json is valid")
}

/// Reads `<config_dir>/batch-languages.json`, first copying the bundled
/// default there when it is absent so the user can edit it. Older copies
/// without a `voices` list inherit the bundled presets for matching ids.
pub fn load(config_dir: &Path) -> Result<Vec<LanguageProfile>, String> {
    let path = config_dir.join(FILE);
    if !path.exists() {
        std::fs::create_dir_all(config_dir)
            .map_err(|e| format!("{}: {e}", config_dir.display()))?;
        std::fs::write(&path, DEFAULT).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut profiles: Vec<LanguageProfile> =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let defaults = bundled_defaults();
    for profile in &mut profiles {
        if profile.voices.is_empty()
            && let Some(def) = defaults.iter().find(|d| d.id == profile.id)
        {
            profile.voices = def.voices.clone();
        }
    }
    Ok(profiles)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_profile_is_philippines_with_four_voice_presets() {
        let tmp = tempfile::tempdir().unwrap();
        let langs = load(tmp.path()).unwrap();
        assert_eq!(langs.len(), 1);
        assert_eq!(langs[0].id, "ph");
        assert_eq!(langs[0].elevenlabs_language_code, "fil");
        assert_eq!(langs[0].voices.len(), 4);
        assert!(tmp.path().join("batch-languages.json").exists());
        for preset in &langs[0].voices {
            assert!(
                sample_bytes(&preset.sample).is_some(),
                "missing bundled sample for {}",
                preset.key
            );
            assert!(!preset.display_name("en").is_empty());
            assert!(!preset.display_name("vi").is_empty());
            assert_eq!(preset.display_name("fr"), preset.display_name("en"));
        }
    }

    #[test]
    fn each_preset_resolves_to_right_voice_id_and_style() {
        let ph = &bundled_defaults()[0];
        let lyn_en = ph.resolve_voice(Some("lyn-en"), Gender::Male);
        assert_eq!(lyn_en.voice_id, "XyQ3jGZPaU6opQOfUVJ6");
        assert_eq!(lyn_en.style, VoiceStyle::English);
        assert_eq!(lyn_en.elevenlabs_language_code, "en");
        assert_eq!(lyn_en.voice_language, ENGLISH_VOICE_LANGUAGE);

        let lyn_tl = ph.resolve_voice(Some("lyn-taglish"), Gender::Male);
        assert_eq!(lyn_tl.voice_id, "XyQ3jGZPaU6opQOfUVJ6");
        assert_eq!(lyn_tl.style, VoiceStyle::Taglish);
        assert_eq!(lyn_tl.elevenlabs_language_code, "fil");

        let boy_en = ph.resolve_voice(Some("boy-en"), Gender::Female);
        assert_eq!(boy_en.voice_id, "sXmQtIh1TPtty63PTU6Q");
        assert_eq!(boy_en.style, VoiceStyle::English);
        assert_eq!(boy_en.elevenlabs_language_code, "en");

        let boy_tl = ph.resolve_voice(Some("boy-taglish"), Gender::Female);
        assert_eq!(boy_tl.voice_id, "sXmQtIh1TPtty63PTU6Q");
        assert_eq!(boy_tl.style, VoiceStyle::Taglish);
        assert_eq!(boy_tl.elevenlabs_language_code, "fil");
    }

    #[test]
    fn none_preset_keeps_legacy_gender_and_taglish_choice() {
        let ph = &bundled_defaults()[0];
        let fem = ph.resolve_voice(None, Gender::Female);
        assert_eq!(fem.voice_id, ph.voice_female);
        assert_eq!(fem.style, VoiceStyle::Taglish);
        assert_eq!(fem.voice_language, ph.gemini_voice_language);
        assert_eq!(fem.elevenlabs_language_code, "fil");

        let male = ph.resolve_voice(None, Gender::Male);
        assert_eq!(male.voice_id, ph.voice_male);
        assert_eq!(male.style, VoiceStyle::Taglish);
    }

    #[test]
    fn user_edits_survive_reload_and_old_file_gets_bundled_voices() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("batch-languages.json");
        let legacy = r#"[{
            "id": "ph",
            "label": "Mine (English text, Taglish voice)",
            "gemini_text_language": "English",
            "gemini_voice_language": "Taglish (Filipino mixed with English)",
            "elevenlabs_language_code": "fil",
            "elevenlabs_model": "eleven_v3",
            "voice_male": "sXmQtIh1TPtty63PTU6Q",
            "voice_female": "XyQ3jGZPaU6opQOfUVJ6"
        }]"#;
        std::fs::write(&file, legacy).unwrap();
        let langs = load(tmp.path()).unwrap();
        assert!(langs[0].label.starts_with("Mine"));
        assert_eq!(langs[0].voices.len(), 4);
    }
}
