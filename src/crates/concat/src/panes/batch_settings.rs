// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! Settings › Batch: which AI batch jobs ask (the person's Antigravity,
//! the Gemini API under their key, or the first with the second behind
//! it), the models of each, the Facebook cookies, the work folder, how
//! many videos run at once, whether the jobs re-check with the AI, and the
//! downloader's update.
//!
//! Everything that waits on a program or the network - finding
//! Antigravity and reading its quota and models, listing the key's
//! models, `yt-dlp -U` - runs on the long lane and answers as a message;
//! the window's thread only writes the preferences and hands them to the
//! batch supervisor.

use std::path::PathBuf;

use concat_batch::ai::{self, AgyQuota, AgyUsage};
use concat_batch::gemini::{Client, DEFAULT_ENDPOINT, GeminiError};
use concat_batch::job::AiBackend;
use slint::{ModelRc, SharedString, VecModel};

use crate::batch::{JobSettings, MAX_CONCURRENCY};
use crate::host::{after_dialog, spawn_long};
use crate::i18n::{t, tf};
use crate::panes::Msg;
use crate::panes::settings::SettingsMsg;
use crate::platform;
use crate::studio::Studio;
use crate::ui::BatchSettingsData;

/// The page's index in the settings sheet's column of pages.
pub const PAGE: i32 = 8;

/// The source choices, in the order the page lists them.
const BACKENDS: [AiBackend; 3] = [AiBackend::Auto, AiBackend::Antigravity, AiBackend::ApiKey];

/// A key shorter than this is still being typed: its models are not
/// asked for. Gemini keys are 39 characters or more.
const SHORTEST_KEY: usize = 30;

/// How long the key field waits after the last keystroke before the key
/// is sealed, saved and asked with.
const KEY_SETTLES: std::time::Duration = std::time::Duration::from_millis(600);

/// What happens on the page.
#[derive(Clone, Debug)]
pub enum BatchSettingsMsg {
    /// Look for Antigravity, its quota and models, and the key's models.
    Refresh,
    /// What the look for Antigravity found.
    AgyChecked(AgyCheck),
    /// An index into [`BACKENDS`].
    BackendChanged(i32),
    AgyModelChanged(i32),
    /// The Gemini API key, typed. Never logged.
    KeyEdited(String),
    /// The key field went quiet after the edit numbered so: the key is
    /// saved and its models asked for.
    KeySettled(u64),
    /// The key's models, for the ask numbered `asked`.
    GeminiModelsListed {
        asked: u64,
        result: Result<Vec<String>, String>,
    },
    GeminiModelChanged(i32),
    ChooseCookies,
    CookiesChosen(PathBuf),
    ClearCookies,
    ChooseFolder,
    FolderChosen(PathBuf),
    /// An index into 1..=MAX_CONCURRENCY.
    ConcurrencyChanged(i32),
    /// The AI re-check switched on or off.
    VerifyChanged(bool),
    /// One voice for the whole video switched on or off.
    SingleTakeChanged(bool),
    /// Ad-safe mode (Facebook ad policy) switched on or off.
    AdSafeChanged(bool),
    /// Default voice preset picked in Settings › Batch.
    VoiceChanged(i32),
    /// Play/stop the selected voice preset's sample.
    PreviewVoice,
    UpdateDownloader,
    /// `yt-dlp -U`'s last line, or why it failed.
    DownloaderUpdated(Result<String, String>),
}

/// What a look for Antigravity found.
#[derive(Clone, Debug)]
pub struct AgyCheck {
    pub found: bool,
    /// What `agy usage` said: the quota left, or that it is signed out.
    pub usage: AgyUsage,
    pub models: Vec<String>,
}

/// The page's state.
#[derive(Default)]
pub struct BatchSettings {
    /// The page has looked once this run; Làm mới looks again.
    looked: bool,
    /// The last look's answer; `None` before it comes.
    agy: Option<AgyCheck>,
    checking: bool,
    /// The key as typed, unsealed.
    key: String,
    /// Edits of the key so far; a settle for an older one is dropped.
    key_edits: u64,
    /// GEMINI_API_KEY is set (its value is never read here).
    env_key: bool,
    gemini_models: Vec<String>,
    /// Loading, or why the models could not be listed.
    models_note: String,
    /// Asks numbered, so an answer to an older key is dropped.
    models_asked: u64,
    updating: bool,
    updater_line: String,
}

impl BatchSettings {
    /// The key as the preferences keep it.
    pub fn restore(&mut self, studio: &Studio) {
        self.key = studio
            .prefs
            .gemini_key
            .as_deref()
            .and_then(concat_host::secrets::unprotect)
            .unwrap_or_default();
        self.env_key = std::env::var_os(crate::batch_worker::GEMINI_KEY_VARIABLE)
            .is_some_and(|value| !value.is_empty());
    }

    /// The page came into view: the first time in a run, it looks.
    pub fn shown(&mut self) {
        if !self.looked {
            self.looked = true;
            self.check_agy();
            self.list_models();
        }
    }

    pub fn update(&mut self, msg: BatchSettingsMsg, studio: &mut Studio) {
        match msg {
            BatchSettingsMsg::Refresh => {
                self.looked = true;
                self.check_agy();
                self.list_models();
            }
            BatchSettingsMsg::AgyChecked(check) => {
                log::info!(
                    "settings: Antigravity {}, {} model(s)",
                    if check.found { "found" } else { "not found" },
                    check.models.len()
                );
                self.checking = false;
                self.agy = Some(check);
            }
            BatchSettingsMsg::BackendChanged(index) => {
                let Some(backend) = usize::try_from(index).ok().and_then(|i| BACKENDS.get(i))
                else {
                    return;
                };
                log::info!("settings: Batch source {backend:?}");
                studio.prefs.ai_backend = Some(*backend);
                Self::save(studio);
            }
            BatchSettingsMsg::AgyModelChanged(index) => {
                let (models, _) = self.agy_choices(studio);
                if let Some(model) = usize::try_from(index).ok().and_then(|i| models.get(i)) {
                    log::info!("settings: Antigravity model {model}");
                    studio.prefs.agy_model = Some(model.clone());
                    Self::save(studio);
                }
            }
            BatchSettingsMsg::KeyEdited(text) => {
                let key = text.trim().to_owned();
                if key == self.key {
                    return;
                }
                // Held until typing stops: sealing, saving and asking
                // Google once per keystroke is work for nothing.
                self.key = key;
                self.key_edits += 1;
                let edit = self.key_edits;
                slint::Timer::single_shot(KEY_SETTLES, move || {
                    crate::host::on_ui(move |studio, _, _| {
                        studio.handle(Msg::Settings(SettingsMsg::Batch(
                            BatchSettingsMsg::KeySettled(edit),
                        )));
                    });
                });
            }
            BatchSettingsMsg::KeySettled(edit) => {
                if edit != self.key_edits {
                    return;
                }
                let saved = studio
                    .prefs
                    .gemini_key
                    .as_deref()
                    .and_then(concat_host::secrets::unprotect)
                    .unwrap_or_default();
                if saved != self.key {
                    // A key is a secret: what it is is nobody's story.
                    log::debug!("settings: Gemini key edited");
                    studio.prefs.gemini_key =
                        (!self.key.is_empty()).then(|| concat_host::secrets::protect(&self.key));
                    Self::save(studio);
                }
                self.list_models();
            }
            BatchSettingsMsg::GeminiModelsListed { asked, result } => {
                if asked != self.models_asked {
                    return;
                }
                match result {
                    Ok(models) => {
                        log::info!("settings: the key lists {} Gemini model(s)", models.len());
                        self.gemini_models = models;
                        self.models_note.clear();
                    }
                    Err(why) => {
                        log::warn!("settings: the key's models could not be listed: {why}");
                        self.models_note = tf("batch.settings.modelsFailed", &[&why]);
                    }
                }
            }
            BatchSettingsMsg::GeminiModelChanged(index) => {
                let (models, _) = self.gemini_choices(studio);
                if let Some(model) = usize::try_from(index).ok().and_then(|i| models.get(i)) {
                    log::info!("settings: Gemini model {model}");
                    studio.prefs.gemini_model = Some(model.clone());
                    Self::save(studio);
                }
            }
            BatchSettingsMsg::ChooseCookies => {
                let title = t("batch.settings.chooseCookies");
                let name = t("batch.settings.textFiles");
                after_dialog(
                    move || {
                        platform::pick_files(&title, Some((name.as_str(), &["txt"][..])))?
                            .into_iter()
                            .next()
                    },
                    |studio, _, _, path| {
                        studio.handle(Msg::Settings(SettingsMsg::Batch(
                            BatchSettingsMsg::CookiesChosen(path),
                        )));
                    },
                );
            }
            BatchSettingsMsg::CookiesChosen(path) => {
                log::info!("settings: Facebook cookies file chosen");
                studio.prefs.facebook_cookies = Some(path);
                Self::save(studio);
            }
            BatchSettingsMsg::ClearCookies => {
                log::info!("settings: Facebook cookies file cleared");
                studio.prefs.facebook_cookies = None;
                Self::save(studio);
            }
            BatchSettingsMsg::ChooseFolder => {
                let title = t("batch.settings.chooseFolder");
                let current = JobSettings::from_prefs(&studio.prefs)
                    .root
                    .to_string_lossy()
                    .into_owned();
                after_dialog(
                    move || platform::pick_folder(&title, &current),
                    |studio, _, _, folder| {
                        studio.handle(Msg::Settings(SettingsMsg::Batch(
                            BatchSettingsMsg::FolderChosen(folder),
                        )));
                    },
                );
            }
            BatchSettingsMsg::FolderChosen(folder) => {
                log::info!("settings: Batch work folder {}", folder.display());
                studio.prefs.batch_dir = Some(folder);
                Self::save(studio);
            }
            BatchSettingsMsg::ConcurrencyChanged(index) => {
                let Some(count) = u8::try_from(index + 1)
                    .ok()
                    .filter(|n| (1..=MAX_CONCURRENCY).contains(&usize::from(*n)))
                else {
                    return;
                };
                log::info!("settings: Batch {count} video(s) at once");
                studio.prefs.batch_concurrency = Some(count);
                Self::save(studio);
            }
            BatchSettingsMsg::VerifyChanged(on) => {
                log::info!(
                    "settings: Batch AI re-check {}",
                    if on { "on" } else { "off" }
                );
                studio.prefs.batch_verify = Some(on);
                Self::save(studio);
            }
            BatchSettingsMsg::SingleTakeChanged(on) => {
                log::info!(
                    "settings: Batch one voice for the whole video {}",
                    if on { "on" } else { "off" }
                );
                studio.prefs.batch_single_take = on;
                Self::save(studio);
            }
            BatchSettingsMsg::AdSafeChanged(on) => {
                log::info!(
                    "settings: Batch ad-safe mode {}",
                    if on { "on" } else { "off" }
                );
                studio.prefs.batch_ad_safe = on;
                Self::save(studio);
            }
            BatchSettingsMsg::VoiceChanged(index) => {
                studio.stop_voice_preview();
                let presets = voice_presets(&studio.host.dirs.config);
                if let Some(preset) = usize::try_from(index).ok().and_then(|i| presets.get(i)) {
                    log::info!("settings: Batch default voice {}", preset.key);
                    studio.prefs.batch_voice = Some(preset.key.clone());
                    Self::save(studio);
                }
            }
            BatchSettingsMsg::PreviewVoice => {
                let presets = voice_presets(&studio.host.dirs.config);
                let chosen = selected_voice_index(&presets, studio.prefs.batch_voice.as_deref());
                if let Some(preset) = presets.get(chosen) {
                    studio.preview_voice_sample(&preset.key, &preset.sample);
                }
            }
            BatchSettingsMsg::UpdateDownloader => {
                if self.updating {
                    return;
                }
                let Some(program) = concat_batch::download::ytdlp_program() else {
                    self.updater_line = t("batch.settings.noDownloader");
                    return;
                };
                log::info!("settings: updating yt-dlp");
                self.updating = true;
                self.updater_line = t("batch.settings.updating");
                spawn_long(
                    move || concat_batch::download::ytdlp_update(&program),
                    |studio, _, _, result| {
                        studio.handle(Msg::Settings(SettingsMsg::Batch(
                            BatchSettingsMsg::DownloaderUpdated(result),
                        )));
                    },
                );
            }
            BatchSettingsMsg::DownloaderUpdated(result) => {
                self.updating = false;
                self.updater_line = match result {
                    Ok(line) => {
                        log::info!("settings: yt-dlp update: {line}");
                        line
                    }
                    Err(why) => {
                        log::warn!("settings: yt-dlp update failed: {why}");
                        tf("batch.settings.updateFailed", &[&why])
                    }
                };
            }
        }
    }

    /// Writes the preferences and hands them to the supervisor.
    fn save(studio: &mut Studio) {
        studio.prefs.save(&studio.host.dirs);
        studio.batch.apply_prefs(&studio.prefs);
    }

    /// Looks for Antigravity and asks it for its quota and models, off the
    /// window's thread.
    fn check_agy(&mut self) {
        if self.checking {
            return;
        }
        self.checking = true;
        spawn_long(
            || {
                let found = ai::agy_program().is_some();
                AgyCheck {
                    found,
                    usage: if found {
                        ai::agy_usage()
                    } else {
                        AgyUsage::Unknown
                    },
                    models: if found { ai::agy_models() } else { Vec::new() },
                }
            },
            |studio, _, _, check| {
                studio.handle(Msg::Settings(SettingsMsg::Batch(
                    BatchSettingsMsg::AgyChecked(check),
                )));
            },
        );
    }

    /// Asks the Gemini API which models the key (typed, else the
    /// environment's) can use, off the window's thread. A key still being
    /// typed is not asked with.
    fn list_models(&mut self) {
        self.models_asked += 1;
        let asked = self.models_asked;
        let typed = self.key.clone();
        // A shortened or cleared key's list is not this key's: only the
        // saved model stays to choose.
        if !typed.is_empty() && typed.len() < SHORTEST_KEY {
            self.gemini_models.clear();
            self.models_note.clear();
            return;
        }
        if typed.is_empty() && !self.env_key {
            self.gemini_models.clear();
            self.models_note.clear();
            return;
        }
        self.models_note = t("batch.settings.modelsLoading");
        spawn_long(
            move || {
                let key = Some(typed)
                    .filter(|k| !k.is_empty())
                    .or_else(|| std::env::var(crate::batch_worker::GEMINI_KEY_VARIABLE).ok())
                    .unwrap_or_default();
                Client::new(DEFAULT_ENDPOINT, key, String::new())
                    .list_models()
                    .map(|models| gemini_only(&models))
                    .map_err(|e| why_not_listed(&e))
            },
            move |studio, _, _, result| {
                studio.handle(Msg::Settings(SettingsMsg::Batch(
                    BatchSettingsMsg::GeminiModelsListed { asked, result },
                )));
            },
        );
    }

    fn agy_choices(&self, studio: &Studio) -> (Vec<String>, usize) {
        let listed = self
            .agy
            .as_ref()
            .map(|a| a.models.clone())
            .unwrap_or_default();
        choices(listed, &JobSettings::from_prefs(&studio.prefs).agy_model)
    }

    fn gemini_choices(&self, studio: &Studio) -> (Vec<String>, usize) {
        choices(
            self.gemini_models.clone(),
            &JobSettings::from_prefs(&studio.prefs).gemini_model,
        )
    }

    /// The page as Slint shows it.
    pub fn data(&self, studio: &Studio) -> BatchSettingsData {
        let settings = JobSettings::from_prefs(&studio.prefs);
        let backend = BACKENDS
            .iter()
            .position(|b| *b == settings.ai_backend)
            .unwrap_or(0);
        let (agy_models, agy_model) = self.agy_choices(studio);
        let (gemini_models, gemini_model) = self.gemini_choices(studio);
        let (agy_state, agy_status) = match &self.agy {
            _ if self.checking => (0, t("batch.settings.agyChecking")),
            None => (0, String::new()),
            Some(check) if !check.found => (2, t("batch.settings.agyMissing")),
            Some(check) => match &check.usage {
                AgyUsage::Quota(quota) => (1, quota_line(quota)),
                AgyUsage::SignedOut => (3, t("batch.settings.agySignedOut")),
                AgyUsage::Unknown => (1, t("batch.settings.agyFound")),
            },
        };
        let strings = |list: Vec<String>| {
            ModelRc::from(std::rc::Rc::new(VecModel::from(
                list.into_iter().map(SharedString::from).collect::<Vec<_>>(),
            )))
        };
        let presets = voice_presets(&studio.host.dirs.config);
        let locale = crate::i18n::current();
        let voice_labels: Vec<String> = presets
            .iter()
            .map(|p| p.display_name(&locale).to_owned())
            .collect();
        let voice_index = selected_voice_index(&presets, settings.voice.as_deref());
        let voice_previewing = presets
            .get(voice_index)
            .is_some_and(|p| studio.previewing_voice() == Some(p.key.as_str()));
        BatchSettingsData {
            backend: backend as i32,
            agy_state,
            agy_status: agy_status.into(),
            agy_models: strings(agy_models),
            agy_model: agy_model as i32,
            gemini_key: self.key.as_str().into(),
            gemini_key_note: if self.key.is_empty() && self.env_key {
                t("batch.settings.envKey").into()
            } else {
                SharedString::new()
            },
            gemini_models: strings(gemini_models),
            gemini_model: gemini_model as i32,
            gemini_models_note: self.models_note.as_str().into(),
            cookies: studio
                .prefs
                .facebook_cookies
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
                .into(),
            folder: settings.root.display().to_string().into(),
            concurrency: settings.concurrency as i32,
            voices: strings(voice_labels),
            voice: voice_index as i32,
            voice_previewing,
            verify: settings.verify,
            single_take: settings.voice_single_take,
            ad_safe: settings.ad_safe,
            updating: self.updating,
            updater_status: self.updater_line.as_str().into(),
        }
    }
}

/// The voice presets available for batch jobs (from the first language
/// profile that defines any, falling back to bundled defaults).
pub(crate) fn voice_presets(config_dir: &std::path::Path) -> Vec<concat_batch::lang::VoicePreset> {
    concat_batch::lang::load(config_dir)
        .unwrap_or_else(|_| concat_batch::lang::bundled_defaults())
        .into_iter()
        .find(|p| !p.voices.is_empty())
        .map(|p| p.voices)
        .unwrap_or_default()
}

/// The selected preset index in `presets` for `key`, defaulting to 0.
pub(crate) fn selected_voice_index(
    presets: &[concat_batch::lang::VoicePreset],
    key: Option<&str>,
) -> usize {
    key.and_then(|k| presets.iter().position(|p| p.key == k))
        .unwrap_or(0)
}

/// A list to choose from and the chosen one's place in it: what was
/// listed, with the chosen model first when the list lacks it (not
/// listed yet, or no longer offered).
fn choices(mut listed: Vec<String>, chosen: &str) -> (Vec<String>, usize) {
    match listed.iter().position(|m| m == chosen) {
        Some(at) => (listed, at),
        None => {
            listed.insert(0, chosen.to_owned());
            (listed, 0)
        }
    }
}

/// The Gemini models of a key's list that read a video and answer in
/// text: not the open-weights ones, nor the speech, image, live, audio,
/// embedding or attributed-answer variants.
fn gemini_only(models: &[String]) -> Vec<String> {
    const NOT: [&str; 6] = ["tts", "image", "live", "embedding", "aqa", "native-audio"];
    models
        .iter()
        .filter(|m| m.starts_with("gemini-") && !NOT.iter().any(|n| m.contains(n)))
        .cloned()
        .collect()
}

/// Why the key's models could not be listed, as the page says it.
fn why_not_listed(error: &GeminiError) -> String {
    match error {
        GeminiError::Key(_) => t("batch.settings.keyRefused"),
        GeminiError::Quota(_) => t("batch.settings.keyQuota"),
        GeminiError::Retryable(why) | GeminiError::Other(why) => why.clone(),
    }
}

/// "Còn 37% hạn mức tuần · 80% hạn mức 5 giờ".
fn quota_line(quota: &AgyQuota) -> String {
    let pct = |p: Option<f32>| p.map_or_else(|| "?".to_owned(), |p| format!("{p:.0}"));
    tf(
        "batch.settings.agyQuota",
        &[&pct(quota.weekly_pct), &pct(quota.five_hour_pct)],
    )
}

/// What the activity log says of a message: never the key.
pub fn activity(msg: &BatchSettingsMsg) -> String {
    match msg {
        BatchSettingsMsg::KeyEdited(_) => "settings: Batch KeyEdited".to_owned(),
        BatchSettingsMsg::GeminiModelsListed { result, .. } => format!(
            "settings: Batch GeminiModelsListed {}",
            if result.is_ok() { "ok" } else { "failed" }
        ),
        other => {
            let text = format!("{other:?}");
            format!(
                "settings: Batch {}",
                text.chars().take(80).collect::<String>()
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_chosen_model_is_always_on_the_list() {
        let listed = vec![
            "gemini-4-neon-low".to_owned(),
            "gemini-4-carbon-medium".into(),
        ];
        assert_eq!(
            choices(listed.clone(), "gemini-4-carbon-medium"),
            (listed.clone(), 1)
        );
        let (with, at) = choices(listed, "gemini-4-hydrogen-high");
        assert_eq!(at, 0);
        assert_eq!(with[0], "gemini-4-hydrogen-high");
        assert_eq!(with.len(), 3);
        assert_eq!(
            choices(Vec::new(), "gemini-3.5-flash"),
            (vec!["gemini-3.5-flash".to_owned()], 0)
        );
    }

    #[test]
    fn only_gemini_models_are_offered() {
        let models: Vec<String> = [
            "gemini-3.5-flash",
            "gemini-embedding-001",
            "gemma-4-27b-it",
            "imagen-4.0-generate",
            "gemini-3.5-flash-preview-tts",
            "gemini-3.5-flash-image",
            "gemini-live-3.5-flash",
            "gemini-3.5-flash-native-audio-dialog",
            "gemini-aqa",
            "gemini-3.5-pro",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(gemini_only(&models), ["gemini-3.5-flash", "gemini-3.5-pro"]);
    }

    /// The key is never in the activity log, whatever is typed.
    #[test]
    fn the_key_is_never_in_the_log() {
        let line = activity(&BatchSettingsMsg::KeyEdited("AIzaSECRETVALUE".into()));
        assert!(!line.contains("SECRET"), "{line}");
        let outer = crate::panes::activity(&Msg::Settings(SettingsMsg::Batch(
            BatchSettingsMsg::KeyEdited("AIzaSECRETVALUE".into()),
        )))
        .expect("a line");
        assert!(!outer.line.contains("SECRET"), "{}", outer.line);
    }
}
