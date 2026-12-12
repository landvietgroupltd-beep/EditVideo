// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! Language profiles: what to write on screen, what to say, and which
//! ElevenLabs voice says it. The user's copy lives in the config folder.

use std::path::Path;

use serde::{Deserialize, Serialize};

const DEFAULT: &str = include_str!("../assets/batch-languages.json");
const FILE: &str = "batch-languages.json";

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
}

/// Reads `<config_dir>/batch-languages.json`, first copying the bundled
/// default there when it is absent so the user can edit it.
pub fn load(config_dir: &Path) -> Result<Vec<LanguageProfile>, String> {
    let path = config_dir.join(FILE);
    if !path.exists() {
        std::fs::create_dir_all(config_dir)
            .map_err(|e| format!("{}: {e}", config_dir.display()))?;
        std::fs::write(&path, DEFAULT).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_profile_is_philippines() {
        let tmp = tempfile::tempdir().unwrap();
        let langs = load(tmp.path()).unwrap();
        assert_eq!(langs.len(), 1);
        assert_eq!(langs[0].id, "ph");
        assert_eq!(langs[0].elevenlabs_language_code, "fil");
        assert!(tmp.path().join("batch-languages.json").exists());
    }

    #[test]
    fn user_edits_survive_reload() {
        let tmp = tempfile::tempdir().unwrap();
        load(tmp.path()).unwrap();
        let file = tmp.path().join("batch-languages.json");
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, text.replace("Philippines (English", "Mine (English")).unwrap();
        let langs = load(tmp.path()).unwrap();
        assert!(langs[0].label.starts_with("Mine"));
    }
}
