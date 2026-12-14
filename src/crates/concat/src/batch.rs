// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! The batch supervisor, in the window's process: a queue of video tabs,
//! at most `concurrency` workers (`PAO --batch-job <job.json>`, see
//! `batch_worker`) running at once - one unless the settings ask for
//! more - their progress lines read back through
//! one reader thread each, and the lot kept in `<config>/batch.json` so a
//! restart picks the queue up where it was.
//!
//! The supervisor is polled: the window calls [`Supervisor::tick`] on a
//! timer and redraws the tabs it reports as changed. Nothing here deletes a
//! project's files.

use std::collections::HashMap;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use concat_batch::download;
use concat_batch::job::{
    AiBackend, DEFAULT_AGY_MODEL, DEFAULT_GEMINI_MODEL, Gender, JobSpec, JobState, Progress,
    Source, Step,
};
use concat_host::AppDirs;
use serde::{Deserialize, Serialize};

use crate::prefs::Preferences;

/// The state file, in the config folder.
const FILE: &str = "batch.json";
/// Workers at once when the settings name no number: one, so the queue
/// runs a video at a time and hands each back as it is done.
const DEFAULT_CONCURRENCY: usize = 1;
/// The most workers the settings may ask for.
pub const MAX_CONCURRENCY: usize = 6;
/// The longest `batch.json` goes without progress it has not saved.
const PROGRESS_SAVE_EVERY: Duration = Duration::from_secs(2);
/// The environment variable that names a program to run in place of this
/// executable as the worker; the tests' fake worker.
const WORKER_VARIABLE: &str = "CONCAT_BATCH_WORKER";
/// `CREATE_NO_WINDOW`: a worker is a console-less child of a GUI process.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn started_by_default() -> bool {
    true
}

/// One video tab.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tab {
    /// Job id, also the worker's identity.
    pub id: String,
    /// What the tab is called, and its folder is named after.
    pub title: String,
    /// Where the video comes from.
    pub source: Source,
    /// A language profile id.
    pub language: String,
    /// Which of the profile's voices reads the script.
    pub gender: Gender,
    /// The folder the job works in.
    pub project_dir: PathBuf,
    /// Where the job stands.
    pub state: JobState,
    /// How far through the running step, 0 to 1.
    #[serde(default)]
    pub step_fraction: f32,
    /// The sales caption, once written.
    #[serde(default)]
    pub caption: Option<String>,
    /// Whether the person has started the tab. A tab added without
    /// starting waits `Queued` and no worker is given to it.
    #[serde(default = "started_by_default")]
    pub started: bool,
    /// Optional voice preset key (e.g. `"lyn-en"`, `"boy-en"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,
}

/// A tab whose state, progress or caption changed in a tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabChange {
    /// The tab's id.
    pub id: String,
}

/// `batch.json`.
#[derive(Serialize, Deserialize, Default)]
struct Saved {
    tabs: Vec<Tab>,
    /// Tabs closed from the bar, oldest first; their files are untouched.
    #[serde(default)]
    closed: Vec<Tab>,
}

/// The most closed tabs kept for reopening.
const MAX_CLOSED: usize = 50;

/// What the reader threads and fetch threads tell the supervisor.
enum Event {
    Progress {
        id: String,
        serial: u64,
        progress: Progress,
    },
    Fetched {
        id: String,
        serial: u64,
        result: Result<String, String>,
    },
}

/// A running worker process.
struct Worker {
    child: Child,
    serial: u64,
    /// The write end of the worker's standard input, kept open for as long
    /// as this window lives: the worker cancels itself when it closes.
    _stdin: Option<std::process::ChildStdin>,
    pid_file: PathBuf,
}

/// A page-source download under way.
struct Fetch {
    serial: u64,
    cancel: Arc<AtomicBool>,
}

/// What the settings say jobs run with, read when a job is added or
/// started.
#[derive(Debug, Clone, PartialEq)]
pub struct JobSettings {
    /// The folder new tabs' projects are made in.
    pub root: PathBuf,
    /// Workers at once.
    pub concurrency: usize,
    /// Which AI the jobs ask.
    pub ai_backend: AiBackend,
    /// The Gemini API model.
    pub gemini_model: String,
    /// The Antigravity model.
    pub agy_model: String,
    /// Whether the jobs re-check their covers with the AI (a draft export
    /// and one more answer); off unless the settings turn it on.
    pub verify: bool,
    /// Whether the jobs read every voice line in one take; off unless the
    /// settings turn it on.
    pub voice_single_take: bool,
    /// Whether the jobs rewrite claims for Facebook ad policy; off unless the
    /// settings turn it on.
    pub ad_safe: bool,
    /// Default voice preset key copied into new jobs, or `None` for legacy.
    pub voice: Option<String>,
}

impl JobSettings {
    /// The settings as the preferences hold them, with their defaults.
    pub fn from_prefs(prefs: &Preferences) -> JobSettings {
        let named = |model: &Option<String>, default: &str| {
            model
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .unwrap_or(default)
                .to_owned()
        };
        let ai_backend = prefs.ai_backend.unwrap_or_default();
        JobSettings {
            root: prefs.batch_dir.clone().unwrap_or_else(default_root),
            concurrency: prefs
                .batch_concurrency
                .map_or(default_concurrency(), usize::from)
                .clamp(1, MAX_CONCURRENCY),
            ai_backend,
            gemini_model: named(&prefs.gemini_model, DEFAULT_GEMINI_MODEL),
            agy_model: named(&prefs.agy_model, DEFAULT_AGY_MODEL),
            verify: prefs.batch_verify(),
            voice_single_take: prefs.batch_single_take,
            ad_safe: prefs.batch_ad_safe,
            voice: prefs
                .batch_voice
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned),
        }
    }
}

/// Workers at once when the settings name no number: one, whichever AI
/// answers.
pub fn default_concurrency() -> usize {
    DEFAULT_CONCURRENCY
}

/// The queue and its workers.
pub struct Supervisor {
    config: PathBuf,
    settings: JobSettings,
    worker_program: Option<PathBuf>,
    /// Arguments in place of `--batch-job <job.json>`; the tests' sleeper.
    worker_args: Option<Vec<std::ffi::OsString>>,
    tabs: Vec<Tab>,
    /// Tabs closed from the bar, oldest first.
    closed: Vec<Tab>,
    workers: HashMap<String, Worker>,
    fetches: HashMap<String, Fetch>,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    serial: u64,
    /// Progress that is not yet in `batch.json`.
    dirty: bool,
    last_save: Instant,
}

impl Supervisor {
    /// Reads `<config>/batch.json` and the settings. Tabs found `Running`
    /// become `Queued`, so they resume where their marker files say.
    pub fn load(dirs: &AppDirs) -> Supervisor {
        let settings = JobSettings::from_prefs(&Preferences::load(dirs));
        Supervisor::with(dirs.config.clone(), settings)
    }

    fn with(config: PathBuf, settings: JobSettings) -> Supervisor {
        let (mut tabs, closed) = match std::fs::read(config.join(FILE)) {
            Ok(bytes) => serde_json::from_slice::<Saved>(&bytes)
                .map(|s| (s.tabs, s.closed))
                .unwrap_or_else(|e| {
                    // Kept for the person to look at, not written over.
                    let bad = config.join(format!("{FILE}.bad"));
                    log::warn!(
                        "batch: {FILE} did not read ({e}); kept as {}",
                        bad.display()
                    );
                    let _ = std::fs::rename(config.join(FILE), bad);
                    (Vec::new(), Vec::new())
                }),
            Err(_) => (Vec::new(), Vec::new()),
        };
        for tab in &mut tabs {
            if matches!(tab.state, JobState::Running(_)) {
                tab.state = JobState::Queued;
            }
        }
        let (tx, rx) = channel();
        Supervisor {
            config,
            settings,
            worker_program: std::env::var_os(WORKER_VARIABLE).map(PathBuf::from),
            worker_args: None,
            tabs,
            closed,
            workers: HashMap::new(),
            fetches: HashMap::new(),
            tx,
            rx,
            serial: 0,
            dirty: false,
            last_save: Instant::now(),
        }
    }

    /// Takes the settings as they are now: new tabs, and jobs started from
    /// here on, follow them; running workers keep what they started with.
    pub fn apply_settings(&mut self, settings: JobSettings) {
        if settings != self.settings {
            log::info!(
                "batch: settings now {:?}, {} at once",
                settings.ai_backend,
                settings.concurrency
            );
            self.settings = settings;
        }
    }

    /// The tabs, in the order they were added.
    pub fn tabs(&self) -> &[Tab] {
        &self.tabs
    }

    /// Adds one tab per source and returns their ids. With `start` they
    /// are handed to workers as slots free up.
    pub fn add(
        &mut self,
        sources: Vec<Source>,
        language: &str,
        gender: Gender,
        start: bool,
    ) -> Vec<String> {
        let mut ids = Vec::new();
        for source in sources {
            let title = title_of(&source);
            let taken = |path: &Path| {
                path.exists()
                    || self
                        .tabs
                        .iter()
                        .chain(&self.closed)
                        .any(|t| t.project_dir == path)
            };
            let project_dir = project_dir_for(&self.settings.root, &title, &taken);
            self.serial += 1;
            let id = format!("{:x}-{:x}", unix_millis(), self.serial);
            self.tabs.push(Tab {
                id: id.clone(),
                title,
                source,
                language: language.to_owned(),
                gender,
                project_dir,
                state: JobState::Queued,
                step_fraction: 0.0,
                caption: None,
                started: start,
                voice: self.settings.voice.clone(),
            });
            ids.push(id);
        }
        self.save();
        ids
    }

    /// Lets the tab have a worker: a tab that was only added, or one that
    /// stopped, goes to the queue. A running or finished tab is left alone.
    pub fn start(&mut self, id: &str) {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) else {
            return;
        };
        match tab.state {
            JobState::Queued => tab.started = true,
            JobState::NeedsSource | JobState::Failed(_) | JobState::Cancelled => {
                tab.started = true;
                tab.state = JobState::Queued;
                tab.step_fraction = 0.0;
            }
            _ => return,
        }
        self.save();
    }

    /// Changes the language and voice of a tab still waiting in the queue.
    /// Refused (false) once a worker has it, or for no such tab.
    pub fn set_options(&mut self, id: &str, language: &str, gender: Gender) -> bool {
        if self.workers.contains_key(id) || self.fetches.contains_key(id) {
            return false;
        }
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|t| t.id == id && t.state == JobState::Queued)
        else {
            return false;
        };
        tab.language = language.to_owned();
        tab.gender = gender;
        self.save();
        true
    }

    /// Changes the voice preset (and matching gender) of a queued tab.
    pub fn set_voice(&mut self, id: &str, voice: Option<String>, gender: Gender) -> bool {
        if self.workers.contains_key(id) || self.fetches.contains_key(id) {
            return false;
        }
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|t| t.id == id && t.state == JobState::Queued)
        else {
            return false;
        };
        tab.voice = voice;
        tab.gender = gender;
        self.save();
        true
    }

    /// Stops the tab's worker (and what it started) and marks it
    /// `Cancelled`. A tab that already finished is left as it is.
    pub fn cancel(&mut self, id: &str) {
        self.stop_work(id);
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) else {
            return;
        };
        if matches!(tab.state, JobState::Queued | JobState::Running(_)) {
            tab.state = JobState::Cancelled;
            self.save();
        }
    }

    /// Drops the tab from the bar and kills its worker. Its files stay on
    /// disk, and it is kept among the closed tabs to be reopened.
    pub fn close(&mut self, id: &str) {
        self.stop_work(id);
        if let Some(index) = self.tabs.iter().position(|t| t.id == id) {
            let mut tab = self.tabs.remove(index);
            // Nothing runs for a closed tab; reopened, it waits for Start.
            if matches!(tab.state, JobState::Running(_) | JobState::Queued) {
                tab.state = JobState::Queued;
                tab.started = false;
                tab.step_fraction = 0.0;
            }
            self.closed.push(tab);
            if self.closed.len() > MAX_CLOSED {
                self.closed.remove(0);
            }
        }
        self.save();
    }

    /// The tabs closed from the bar, oldest first.
    pub fn closed_tabs(&self) -> &[Tab] {
        &self.closed
    }

    /// Puts a closed tab back on the bar, as it was when closed (a running
    /// one waits, queued, for Start). False when no closed tab has that id.
    pub fn reopen(&mut self, id: &str) -> bool {
        let Some(index) = self.closed.iter().position(|t| t.id == id) else {
            return false;
        };
        let tab = self.closed.remove(index);
        self.tabs.push(tab);
        self.save();
        true
    }

    /// For a tab whose link needs the page's source: takes the first
    /// video link in `html`, downloads it on a background thread into the
    /// job's `source.mp4` (the worker skips its Download step when that
    /// exists), and requeues the tab with `Source::Url(first)`.
    pub fn retry_with_source(&mut self, id: &str, html: &str) -> Result<(), String> {
        let tab = self
            .tabs
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or("no such tab")?;
        if tab.state != JobState::NeedsSource
            || self.workers.contains_key(id)
            || self.fetches.contains_key(id)
        {
            return Err("the tab does not need a page source".into());
        }
        let url = download::video_urls_in_source(html)
            .into_iter()
            .next()
            .ok_or("no video link in that page source")?;
        let folder = tab.project_dir.join("batch");
        std::fs::create_dir_all(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
        tab.state = JobState::Running(Step::Download);
        tab.step_fraction = 0.0;
        tab.started = true;
        self.serial += 1;
        let serial = self.serial;
        let cancel = Arc::new(AtomicBool::new(false));
        self.fetches.insert(
            id.to_owned(),
            Fetch {
                serial,
                cancel: Arc::clone(&cancel),
            },
        );
        let tx = self.tx.clone();
        let id = id.to_owned();
        std::thread::spawn(move || {
            let out = folder.join(Step::Download.file());
            let result = download::fetch_url(&url, &out, &cancel).map(|()| url);
            let _ = tx.send(Event::Fetched { id, serial, result });
        });
        self.save();
        Ok(())
    }

    /// One turn of the loop: reads what the workers said, reaps the ones
    /// that exited, starts queued tabs while fewer than `concurrency`
    /// workers run, and saves `batch.json` when anything changed.
    pub fn tick(&mut self) -> Vec<TabChange> {
        let mut changed: Vec<String> = Vec::new();
        let mut structural = false;
        let note = |id: &str, changed: &mut Vec<String>| {
            if !changed.iter().any(|c| c == id) {
                changed.push(id.to_owned());
            }
        };
        while let Ok(event) = self.rx.try_recv() {
            match event {
                Event::Progress {
                    id,
                    serial,
                    progress,
                } => {
                    if self.workers.get(&id).is_some_and(|w| w.serial == serial)
                        && let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id)
                    {
                        let state = JobState::Running(progress.step);
                        if tab.state != state {
                            structural = true;
                            tab.state = state;
                        }
                        tab.step_fraction = progress.fraction.clamp(0.0, 1.0);
                        self.dirty = true;
                        note(&id, &mut changed);
                    }
                }
                Event::Fetched { id, serial, result } => {
                    if self.fetches.get(&id).is_some_and(|f| f.serial == serial) {
                        self.fetches.remove(&id);
                        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) {
                            match result {
                                Ok(url) => {
                                    tab.source = Source::Url(url);
                                    tab.state = JobState::Queued;
                                }
                                Err(message) => {
                                    log::warn!(
                                        "batch: tab {id}: download from page source: {message}"
                                    );
                                    tab.state = JobState::Failed(message);
                                }
                            }
                            structural = true;
                            note(&id, &mut changed);
                        }
                    }
                }
            }
        }

        let exited: Vec<(String, Option<i32>)> = self
            .workers
            .iter_mut()
            .filter_map(|(id, worker)| match worker.child.try_wait() {
                Ok(Some(status)) => Some((id.clone(), status.code())),
                Ok(None) => None,
                Err(_) => Some((id.clone(), None)),
            })
            .collect();
        for (id, code) in exited {
            if let Some(worker) = self.workers.remove(&id) {
                let _ = std::fs::remove_file(&worker.pid_file);
            }
            if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) {
                finish(tab, code);
                structural = true;
                note(&id, &mut changed);
            }
        }

        let queued: Vec<String> = self
            .tabs
            .iter()
            .filter(|t| t.started && t.state == JobState::Queued)
            .map(|t| t.id.clone())
            .collect();
        for id in queued {
            if self.workers.len() >= self.settings.concurrency {
                break;
            }
            if self.fetches.contains_key(&id) {
                continue;
            }
            if let Err(message) = self.spawn(&id) {
                log::warn!("batch: tab {id}: {message}");
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) {
                    tab.state = JobState::Failed(message);
                }
            }
            structural = true;
            note(&id, &mut changed);
        }

        // A change of state is saved at once; progress alone at most every
        // couple of seconds, since a worker reports many times a second.
        if structural || (self.dirty && self.last_save.elapsed() >= PROGRESS_SAVE_EVERY) {
            self.save();
        }
        changed.into_iter().map(|id| TabChange { id }).collect()
    }

    /// Writes the tab's `job.json` and starts its worker.
    fn spawn(&mut self, id: &str) -> Result<(), String> {
        let tab = self
            .tabs
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or("no such tab")?;
        let spec = JobSpec {
            id: tab.id.clone(),
            source: tab.source.clone(),
            language: tab.language.clone(),
            gender: tab.gender,
            project_dir: tab.project_dir.clone(),
            gemini_model: self.settings.gemini_model.clone(),
            ai_backend: self.settings.ai_backend,
            agy_model: self.settings.agy_model.clone(),
            verify: self.settings.verify,
            voice_single_take: self.settings.voice_single_take,
            ad_safe: self.settings.ad_safe,
            voice: tab.voice.clone().or_else(|| self.settings.voice.clone()),
        };
        let folder = tab.project_dir.join("batch");
        std::fs::create_dir_all(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
        let job = folder.join("job.json");
        let text = serde_json::to_string_pretty(&spec).map_err(|e| e.to_string())?;
        std::fs::write(&job, text).map_err(|e| format!("{}: {e}", job.display()))?;
        // A result left by an earlier run is not this run's.
        let _ = std::fs::remove_file(folder.join(crate::batch_worker::RESULT_FILE));

        let pid_file = folder.join(PID_FILE);
        kill_stale_worker(&pid_file);

        let program = match &self.worker_program {
            Some(program) => program.clone(),
            None => std::env::current_exe().map_err(|e| format!("current exe: {e}"))?,
        };
        let mut command = Command::new(program);
        match &self.worker_args {
            Some(args) => command.args(args),
            None => command.arg("--batch-job").arg(&job),
        };
        command
            .env(crate::batch_worker::PARENT_PIPE_VARIABLE, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Its own process group, so a cancel can take its children too.
            command.process_group(0);
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("could not start the worker: {e}"))?;
        self.serial += 1;
        let serial = self.serial;
        // The id and when the process started: an id alone can come back as
        // another program's once this one has ended.
        let started = concat_host::jobs::process_start(child.id());
        let record = format!("{} {}", child.id(), started.unwrap_or_default());
        if let Err(e) = std::fs::write(&pid_file, record) {
            log::warn!("batch: could not write {}: {e}", pid_file.display());
        }
        let stdin = child.stdin.take();
        if let Some(stdout) = child.stdout.take() {
            let tx = self.tx.clone();
            let id = id.to_owned();
            std::thread::spawn(move || {
                // Bytes, not `lines()`: a line that is not UTF-8 must not end
                // the reading, or the pipe fills and the worker hangs. Cap
                // each line so a runaway write cannot grow memory unbounded.
                let mut reader = std::io::BufReader::new(stdout);
                let mut raw = Vec::new();
                loop {
                    raw.clear();
                    match read_line_bounded(&mut reader, &mut raw, MAX_PROGRESS_LINE) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let line = String::from_utf8_lossy(&raw);
                    if let Some(progress) = Progress::parse(&line) {
                        let event = Event::Progress {
                            id: id.clone(),
                            serial,
                            progress,
                        };
                        if tx.send(event).is_err() {
                            break;
                        }
                    }
                }
            });
        }
        tab.state = JobState::Running(Step::Download);
        tab.step_fraction = 0.0;
        self.workers.insert(
            id.to_owned(),
            Worker {
                child,
                serial,
                _stdin: stdin,
                pid_file,
            },
        );
        Ok(())
    }

    /// Kills the tab's worker and its children, and abandons its fetch.
    fn stop_work(&mut self, id: &str) {
        if let Some(fetch) = self.fetches.remove(id) {
            fetch.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(worker) = self.workers.remove(id) {
            end_worker(worker);
        }
    }

    fn save(&mut self) {
        self.dirty = false;
        self.last_save = Instant::now();
        let saved = Saved {
            tabs: self.tabs.clone(),
            closed: self.closed.clone(),
        };
        let Ok(text) = serde_json::to_string_pretty(&saved) else {
            return;
        };
        let _ = std::fs::create_dir_all(&self.config);
        let path = self.config.join(FILE);
        let part = self.config.join(format!("{FILE}.part"));
        let written = std::fs::write(&part, text).and_then(|()| std::fs::rename(&part, &path));
        if let Err(e) = written {
            log::warn!("batch: could not save {}: {e}", path.display());
        }
    }
}

impl Drop for Supervisor {
    /// Workers do not outlive the window; the tabs they were on are saved
    /// as they were and resume as `Queued` at the next start.
    fn drop(&mut self) {
        for fetch in self.fetches.values() {
            fetch.cancel.store(true, Ordering::Relaxed);
        }
        for (_, worker) in self.workers.drain() {
            end_worker(worker);
        }
    }
}

/// Ends the worker without making the caller wait: closing its input tells
/// it the window is gone, and the kill (`taskkill` and the wait for the
/// process) runs on a thread of its own. Should the window exit first, the
/// closed input is what stops the worker.
fn end_worker(worker: Worker) {
    let Worker {
        mut child,
        _stdin,
        pid_file,
        ..
    } = worker;
    drop(_stdin);
    let spawned = std::thread::Builder::new()
        .name("batch-kill".into())
        .spawn(move || {
            kill_tree(&mut child);
            let _ = std::fs::remove_file(&pid_file);
            clean_agy_workspace(&pid_file);
        });
    if let Err(e) = spawned {
        log::warn!("batch: could not start the kill thread: {e}");
    }
}

/// The file in a job's batch folder that holds its worker's process id.
const PID_FILE: &str = "worker.pid";

/// A worker an earlier window left behind (it crashed, so nothing killed
/// its workers) must not run beside the one about to start. If `pid_file`
/// names a process that is still running and started when the file says,
/// it is ended.
fn kill_stale_worker(pid_file: &Path) {
    let text = std::fs::read_to_string(pid_file).unwrap_or_default();
    if let Some(pid) = stale_worker(&text, std::process::id(), &concat_host::jobs::process_start) {
        log::warn!("batch: ending worker {pid} left by an earlier run");
        kill_pid(pid);
        clean_agy_workspace(pid_file);
    }
    let _ = std::fs::remove_file(pid_file);
}

/// The longest worker stdout line kept in memory; anything past this up to
/// the next newline is drained so the pipe never blocks.
const MAX_PROGRESS_LINE: usize = 64 * 1024;

/// Reads up to a newline into `buf`, keeping at most `limit` bytes and
/// draining any overflow up to the newline. Returns total bytes consumed.
fn read_line_bounded(
    reader: &mut impl BufRead,
    buf: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<usize> {
    let mut total = 0;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(total);
        }
        let newline = available.iter().position(|&b| b == b'\n');
        let take = newline.map_or(available.len(), |pos| pos + 1);
        let keep = limit.saturating_sub(buf.len()).min(take);
        if keep > 0 {
            buf.extend_from_slice(&available[..keep]);
        }
        reader.consume(take);
        total += take;
        if newline.is_some() {
            return Ok(total);
        }
    }
}

/// Removes the `agy` scratch workspace beside `pid_file` after a forced kill
/// skipped the worker's own `finish()` cleanup.
fn clean_agy_workspace(pid_file: &Path) {
    let Some(agy) = pid_file.parent().map(|dir| dir.join("agy")) else {
        return;
    };
    if !agy.exists() {
        return;
    }
    clear_readonly(&agy);
    let _ = std::fs::remove_dir_all(&agy);
}

fn clear_readonly(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(path, perms);
        }
    }
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            clear_readonly(&entry.path());
        }
    }
}

/// The process id `record` (`<pid> <start>`, as `spawn` writes it) names, if
/// it is safe to end: never this process, and only when `start_of` reports
/// the very start time written down. An id whose start time cannot be read
/// on either side is left alone.
fn stale_worker(
    record: &str,
    own_pid: u32,
    start_of: &dyn Fn(u32) -> Option<String>,
) -> Option<u32> {
    let mut parts = record.split_whitespace();
    let pid: u32 = parts.next()?.parse().ok()?;
    let written = parts.next()?;
    if pid == own_pid {
        return None;
    }
    match start_of(pid) {
        Some(now) if now == written => Some(pid),
        Some(_) => None,
        None => {
            log::warn!("batch: cannot tell whether process {pid} is the old worker; leaving it");
            None
        }
    }
}

/// Ends process `pid` and what it started.
fn kill_pid(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Sets the tab's final state from what its worker left: `result.json` is
/// the word, the exit code the fallback.
fn finish(tab: &mut Tab, code: Option<i32>) {
    let result = std::fs::read(
        tab.project_dir
            .join("batch")
            .join(crate::batch_worker::RESULT_FILE),
    )
    .ok()
    .and_then(|bytes| serde_json::from_slice::<JobState>(&bytes).ok());
    tab.state = result.unwrap_or_else(|| match code {
        Some(crate::batch_worker::EXIT_DONE) => JobState::Done,
        Some(crate::batch_worker::EXIT_NEEDS_SOURCE) => JobState::NeedsSource,
        Some(code) => JobState::Failed(format!("the worker exited with code {code}")),
        None => JobState::Failed("the worker ended without an exit code".into()),
    });
    if matches!(tab.state, JobState::Done | JobState::NeedsReview(_)) {
        tab.step_fraction = 1.0;
        tab.caption =
            std::fs::read_to_string(tab.project_dir.join("batch").join(Step::Caption.file())).ok();
    }
}

/// Ends `child` and everything it started (yt-dlp, ffmpeg).
///
/// Windows: `taskkill /T /F /PID`, which walks the process tree. A Job
/// Object would also catch the case of the window itself dying, but needs
/// unsafe FFI and a new dependency; `taskkill` ships with Windows, and the
/// worker's own children are short-lived, so the tree walk is enough.
/// Elsewhere the worker is its own process group (see `spawn`) and the
/// group gets SIGKILL.
fn kill_tree(child: &mut Child) {
    kill_pid(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

/// The folder jobs live in unless the settings name one: `PAO Batch` in
/// the person's Videos, else home.
/// Asked of the system once: Settings › Batch shows it on every redraw.
fn default_root() -> PathBuf {
    static ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        dirs::video_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("PAO Batch")
    })
    .clone()
}

fn unix_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

/// A tab's first name, from its source: the file's name, or the last part
/// of the link's path.
fn title_of(source: &Source) -> String {
    let raw = match source {
        Source::File(path) => path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
        Source::Url(url) => url
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_owned(),
    };
    if raw.is_empty() { "Video".into() } else { raw }
}

/// `root/<title>` with `title` made safe as a folder name, and ` (2)`,
/// ` (3)` and so on appended until `taken` says the folder is free.
pub fn project_dir_for(root: &Path, title: &str, taken: &dyn Fn(&Path) -> bool) -> PathBuf {
    let mut name: String = title
        .chars()
        .map(|c| {
            if c.is_control() || "<>:\"/\\|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    name = name.trim().trim_end_matches('.').trim().to_owned();
    if name.chars().count() > 80 {
        name = name
            .chars()
            .take(80)
            .collect::<String>()
            .trim_end()
            .to_owned();
    }
    if name.is_empty() {
        name = "Video".into();
    }
    let first = root.join(&name);
    if !taken(&first) {
        return first;
    }
    (2..)
        .map(|n| root.join(format!("{name} ({n})")))
        .find(|path| !taken(path))
        .unwrap_or(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh empty folder under the system's temp, gone with the test.
    struct Scratch(PathBuf);
    impl Scratch {
        fn new(name: &str) -> Scratch {
            let path = std::env::temp_dir().join(format!(
                "pao-batch-test-{name}-{}-{}",
                std::process::id(),
                unix_millis()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Scratch(path)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A program and arguments that sleep for a while.
    fn fake_worker() -> (PathBuf, Vec<std::ffi::OsString>) {
        #[cfg(windows)]
        {
            let args = ["-NoProfile", "-Command", "Start-Sleep 60"];
            ("powershell.exe".into(), args.map(Into::into).to_vec())
        }
        #[cfg(unix)]
        {
            ("sh".into(), vec!["-c".into(), "sleep 60".into()])
        }
    }

    fn supervisor(scratch: &Scratch, concurrency: usize) -> Supervisor {
        let mut s = Supervisor::with(
            scratch.0.join("config"),
            JobSettings {
                root: scratch.0.join("root"),
                concurrency,
                ai_backend: AiBackend::Auto,
                gemini_model: "gemini-2.5-pro".into(),
                agy_model: DEFAULT_AGY_MODEL.into(),
                verify: false,
                voice_single_take: false,
                ad_safe: false,
                voice: None,
            },
        );
        let (program, args) = fake_worker();
        s.worker_program = Some(program);
        s.worker_args = Some(args);
        s
    }

    fn links(n: usize) -> Vec<Source> {
        (0..n)
            .map(|i| Source::Url(format!("https://fb.watch/v{i}")))
            .collect()
    }

    fn running(s: &Supervisor) -> usize {
        s.tabs()
            .iter()
            .filter(|t| matches!(t.state, JobState::Running(_)))
            .count()
    }

    #[test]
    fn same_name_gets_distinct_folder() {
        let root = Path::new("/r");
        let made = std::cell::RefCell::new(Vec::<PathBuf>::new());
        let mut got = Vec::new();
        for _ in 0..3 {
            let dir = project_dir_for(root, "Sale: 50%?", &|p| {
                made.borrow().iter().any(|m| m == p)
            });
            made.borrow_mut().push(dir.clone());
            got.push(dir);
        }
        assert_eq!(got[0], root.join("Sale_ 50%_"));
        assert_eq!(got[1], root.join("Sale_ 50%_ (2)"));
        assert_eq!(got[2], root.join("Sale_ 50%_ (3)"));
    }

    #[test]
    fn concurrency_limit_respected() {
        let scratch = Scratch::new("limit");
        let mut s = supervisor(&scratch, 3);
        let ids = s.add(links(5), "ph", Gender::Female, true);
        assert_eq!(ids.len(), 5);
        let changes = s.tick();
        assert_eq!(running(&s), 3);
        assert_eq!(changes.len(), 3);
        assert_eq!(
            s.tabs()
                .iter()
                .filter(|t| t.state == JobState::Queued)
                .count(),
            2
        );
        std::thread::sleep(std::time::Duration::from_millis(500));
        s.tick();
        let states: Vec<_> = s.tabs().iter().map(|t| t.state.clone()).collect();
        assert_eq!(running(&s), 3, "workers died before the cancel: {states:?}");
        // Cancelling one frees a slot for the next queued tab.
        s.cancel(&ids[0]);
        assert_eq!(s.tabs()[0].state, JobState::Cancelled);
        s.tick();
        let states: Vec<_> = s.tabs().iter().map(|t| t.state.clone()).collect();
        assert_eq!(running(&s), 3, "{states:?}");
        // The job file the worker is given exists.
        assert!(s.tabs()[1].project_dir.join("batch/job.json").exists());
    }

    /// What Settings › Batch holds reaches the jobs: the backend, both
    /// models, the folder, the AI re-check (off by default), and one
    /// worker by default whichever AI runs them.
    #[test]
    fn settings_come_from_the_preferences() {
        let defaults = JobSettings::from_prefs(&Preferences::default());
        assert_eq!(defaults.concurrency, 1);
        assert!(defaults.verify);
        assert_eq!(default_concurrency(), 1);
        assert_eq!(defaults.ai_backend, AiBackend::Auto);
        assert_eq!(defaults.gemini_model, DEFAULT_GEMINI_MODEL);
        assert_eq!(defaults.agy_model, DEFAULT_AGY_MODEL);
        let mut free = Preferences::default();
        free.ai_backend = Some(AiBackend::ApiKey);
        free.gemini_model = Some(" gemini-3.5-flash-lite ".into());
        free.agy_model = Some("  ".into());
        free.batch_dir = Some(PathBuf::from("work"));
        let got = JobSettings::from_prefs(&free);
        assert_eq!(got.concurrency, 1);
        assert_eq!(got.ai_backend, AiBackend::ApiKey);
        assert_eq!(got.gemini_model, "gemini-3.5-flash-lite");
        assert_eq!(got.agy_model, DEFAULT_AGY_MODEL);
        assert_eq!(got.root, PathBuf::from("work"));
        let chosen = |n| {
            let mut prefs = Preferences::default();
            prefs.ai_backend = Some(AiBackend::ApiKey);
            prefs.batch_concurrency = Some(n);
            JobSettings::from_prefs(&prefs).concurrency
        };
        assert_eq!(chosen(4), 4);
        assert_eq!(chosen(0), 1);
        assert_eq!(chosen(40), MAX_CONCURRENCY);
        let mut checking = Preferences::default();
        checking.batch_verify = Some(false);
        assert!(!JobSettings::from_prefs(&checking).verify);
        assert!(!defaults.voice_single_take);
        checking.batch_single_take = true;
        assert!(JobSettings::from_prefs(&checking).voice_single_take);
        assert!(!defaults.ad_safe);
        checking.batch_ad_safe = true;
        assert!(JobSettings::from_prefs(&checking).ad_safe);
        assert_eq!(defaults.voice, None);
        checking.batch_voice = Some("boy-en".into());
        assert_eq!(
            JobSettings::from_prefs(&checking).voice.as_deref(),
            Some("boy-en")
        );
    }

    #[test]
    fn a_started_job_runs_with_the_settings_in_effect() {
        let scratch = Scratch::new("settings");
        let mut s = supervisor(&scratch, 2);
        let first = s.add(links(1), "ph", Gender::Female, false);
        s.apply_settings(JobSettings {
            root: scratch.0.join("elsewhere"),
            concurrency: 1,
            ai_backend: AiBackend::Antigravity,
            gemini_model: "gemini-3.5-flash".into(),
            agy_model: "gemini-4-neon-low".into(),
            verify: true,
            voice_single_take: true,
            ad_safe: true,
            voice: Some("boy-en".into()),
        });
        let second = s.add(links(1), "ph", Gender::Female, false);
        assert!(
            s.tabs()[1]
                .project_dir
                .starts_with(scratch.0.join("elsewhere"))
        );
        s.start(&first[0]);
        s.start(&second[0]);
        s.tick();
        assert_eq!(running(&s), 1, "one at once now");
        let job = s.tabs()[0].project_dir.join("batch/job.json");
        let spec: JobSpec = serde_json::from_str(&std::fs::read_to_string(job).unwrap()).unwrap();
        assert_eq!(spec.ai_backend, AiBackend::Antigravity);
        assert_eq!(spec.agy_model, "gemini-4-neon-low");
        assert_eq!(spec.gemini_model, "gemini-3.5-flash");
        assert!(spec.verify);
        assert!(spec.voice_single_take);
        assert!(spec.ad_safe);
        assert_eq!(spec.voice.as_deref(), Some("boy-en"));
        s.cancel(&first[0]);
    }

    #[test]
    fn tabs_not_started_get_no_worker() {
        let scratch = Scratch::new("idle");
        let mut s = supervisor(&scratch, 3);
        let ids = s.add(links(1), "ph", Gender::Male, false);
        s.tick();
        assert_eq!(running(&s), 0);
        s.start(&ids[0]);
        s.tick();
        assert_eq!(running(&s), 1);
    }

    #[test]
    fn closed_tabs_reopen_idle_and_survive_a_restart() {
        let scratch = Scratch::new("reopen");
        let mut s = supervisor(&scratch, 3);
        let ids = s.add(links(2), "ph", Gender::Female, true);
        s.tick();
        assert_eq!(running(&s), 2);
        s.close(&ids[0]);
        assert_eq!(s.tabs().len(), 1);
        assert_eq!(s.closed_tabs().len(), 1);
        assert_eq!(s.closed_tabs()[0].id, ids[0]);
        drop(s);
        let mut s = supervisor(&scratch, 3);
        assert_eq!(s.closed_tabs().len(), 1);
        assert!(s.reopen(&ids[0]));
        assert!(!s.reopen(&ids[0]));
        assert!(s.closed_tabs().is_empty());
        let tab = s.tabs().iter().find(|t| t.id == ids[0]).unwrap();
        // It was running: it comes back queued and waits for Start.
        assert_eq!(tab.state, JobState::Queued);
        assert!(!tab.started);
        s.tick();
        assert_eq!(running(&s), 1);
        drop(s);
        let s = supervisor(&scratch, 3);
        assert_eq!(s.tabs().len(), 2);
        assert!(s.closed_tabs().is_empty());
    }

    #[test]
    fn options_change_only_while_queued() {
        let scratch = Scratch::new("options");
        let mut s = supervisor(&scratch, 1);
        let ids = s.add(links(2), "ph", Gender::Female, false);
        assert!(s.set_options(&ids[0], "xx", Gender::Male));
        assert_eq!(s.tabs()[0].language, "xx");
        assert_eq!(s.tabs()[0].gender, Gender::Male);
        // Saved, so a restart keeps the choice.
        drop(s);
        let mut s = supervisor(&scratch, 1);
        assert_eq!(s.tabs()[0].gender, Gender::Male);
        s.start(&ids[0]);
        s.tick();
        assert!(matches!(s.tabs()[0].state, JobState::Running(_)));
        assert!(!s.set_options(&ids[0], "ph", Gender::Female));
        assert_eq!(s.tabs()[0].gender, Gender::Male);
        assert!(!s.set_options("nope", "ph", Gender::Female));
    }

    #[test]
    fn running_tabs_resume_as_queued_after_reload() {
        let scratch = Scratch::new("reload");
        {
            let mut s = supervisor(&scratch, 3);
            s.add(links(2), "ph", Gender::Female, true);
            s.tick();
            assert_eq!(running(&s), 2);
        }
        let s = supervisor(&scratch, 3);
        assert_eq!(s.tabs().len(), 2);
        assert!(s.tabs().iter().all(|t| t.state == JobState::Queued));
    }

    #[test]
    fn close_never_deletes_files() {
        let scratch = Scratch::new("close");
        let mut s = supervisor(&scratch, 3);
        let ids = s.add(links(1), "ph", Gender::Female, true);
        s.tick();
        let marker = s.tabs()[0].project_dir.join("batch/source.mp4");
        std::fs::write(&marker, b"video").unwrap();
        let dir = s.tabs()[0].project_dir.clone();
        s.close(&ids[0]);
        assert!(s.tabs().is_empty());
        assert!(marker.exists());
        assert!(dir.join("batch/job.json").exists());
        assert!(s.workers.is_empty());
    }

    /// Waits up to ten seconds for `done` to hold, ticking as it goes.
    fn tick_until(s: &mut Supervisor, mut done: impl FnMut(&Supervisor) -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            s.tick();
            if done(s) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// A worker that reports Analyze at 0.5, prints a line that is not
    /// UTF-8, reports Analyze at 0.8, waits a moment, writes `Done` as its
    /// result and exits 0.
    fn talking_worker(dir: &Path, project: &Path) -> (PathBuf, Vec<std::ffi::OsString>) {
        let result = project.join("batch").join("result.json");
        let first = r#"{"step":"Analyze","fraction":0.5,"message":"a"}"#;
        let second = r#"{"step":"Analyze","fraction":0.8,"message":"b"}"#;
        #[cfg(windows)]
        {
            let script = dir.join("talk.ps1");
            let text = format!(
                "$o = [Console]::OpenStandardOutput()\n\
                 function Say($t) {{ $b = [Text.Encoding]::UTF8.GetBytes($t + \"`n\"); $o.Write($b, 0, $b.Length); $o.Flush() }}\n\
                 Say '{first}'\n\
                 $bad = [byte[]](0xff, 0xfe, 0x80, 10); $o.Write($bad, 0, 4); $o.Flush()\n\
                 Say '{second}'\n\
                 Start-Sleep -Milliseconds 1500\n\
                 Set-Content -Path '{}' -Value '\"Done\"' -Encoding ascii\n\
                 exit 0\n",
                result.display()
            );
            std::fs::write(&script, text).unwrap();
            let args = ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"];
            let mut args: Vec<std::ffi::OsString> = args.map(Into::into).to_vec();
            args.push(script.into());
            ("powershell.exe".into(), args)
        }
        #[cfg(unix)]
        {
            let script = dir.join("talk.sh");
            let text = format!(
                "printf '%s\\n' '{first}'\nprintf '\\377\\376\\200\\n'\nprintf '%s\\n' '{second}'\n\
                 sleep 1.5\nprintf '\"Done\"' > '{}'\nexit 0\n",
                result.display()
            );
            std::fs::write(&script, text).unwrap();
            ("sh".into(), vec![script.into()])
        }
    }

    #[test]
    fn worker_output_is_read_past_bad_bytes_and_exit_is_reaped() {
        let scratch = Scratch::new("talk");
        let mut s = supervisor(&scratch, 3);
        s.add(links(1), "ph", Gender::Female, true);
        let (program, args) = talking_worker(&scratch.0, &s.tabs()[0].project_dir);
        s.worker_program = Some(program);
        s.worker_args = Some(args);
        // The second report comes after the line that is not UTF-8.
        assert!(
            tick_until(&mut s, |s| {
                s.tabs()[0].state == JobState::Running(Step::Analyze)
                    && (s.tabs()[0].step_fraction - 0.8).abs() < 1e-6
            }),
            "{:?}",
            s.tabs()[0]
        );
        assert!(tick_until(&mut s, |s| s.tabs()[0].state == JobState::Done));
        assert!((s.tabs()[0].step_fraction - 1.0).abs() < 1e-6);
        assert!(s.workers.is_empty());
        assert!(!s.tabs()[0].project_dir.join("batch/worker.pid").exists());
    }

    #[test]
    fn cancel_does_not_wait_for_the_kill() {
        let scratch = Scratch::new("quick-cancel");
        let mut s = supervisor(&scratch, 3);
        let ids = s.add(links(1), "ph", Gender::Female, true);
        s.tick();
        assert_eq!(running(&s), 1);
        let began = Instant::now();
        s.cancel(&ids[0]);
        assert!(began.elapsed() < Duration::from_millis(200));
        assert_eq!(s.tabs()[0].state, JobState::Cancelled);
        let began = Instant::now();
        drop(s);
        assert!(began.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn retry_with_source_downloads_and_requeues() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0u8; 2048];
                let _ = stream.read(&mut request);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc",
                );
            }
        });
        let scratch = Scratch::new("retry");
        let mut s = supervisor(&scratch, 3);
        let ids = s.add(links(1), "ph", Gender::Female, false);
        let html = format!(r#"{{"browser_native_hd_url":"http://127.0.0.1:{port}/v.mp4"}}"#);
        // Only a tab that asked for the page source takes it.
        assert!(s.retry_with_source(&ids[0], &html).is_err());
        s.tabs[0].state = JobState::NeedsSource;
        assert!(s.retry_with_source(&ids[0], "no links here").is_err());
        s.retry_with_source(&ids[0], &html).unwrap();
        assert!(tick_until(&mut s, |s| {
            s.tabs()[0].source == Source::Url(format!("http://127.0.0.1:{port}/v.mp4"))
        }));
        let source = s.tabs()[0].project_dir.join("batch/source.mp4");
        assert_eq!(std::fs::read(source).unwrap(), b"abc");
        // Requeued, and the sleeper took it.
        assert!(tick_until(&mut s, |s| running(s) == 1));
    }

    #[test]
    fn a_stale_pid_is_only_killed_when_id_and_start_match() {
        let start = |pid: u32| (pid == 40).then(|| "T1".to_owned());
        assert_eq!(stale_worker("40 T1", 7, &start), Some(40));
        // The id came back as another process.
        assert_eq!(stale_worker("40 T0", 7, &start), None);
        // Gone, or unreadable.
        assert_eq!(stale_worker("41 T1", 7, &start), None);
        // Written by a version that kept no start time, or garbage.
        assert_eq!(stale_worker("40", 7, &start), None);
        assert_eq!(stale_worker("40 ", 7, &start), None);
        assert_eq!(stale_worker("", 7, &start), None);
        assert_eq!(stale_worker("x y", 7, &start), None);
        // Never this process, even when the start time matches.
        assert_eq!(stale_worker("7 T1", 7, &|_| Some("T1".to_owned())), None);
    }

    #[test]
    fn a_pid_file_naming_this_process_is_not_acted_on() {
        let scratch = Scratch::new("selfpid");
        let file = scratch.0.join("worker.pid");
        let me = std::process::id();
        let start = concat_host::jobs::process_start(me).unwrap_or_default();
        for text in [format!("{me} {start}"), format!("{me} not-the-start")] {
            std::fs::write(&file, text).unwrap();
            kill_stale_worker(&file);
            // Still here to say so, and the stale file is cleared.
            assert!(!file.exists());
        }
    }

    #[test]
    fn unreadable_batch_json_is_kept_aside() {
        let scratch = Scratch::new("bad");
        let config = scratch.0.join("config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join(FILE), b"{ not json").unwrap();
        let s = supervisor(&scratch, 3);
        assert!(s.tabs().is_empty());
        assert_eq!(
            std::fs::read(config.join("batch.json.bad")).unwrap(),
            b"{ not json"
        );
    }

    #[test]
    fn exit_reads_result_then_exit_code() {
        let scratch = Scratch::new("finish");
        let dir = scratch.0.join("p");
        std::fs::create_dir_all(dir.join("batch")).unwrap();
        let mut tab = Tab {
            id: "t".into(),
            title: "t".into(),
            source: Source::File("a.mp4".into()),
            language: "ph".into(),
            gender: Gender::Male,
            project_dir: dir.clone(),
            state: JobState::Running(Step::Export),
            step_fraction: 0.4,
            caption: None,
            started: true,
            voice: None,
        };
        finish(&mut tab, Some(1));
        assert!(matches!(tab.state, JobState::Failed(_)));
        finish(&mut tab, Some(2));
        assert_eq!(tab.state, JobState::NeedsSource);
        std::fs::write(dir.join("batch/caption.txt"), "Buy now").unwrap();
        std::fs::write(
            dir.join("batch/result.json"),
            serde_json::to_string(&JobState::NeedsReview(vec!["x".into()])).unwrap(),
        )
        .unwrap();
        finish(&mut tab, Some(0));
        assert_eq!(tab.state, JobState::NeedsReview(vec!["x".into()]));
        assert_eq!(tab.caption.as_deref(), Some("Buy now"));
    }

    #[test]
    fn read_line_bounded_caps_memory_and_keeps_next_line() {
        let input = b"aaaaaaaaaa\nshort\n";
        let mut reader = std::io::BufReader::new(&input[..]);
        let mut buf = Vec::new();
        assert_eq!(read_line_bounded(&mut reader, &mut buf, 4).unwrap(), 11);
        assert_eq!(buf, b"aaaa");
        buf.clear();
        assert_eq!(read_line_bounded(&mut reader, &mut buf, 4).unwrap(), 6);
        assert_eq!(buf, b"shor");
        buf.clear();
        assert_eq!(read_line_bounded(&mut reader, &mut buf, 4).unwrap(), 0);
    }

    #[test]
    fn clean_agy_workspace_removes_readonly_files() {
        let scratch = Scratch::new("agy-clean");
        let batch = scratch.0.join("batch");
        let agy = batch.join("agy");
        std::fs::create_dir_all(&agy).unwrap();
        let file = agy.join("source.mp4");
        std::fs::write(&file, b"x").unwrap();
        let mut perms = std::fs::metadata(&file).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&file, perms).unwrap();
        clean_agy_workspace(&batch.join(PID_FILE));
        assert!(!agy.exists());
    }
}
