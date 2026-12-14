// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! The batch tabs: the strip of video jobs under the title bar, the
//! "Add videos" dialog, and the panel that stands in for the editor while
//! the chosen tab is still being made.
//!
//! The pane owns the process's one [`Supervisor`]. PAO has one window per
//! process (the `Shell` is installed once, in `main`), so the studio is the
//! owner that lives as long as the process does. Two PAO processes would
//! both read `batch.json` and start the same jobs, so the supervisor is
//! made only by the process that holds `<config>/batch/concat.lock`; any
//! other keeps asking, and takes the queue over once the first has gone
//! (a restart for a setting starts the new process while the old exits).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use concat_batch::job::{Gender, JobState, Source, Step};
use concat_batch::lang::LanguageProfile;
use concat_host::lock::{LockError, ProjectLock};
use slint::SharedString;

use crate::batch::{Supervisor, Tab};
use crate::i18n::{t, tf};
use crate::platform;
use crate::studio::{Models, Studio, sync};
use crate::ui::{App, BatchDialogData, BatchPanelData, BatchTabData};

/// How often a process without the queue asks for it again.
const RETRY_LOCK: Duration = Duration::from_secs(3);

/// The steps in the order the panel lists them.
pub const STEPS: [Step; 9] = [
    Step::Download,
    Step::Analyze,
    Step::Script,
    Step::Isolate,
    Step::Voice,
    Step::Build,
    Step::Verify,
    Step::Export,
    Step::Caption,
];

/// A tab's state as the window draws it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shown {
    /// Added, not started.
    Idle = 0,
    /// Started, waiting for a worker.
    Waiting = 1,
    Running = 2,
    NeedsSource = 3,
    Failed = 4,
    Cancelled = 5,
    NeedsReview = 6,
    Done = 7,
}

/// Everything that can happen to the batch tabs.
#[derive(Debug)]
pub enum BatchMsg {
    OpenDialog,
    CloseDialog,
    LinksEdited(String),
    ChooseFiles,
    /// Files picked or dropped on the dialog; only MP4s are kept.
    FilesAdded(Vec<PathBuf>),
    RemoveFile(usize),
    LanguageChanged(i32),
    GenderChanged(i32),
    PreviewDialogVoice,
    /// Add the dialog's videos as tabs, started or not.
    Add {
        start: bool,
    },
    /// A tab pressed: the selected one again puts the editor back.
    Select(String),
    /// The × on a tab; a running one asks first.
    Close(String),
    /// The close, confirmed.
    CloseConfirmed(String),
    Cancel(String),
    Start(String),
    TabLanguage(String, i32),
    TabGender(String, i32),
    PreviewTabVoice(String),
    /// The page source pasted for a tab whose link failed.
    /// A paste into the box: added to what the tab already holds.
    SourceEdited(String, String),
    /// The box's Clear: what the tab holds is thrown away.
    SourceCleared(String),
    UseSource(String),
    OpenFolder(String),
    /// Back to the editor: no tab chosen.
    Deselect,
    /// A closed tab brought back.
    Reopen(String),
}

/// The dialog's fields.
#[derive(Default)]
pub struct AddDialog {
    pub open: bool,
    links: String,
    files: Vec<PathBuf>,
    language: usize,
    gender: Option<Gender>,
    voice: Option<String>,
    error: String,
}

/// The batch tabs' state.
#[derive(Default)]
pub struct BatchPane {
    supervisor: Option<Supervisor>,
    _lock: Option<ProjectLock>,
    /// When the queue was last asked for, while another PAO has it.
    asked: Option<Instant>,
    /// Why this process has no queue: another PAO holds it, or its lock
    /// could not be taken. Empty once it has it.
    lock_note: String,
    languages: Vec<LanguageProfile>,
    languages_error: String,
    pub dialog: AddDialog,
    selected: Option<String>,
    /// The project that was open when the tab was chosen (or the tab's own,
    /// once opened): another opened or closed since unchooses the tab.
    selected_with: Option<String>,
    /// The chosen tab's facts read off its folder, so a publish reads no disk.
    info: Option<Info>,
    /// Page sources pasted, by tab.
    sources: HashMap<String, String>,
}

/// What a chosen tab's folder says: its export and how far it got.
struct Info {
    id: String,
    export: Option<String>,
    steps: i32,
    caption: Option<String>,
    script: String,
}

/// What a tick changed, and so what has to be redrawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Redraw {
    Nothing,
    Batch,
    All,
}

impl BatchPane {
    /// Applies one message.
    pub fn update(&mut self, msg: BatchMsg, studio: &mut Studio) {
        match msg {
            BatchMsg::OpenDialog => {
                self.ensure(studio);
                self.dialog.open = true;
                self.dialog.voice = studio.prefs.batch_voice.clone();
                self.dialog.error.clear();
            }
            BatchMsg::CloseDialog => {
                studio.stop_voice_preview();
                self.dialog = AddDialog::default();
            }
            BatchMsg::LinksEdited(text) => self.dialog.links = text,
            BatchMsg::ChooseFiles => {
                let filter = Some((t("batch.videoFiles"), &["mp4", "MP4"][..]));
                crate::host::pick_files_then(
                    t("batch.chooseFiles"),
                    filter,
                    |studio, _, _, paths| {
                        studio.handle(crate::panes::Msg::Batch(BatchMsg::FilesAdded(paths)));
                    },
                );
            }
            BatchMsg::FilesAdded(paths) => {
                for path in mp4s(paths) {
                    if !self.dialog.files.contains(&path) {
                        self.dialog.files.push(path);
                    }
                }
            }
            BatchMsg::RemoveFile(index) => {
                if index < self.dialog.files.len() {
                    self.dialog.files.remove(index);
                }
            }
            BatchMsg::LanguageChanged(index) => {
                if index >= 0 && (index as usize) < self.languages.len() {
                    self.dialog.language = index as usize;
                }
            }
            BatchMsg::GenderChanged(index) => {
                studio.stop_voice_preview();
                let picked = self
                    .dialog_presets()
                    .get(usize::try_from(index).unwrap_or(usize::MAX))
                    .map(|p| (p.key.clone(), p.gender));
                if let Some((key, gender)) = picked {
                    self.dialog.voice = Some(key);
                    self.dialog.gender = Some(gender);
                } else {
                    self.dialog.gender = Some(gender_of(index));
                }
            }
            BatchMsg::PreviewDialogVoice => {
                let presets = self.dialog_presets();
                let chosen = crate::panes::batch_settings::selected_voice_index(
                    presets,
                    self.dialog.voice.as_deref(),
                );
                if let Some(preset) = presets.get(chosen) {
                    studio.preview_voice_sample(&preset.key, &preset.sample);
                }
            }
            BatchMsg::Add { start } => self.add(start, studio),
            BatchMsg::Select(id) => self.select(id, studio),
            BatchMsg::Close(id) => {
                let running = self.tab(&id).is_some_and(|tab| {
                    matches!(tab.state, JobState::Running(_))
                        || (tab.started && tab.state == JobState::Queued)
                });
                if running {
                    let title = self
                        .tab(&id)
                        .map(|tab| tab.title.clone())
                        .unwrap_or_default();
                    studio.confirm = Some(crate::studio::Confirm::CloseBatchTab { id, title });
                } else {
                    self.close(&id);
                }
            }
            BatchMsg::CloseConfirmed(id) => self.close(&id),
            BatchMsg::Cancel(id) => {
                if let Some(supervisor) = &mut self.supervisor {
                    supervisor.cancel(&id);
                }
                self.refresh_info_of(&id);
            }
            BatchMsg::Start(id) => {
                if let Some(supervisor) = &mut self.supervisor {
                    supervisor.start(&id);
                }
                self.refresh_info_of(&id);
            }
            BatchMsg::TabLanguage(id, index) => {
                let gender = self.tab(&id).map(|tab| tab.gender);
                let profile = usize::try_from(index)
                    .ok()
                    .and_then(|i| self.languages.get(i));
                if let (Some(profile), Some(gender)) = (profile, gender)
                    && let Some(supervisor) = &mut self.supervisor
                {
                    supervisor.set_options(&id, &profile.id, gender);
                }
            }
            BatchMsg::TabGender(id, index) => {
                studio.stop_voice_preview();
                let language = self.tab(&id).map(|tab| tab.language.clone());
                let preset = language
                    .as_deref()
                    .and_then(|lang| self.presets_for(lang).get(usize::try_from(index).ok()?))
                    .cloned();
                if let Some(supervisor) = &mut self.supervisor {
                    if let Some(preset) = preset {
                        supervisor.set_voice(&id, Some(preset.key), preset.gender);
                    } else if let Some(language) = language {
                        supervisor.set_options(&id, &language, gender_of(index));
                    }
                }
            }
            BatchMsg::PreviewTabVoice(id) => {
                if let Some(tab) = self.tab(&id) {
                    let presets = self.presets_for(&tab.language);
                    let chosen = crate::panes::batch_settings::selected_voice_index(
                        presets,
                        tab.voice.as_deref(),
                    );
                    if let Some(preset) = presets.get(chosen) {
                        studio.preview_voice_sample(&preset.key, &preset.sample);
                    }
                }
            }
            // The box keeps no text: each paste arrives once, as it was
            // pasted, and is added to the rest.
            BatchMsg::SourceEdited(id, chunk) => append_source(&mut self.sources, id, &chunk),
            BatchMsg::SourceCleared(id) => {
                self.sources.remove(&id);
            }
            BatchMsg::UseSource(id) => {
                let html = self.sources.get(&id).cloned().unwrap_or_default();
                let Some(supervisor) = &mut self.supervisor else {
                    return;
                };
                match supervisor.retry_with_source(&id, &html) {
                    Ok(()) => {
                        self.sources.remove(&id);
                        self.refresh_info_of(&id);
                    }
                    Err(error) => {
                        log::warn!("batch: tab {id}: the page source was not used: {error}");
                        studio.notify(&tf("batch.sourceRefused", &[&error]), true);
                    }
                }
            }
            BatchMsg::OpenFolder(id) => {
                let Some(tab) = self.tab(&id) else {
                    return;
                };
                let export = match &self.info {
                    Some(info) if info.id == id => info.export.clone(),
                    _ => export_path(&tab.project_dir),
                };
                let target =
                    export.unwrap_or_else(|| tab.project_dir.to_string_lossy().into_owned());
                if let Err(error) = platform::reveal(&target) {
                    studio.notify(&tf("batch.couldNotOpenFolder", &[&error]), true);
                }
            }
            BatchMsg::Deselect => self.unselect(),
            BatchMsg::Reopen(id) => {
                if let Some(supervisor) = &mut self.supervisor
                    && supervisor.reopen(&id)
                {
                    log::info!("batch: tab {id} reopened");
                }
            }
        }
    }

    fn unselect(&mut self) {
        self.selected = None;
        self.selected_with = None;
        self.info = None;
    }

    /// Reads the chosen tab's folder again: on choosing it and when its
    /// state changes, never on a publish.
    fn refresh_info(&mut self) {
        self.info = self
            .selected
            .as_deref()
            .and_then(|id| self.tab(id))
            .map(|tab| Info {
                id: tab.id.clone(),
                export: export_path(&tab.project_dir),
                steps: steps_done(&tab.project_dir),
                caption: read_caption(&tab.project_dir),
                script: read_script_summary(&tab.project_dir),
            });
    }

    /// [`Self::refresh_info`] when `id` is the chosen tab: its state was
    /// just changed from here, not by a tick.
    fn refresh_info_of(&mut self, id: &str) {
        if self.selected.as_deref() == Some(id) {
            self.refresh_info();
        }
    }

    /// The open project's folder, as the studio has it.
    fn open_project(studio: &Studio) -> Option<String> {
        studio.session.as_ref().map(|s| s.path().to_owned())
    }

    /// Settings › Batch changed: jobs added or started from now on follow
    /// the preferences as they are.
    pub fn apply_prefs(&mut self, prefs: &crate::prefs::Preferences) {
        if let Some(supervisor) = &mut self.supervisor {
            supervisor.apply_settings(crate::batch::JobSettings::from_prefs(prefs));
        }
    }

    /// One turn of the timer: the supervisor's tick, and the project of a
    /// tab that finished while it was the one shown opened in the editor.
    pub fn tick(&mut self, studio: &mut Studio) -> Redraw {
        let mut redraw = if self.ensure(studio) {
            Redraw::Batch
        } else {
            Redraw::Nothing
        };
        // Another project opened, or this one closed, since the tab was
        // chosen: the tab is no longer what the window shows.
        if self.selected.is_some() && Self::open_project(studio) != self.selected_with {
            self.unselect();
            redraw = Redraw::Batch;
        }
        let Some(supervisor) = &mut self.supervisor else {
            return redraw;
        };
        let changes = supervisor.tick();
        if changes.is_empty() {
            return redraw;
        }
        let selected_changed = self
            .selected
            .as_ref()
            .is_some_and(|id| changes.iter().any(|c| &c.id == id));
        if selected_changed {
            self.refresh_info();
            if let Some(id) = self.selected.clone()
                && self.tab(&id).is_some_and(finished)
            {
                self.open(&id, studio);
                return Redraw::All;
            }
        }
        Redraw::Batch
    }

    /// Makes the supervisor, when this process can hold the queue. True
    /// when it was made just now.
    fn ensure(&mut self, studio: &mut Studio) -> bool {
        if self.supervisor.is_some() || self.asked.is_some_and(|asked| asked.elapsed() < RETRY_LOCK)
        {
            return false;
        }
        self.asked = Some(Instant::now());
        let dirs = &studio.host.dirs;
        let folder = dirs.config.join("batch");
        let _ = std::fs::create_dir_all(&folder);
        match ProjectLock::acquire(&folder, "window") {
            Ok(lock) => {
                self._lock = Some(lock);
                self.lock_note.clear();
            }
            Err(error) => {
                let note = match &error {
                    LockError::Held(_) => t("batch.heldElsewhere"),
                    LockError::Io(why) => tf("batch.queueLockFailed", &[why]),
                };
                if self.lock_note != note {
                    log::info!("batch: the queue could not be taken ({error}); asking again");
                }
                self.lock_note = note;
                return false;
            }
        }
        match concat_batch::lang::load(&dirs.config) {
            Ok(languages) => self.languages = languages,
            Err(error) => {
                log::warn!("batch: the language profiles did not read: {error}");
                self.languages_error = error;
            }
        }
        let supervisor = Supervisor::load(dirs);
        log::info!("batch: {} tab(s) loaded", supervisor.tabs().len());
        self.supervisor = Some(supervisor);
        true
    }

    fn tabs(&self) -> &[Tab] {
        self.supervisor
            .as_ref()
            .map(|s| s.tabs())
            .unwrap_or_default()
    }

    fn tab(&self, id: &str) -> Option<&Tab> {
        self.tabs().iter().find(|tab| tab.id == id)
    }

    fn add(&mut self, start: bool, studio: &mut Studio) {
        let (links, bad) = parse_links(&self.dialog.links);
        if let Some(line) = bad.first() {
            self.dialog.error = tf("batch.notALink", &[line]);
            return;
        }
        let mut sources: Vec<Source> = links.into_iter().map(Source::Url).collect();
        sources.extend(self.dialog.files.iter().cloned().map(Source::File));
        if sources.is_empty() {
            self.dialog.error = t("batch.nothingToAdd");
            return;
        }
        let Some(profile) = self.languages.get(self.dialog.language) else {
            self.dialog.error = t("batch.noLanguages");
            return;
        };
        let language = profile.id.clone();
        let presets = profile.voices.clone();
        let voice = self
            .dialog
            .voice
            .clone()
            .or_else(|| studio.prefs.batch_voice.clone())
            .or_else(|| presets.first().map(|p| p.key.clone()));
        let gender = voice
            .as_deref()
            .and_then(|k| presets.iter().find(|p| p.key == k))
            .map(|p| p.gender)
            .or(self.dialog.gender)
            .unwrap_or(Gender::Female);
        let Some(supervisor) = &mut self.supervisor else {
            self.dialog.error = self.lock_note.clone();
            return;
        };
        studio.stop_voice_preview();
        let count = sources.len();
        let ids = supervisor.add(sources, &language, gender, start);
        if let Some(key) = voice {
            for id in &ids {
                supervisor.set_voice(id, Some(key.clone()), gender);
            }
        }
        log::info!("batch: {count} video(s) added, started: {start}");
        self.dialog = AddDialog::default();
        if start && let Some(first) = ids.into_iter().next() {
            self.select(first, studio);
        }
    }

    fn select(&mut self, id: String, studio: &mut Studio) {
        if self.selected.as_deref() == Some(id.as_str()) {
            self.unselect();
            return;
        }
        let Some(tab) = self.tab(&id) else {
            return;
        };
        let done = finished(tab);
        self.selected = Some(id.clone());
        self.selected_with = Self::open_project(studio);
        self.refresh_info();
        if done {
            self.open(&id, studio);
        }
    }

    /// Opens a finished tab's project in the editor, as Recents does.
    fn open(&mut self, id: &str, studio: &mut Studio) {
        let Some(path) = self
            .tab(id)
            .map(|tab| tab.project_dir.to_string_lossy().into_owned())
        else {
            return;
        };
        if let Err(error) = studio.open_project_at(&path) {
            studio.notify(&error, true);
            self.unselect();
            return;
        }
        self.selected_with = Self::open_project(studio);
    }

    fn close(&mut self, id: &str) {
        if let Some(supervisor) = &mut self.supervisor {
            supervisor.close(id);
        }
        self.sources.remove(id);
        if self.selected.as_deref() == Some(id) {
            self.unselect();
        }
    }

    fn dialog_presets(&self) -> &[concat_batch::lang::VoicePreset] {
        self.languages
            .get(self.dialog.language)
            .map(|p| p.voices.as_slice())
            .unwrap_or(&[])
    }

    fn presets_for(&self, language_id: &str) -> &[concat_batch::lang::VoicePreset] {
        self.languages
            .iter()
            .find(|p| p.id == language_id)
            .or_else(|| self.languages.first())
            .map(|p| p.voices.as_slice())
            .unwrap_or(&[])
    }

    /// Puts the tabs, the dialog and the panel on the window.
    /// `open` is the folder of the project open in the editor, if any.
    pub fn publish(
        &self,
        open: Option<&str>,
        previewing: Option<&str>,
        app: &App,
        models: &Models,
    ) {
        sync(
            &models.batch_languages,
            self.languages
                .iter()
                .map(|p| SharedString::from(p.label.as_str()))
                .collect(),
        );
        let locale = crate::i18n::current();
        let active_presets = if self.dialog.open {
            self.dialog_presets()
        } else if let Some(tab) = self.selected.as_deref().and_then(|id| self.tab(id)) {
            self.presets_for(&tab.language)
        } else {
            self.dialog_presets()
        };
        sync(
            &models.batch_voices,
            active_presets
                .iter()
                .map(|p| SharedString::from(p.display_name(&locale)))
                .collect(),
        );
        sync(
            &models.batch_tabs,
            self.tabs()
                .iter()
                .map(|tab| BatchTabData {
                    id: tab.id.as_str().into(),
                    title: tab.title.as_str().into(),
                    state: shown(tab) as i32,
                    step: step_of(&tab.state),
                    fraction: tab.step_fraction,
                    selected: self.selected.as_deref() == Some(tab.id.as_str()),
                })
                .collect(),
        );
        sync(
            &models.batch_closed,
            self.supervisor
                .as_ref()
                .map(|s| s.closed_tabs())
                .unwrap_or_default()
                .iter()
                .rev()
                .map(|tab| BatchTabData {
                    id: tab.id.as_str().into(),
                    title: tab.title.as_str().into(),
                    state: shown(tab) as i32,
                    step: step_of(&tab.state),
                    fraction: tab.step_fraction,
                    selected: false,
                })
                .collect(),
        );
        sync(
            &models.batch_files,
            self.dialog
                .files
                .iter()
                .map(|path| {
                    path.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                        .into()
                })
                .collect(),
        );
        let note = if self.lock_note.is_empty() {
            self.languages_error.clone()
        } else {
            self.lock_note.clone()
        };
        let dialog_presets = self.dialog_presets();
        let dialog_voice_idx = crate::panes::batch_settings::selected_voice_index(
            dialog_presets,
            self.dialog.voice.as_deref(),
        );
        let dialog_previewing = dialog_presets
            .get(dialog_voice_idx)
            .is_some_and(|p| previewing == Some(p.key.as_str()));
        let dialog = BatchDialogData {
            open: self.dialog.open,
            links: self.dialog.links.as_str().into(),
            language: self.dialog.language as i32,
            gender: dialog_voice_idx as i32,
            voice_previewing: dialog_previewing,
            error: self.dialog.error.as_str().into(),
            note: note.into(),
            can_add: self.supervisor.is_some() && !self.languages.is_empty(),
        };
        if app.get_batch_dialog() != dialog {
            app.set_batch_dialog(dialog);
        }
        let tab = self.selected.as_deref().and_then(|id| self.tab(id));
        let review = match tab.map(|tab| &tab.state) {
            Some(JobState::NeedsReview(items)) => items
                .iter()
                .map(|item| SharedString::from(item.as_str()))
                .collect(),
            _ => Vec::new(),
        };
        sync(&models.batch_review, review);
        let panel = tab
            .map(|tab| self.panel(tab, open, previewing))
            .unwrap_or_default();
        if app.get_batch_panel() != panel {
            app.set_batch_panel(panel);
        }
    }

    fn panel(&self, tab: &Tab, open: Option<&str>, previewing: Option<&str>) -> BatchPanelData {
        let state = shown(tab);
        let done = matches!(state, Shown::Done | Shown::NeedsReview);
        // The strip speaks of the project in the editor: only when that is
        // this tab's.
        let here = open.is_some_and(|open| {
            crate::studio::same_folder(open, &tab.project_dir.to_string_lossy())
        });
        let info = self.info.as_ref().filter(|info| info.id == tab.id);
        let (source, view) = match &tab.source {
            Source::Url(url) => (url.clone(), view_source(url)),
            Source::File(path) => (path.to_string_lossy().into_owned(), String::new()),
        };
        let pasted = self.sources.get(&tab.id).map_or(0, String::len);
        BatchPanelData {
            shown: !done,
            strip: done && here,
            id: tab.id.as_str().into(),
            title: tab.title.as_str().into(),
            source: source.into(),
            view_source: view.into(),
            state: state as i32,
            step: match tab.state {
                JobState::Running(_) | JobState::Done | JobState::NeedsReview(_) => {
                    step_of(&tab.state)
                }
                // Where a stopped job got to: the first step whose file is
                // not there yet.
                _ => info.map_or(-1, |info| info.steps),
            },
            fraction: tab.step_fraction,
            message: match &tab.state {
                JobState::Failed(message) => crate::messages::localize(message).into(),
                _ => SharedString::default(),
            },
            language: self
                .languages
                .iter()
                .position(|p| p.id == tab.language)
                .map_or(-1, |i| i as i32),
            gender: {
                let presets = self.presets_for(&tab.language);
                crate::panes::batch_settings::selected_voice_index(presets, tab.voice.as_deref())
                    as i32
            },
            voice_previewing: {
                let presets = self.presets_for(&tab.language);
                let idx = crate::panes::batch_settings::selected_voice_index(
                    presets,
                    tab.voice.as_deref(),
                );
                presets
                    .get(idx)
                    .is_some_and(|p| previewing == Some(p.key.as_str()))
            },
            editable: tab.state == JobState::Queued,
            pasted: if pasted == 0 {
                SharedString::default()
            } else {
                tf("batch.sourcePasted", &[&format_size(pasted)]).into()
            },
            export_path: info
                .and_then(|info| info.export.clone())
                .unwrap_or_default()
                .into(),
            caption: info
                .and_then(|info| info.caption.clone())
                .or_else(|| tab.caption.clone())
                .unwrap_or_default()
                .into(),
            script: info
                .map(|info| info.script.clone())
                .unwrap_or_default()
                .into(),
        }
    }
}

fn read_caption(project_dir: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(project_dir.join("batch").join(Step::Caption.file()))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn read_script_summary(project_dir: &std::path::Path) -> String {
    let Ok(raw) = std::fs::read_to_string(project_dir.join("batch").join(Step::Script.file()))
    else {
        return String::new();
    };
    let Ok(script) = serde_json::from_str::<concat_batch::script::Script>(&raw) else {
        return String::new();
    };
    let mut out = Vec::new();
    if !script.voice.is_empty() {
        out.push("VOICE:".to_owned());
        for (i, line) in script.voice.iter().enumerate() {
            out.push(format!("{}. {}", i + 1, line.text.trim()));
            if let Some(vi) = line.vi.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                out.push(format!("   → {vi}"));
            }
        }
    }
    if !script.texts.is_empty() {
        if !out.is_empty() {
            out.push(String::new());
        }
        out.push("TEXT:".to_owned());
        for (i, line) in script.texts.iter().enumerate() {
            out.push(format!("{}. {}", i + 1, line.text.trim()));
        }
    }
    out.join("\n")
}

/// [`BatchPane::tick`] on the studio's pane.
pub fn tick(studio: &mut Studio) -> Redraw {
    let mut pane = std::mem::take(&mut studio.batch);
    let redraw = pane.tick(studio);
    studio.batch = pane;
    redraw
}

/// What the activity log says of a message: never what was typed.
pub fn activity(msg: &BatchMsg) -> Option<(log::Level, String)> {
    let line = match msg {
        BatchMsg::LinksEdited(_) | BatchMsg::SourceEdited(..) => return None,
        BatchMsg::FilesAdded(paths) => format!("batch: {} file(s) offered", paths.len()),
        BatchMsg::Add { start } => format!("batch: add, start {start}"),
        other => {
            let text = format!("{other:?}");
            format!("batch: {}", text.chars().take(80).collect::<String>())
        }
    };
    Some((log::Level::Debug, line))
}

fn finished(tab: &Tab) -> bool {
    matches!(tab.state, JobState::Done | JobState::NeedsReview(_))
}

/// How the window draws a tab's state.
pub fn shown(tab: &Tab) -> Shown {
    match &tab.state {
        JobState::Queued if tab.started => Shown::Waiting,
        JobState::Queued => Shown::Idle,
        JobState::Running(_) => Shown::Running,
        JobState::NeedsSource => Shown::NeedsSource,
        JobState::Failed(_) => Shown::Failed,
        JobState::Cancelled => Shown::Cancelled,
        JobState::NeedsReview(_) => Shown::NeedsReview,
        JobState::Done => Shown::Done,
    }
}

/// The running step's place in [`STEPS`]; past the last when finished,
/// -1 when nothing ran yet.
pub fn step_of(state: &JobState) -> i32 {
    match state {
        JobState::Running(step) => STEPS
            .iter()
            .position(|s| s == step)
            .map_or(-1, |i| i as i32),
        JobState::Done | JobState::NeedsReview(_) => STEPS.len() as i32,
        _ => -1,
    }
}

fn gender_of(index: i32) -> Gender {
    if index == 0 {
        Gender::Male
    } else {
        Gender::Female
    }
}

/// The links in the dialog's text, one a line, and the lines that are not
/// links. A link written without its scheme gets `https://`; blank lines
/// and repeats are skipped.
pub fn parse_links(text: &str) -> (Vec<String>, Vec<String>) {
    let mut links: Vec<String> = Vec::new();
    let mut bad = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let lower = line.to_ascii_lowercase();
        let link = if lower.starts_with("https://") || lower.starts_with("http://") {
            line.to_owned()
        } else if !line.contains(char::is_whitespace)
            && !line.contains("://")
            && line
                .split('/')
                .next()
                .is_some_and(|host| host.contains('.'))
        {
            format!("https://{line}")
        } else {
            bad.push(line.to_owned());
            continue;
        };
        if !links.contains(&link) {
            links.push(link);
        }
    }
    (links, bad)
}

/// The MP4 files among `paths`.
pub fn mp4s(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths
        .into_iter()
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case("mp4"))
        })
        .collect()
}

/// The address that shows a page's source in a browser.
pub fn view_source(url: &str) -> String {
    format!("view-source:{url}")
}

/// How many steps of a job left their file: the place of the first that
/// did not.
pub fn steps_done(project_dir: &Path) -> i32 {
    let folder = project_dir.join("batch");
    STEPS
        .iter()
        .position(|step| !folder.join(step.file()).exists())
        .unwrap_or(STEPS.len()) as i32
}

/// The exported video a job wrote, as its `export.done` names it.
pub fn export_path(project_dir: &Path) -> Option<String> {
    let marker = project_dir.join("batch").join(Step::Export.file());
    let text = std::fs::read_to_string(marker).ok()?;
    let path = text.trim();
    (!path.is_empty()).then(|| path.to_owned())
}

fn format_size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
}

/// Adds one paste to what tab `id` holds.
fn append_source(sources: &mut HashMap<String, String>, id: String, chunk: &str) {
    if !chunk.is_empty() {
        sources.entry(id).or_default().push_str(chunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pastes_add_up_and_the_link_is_still_found() {
        let mut sources = HashMap::new();
        let first = r#"<script>{"browser_native_hd_url":"https:\/\/video.xx.fbcdn"#;
        let second = r#".net\/v\/a.mp4?x=1","other":1}</script>"#;
        append_source(&mut sources, "t".into(), first);
        append_source(&mut sources, "t".into(), "");
        append_source(&mut sources, "t".into(), second);
        let held = &sources["t"];
        assert_eq!(held, &format!("{first}{second}"));
        assert_eq!(
            concat_batch::download::video_urls_in_source(held),
            ["https://video.xx.fbcdn.net/v/a.mp4?x=1"]
        );
        assert!(!sources.contains_key("u"));
    }

    #[test]
    fn links_are_one_a_line() {
        let text = "  https://www.facebook.com/reel/1 \n\nfb.watch/abc\nhttps://www.facebook.com/reel/1\nhello there\nHTTP://x.com/v";
        let (links, bad) = parse_links(text);
        assert_eq!(
            links,
            [
                "https://www.facebook.com/reel/1",
                "https://fb.watch/abc",
                "HTTP://x.com/v"
            ]
        );
        assert_eq!(bad, ["hello there"]);
        assert_eq!(parse_links("ftp://a.b/c").1, ["ftp://a.b/c"]);
    }

    #[test]
    fn only_mp4_files_are_kept() {
        let dir = std::env::temp_dir().join(format!("pao-batch-pane-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.MP4");
        let b = dir.join("b.mov");
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"x").unwrap();
        let kept = mp4s(vec![a.clone(), b, dir.join("gone.mp4"), dir.clone()]);
        assert_eq!(kept, [a]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn tab(state: JobState, started: bool) -> Tab {
        Tab {
            id: "t".into(),
            title: "t".into(),
            source: Source::Url("https://fb.watch/x".into()),
            language: "ph".into(),
            gender: Gender::Female,
            project_dir: "p".into(),
            state,
            step_fraction: 0.0,
            caption: None,
            started,
            voice: None,
        }
    }

    #[test]
    fn states_and_steps_as_drawn() {
        assert_eq!(shown(&tab(JobState::Queued, false)), Shown::Idle);
        assert_eq!(shown(&tab(JobState::Queued, true)), Shown::Waiting);
        assert_eq!(
            shown(&tab(JobState::Failed("x".into()), true)),
            Shown::Failed
        );
        assert_eq!(step_of(&JobState::Running(Step::Download)), 0);
        assert_eq!(step_of(&JobState::Running(Step::Caption)), 8);
        assert_eq!(step_of(&JobState::Done), 9);
        assert_eq!(step_of(&JobState::Queued), -1);
    }

    #[test]
    fn export_path_is_read_from_the_marker() {
        let dir = std::env::temp_dir().join(format!("pao-batch-export-{}", std::process::id()));
        assert_eq!(export_path(&dir), None);
        assert_eq!(steps_done(&dir), 0);
        std::fs::create_dir_all(dir.join("batch")).unwrap();
        std::fs::write(dir.join("batch/source.mp4"), "").unwrap();
        std::fs::write(dir.join("batch/script.json"), "").unwrap();
        assert_eq!(steps_done(&dir), 1);
        std::fs::write(dir.join("batch/export.done"), "C:/out/a-ph.mp4\n").unwrap();
        assert_eq!(export_path(&dir).as_deref(), Some("C:/out/a-ph.mp4"));
        assert_eq!(
            view_source("https://fb.watch/x"),
            "view-source:https://fb.watch/x"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
