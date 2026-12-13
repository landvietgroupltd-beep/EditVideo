// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! The Concat API: the one dispatcher every way of driving the editor
//! without its window goes through.
//!
//! The command line, a daemon on a socket, an MCP server, a plugin: each is
//! a transport, and a transport is a loop that reads a [`Request`], hands
//! it to [`Api::dispatch`], and writes the [`Response`] back, forwarding
//! the [`Event`]s the API's jobs raise as they come. Nothing about what a
//! request *means* lives in a transport, so two of them cannot disagree,
//! and a method added here reaches all of them. What a line transport puts
//! around the three is the JSON-RPC 2.0 envelope in [`rpc`].
//!
//! The crate decides nothing about the edit either. Edits are
//! `concat_project` [`Command`]s carried as they are; projects, media,
//! templates, titles, cutouts and exports are `concat_host`'s. What this
//! crate owns is the choreography the window performs by hand - probe then
//! add, find masks and paint titles before rendering, save through the
//! session - stated once so a file exported here is the file the window
//! would have written.
//!
//! One [`Api`] holds one session per open project folder. It is not
//! thread-safe by design: a transport that serves several callers owns the
//! one `Api` and serialises through it, the way the window's event loop
//! does. A method that would keep everyone waiting - an export - runs as a
//! job on its own thread instead: [`Api::dispatch`] returns its name at
//! once and the job reports through the [`EventSink`] the API was made
//! with, from that thread, which is why the sink must be `Send + Sync`.

#[cfg(feature = "schema")]
mod contract;
mod job;
pub mod live;
pub mod message;
#[cfg(test)]
mod project_close_tests;
pub mod rpc;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use concat_core::Halt;
use concat_effects::Catalogue;
use concat_effects::manifest::Kind;
use concat_export::{ExportClip, ExportRequest};
pub use concat_host::AppDirs;
use concat_host::cutout::{self, AnalyseRequest, Cutouts};
use concat_host::export::{self, Exporter};
use concat_host::preview::{FrameSpec, Monitor};
use concat_host::read_aloud::{self, Line};
use concat_host::session::EditorView;
use concat_host::stabilize::{StabilizeRequest, Stabilizers};
use concat_host::templates::{self, SlotFill};
use concat_host::{ProjectInfo, Session, Titles, lock, media, projects};
use concat_project::Command;
use concat_project::commands::FileCue;
use concat_project::model::{Cover, MediaOrigin, VideoSettings};

pub use message::{
    API_VERSION, ApiError, CaptionSegment, CaptionWord, ClipBounds, Dirs, Done, ErrorCode, Event,
    ExportSpec, Fill, JobState, JobStatus, ModelInfo, ModelsInfo, PackageInfo, ParamInfo,
    PeaksInfo, Picture, ReadPlaced, Reply, Request, Response, ShapeCard, SoundInfo, Started,
    VersionInfo, VoiceItem, Written, WrittenCaption,
};

/// The export sheet's middle quality, and what an export gets when the
/// caller says nothing.
const DEFAULT_CRF: u8 = 20;
/// The x264 preset every export uses unless told otherwise.
const DEFAULT_PRESET: &str = "medium";

/// What every build of the API serves, before what is decided by the
/// build or the embedder is added; see [`VersionInfo::capabilities`].
const CAPABILITIES: &[&str] = &["events", "captions", "models", "speech"];

/// The JSON Schema of [`Request`]: one alternative per method, each the
/// object its params are with `method` naming it, and every type a request
/// carries - an edit [`Command`] and all it holds - under `$defs`. The
/// descriptions are this crate's and `concat_project`'s doc comments, so
/// what a caller is told about a field is what its maintainer wrote next
/// to it. Generated, never written by hand: a method or a command field
/// added to the types is in the schema on the next build.
#[cfg(feature = "schema")]
pub use contract::contract_schema;

/// The JSON Schema of [`Request`] alone; see [`contract_schema`] for the
/// whole contract.
#[cfg(feature = "schema")]
pub fn request_schema() -> serde_json::Value {
    serde_json::to_value(schemars::schema_for!(Request)).unwrap_or_default()
}

/// Where a job's events go. Called from the job's thread, so a transport
/// that writes them to a caller locks its writer inside.
pub type EventSink = Arc<dyn Fn(Event) + Send + Sync>;

/// The largest frame a preview or an export may ask for, a side: 8K, the
/// engine's own ceiling. A caller with the token is trusted to edit, not
/// to ask the machine for seventeen gigabytes of pixels (audit 2026-09-23,
/// #4).
pub const MAX_SIDE: u32 = concat_core::frame::MAX_SIDE;
/// The highest constant rate factor any codec here takes.
const MAX_CRF: u8 = 63;
/// The fastest frame rate an export may ask for.
const MAX_RATE: f64 = 240.0;

/// Who holds a project folder open on this machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
    /// The window, on screen.
    Window,
    /// The API, for a caller on a socket.
    Api,
}

impl std::fmt::Display for Holder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Holder::Window => "the window",
            Holder::Api => "the API",
        })
    }
}

/// Why a project folder could not be claimed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The other side of this process has it: the window, or the API it
    /// serves.
    Here(Holder),
    /// Another process has it - a second window, `concat --mcp`, the CLI -
    /// as its lock file says.
    Elsewhere(lock::Owner),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Here(holder) => write!(f, "open in {holder}"),
            Refusal::Elsewhere(owner) => {
                let what = if owner.role == "window" {
                    "an editor window"
                } else {
                    "another editor process"
                };
                match owner.pid {
                    Some(pid) => write!(f, "open in {what} (process {pid})"),
                    None => write!(f, "open in {what}"),
                }
            }
        }
    }
}

/// One claimed folder: who has it in this process, and the lock that
/// keeps every other process off it.
struct Claim {
    holder: Holder,
    /// `None` where the folder would not take a lock file - one that
    /// cannot be written - which costs the guard, not the open.
    _lock: Option<lock::ProjectLock>,
}

/// The project folders open on this machine and who has each, shared
/// between a window and the API it embeds, so neither opens a folder the
/// other is editing and saves over its work (audit 2026-09-23, #5). Cheap
/// to clone; every clone is the same register.
///
/// Each claimed folder is also locked against every other process
/// ([`lock::ProjectLock`]): a second window, `concat --mcp` working on its
/// own, the CLI. The lock goes with the claim, and with the process if it
/// dies, so a crash leaves a folder the next opener takes over.
#[derive(Clone, Default)]
pub struct OpenProjects(Arc<Mutex<BTreeMap<String, Claim>>>);

impl OpenProjects {
    /// Claims `path` for `holder`. Refused, naming who has it, when the
    /// other side of this process does or another process does; claiming
    /// again what one already holds is fine.
    pub fn claim(&self, path: &str, holder: Holder) -> Result<(), Refusal> {
        let key = key_of(path);
        let mut open = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match open.get(&key) {
            Some(claim) if claim.holder != holder => Err(Refusal::Here(claim.holder)),
            Some(_) => Ok(()),
            None => {
                let role = match holder {
                    Holder::Window => "window",
                    Holder::Api => "api",
                };
                let lock = match lock::ProjectLock::acquire(Path::new(path), role) {
                    Ok(lock) => Some(lock),
                    Err(lock::LockError::Held(owner)) => return Err(Refusal::Elsewhere(owner)),
                    // A folder that will not take the file: a read-only
                    // one, which nobody can save over anyway.
                    Err(lock::LockError::Io(_)) => None,
                };
                open.insert(
                    key,
                    Claim {
                        holder,
                        _lock: lock,
                    },
                );
                Ok(())
            }
        }
    }

    /// Gives `path` back, whoever had it.
    pub fn release(&self, path: &str) {
        let key = key_of(path);
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&key);
    }

    /// Who has `path` open, if anyone.
    pub fn holder(&self, path: &str) -> Option<Holder> {
        let key = key_of(path);
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
            .map(|claim| claim.holder)
    }
}

/// The way to the project open in the window, for a window that lets
/// scripts edit it ("live mode", #337).
///
/// A request naming that project is not refused but run against the
/// window's own session, on the window's thread: the edit lands on screen
/// and in the window's undo history, one step a call. What a request means
/// stays here; the window only lends its session. Every method names the
/// project it was asked about, and answers [`ErrorCode::NotOpen`] when, by
/// the time the window gets to it, the window has moved on to another
/// project, the switch has been turned off, or the window or the server is
/// going away.
///
/// The methods block until the window has answered, so they are called
/// from the API's thread and never from the window's. [`live`] is how a
/// window carries them across: a request runs once or never, a stopped
/// server applies nothing, and the wait is bounded - a request the window
/// did not get to in time is [`ErrorCode::Busy`], with nothing changed.
pub trait WindowLink: Send + Sync {
    /// Whether the window lets scripts edit its project just now - the
    /// switch on its Automation page.
    fn live(&self) -> bool;

    /// The window's session as it stands.
    fn view(&self, path: &str) -> Result<EditorView, ApiError>;

    /// A copy of the window's session to read or render from; see
    /// [`Session::snapshot`].
    fn snapshot(&self, path: &str) -> Result<Session, ApiError>;

    /// Applies one edit, as one undo step.
    fn apply(&self, path: &str, command: Command) -> Result<EditorView, ApiError>;

    /// Sets the frame and rate of the timeline on screen, as an edit.
    fn set_video(&self, path: &str, video: VideoSettings) -> Result<EditorView, ApiError>;

    /// Steps the window's history back one edit - the caller's own, the
    /// window may insist: an undo that would take back the person's work is
    /// [`ErrorCode::Refused`].
    fn undo(&self, path: &str) -> Result<EditorView, ApiError>;

    /// Steps the window's history forward one edit, on the same terms as
    /// [`WindowLink::undo`].
    fn redo(&self, path: &str) -> Result<EditorView, ApiError>;

    /// Saves the project as the window's own Save does, and returns once
    /// the document is written: an error is the write's.
    fn save(&self, path: &str) -> Result<(), ApiError>;
}

/// A session to read from: one of the API's own, or a copy of the
/// window's.
enum Held<'a> {
    Here(&'a Session),
    Window(Box<Session>),
}

impl std::ops::Deref for Held<'_> {
    type Target = Session;

    fn deref(&self) -> &Session {
        match self {
            Held::Here(session) => session,
            Held::Window(session) => session,
        }
    }
}

/// What a transcription that names no speech model, or no language, is
/// heard with: the choices of the window this API is embedded in, so an
/// agent's captions are heard as the window would hear them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hearing {
    /// The speech model the window's Settings chose, by id. Taken while
    /// it is installed and hears the language; otherwise the most accurate
    /// installed model that does.
    pub model: Option<String>,
    /// The language the window would have a clip heard in, by whisper's
    /// code: Vietnamese in a Vietnamese window. `None` is whisper's to
    /// hear.
    pub language: Option<String>,
}

/// [`Hearing`] as an embedder keeps it: set there whenever a choice it is
/// made of changes, and read at each transcription, so a server started
/// before a model or a language was picked hears with the one picked.
/// Cheap to clone; every clone is the same.
#[derive(Clone, Debug, Default)]
pub struct DefaultHearing(Arc<Mutex<Hearing>>);

impl DefaultHearing {
    /// The choices from now on.
    pub fn set(&self, hearing: Hearing) {
        *self.held() = hearing;
    }

    /// The choices as they stand.
    pub fn get(&self) -> Hearing {
        self.held().clone()
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Hearing> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// What captions are placed in when their caller names no placement, size,
/// length, word effect or keyword switch, and the look they are set in
/// when it names none (only captions written out whole, `captions.add`,
/// can bring a look of their own): the choices of the Captions sheet in
/// the window this API is embedded in, so an agent's captions come out as
/// the sheet would place them.
#[derive(Clone, Debug, Default)]
pub struct Captioning {
    /// Where the sheet places captions, as a fraction of frame height from
    /// the centre, positive down: one of
    /// [`concat_host::captions::CAPTION_OFFSETS`]. `None` is near the
    /// bottom.
    pub offset_y: Option<f64>,
    /// How large, as a cap height in fractions of the frame: one of
    /// [`concat_host::captions::CAPTION_SIZES`]. `None` is medium.
    pub font_size: Option<f64>,
    /// The look captions are set in before their own place and size: the
    /// text preset picked on the sheet, or the look a title was kept as.
    /// `None` is the plain caption look.
    pub style: Option<concat_project::model::TextStyle>,
    /// The font that look's preset brings, registered on the project in
    /// the same undo step as the captions.
    pub font: Option<CaptionFont>,
    /// How much each caption holds, as the sheet's Length row has it.
    /// `None` is short runs.
    pub length: Option<concat_host::captions::Length>,
    /// The sheet's Word effect. `None` is none.
    pub effect: Option<concat_host::captions::WordEffect>,
    /// Whether the sheet picks out sales words and prices. `None` is off.
    pub keywords: Option<bool>,
}

/// A font a caption look brings, as its embedder installs it: put where
/// the app keeps fonts when captions are first placed in it, not when it
/// is picked. Cheap to clone; every clone installs the same font.
#[derive(Clone)]
pub struct CaptionFont(Arc<dyn Fn() -> Option<(String, String)> + Send + Sync>);

impl CaptionFont {
    /// The font `install` puts in place, handing back its family and the
    /// installed file - what [`Command::AddFont`] registers - or `None`
    /// when it cannot be installed. Called as captions are placed, on the
    /// API's thread.
    pub fn new(install: impl Fn() -> Option<(String, String)> + Send + Sync + 'static) -> Self {
        CaptionFont(Arc::new(install))
    }

    /// Installs the font, and hands back the command that registers it on
    /// a project; `None` when it cannot be installed.
    pub fn install(&self) -> Option<Command> {
        (self.0)().map(|(family, path)| Command::AddFont { family, path })
    }
}

impl std::fmt::Debug for CaptionFont {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CaptionFont")
    }
}

/// [`Captioning`] as an embedder keeps it: set there whenever a choice it
/// is made of changes, and read at each placing, so a server started
/// before a look was picked places captions in the one picked. Cheap to
/// clone; every clone is the same.
#[derive(Clone, Debug, Default)]
pub struct DefaultCaptioning(Arc<Mutex<Captioning>>);

impl DefaultCaptioning {
    /// The choices from now on.
    pub fn set(&self, captioning: Captioning) {
        *self.held() = captioning;
    }

    /// The choices as they stand.
    pub fn get(&self) -> Captioning {
        self.held().clone()
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Captioning> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The dispatcher: the open sessions and the services behind them.
pub struct Api {
    dirs: AppDirs,
    /// Open projects by canonical folder path.
    sessions: BTreeMap<String, Session>,
    /// Where this API may write: a created project, an instantiated
    /// template, an export or a preview file lands under one of these.
    /// Empty means anywhere, for the process's own owner at a terminal.
    roots: Vec<PathBuf>,
    /// Which project folders are open on this machine, across this API
    /// and a window it is embedded in.
    open: OpenProjects,
    titles: Titles,
    cutouts: Arc<Cutouts>,
    stabilizers: Arc<Stabilizers>,
    monitor: Monitor,
    exporter: Exporter,
    events: EventSink,
    jobs: Jobs,
    /// Every job's last known state and each running one's stop flag, fed
    /// by the events on their way to `events`.
    book: Arc<job::Book>,
    /// [`VersionInfo::capabilities`], in the order they were added.
    capabilities: Vec<String>,
    /// The speech model, kept loaded between transcriptions.
    transcriber: Arc<concat_speech::Transcriber>,
    /// What a transcription that names no model or language is heard
    /// with, as the embedder keeps it; see [`Api::hear_by_default`].
    hearing: DefaultHearing,
    /// What captions are placed in, as the embedder keeps it; see
    /// [`Api::caption_by_default`].
    captioning: DefaultCaptioning,
    /// The reading-aloud model, kept loaded between readings.
    speech: Arc<concat_speech::Speech>,
    /// The one-at-a-time slot reversed copies are written through.
    reversers: Arc<concat_host::Reversers>,
    /// What finished readings left to land in sessions of this API's own;
    /// see [`Api::land`].
    landings: Landings,
    /// The window this API is embedded in, when it lends its project.
    window: Option<Arc<dyn WindowLink>>,
    /// Whether this API edits the window's project and nothing else; see
    /// [`Api::live_only`].
    live_only: bool,
}

/// A way to stop the jobs of one [`Api`] from any thread, without waiting
/// for its thread to be free: what a server that is shutting down calls
/// before it waits for that thread. Cheap to clone.
#[derive(Clone)]
pub struct Stopper {
    book: Arc<job::Book>,
    cutouts: Arc<Cutouts>,
}

impl Stopper {
    /// How many jobs this API started are running now: what a stop would
    /// cancel, for a front end that asks before it stops them.
    pub fn running(&self) -> usize {
        self.book.running()
    }

    /// Asks every job this API started to stop at its next frame - its
    /// own and no other, even where the slot it runs in is shared with a
    /// window: an export's, a reverse's, a model download's. Each then
    /// ends with [`ErrorCode::Cancelled`], and lets its slot go for the
    /// window's own. How many were running.
    pub fn cancel_all(&self) -> usize {
        let running = self.book.cancel_all();
        if running > 0 {
            // A job still finding masks is in the analysis, not the
            // render; the analysis is this API's own.
            self.cutouts.cancel();
        }
        running
    }
}

impl Api {
    /// An API over this machine's app directories, reporting its jobs
    /// through `events`.
    pub fn new(events: EventSink) -> Result<Api, String> {
        Ok(Api::with_dirs(AppDirs::locate()?, events))
    }

    /// An API over the given directories: a test's scratch, or an embedder
    /// with a home of its own.
    pub fn with_dirs(dirs: AppDirs, events: EventSink) -> Api {
        let book = Arc::new(job::Book::default());
        let events: EventSink = {
            let book = Arc::clone(&book);
            Arc::new(move |event: Event| {
                book.record(&event);
                events(event);
            })
        };
        Api {
            book,
            titles: Titles::new(&dirs),
            cutouts: Arc::new(Cutouts::new(&dirs.data)),
            stabilizers: Arc::new(Stabilizers::new()),
            monitor: Monitor::new(),
            exporter: Exporter::new(),
            sessions: BTreeMap::new(),
            roots: Vec::new(),
            open: OpenProjects::default(),
            events,
            jobs: Jobs::default(),
            dirs,
            capabilities: CAPABILITIES.iter().map(|name| (*name).to_owned()).collect(),
            transcriber: Arc::new(concat_speech::Transcriber::new()),
            hearing: DefaultHearing::default(),
            captioning: DefaultCaptioning::default(),
            speech: Arc::new(concat_speech::Speech::new()),
            reversers: Arc::new(concat_host::Reversers::new()),
            landings: Landings::default(),
            window: None,
            live_only: false,
        }
    }

    /// The directories this API works under.
    pub fn dirs(&self) -> &AppDirs {
        &self.dirs
    }

    /// Adds a name to [`VersionInfo::capabilities`]: what the transport
    /// or embedder around this API serves that the API cannot know of
    /// itself, such as the sockets it is listening on. A name already
    /// there is not repeated.
    pub fn add_capability(&mut self, name: &str) {
        if !self.capabilities.iter().any(|known| known == name) {
            self.capabilities.push(name.to_owned());
        }
    }

    /// What stops this API's jobs from another thread; see [`Stopper`].
    pub fn stopper(&self) -> Stopper {
        Stopper {
            book: Arc::clone(&self.book),
            cutouts: Arc::clone(&self.cutouts),
        }
    }

    /// [`Request::ExportStatus`].
    pub fn job_status(&mut self, job: &str) -> Result<JobStatus, ApiError> {
        self.jobs.reap(&self.book);
        self.book.status(job).ok_or_else(|| {
            ApiError::new(
                ErrorCode::NotFound,
                format!("no job {job}: it never ran, or ended long ago"),
            )
        })
    }

    /// The export slot, for an embedder that shares it with a window.
    pub fn exporter(&self) -> Exporter {
        self.exporter.clone()
    }

    /// Takes an embedder's export slot in place of its own, so "one export
    /// at a time" holds across a window and this API together.
    pub fn share_exporter(&mut self, exporter: Exporter) {
        self.exporter = exporter;
    }

    /// Takes an embedder's speech model in place of its own: one model
    /// loaded in the process, and one transcription at a time across a
    /// window and this API.
    pub fn share_transcriber(&mut self, transcriber: Arc<concat_speech::Transcriber>) {
        self.transcriber = transcriber;
    }

    /// Takes an embedder's choices for a transcription that names no
    /// speech model or no language, as it keeps them: a window's, so its
    /// callers' captions are heard as the window would hear them at the
    /// time. Without them such a transcription is heard by the most
    /// accurate installed model, its language by ear.
    pub fn hear_by_default(&mut self, hearing: DefaultHearing) {
        self.hearing = hearing;
    }

    /// Takes an embedder's choices for the captions its callers place, as
    /// it keeps them: a window's, so they come out as its Captions sheet
    /// would place them at the time - in its look, and where and as large
    /// as it places them unless a request names a look, placement, size,
    /// length, word effect or keyword switch.
    /// Without them captions are placed in the plain look, near the bottom
    /// and medium-sized.
    pub fn caption_by_default(&mut self, captioning: DefaultCaptioning) {
        self.captioning = captioning;
    }

    /// Takes an embedder's reading-aloud model in place of its own, on the
    /// terms of [`Api::share_transcriber`].
    pub fn share_speech(&mut self, speech: Arc<concat_speech::Speech>) {
        self.speech = speech;
    }

    /// Takes an embedder's slot for reversed copies in place of its own, so
    /// one reverse at a time holds across a window and this API.
    pub fn share_reversers(&mut self, reversers: Arc<concat_host::Reversers>) {
        self.reversers = reversers;
    }

    /// Takes an embedder's register of open projects in place of its own,
    /// so a folder the window has open is refused here, and the other way
    /// round.
    pub fn share_open_projects(&mut self, open: OpenProjects) {
        self.open = open;
    }

    /// Takes the way to the window's open project: a request naming it is
    /// run there while [`WindowLink::live`] says so, and refused as before
    /// while it does not. Pairs with [`Api::share_open_projects`], whose
    /// register says which project that is. [`Api::version`] names the
    /// `project.live` capability while the window lends it, and only then.
    pub fn share_window(&mut self, window: Arc<dyn WindowLink>) {
        self.window = Some(window);
    }

    /// Confines this API to the window's project: from here on it creates,
    /// opens and instantiates nothing of its own - each is refused - so a
    /// request naming any other project finds it not open. For a server
    /// made for one caller that is to work on what is on screen and
    /// nothing else - an assistant inside the window - and that so never
    /// holds a project the window's own server, or the window, might want.
    /// The speech models and the templates are the app's, not the
    /// project's: downloading or removing a model and saving a template are
    /// refused too; listing either is not.
    pub fn live_only(&mut self) {
        self.live_only = true;
        self.add_capability("project.liveOnly");
    }

    /// The refusal for a project a live-only API will not take on.
    fn not_the_window_s(&self, path: &str) -> Result<(), ApiError> {
        if !self.live_only {
            return Ok(());
        }
        Err(ApiError::new(
            ErrorCode::Refused,
            format!(
                "{path} is not the project open in the window, and this server edits only that one"
            ),
        ))
    }

    /// The refusal for a change to the app's own things - its speech
    /// models, its templates - which a live-only API leaves to the person;
    /// `where_` says where the person makes it.
    fn the_app_s(&self, where_: &str) -> Result<(), ApiError> {
        if !self.live_only {
            return Ok(());
        }
        Err(ApiError::new(
            ErrorCode::Refused,
            format!("this server edits the project open in the window and nothing else: {where_}"),
        ))
    }

    /// The window, when `path` is the project it has open and lets
    /// scripts edit. A project of the API's own is never the window's.
    fn live(&self, path: &str) -> Option<Arc<dyn WindowLink>> {
        let window = self.window.as_ref()?;
        if self.sessions.contains_key(&key_of(path))
            || self.open.holder(path) != Some(Holder::Window)
            || !window.live()
        {
            return None;
        }
        Some(Arc::clone(window))
    }

    /// Confines every write to `roots`: from here on a created project, an
    /// instantiated template, an export and a preview file must land under
    /// one of them, and any other path is `refused`. Reads - a probe, a
    /// project opened by path - are not confined. An empty list confines
    /// nothing, which is right for the process's own owner at a terminal
    /// and wrong for a socket.
    pub fn restrict_writes_to(&mut self, roots: Vec<PathBuf>) {
        self.roots = roots
            .into_iter()
            .map(|root| root.canonicalize().unwrap_or(root))
            .collect();
    }

    /// The roots writes are confined to; empty when they are not.
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// `path` as somewhere this API may write, or why not.
    fn writable(&self, path: &str) -> Result<(), ApiError> {
        if self.roots.is_empty() {
            return Ok(());
        }
        let outside = || {
            let roots = self
                .roots
                .iter()
                .map(|root| root.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            ApiError::new(
                ErrorCode::Refused,
                format!("{path} is outside where this API writes ({roots})"),
            )
        };
        let given = Path::new(path);
        // A `..` past the part of the path that exists cannot be resolved
        // and would walk out of a root on paper while staying under it in
        // this check; there is no reason a caller needs one.
        if given
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(outside());
        }
        let target = resolved(given);
        if self.roots.iter().any(|root| target.starts_with(root)) {
            Ok(())
        } else {
            Err(outside())
        }
    }

    /// How many jobs are still running.
    pub fn running(&mut self) -> usize {
        self.jobs.reap(&self.book);
        self.jobs.running.len()
    }

    /// Waits for every running job to end. A transport calls this before
    /// it exits, so an export begun on its last line still finishes.
    pub fn finish(&mut self) {
        self.jobs.finish();
    }

    /// Runs one request. The response is what the request is worth; a job
    /// it begins reports through the sink from then on.
    pub fn dispatch(&mut self, request: Request) -> Response {
        self.jobs.reap(&self.book);
        self.land();
        self.run(request).into()
    }

    fn run(&mut self, request: Request) -> Result<Reply, ApiError> {
        let view = |view: EditorView| Ok(Reply::View(Box::new(view)));
        match request {
            Request::Version => Ok(Reply::Version(self.version())),
            Request::ProjectCreate {
                location,
                name,
                video,
            } => view(self.create(&location, &name, video.unwrap_or_default())?),
            Request::ProjectOpen { path } => view(self.open(&path)?),
            Request::ProjectClose { path, save } => {
                self.close(&path, save)?;
                Ok(Reply::Done(Done {}))
            }
            Request::ProjectList => Ok(Reply::Projects(self.recents())),
            Request::ProjectGet { path } => view(self.view_of(&path)?),
            Request::ProjectDocument { path } => {
                Ok(Reply::Document(self.session(&path)?.document()))
            }
            Request::ProjectSave { path, name } => {
                self.save(&path, name.as_deref())?;
                Ok(Reply::Done(Done {}))
            }
            Request::ProjectSetVideo { path, video } => view(self.set_video(&path, video)?),
            Request::EditApply { path, command } => view(self.apply(&path, *command)?),
            Request::EditUndo { path } => view(self.undo(&path)?),
            Request::EditRedo { path } => view(self.redo(&path)?),
            Request::MediaProbe { path } => {
                Ok(Reply::Media(media::probe(&path).map_err(ApiError::failed)?))
            }
            Request::MediaImport { path, file } => view(self.import(&path, &file)?),
            Request::CatalogueList { kind } => Ok(Reply::Packages(catalogue(kind.as_deref())?)),
            Request::TemplateList => Ok(Reply::Templates(templates::list(&self.dirs.config))),
            Request::ShapesList => Ok(Reply::Shapes(shape_cards())),
            Request::SoundsList => Ok(Reply::Sounds(builtin_sounds())),
            Request::SoundsPlace {
                path,
                sound_id,
                start,
            } => view(self.place_sound(&path, &sound_id, start)?),
            Request::ClipsBounds { path } => Ok(Reply::Bounds(self.bounds(&path)?)),
            Request::ProjectCover {
                path,
                output,
                width,
                height,
            } => Ok(Reply::Written(self.cover(
                &path,
                &output,
                width.zip(height),
            )?)),
            Request::TemplateInstantiate {
                template,
                location,
                name,
                fills,
            } => view(self.instantiate(&template, &location, &name, fills)?),
            Request::TemplateSave { path, name } => {
                Ok(Reply::Template(self.save_template(&path, &name)?))
            }
            Request::ExportRun { path, spec } => Ok(Reply::Started(self.export(&path, &spec)?)),
            Request::CaptionsTranscribe {
                path,
                clip_id,
                model,
                language,
            } => Ok(Reply::Started(
                self.transcribe(&path, &clip_id, model, language)?,
            )),
            Request::CaptionsPlace {
                path,
                clip_id,
                segments,
                placement,
                size,
                length,
                word_effect,
                keywords,
            } => view(self.place_captions(
                &path,
                &clip_id,
                &segments,
                placement.as_deref(),
                size.as_deref(),
                length.as_deref(),
                word_effect.as_deref(),
                keywords,
            )?),
            Request::CaptionsAdd {
                path,
                captions,
                style,
                offset_y,
                word_effect,
                keywords,
            } => view(self.add_captions(
                &path,
                &captions,
                style,
                offset_y,
                word_effect.as_deref(),
                keywords,
            )?),
            Request::CaptionsCancel { job } => {
                self.cancel_transcription(&job)?;
                Ok(Reply::Done(Done {}))
            }
            Request::ModelsList => Ok(Reply::Models(self.models()?)),
            Request::MediaFilmstrip {
                file,
                from,
                to,
                count,
                height,
            } => Ok(Reply::Picture(filmstrip(&file, from, to, count, height)?)),
            Request::MediaPeaks {
                path,
                file,
                stream,
                per_second,
            } => {
                let project = match path.as_deref() {
                    Some(path) => Some(self.folder_of(path)?),
                    None => None,
                };
                Ok(Reply::Peaks(peaks(
                    &file,
                    stream,
                    project.as_deref(),
                    per_second,
                )?))
            }
            Request::ModelsDownload { kind, id } => {
                Ok(Reply::Started(self.download_model(&kind, id)?))
            }
            Request::ModelsDelete { kind, id } => {
                self.delete_model(&kind, &id)?;
                Ok(Reply::Done(Done {}))
            }
            Request::SpeechSpeak {
                path,
                text,
                model,
                voice,
                speed,
            } => Ok(Reply::Started(
                self.speak(&path, text, model, voice, speed)?,
            )),
            Request::SpeechReadTitles {
                path,
                clip_ids,
                track_id,
                model,
                voice,
                speed,
            } => Ok(Reply::Started(self.read_titles(
                &path,
                &clip_ids,
                track_id.as_deref(),
                model,
                voice,
                speed,
            )?)),
            Request::SpeechNarrate {
                path,
                text,
                start,
                model,
                voice,
                speed,
            } => Ok(Reply::Started(
                self.narrate(&path, &text, start, model, voice, speed)?,
            )),
            Request::SpeechCancel { job } => {
                self.cancel_reading(&job)?;
                Ok(Reply::Done(Done {}))
            }
            Request::ClipsFreeze {
                path,
                clip_id,
                time,
                duration,
            } => view(self.freeze(&path, &clip_id, time, duration)?),
            Request::ClipsCutSilences {
                path,
                clip_id,
                min_silence,
                pad,
                ripple,
            } => view(self.cut_silences(&path, &clip_id, min_silence, pad, ripple)?),
            Request::ClipsAutoDuck {
                path,
                clip_id,
                level,
                attack,
                release,
            } => view(self.auto_duck(&path, &clip_id, level, attack, release)?),
            Request::ClipsReframe { path, clip_id } => view(self.reframe(&path, &clip_id)?),
            Request::ClipsReplace {
                path,
                clip_id,
                file,
            } => view(self.replace(&path, &clip_id, &file)?),
            Request::ClipsReverse { path, clip_id } => {
                Ok(Reply::Started(self.reverse(&path, &clip_id)?))
            }
            Request::ClipsUseReversed {
                path,
                clip_id,
                file,
                source_start,
                covered,
            } => view(self.use_reversed(&path, &clip_id, &file, source_start, covered)?),
            Request::ReverseCancel { job } => {
                self.cancel_reverse(&job)?;
                Ok(Reply::Done(Done {}))
            }
            Request::ExportCancel { job } => {
                self.cancel(&job)?;
                Ok(Reply::Done(Done {}))
            }
            Request::ExportStatus { job } => Ok(Reply::Job(self.job_status(&job)?)),
            Request::PreviewFrame {
                path,
                time,
                output,
                width,
                height,
            } => {
                let size = width.zip(height);
                match output {
                    Some(output) => Ok(Reply::Written(self.frame(&path, time, &output, size)?)),
                    None => Ok(Reply::Picture(self.picture(&path, time, size)?)),
                }
            }
        }
    }

    /// [`Request::Version`].
    pub fn version(&self) -> VersionInfo {
        VersionInfo {
            api_version: API_VERSION.to_owned(),
            concat: env!("CARGO_PKG_VERSION").to_owned(),
            dirs: Dirs::from(&self.dirs),
            capabilities: {
                let mut capabilities = self.capabilities.clone();
                if self.monitor.has_gpu() {
                    capabilities.push("gpu".to_owned());
                }
                // Asked at every call, as the switch is read at every call:
                // a caller is told what it would get now.
                if self.window.as_ref().is_some_and(|window| window.live()) {
                    capabilities.push("project.live".to_owned());
                }
                capabilities
            },
        }
    }

    /// [`Request::ProjectCreate`]: the folder, its manifest, and a session
    /// on it, remembered in recents like a project the window made.
    pub fn create(
        &mut self,
        location: &str,
        name: &str,
        video: VideoSettings,
    ) -> Result<EditorView, ApiError> {
        self.not_the_window_s(location)?;
        // What a create writes is the project's own folder, so that is what
        // has to be under a root: a caller confined to one project folder
        // may still make it in the folder above.
        let folder = Path::new(location).join(projects::folder_name(name));
        self.writable(&folder.to_string_lossy())?;
        let info = projects::create(
            location,
            name,
            video.width,
            video.height,
            video.rate_num,
            video.rate_den,
            video.canvas,
        )
        .map_err(ApiError::failed)?;
        self.adopt(info)
    }

    /// [`Request::ProjectOpen`].
    pub fn open(&mut self, path: &str) -> Result<EditorView, ApiError> {
        let key = key_of(path);
        if let Some(session) = self.sessions.get(&key) {
            return Ok(session.view());
        }
        // The window's, lent: nothing to claim and nothing to remember.
        // Every call naming it runs in the window while it is lent, before
        // an open as after a `project.close`; this only answers with it as
        // the window has it.
        if let Some(window) = self.live(path) {
            return window.view(path);
        }
        self.not_the_window_s(path)?;
        let info = projects::open(path).map_err(ApiError::failed)?;
        self.adopt(info)
    }

    /// Opens a session on a project the host just described and puts it at
    /// the front of the recents list.
    fn adopt(&mut self, info: ProjectInfo) -> Result<EditorView, ApiError> {
        self.not_the_window_s(&info.path)?;
        if let Err(refusal) = self.open.claim(&info.path, Holder::Api) {
            // A window holding it is the case an agent meets: say how to
            // go through that window instead of around it.
            let how = match &refusal {
                Refusal::Elsewhere(owner) if owner.role == "window" => {
                    ". To work on it from an agent, turn on Settings > Automation in that window, with \"Let scripts edit the project that's open\", and start the agent's MCP server with `--mcp window`"
                }
                Refusal::Elsewhere(_) => ". Close it there first",
                Refusal::Here(Holder::Window) if self.window.is_some() => {
                    ". To let a script edit it, turn on \"Let scripts edit the project that's open\" in Settings > Automation"
                }
                Refusal::Here(_) => "",
            };
            return Err(ApiError::new(
                ErrorCode::Refused,
                format!("{} is {refusal}{how}", info.path),
            ));
        }
        let session = match Session::open_info(&info) {
            Ok(session) => session,
            Err(error) => {
                self.open.release(&info.path);
                return Err(ApiError::failed(error));
            }
        };
        // Recents are a convenience for the launch screen; a machine whose
        // config folder cannot be written still edits.
        let _ = projects::remember(&self.dirs.config, &info);
        let view = session.view();
        self.sessions.insert(key_of(&info.path), session);
        Ok(view)
    }

    /// [`Request::ProjectClose`].
    ///
    /// The project open in the window, lent, is not closed and nothing is
    /// let go: the window keeps it, unsaved edits and all, and every later
    /// call naming it still runs in the window - the API serves every
    /// connection alike and knows no caller to let go of. With `save` it is
    /// saved first, as the window's Save does; otherwise this does nothing.
    /// Turning the window's switch off is what stops scripts editing it.
    pub fn close(&mut self, path: &str, save: bool) -> Result<(), ApiError> {
        if let Some(window) = self.live(path) {
            if save {
                window.save(path)?;
            }
            return Ok(());
        }
        if save {
            self.save(path, None)?;
        }
        let closed = self
            .sessions
            .remove(&key_of(path))
            .map(drop)
            .ok_or_else(|| not_open(path));
        if closed.is_ok() {
            self.open.release(path);
        }
        closed
    }

    /// The graphics adapter `preview.frame` draws on, as its back end and
    /// its name, or None when it draws on the processor.
    pub fn adapter(&self) -> Option<(String, String)> {
        self.monitor.adapter()
    }

    /// [`Request::ProjectList`].
    pub fn recents(&self) -> Vec<ProjectInfo> {
        projects::list(&self.dirs.config)
    }

    /// [`Request::ProjectSave`].
    pub fn save(&mut self, path: &str, name: Option<&str>) -> Result<(), ApiError> {
        let renames = name.is_some_and(|name| !name.trim().is_empty());
        match self.live(path) {
            // A rename moves the window's title and its recents; that is
            // the window's to do.
            Some(_) if renames => Err(ApiError::new(
                ErrorCode::Refused,
                format!("{path} is open in the window: rename it there"),
            )),
            Some(window) => window.save(path),
            None => self.session_mut(path)?.save(name).map_err(ApiError::failed),
        }
    }

    /// [`Request::ProjectSetVideo`].
    pub fn set_video(&mut self, path: &str, video: VideoSettings) -> Result<EditorView, ApiError> {
        match self.live(path) {
            Some(window) => window.set_video(path, video),
            None => self.session_mut(path)?.set_video(video).map_err(refused),
        }
    }

    /// [`Request::EditApply`].
    pub fn apply(&mut self, path: &str, command: Command) -> Result<EditorView, ApiError> {
        match self.live(path) {
            Some(window) => window.apply(path, command),
            None => self.session_mut(path)?.apply(command).map_err(refused),
        }
    }

    /// [`Request::EditUndo`].
    pub fn undo(&mut self, path: &str) -> Result<EditorView, ApiError> {
        match self.live(path) {
            Some(window) => window.undo(path),
            None => Ok(self.session_mut(path)?.undo()),
        }
    }

    /// [`Request::EditRedo`].
    pub fn redo(&mut self, path: &str) -> Result<EditorView, ApiError> {
        match self.live(path) {
            Some(window) => window.redo(path),
            None => Ok(self.session_mut(path)?.redo()),
        }
    }

    /// [`Request::MediaImport`]: the probe and the add, as one.
    pub fn import(&mut self, path: &str, file: &str) -> Result<EditorView, ApiError> {
        let item = media::probe(file).map_err(ApiError::failed)?.to_new_media();
        self.apply(path, Command::AddMedia { item })
    }

    /// [`Request::TemplateInstantiate`].
    pub fn instantiate(
        &mut self,
        template: &str,
        location: &str,
        name: &str,
        fills: Vec<Fill>,
    ) -> Result<EditorView, ApiError> {
        self.not_the_window_s(location)?;
        self.writable(location)?;
        // Every file is probed before anything is made, so a bad path
        // refuses the whole request rather than leaving a folder behind.
        let fills = fills
            .into_iter()
            .map(|fill| {
                Ok(SlotFill {
                    media_id: fill.media_id,
                    item: media::probe(&fill.file)
                        .map_err(ApiError::failed)?
                        .to_new_media(),
                })
            })
            .collect::<Result<Vec<SlotFill>, ApiError>>()?;
        let info =
            templates::instantiate(template, location, name, fills).map_err(ApiError::failed)?;
        self.adopt(info)
    }

    /// [`Request::TemplateSave`].
    pub fn save_template(
        &mut self,
        path: &str,
        name: &str,
    ) -> Result<concat_host::templates::TemplateInfo, ApiError> {
        self.the_app_s("templates are saved from the window's File menu")?;
        let session = self.session(path)?;
        templates::save(
            &self.dirs.config,
            &session.document(),
            &session.settings(),
            session.path(),
            name,
        )
        .map_err(ApiError::failed)
    }

    /// [`Request::ExportRun`]: what the window's Export sheet does, in its
    /// order, on a thread of its own. Masks first, because the frame loop
    /// reads whatever is in the project's cache and draws the picture as
    /// shot where there is none; then the render, with the titles already
    /// painted here and rejoining the clip list as stills.
    pub fn export(&mut self, path: &str, spec: &ExportSpec) -> Result<Started, ApiError> {
        self.writable(&spec.output)?;
        let session = self.session(path)?;
        if session.project().active().clips.is_empty() {
            return Err(ApiError::new(
                ErrorCode::Refused,
                "There is nothing on the timeline to export",
            ));
        }
        let settings = session.settings();
        let (width, height) = checked_size(
            spec.width.unwrap_or(settings.width),
            spec.height.unwrap_or(settings.height),
        )?;
        if let Some(crf) = spec.crf
            && crf > MAX_CRF
        {
            return Err(ApiError::invalid(format!("crf {crf} is over {MAX_CRF}")));
        }
        let rate_num = spec.rate_num.unwrap_or(settings.rate_num);
        let rate_den = spec.rate_den.unwrap_or(settings.rate_den);
        checked_rate(rate_num, rate_den)?;
        let hdr = session.video().color_space.is_hdr() && spec.hdr.unwrap_or(true);
        let codec = match spec.codec.as_deref() {
            None if hdr => export::VideoCodec::Hevc,
            None => export::VideoCodec::H264,
            Some(name) => export::VideoCodec::parse(name).ok_or_else(|| {
                ApiError::invalid(format!(
                    "unknown codec {name:?}: h264, hevc, av1, prores-4444 or vp9-alpha"
                ))
            })?,
        };
        if hdr && codec == export::VideoCodec::H264 {
            return Err(ApiError::invalid(
                "H.264 does not carry HDR: hevc or av1, or hdr false for SDR".to_owned(),
            ));
        }
        let color_range = match spec.color_range.as_deref() {
            None => export::ColorRange::Limited,
            Some(name) => export::ColorRange::parse(name).ok_or_else(|| {
                ApiError::invalid(format!("unknown colour range {name:?}: limited or full"))
            })?,
        };
        let host_spec = export::ExportSpec {
            output: spec.output.clone(),
            crf: spec.crf.unwrap_or(DEFAULT_CRF),
            preset: spec
                .preset
                .clone()
                .unwrap_or_else(|| DEFAULT_PRESET.to_owned()),
            codec,
            ten_bit: spec.ten_bit.unwrap_or(false),
            rate_mode: export::RateMode::Vbr,
            bitrate_kbps: 0,
            color_range,
            hdr,
        };

        let project_path = session.path().to_owned();
        let project_dir = PathBuf::from(&project_path);
        let masks: Vec<(String, AnalyseRequest)> =
            Cutouts::requests(session.project(), &project_dir)
                .into_iter()
                .filter(|(_, request)| Cutouts::outstanding(request) != 0)
                .collect();
        let steadies: Vec<(String, StabilizeRequest)> =
            Stabilizers::requests(session.project(), &project_dir)
                .into_iter()
                .filter(|(_, request)| !Stabilizers::outstanding(request).is_empty())
                .collect();
        // In a worker where this program serves them, as the window's own
        // exports are: a crash there is an `export.failed` for the caller,
        // not this process gone (#762). The worker paints the titles.
        let render = match concat_host::export_apart::program() {
            Some(_) => Render::Apart(Box::new(concat_host::export_apart::Order::new(
                session.project().clone(),
                project_dir.clone(),
                &host_spec,
                width,
                height,
                rate_num,
                rate_den,
            ))),
            None => {
                let titles = self.title_clips(&session, width, height);
                let mut request = export::request(&session, &host_spec, titles);
                request.width = width;
                request.height = height;
                request.rate_num = rate_num;
                request.rate_den = rate_den;
                Render::Here(Box::new(request))
            }
        };

        let slot = self
            .exporter
            .begin()
            .map_err(|message| ApiError::new(ErrorCode::Busy, message))?;
        let started = Started {
            job: self.jobs.mint(),
            path: project_path,
            output: spec.output.clone(),
        };
        self.book.start(
            JobStatus::running(&started.job, &started.path, &started.output),
            slot.cancel_handle(),
        );
        let job = ExportJob {
            name: started.job.clone(),
            path: started.path.clone(),
            render,
            width,
            height,
            masks,
            cutouts: Arc::clone(&self.cutouts),
            steadies,
            stabilizers: Arc::clone(&self.stabilizers),
            events: Arc::clone(&self.events),
        };
        // On the scheduler's foreground lane, across the cores it grants:
        // the export takes its turn with whatever else in the process
        // computes, the window's jobs included when the API is the
        // window's own.
        use concat_host::jobs::sched::{End, Job, Lane};
        let ticket = concat_host::jobs::scheduler().submit_then(
            Job::infallible(Lane::Foreground, move |_| job.run(slot))
                .label("export")
                .wide(),
            |_| {},
        );
        if let Some(End::Refused(why)) = ticket.end() {
            self.book.abandon(&started.job);
            return Err(ApiError::failed(format!(
                "could not start the export: {why:?}"
            )));
        }
        self.jobs.start(started.job.clone(), "export", ticket);
        Ok(started)
    }

    /// The refusal for a cancel naming no running job of `kind`.
    fn no_such_job(&mut self, job: &str, kind: &str) -> Result<(), ApiError> {
        self.jobs.reap(&self.book);
        if self.jobs.runs(job, kind) {
            return Ok(());
        }
        Err(ApiError::new(
            ErrorCode::NotFound,
            format!("no {kind} {job} is running"),
        ))
    }

    /// [`Request::ExportCancel`]. The export slot may be the window's as
    /// well; only a job of this API's that is an export reaches it. A
    /// reading, which `export.status` follows as it follows an export, is
    /// stopped as [`Request::SpeechCancel`] stops it.
    pub fn cancel(&mut self, job: &str) -> Result<(), ApiError> {
        self.jobs.reap(&self.book);
        if self.jobs.runs(job, "reading") {
            return self.cancel_reading(job);
        }
        self.no_such_job(job, "export")?;
        // Whichever phase it is in: the analysis ahead of the render, or
        // the render itself.
        self.cutouts.cancel();
        self.stabilizers.cancel();
        self.exporter.cancel();
        Ok(())
    }

    /// [`Request::ClipsBounds`]: each title's and shape's block as the
    /// painter left it at the timeline's own size, in fractions of it.
    fn bounds(&self, path: &str) -> Result<Vec<ClipBounds>, ApiError> {
        let session = self.session(path)?;
        let settings = session.settings();
        let (width, height) = checked_size(settings.width, settings.height)?;
        let (w, h) = (f64::from(width), f64::from(height));
        Ok(self
            .titles
            .clips_live(session.project(), width, height)
            .into_iter()
            .map(|title| ClipBounds {
                clip_id: title.clip_id,
                width: f64::from(title.block.0) / w,
                height: f64::from(title.block.1) / h,
                offset_x: f64::from(title.offset.0) / w,
                offset_y: f64::from(title.offset.1) / h,
            })
            .collect())
    }

    /// The timeline's titles painted for a `width` × `height` frame, as
    /// the stills that stand in for them.
    fn title_clips(&self, session: &Session, width: u32, height: u32) -> Vec<ExportClip> {
        self.titles
            .clips(session.project(), width, height)
            .into_iter()
            .map(|title| title.clip)
            .collect()
    }

    /// [`Request::PreviewFrame`] with an output: the paused monitor's true
    /// frame, to a file.
    pub fn frame(
        &mut self,
        path: &str,
        time: f64,
        output: &str,
        size: Option<(u32, u32)>,
    ) -> Result<Written, ApiError> {
        self.writable(output)?;
        let (width, height, pixels) = self.pixels(path, time, size)?;
        write_png(Path::new(output), width, height, &pixels)?;
        Ok(Written {
            path: output.to_owned(),
            width,
            height,
        })
    }

    /// [`Request::ProjectCover`]: the cover, to a file.
    pub fn cover(
        &mut self,
        path: &str,
        output: &str,
        size: Option<(u32, u32)>,
    ) -> Result<Written, ApiError> {
        self.writable(output)?;
        let session = self.session(path)?;
        let settings = session.settings();
        let (width, height) = size.unwrap_or((settings.width, settings.height));
        let (width, height) = checked_size(width, height)?;
        let cover = session.project().cover.clone();
        let length = session.project().active().duration();
        let pixels = match cover {
            Some(Cover::Picture { path: file }) => picture_cover(&file, width, height)?,
            Some(Cover::Frame { time }) => {
                self.pixels_of(&session, time.min(length), Some((width, height)))?
                    .2
            }
            None => {
                self.pixels_of(&session, early_frame(length), Some((width, height)))?
                    .2
            }
        };
        write_png(Path::new(output), width, height, &pixels)?;
        Ok(Written {
            path: output.to_owned(),
            width,
            height,
        })
    }

    /// [`Request::PreviewFrame`] without one: the same frame, inline.
    pub fn picture(
        &mut self,
        path: &str,
        time: f64,
        size: Option<(u32, u32)>,
    ) -> Result<Picture, ApiError> {
        let (width, height, pixels) = self.pixels(path, time, size)?;
        let mut png = Vec::new();
        encode_png(&mut png, width, height, &pixels)
            .map_err(|error| ApiError::failed(format!("could not encode the frame: {error}")))?;
        Ok(Picture {
            width,
            height,
            png: base64::engine::general_purpose::STANDARD.encode(png),
        })
    }

    /// The composited RGBA frame at `time`.
    fn pixels(
        &mut self,
        path: &str,
        time: f64,
        size: Option<(u32, u32)>,
    ) -> Result<(u32, u32, Vec<u8>), ApiError> {
        let session = self.session(path)?;
        self.pixels_of(&session, time, size)
    }

    /// [`Api::pixels`] of a session in hand: one read of the window's
    /// project serves the whole frame, its titles included.
    fn pixels_of(
        &self,
        session: &Session,
        time: f64,
        size: Option<(u32, u32)>,
    ) -> Result<(u32, u32, Vec<u8>), ApiError> {
        let settings = session.settings();
        let (width, height) = size.unwrap_or((settings.width, settings.height));
        let (width, height) = checked_size(width, height)?;
        let mut clips = session.flattened_clips();
        // Painted at the timeline's size in memory, whatever size this
        // frame is: the compositor scales them as it scales any picture.
        clips.extend(self.title_pictures_in(session)?);
        let pixels = self
            .monitor
            .frame(
                Arc::new(clips),
                &settings,
                FrameSpec {
                    time,
                    width,
                    height,
                    moving: false,
                    proxy: false,
                    color_space: session.video().color_space,
                    canvas: session.video().canvas,
                    nearest: false,
                },
            )
            .map_err(ApiError::failed)?;
        Ok((width, height, pixels))
    }

    /// The folder of the open project at `path`, for a request that needs
    /// no more of it: the window's, lent, without a copy of its session.
    fn folder_of(&self, path: &str) -> Result<String, ApiError> {
        if self.live(path).is_some() {
            return Ok(key_of(path));
        }
        Ok(self.session(path)?.path().to_owned())
    }

    /// The session to read `path` from: the API's own, or a copy of the
    /// window's when it lends it.
    fn session(&self, path: &str) -> Result<Held<'_>, ApiError> {
        if let Some(window) = self.live(path) {
            return Ok(Held::Window(Box::new(window.snapshot(path)?)));
        }
        self.sessions
            .get(&key_of(path))
            .map(Held::Here)
            .ok_or_else(|| not_open(path))
    }

    /// [`Request::CaptionsTranscribe`]: the clip's sound heard on the
    /// scheduler's background lane, its words coming back as an event. A
    /// request that names no model or no language is heard as
    /// [`Api::hear_by_default`] says. The run is stopped by its job's own
    /// flag, so a cancel of the job and a server stopping end it, and
    /// never a run that is not this API's.
    fn transcribe(
        &mut self,
        path: &str,
        clip_id: &str,
        model: Option<String>,
        language: Option<String>,
    ) -> Result<Started, ApiError> {
        let (request, project_path) = {
            let session = self.session(path)?;
            let project = session.project();
            let clip = project
                .active()
                .clip(clip_id)
                .ok_or_else(|| ApiError::invalid(format!("no clip {clip_id} on the timeline")))?;
            let media = project
                .media_by_id(&clip.media_id)
                .ok_or_else(|| ApiError::invalid(format!("clip {clip_id} has no file to hear")))?;
            let hearing = self.hearing.get();
            let language = language.or(hearing.language);
            let model = match model {
                Some(model) => model,
                None => self.default_transcriber(hearing.model.as_deref(), language.as_deref())?,
            };
            let request = concat_speech::transcribe::TranscribeRequest {
                path: media.path.clone(),
                audio_stream: clip.audio_stream,
                source_start: clip.source_start,
                window: clip.duration * clip.speed,
                language: (!concat_speech::transcribe::english_only(&model))
                    .then_some(language)
                    .flatten(),
                model_id: model,
            };
            (request, session.path().to_owned())
        };
        let started = Started {
            job: self.jobs.mint(),
            path: project_path.clone(),
            output: String::new(),
        };
        let job = started.job.clone();
        let clip_id = clip_id.to_owned();
        let transcriber = Arc::clone(&self.transcriber);
        let dirs = self.dirs.clone();
        let events = Arc::clone(&self.events);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.background_stopped_by(started, "transcription", Arc::clone(&stop), move || {
            let said = {
                let (job, path, events) = (job.clone(), project_path.clone(), Arc::clone(&events));
                move |stage: concat_speech::JobStage| {
                    let (stage, fraction) = match stage {
                        concat_speech::JobStage::Reading => ("reading", 0.0),
                        concat_speech::JobStage::Loading => ("loading", 0.0),
                        concat_speech::JobStage::Working { done, .. } => ("hearing", done),
                    };
                    events(Event::CaptionsProgress {
                        job: job.clone(),
                        path: path.clone(),
                        stage: stage.to_owned(),
                        fraction,
                    });
                }
            };
            match transcriber.transcribe_stopped_by(&dirs, &request, stop, said) {
                Ok(segments) => Event::CaptionsDone {
                    job,
                    path: project_path,
                    clip_id,
                    segments: segments
                        .into_iter()
                        .map(|segment| CaptionSegment {
                            start: segment.start,
                            end: segment.end,
                            text: segment.text,
                            words: segment
                                .words
                                .into_iter()
                                .map(|word| CaptionWord {
                                    start: word.start,
                                    end: word.end,
                                    text: word.text,
                                })
                                .collect(),
                        })
                        .collect(),
                },
                Err(halt) => Event::CaptionsFailed {
                    job,
                    path: project_path,
                    error: halt_error(halt, "The transcription was cancelled"),
                },
            }
        })
    }

    /// The speech model a transcription of `language` that names none is
    /// heard with, of those on this machine, the embedder having `chosen`
    /// one; see [`pick_transcriber`].
    fn default_transcriber(
        &self,
        chosen: Option<&str>,
        language: Option<&str>,
    ) -> Result<String, ApiError> {
        let status = concat_speech::Transcriber::status(&self.dirs).map_err(ApiError::failed)?;
        let installed: Vec<(&str, bool)> = status
            .models
            .iter()
            .filter(|model| model.downloaded)
            .map(|model| (model.id.as_str(), model.english_only))
            .collect();
        pick_transcriber(&installed, chosen, language).ok_or_else(|| {
            let message = if installed.is_empty() {
                "no speech model is downloaded - see Settings > Transcriber".to_owned()
            } else {
                format!(
                    "no downloaded speech model hears {} - see Settings > Transcriber",
                    language.unwrap_or_default()
                )
            };
            ApiError::new(ErrorCode::NotFound, message)
        })
    }

    /// [`Request::CaptionsPlace`]: heard words as captions over the clip
    /// they were heard in, cut and lit as the window's Captions sheet
    /// would, in one undo step - in the sheet's look, and where and as
    /// large as it places them unless the request says (see
    /// [`Api::caption_by_default`]).
    #[allow(clippy::too_many_arguments)]
    fn place_captions(
        &mut self,
        path: &str,
        clip_id: &str,
        segments: &[CaptionSegment],
        placement: Option<&str>,
        size: Option<&str>,
        length: Option<&str>,
        word_effect: Option<&str>,
        keywords: Option<bool>,
    ) -> Result<EditorView, ApiError> {
        use concat_host::captions::{
            CAPTION_OFFSETS, CAPTION_SIZES, Heard, Length, Word, caption_look, heard_cues,
            place_captions,
        };
        let chosen = self.captioning.get();
        let offset = match placement {
            None => chosen.offset_y.unwrap_or(CAPTION_OFFSETS[0]),
            Some("bottom") => CAPTION_OFFSETS[0],
            Some("middle") => CAPTION_OFFSETS[1],
            Some("top") => CAPTION_OFFSETS[2],
            Some(other) => {
                return Err(ApiError::invalid(format!(
                    "unknown placement {other:?}: top, middle or bottom"
                )));
            }
        };
        let font_size = match size {
            None => chosen.font_size.unwrap_or(CAPTION_SIZES[1]),
            Some("small") => CAPTION_SIZES[0],
            Some("medium") => CAPTION_SIZES[1],
            Some("large") => CAPTION_SIZES[2],
            Some(other) => {
                return Err(ApiError::invalid(format!(
                    "unknown size {other:?}: small, medium or large"
                )));
            }
        };
        let length = match length {
            None => chosen.length.unwrap_or(Length::Short),
            Some("line") => Length::Line,
            Some("short") => Length::Short,
            Some("word") => Length::Word,
            Some(other) => {
                return Err(ApiError::invalid(format!(
                    "unknown length {other:?}: line, short or word"
                )));
            }
        };
        let effect = word_effect_named(word_effect, chosen.effect)?;
        let keywords = keywords.or(chosen.keywords).unwrap_or(false);
        let (start, speed) = {
            let session = self.session(path)?;
            let clip =
                session.project().active().clip(clip_id).ok_or_else(|| {
                    ApiError::invalid(format!("no clip {clip_id} on the timeline"))
                })?;
            (clip.start, clip.speed)
        };
        let heard: Vec<Heard> = segments
            .iter()
            .map(|segment| Heard {
                start: segment.start,
                end: segment.end,
                text: segment.text.clone(),
                words: segment
                    .words
                    .iter()
                    .map(|word| Word {
                        start: word.start,
                        end: word.end,
                        text: word.text.clone(),
                    })
                    .collect(),
            })
            .collect();
        let look = (offset, font_size);
        let base = chosen.style.as_ref();
        let style = caption_look(look, base).style;
        let cues = heard_cues(&heard, start, speed, length, effect, &style, keywords);
        let Some(command) = place_captions(cues, look, base) else {
            return Err(ApiError::invalid("there are no words to place"));
        };
        // The font the look brings, installed now that captions are set in
        // it and registered in the same undo step, as the sheet does.
        let command = match chosen.font.as_ref().and_then(CaptionFont::install) {
            Some(font) => Command::Batch {
                commands: vec![font, command],
            },
            None => command,
        };
        self.apply(path, command)
    }

    /// [`Request::CaptionsAdd`]: captions written out whole on a caption
    /// lane of their own, in one undo step - in the look of the window's
    /// Captions sheet, where and as large as it places them, with its word
    /// effect and its switch for sales words, unless the request says (see
    /// [`Api::caption_by_default`]).
    fn add_captions(
        &mut self,
        path: &str,
        captions: &[WrittenCaption],
        style: Option<concat_project::model::TextStyle>,
        offset_y: Option<f64>,
        word_effect: Option<&str>,
        keywords: Option<bool>,
    ) -> Result<EditorView, ApiError> {
        use concat_host::captions::{CAPTION_OFFSETS, CAPTION_SIZES, caption_look, written_cues};
        use concat_project::model::{CaptionLook, TextStyle};
        self.session(path)?;
        for (index, caption) in captions.iter().enumerate() {
            if !(caption.start >= 0.0 && caption.end > caption.start) {
                return Err(ApiError::invalid(format!(
                    "caption {index} ends at {} s, not after its start at {} s",
                    caption.end, caption.start
                )));
            }
        }
        // Three frame heights either way of the centre, as a title's
        // offset may go: anything further is no place for a caption.
        if let Some(offset) = offset_y
            && !(-3.0..=3.0).contains(&offset)
        {
            return Err(ApiError::invalid(format!(
                "offsetY {offset} is not between -3 and 3 frame heights from the centre"
            )));
        }
        let chosen = self.captioning.get();
        let offset = offset_y.unwrap_or_else(|| chosen.offset_y.unwrap_or(CAPTION_OFFSETS[0]));
        let effect = word_effect_named(word_effect, chosen.effect)?;
        let keywords = keywords.or(chosen.keywords).unwrap_or(false);
        // A look the request brings is taken whole, at its own size, as a
        // title's style is; the sheet's is set at the sheet's size, in the
        // font its preset brings.
        let sheets = style.is_none();
        let look = match style {
            Some(style) => CaptionLook {
                style: TextStyle {
                    content: String::new(),
                    runs: Vec::new(),
                    ..style
                },
                offset_y: offset,
            },
            None => caption_look(
                (offset, chosen.font_size.unwrap_or(CAPTION_SIZES[1])),
                chosen.style.as_ref(),
            ),
        };
        let cues = written_cues(
            captions.iter().map(|caption| {
                (
                    caption.start,
                    caption.end - caption.start,
                    caption.text.clone(),
                )
            }),
            effect,
            &look.style,
            keywords,
        );
        if cues.is_empty() {
            return Err(ApiError::invalid("there are no words to place"));
        }
        let command = Command::PlaceCaptions {
            track_id: None,
            look,
            cues,
        };
        // The sheet's font, installed now that captions are set in it and
        // registered in the same undo step, as the sheet does.
        let font = sheets
            .then(|| chosen.font.as_ref().and_then(CaptionFont::install))
            .flatten();
        let command = match font {
            Some(font) => Command::Batch {
                commands: vec![font, command],
            },
            None => command,
        };
        self.apply(path, command)
    }

    /// [`Request::SoundsPlace`]: one of the sounds the app carries, its
    /// file copied into the project's `audio` folder as the Audio page's
    /// plus copies it - under the same name, so either finds the other's
    /// copy and the bin item already made from it - and laid at `start` on
    /// the first lane with room; a new bin item and its clip as one step.
    fn place_sound(&mut self, path: &str, id: &str, start: f64) -> Result<EditorView, ApiError> {
        if !(start.is_finite() && start >= 0.0) {
            return Err(ApiError::invalid(format!(
                "a sound starts at 0 s or later, not {start} s"
            )));
        }
        let sound = concat_host::sounds::builtin_catalogue()
            .and_then(|catalogue| catalogue.get(id).cloned())
            .ok_or_else(|| {
                ApiError::invalid(format!(
                    "no built-in sound {id:?}: sounds.list names the sounds this build carries"
                ))
            })?;
        // The project's folder as its session has it - the window's own
        // spelling in live mode - not the caller's, which may name the same
        // folder another way: the bin item's path must be the one the
        // window finds.
        let (folder, known): (PathBuf, Vec<(String, String)>) = {
            let session = self.session(path)?;
            let folder = Path::new(session.path()).join("audio");
            let known = session
                .project()
                .media
                .iter()
                .map(|item| (item.path.clone(), item.id.clone()))
                .collect();
            (folder, known)
        };
        let cached = concat_host::sounds::fetch_sound(
            &self.dirs,
            &sound,
            &std::sync::atomic::AtomicBool::new(false),
            &mut |_, _| {},
        )
        .map_err(|halt| ApiError::failed(halt.to_string()))?;
        let size = std::fs::metadata(&cached)
            .map_err(|error| ApiError::failed(format!("{}: {error}", cached.display())))?
            .len();
        let stem = cached
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| sound.id.clone());
        let extension = cached
            .extension()
            .map(|extension| format!(".{}", extension.to_string_lossy()))
            .unwrap_or_default();
        // A file of that name that is not this sound - another size -
        // stays, and the copy takes a numbered name.
        let mut target = folder.join(format!("{stem}{extension}"));
        let mut n = 2;
        while target.exists()
            && std::fs::metadata(&target).map(|meta| meta.len()).ok() != Some(size)
        {
            target = folder.join(format!("{stem} {n}{extension}"));
            n += 1;
        }
        let target_text = target.to_string_lossy().into_owned();
        if let Some((_, media_id)) = known.iter().find(|(item, _)| *item == target_text) {
            return self.apply(
                path,
                Command::AddClipAtFirstFree {
                    media_id: media_id.clone(),
                    start,
                },
            );
        }
        if !target.exists() {
            std::fs::create_dir_all(&folder)
                .and_then(|()| std::fs::copy(&cached, &target).map(drop))
                .map_err(|error| {
                    ApiError::failed(format!(
                        "could not copy {} into the project: {error}",
                        sound.name
                    ))
                })?;
        }
        let summary = media::probe(&target_text).map_err(ApiError::failed)?;
        let mut item = summary.to_new_media();
        item.name = format!("{}{extension}", sound.name);
        self.apply(
            path,
            Command::PlaceFiles {
                files: vec![FileCue { item, start }],
            },
        )
    }

    /// [`Request::ModelsList`].
    fn models(&self) -> Result<ModelsInfo, ApiError> {
        let heard = concat_speech::Transcriber::status(&self.dirs).map_err(ApiError::failed)?;
        let read = concat_speech::Speech::status(&self.dirs).map_err(ApiError::failed)?;
        let family = |family: concat_speech::tts::Family| match family {
            concat_speech::tts::Family::Chatterbox => "chatterbox".to_owned(),
            concat_speech::tts::Family::System => "system".to_owned(),
            concat_speech::tts::Family::Vits => "vits".to_owned(),
            concat_speech::tts::Family::Orpheus => "orpheus".to_owned(),
            concat_speech::tts::Family::ElevenLabs => "elevenlabs".to_owned(),
        };
        Ok(ModelsInfo {
            transcribers: heard
                .models
                .into_iter()
                .map(|model| ModelInfo {
                    id: model.id,
                    label: model.label,
                    blurb: model.blurb,
                    family: String::new(),
                    english_only: model.english_only,
                    size_bytes: model.size_bytes,
                    downloaded: model.downloaded,
                })
                .collect(),
            speech: read
                .models
                .into_iter()
                .map(|model| ModelInfo {
                    id: model.id,
                    label: model.label,
                    blurb: model.blurb,
                    family: family(model.family),
                    english_only: false,
                    size_bytes: model.size_bytes,
                    downloaded: model.downloaded,
                })
                .collect(),
            voices: read
                .voices
                .into_iter()
                .map(|voice| VoiceItem {
                    id: voice.id,
                    name: voice.name,
                    family: family(voice.family),
                })
                .collect(),
        })
    }

    /// Starts `work` on the scheduler's background lane as job `started`,
    /// its outcome the event `work` hands back, the job stopped by `stop`:
    /// the flag `work` looks at, which a cancel of this job and
    /// [`Stopper::cancel_all`] - a server stopping - raise. Where `work`
    /// runs in a slot, it begins its run on `stop`
    /// ([`concat_host::SingleFlight::begin_with`]): a flag the slot made
    /// itself is one nothing here raises.
    fn background_stopped_by(
        &mut self,
        started: Started,
        label: &'static str,
        stop: Arc<std::sync::atomic::AtomicBool>,
        work: impl FnOnce() -> Event + Send + 'static,
    ) -> Result<Started, ApiError> {
        self.background_stopping(started, label, stop, move |_| work())
    }

    /// [`Api::background_stopped_by`], with `work` handed the job's stop
    /// flag `cancel` - raised by [`Request::SpeechCancel`] for a reading
    /// and by [`Stopper::cancel_all`] - to look at between the steps of a
    /// job of several. A flag a slot handed the job for its own run (a held
    /// voice's) stops the step inside it as well.
    fn background_stopping(
        &mut self,
        started: Started,
        label: &'static str,
        cancel: Arc<std::sync::atomic::AtomicBool>,
        work: impl FnOnce(&std::sync::atomic::AtomicBool) -> Event + Send + 'static,
    ) -> Result<Started, ApiError> {
        self.book.start(
            JobStatus::running(&started.job, &started.path, ""),
            Arc::clone(&cancel),
        );
        let events = Arc::clone(&self.events);
        use concat_host::jobs::sched::{End, Job, Lane};
        let ticket = concat_host::jobs::scheduler().submit_then(
            Job::infallible(Lane::Background, move |_| events(work(&cancel))).label(label),
            |_| {},
        );
        if let Some(End::Refused(why)) = ticket.end() {
            self.book.abandon(&started.job);
            return Err(ApiError::failed(format!(
                "could not start the {label}: {why:?}"
            )));
        }
        self.jobs.start(started.job.clone(), label, ticket);
        Ok(started)
    }

    /// [`Request::ModelsDownload`]. The download is stopped by its job's
    /// own flag, so a server stopping ends it - as cancelled, its slot free
    /// for a download in the window's Settings - and never one of the
    /// window's sharing the slot.
    fn download_model(&mut self, kind: &str, id: String) -> Result<Started, ApiError> {
        self.the_app_s("speech models are downloaded in Settings")?;
        let speech = match kind {
            "transcriber" => false,
            "speech" => true,
            other => {
                return Err(ApiError::invalid(format!(
                    "unknown kind {other:?}: transcriber or speech"
                )));
            }
        };
        let started = Started {
            job: self.jobs.mint(),
            path: String::new(),
            output: String::new(),
        };
        let job = started.job.clone();
        let dirs = self.dirs.clone();
        let events = Arc::clone(&self.events);
        let transcriber = Arc::clone(&self.transcriber);
        let reader = Arc::clone(&self.speech);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.background_stopped_by(started, "model download", Arc::clone(&stop), move || {
            let progress = {
                let (job, events) = (job.clone(), Arc::clone(&events));
                move |step: concat_speech::DownloadProgress| {
                    events(Event::ModelsProgress {
                        job: job.clone(),
                        id: step.id,
                        received: step.received,
                        total: step.total,
                        unpacking: step.unpacking,
                    });
                }
            };
            let outcome = if speech {
                reader.download_model_stopped_by(&dirs, &id, stop, progress)
            } else {
                transcriber.download_model_stopped_by(&dirs, &id, stop, progress)
            };
            match outcome {
                Ok(()) => Event::ModelsDone { job, id },
                Err(halt) => Event::ModelsFailed {
                    job,
                    id,
                    error: halt_error(halt, "The download was cancelled"),
                },
            }
        })
    }

    /// [`Request::ModelsDelete`].
    fn delete_model(&mut self, kind: &str, id: &str) -> Result<(), ApiError> {
        self.the_app_s("speech models are removed in Settings")?;
        match kind {
            "transcriber" => self.transcriber.delete_model(&self.dirs, id),
            "speech" => self.speech.delete_model(&self.dirs, id),
            other => {
                return Err(ApiError::invalid(format!(
                    "unknown kind {other:?}: transcriber or speech"
                )));
            }
        }
        .map_err(ApiError::failed)
    }

    /// [`Request::SpeechSpeak`].
    fn speak(
        &mut self,
        path: &str,
        text: String,
        model: String,
        voice: i32,
        speed: Option<f32>,
    ) -> Result<Started, ApiError> {
        if text.trim().is_empty() {
            return Err(ApiError::invalid("there is no text to read"));
        }
        let project = self.folder_of(path)?;
        let request = concat_speech::tts::SpeakRequest {
            model_id: model,
            voice,
            reference: None,
            text,
            speed: speed.unwrap_or(1.0),
            project: project.clone(),
        };
        let reader = self.hold_voice()?;
        let started = Started {
            job: self.jobs.mint(),
            path: project.clone(),
            output: String::new(),
        };
        let job = started.job.clone();
        let dirs = self.dirs.clone();
        let events = Arc::clone(&self.events);
        let stop = reader.stop();
        self.background_stopping(started, "reading", stop, move |_| {
            let progress = {
                let (job, path, events) = (job.clone(), project.clone(), Arc::clone(&events));
                move |stage: concat_speech::JobStage| {
                    let (stage, fraction) = match stage {
                        concat_speech::JobStage::Reading | concat_speech::JobStage::Loading => {
                            ("loading", 0.0)
                        }
                        concat_speech::JobStage::Working { done, .. } => ("reading", done),
                    };
                    events(Event::SpeechProgress {
                        job: job.clone(),
                        path: path.clone(),
                        stage: stage.to_owned(),
                        fraction,
                    });
                }
            };
            match reader.speak(&dirs, &request, progress) {
                Ok(said) => Event::SpeechDone {
                    job,
                    path: project,
                    file: said.path,
                    duration: said.duration,
                },
                Err(halt) => Event::SpeechFailed {
                    job,
                    path: project,
                    error: halt_error(halt, "The reading was cancelled"),
                },
            }
        })
    }

    /// [`Request::SpeechReadTitles`]: the titles named and those on the
    /// lane named, in timeline order.
    fn read_titles(
        &mut self,
        path: &str,
        clip_ids: &[String],
        track_id: Option<&str>,
        model: Option<String>,
        voice: Option<i32>,
        speed: Option<f32>,
    ) -> Result<Started, ApiError> {
        let lines = {
            let session = self.session(path)?;
            let timeline = session.project().active();
            if let Some(track) = track_id
                && timeline.track(track).is_none()
            {
                return Err(ApiError::invalid(format!(
                    "no lane {track} on the timeline"
                )));
            }
            if let Some(missing) = clip_ids.iter().find(|id| timeline.clip(id).is_none()) {
                return Err(ApiError::invalid(format!(
                    "no clip {missing} on the timeline"
                )));
            }
            read_aloud::lines_of(timeline.clips.iter().map(Arc::as_ref).filter(|clip| {
                clip_ids.contains(&clip.id) || track_id == Some(clip.track_id.as_str())
            }))
        };
        if lines.is_empty() {
            return Err(ApiError::invalid(
                if clip_ids.is_empty() && track_id.is_none() {
                    "name the titles to read: their clipIds, or the trackId of their lane"
                } else {
                    "there are no words to read: none of those clips is a title with words in it"
                },
            ));
        }
        let reading = self.reading(model, voice, speed)?;
        self.read_aloud(path, lines, reading)
    }

    /// [`Request::SpeechNarrate`].
    fn narrate(
        &mut self,
        path: &str,
        text: &str,
        start: f64,
        model: Option<String>,
        voice: Option<i32>,
        speed: Option<f32>,
    ) -> Result<Started, ApiError> {
        self.folder_of(path)?;
        let text = text.trim();
        if text.is_empty() {
            return Err(ApiError::invalid("there is no text to read"));
        }
        if !(start.is_finite() && start >= 0.0) {
            return Err(ApiError::invalid(format!(
                "{start} s is not a time on the timeline"
            )));
        }
        let reading = self.reading(model, voice, speed)?;
        self.read_aloud(path, vec![Line::script(start, text)], reading)
    }

    /// The voice a reading is read in: the model, voice and pace asked
    /// for, filled in from the speech models on this machine where they
    /// are not ([`Api::reading_from`]). Refused up front, before the voice
    /// is held or a job begun, for what it cannot be read with.
    fn reading(
        &self,
        model: Option<String>,
        voice: Option<i32>,
        speed: Option<f32>,
    ) -> Result<Reading, ApiError> {
        let pace = speed.unwrap_or(1.0);
        if !(0.5..=2.0).contains(&pace) {
            return Err(ApiError::invalid(format!(
                "speed {pace} is not a pace from 0.5 to 2"
            )));
        }
        let status = concat_speech::Speech::status(&self.dirs).map_err(ApiError::failed)?;
        Self::reading_from(&status, model, voice, pace)
    }

    /// The voice a reading is read in at `pace`, from the speech models
    /// `status` says this machine has: the model and voice asked for,
    /// filled in where they are not.
    ///
    /// A model named is read with, whatever its language. With none named
    /// a reading is read in a Vietnamese voice and never another: PAO's
    /// people sell in Vietnamese, and their words in an English voice are
    /// noise nobody asked for, so neither the model still loaded from the
    /// last read nor the first downloaded stands in. A Vietnamese voice
    /// named says its own model, any other voice is refused, and with no
    /// voice named it is the one downloaded - Piper, which reads most
    /// clearly, then Mimic 3 - or, with neither, a refusal saying what to
    /// download ([`no_voice`]). The voice is the model's own when none is
    /// named.
    fn reading_from(
        status: &concat_speech::tts::TtsStatus,
        model: Option<String>,
        voice: Option<i32>,
        pace: f32,
    ) -> Result<Reading, ApiError> {
        use concat_speech::tts::{self, Family};
        let downloaded: Vec<&str> = status
            .models
            .iter()
            .filter(|model| model.downloaded)
            .map(|model| model.id.as_str())
            .collect();
        let model = match (model, voice) {
            (Some(model), _) => model,
            (None, Some(voice)) => tts::own_model_of(voice)
                .ok_or_else(|| {
                    ApiError::invalid(format!(
                        "voice {voice} is not a voice of one model's own (a Vietnamese or a Mongolian one), and a reading that names no model is read in one: name the model that reads with it as well - models.list names them"
                    ))
                })?
                .to_owned(),
            // Piper, else Mimic 3, whatever language the interface is in.
            (None, None) => tts::vietnamese_default("vi", &downloaded)
                .map(|(model, _)| model.to_owned())
                .ok_or_else(|| no_voice(&status.models))?,
        };
        if !downloaded.contains(&model.as_str()) {
            return Err(if status.models.iter().any(|known| known.id == model) {
                ApiError::failed(format!(
                    "the speech model {model} is not downloaded: download it in Settings > Speech"
                ))
            } else {
                ApiError::invalid(format!(
                    "unknown speech model {model:?}: models.list names them"
                ))
            });
        }
        let family = tts::family_of(&model);
        let reads_with = |id: i32| {
            tts::voice_family(id) == Some(family)
                && !tts::is_clone(id)
                && tts::own_model_of(id).is_none_or(|own| own == model)
        };
        let voice = match voice {
            Some(voice) if reads_with(voice) => voice,
            Some(voice) => {
                return Err(ApiError::invalid(format!(
                    "{model} does not read with voice {voice}: models.list names the voices"
                )));
            }
            None => status
                .voices
                .iter()
                .map(|offered| offered.id)
                .find(|id| reads_with(*id))
                .ok_or_else(|| ApiError::failed(format!("{model} has no voice to read with")))?,
        };
        Ok(Reading {
            model,
            voice,
            pace,
            // Chatterbox and Orpheus read at their own pace; ElevenLabs is
            // not read again faster to fit, since each read is billed.
            paced: !matches!(
                family,
                Family::Chatterbox | Family::Orpheus | Family::ElevenLabs
            ),
        })
    }

    /// Reads `lines` in `reading` as one job on the scheduler's background
    /// lane - each read fitted to its line, up to [`read_aloud::MAX_RATE`]
    /// times the pace by a voice that honours one - and once every one is
    /// read places them all, their files in the bin, in one undo step: in
    /// the window, from the job's own thread; in a session of this API's,
    /// before the next request runs ([`Api::land`]). A reading, as
    /// [`Request::SpeechCancel`] knows it: stopped before its voices are
    /// placed, nothing lands. The voice is held from now until the last
    /// line is read ([`Api::hold_voice`]).
    fn read_aloud(
        &mut self,
        path: &str,
        lines: Vec<Line>,
        reading: Reading,
    ) -> Result<Started, ApiError> {
        let voice = self.hold_voice()?;
        let (stop, dirs) = (voice.stop(), self.dirs.clone());
        self.start_reading(
            path,
            lines,
            reading,
            stop,
            Box::new(move |request, progress| voice.speak(&dirs, request, progress)),
        )
    }

    /// The voice, held for a reading of this API's from the request until
    /// its last line is read, so nobody's read - the window's, another
    /// server's sharing the voice, one of this API's own - begins between
    /// two of its lines and fails it part-way. Busy while another holds
    /// it, and nothing begins.
    fn hold_voice(&self) -> Result<concat_speech::tts::Lease, ApiError> {
        self.speech.lease().map_err(|_| {
            ApiError::new(
                ErrorCode::Busy,
                "the voice is busy with another reading, here or in the window: wait for it to end, then ask again",
            )
        })
    }

    /// Starts the job that reads `lines` with `speak`, one read a request,
    /// stopped by `stop`, and places them where `path`'s project is: in the
    /// window, for the project it lends; in this API's own session else.
    fn start_reading(
        &mut self,
        path: &str,
        lines: Vec<Line>,
        reading: Reading,
        stop: Arc<std::sync::atomic::AtomicBool>,
        speak: Speak,
    ) -> Result<Started, ApiError> {
        let folder = self.folder_of(path)?;
        let landing = match self.live(path) {
            Some(window) => Landing::Window(window, path.to_owned()),
            None => Landing::Here(Arc::clone(&self.landings), folder.clone()),
        };
        let started = Started {
            job: self.jobs.mint(),
            path: folder.clone(),
            output: String::new(),
        };
        let job = ReadingJob {
            job: started.job.clone(),
            folder,
            lines,
            reading,
            events: Arc::clone(&self.events),
            landing,
        };
        self.background_stopping(started, "reading", stop, move |stop| job.run(stop, speak))
    }

    /// Lands what finished readings left for sessions of this API's own -
    /// whose state only this thread may touch - before the request about
    /// to run, so no request ever finds such a project without them. A
    /// project closed before its reading ended gets nothing.
    fn land(&mut self) {
        let landings = std::mem::take(
            &mut *self
                .landings
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for (folder, command) in landings {
            if let Some(session) = self.sessions.get_mut(&key_of(&folder)) {
                // Its numbers were checked on the job's thread, and past
                // them a placing refuses nothing: every file goes in the
                // bin, and every clip on a lane, a new one if need be.
                let _ = session.apply(command);
            }
        }
    }

    /// [`Request::SpeechCancel`]: the job's own stop flag, which is also
    /// the voice's for its reads while the job holds it, so a read of the
    /// window's or another server's - the voice is shared - is never the
    /// one stopped. A reading of titles is stopped between them too; one
    /// already placing its voices places them all the same.
    fn cancel_reading(&mut self, job: &str) -> Result<(), ApiError> {
        self.no_such_job(job, "reading")?;
        self.book.cancel(job);
        Ok(())
    }

    /// [`Request::ClipsFreeze`]: what the window's Freeze does - the still
    /// written through the same `concat_host::media::freeze_still`, then
    /// the command that splits and holds.
    fn freeze(
        &mut self,
        path: &str,
        clip_id: &str,
        time: f64,
        duration: Option<f64>,
    ) -> Result<EditorView, ApiError> {
        use concat_project::model::ClipKind;
        let still = {
            let session = self.session(path)?;
            let project = session.project();
            let clip = project
                .active()
                .clip(clip_id)
                .ok_or_else(|| ApiError::invalid(format!("no clip {clip_id} on the timeline")))?;
            match clip.kind {
                ClipKind::Image => None,
                ClipKind::Video => {
                    if time <= clip.start || time >= clip.start + clip.duration {
                        return Err(ApiError::invalid(format!(
                            "{time} s is not inside clip {clip_id}"
                        )));
                    }
                    let media = project.media_by_id(&clip.media_id).ok_or_else(|| {
                        ApiError::invalid(format!("clip {clip_id} has no file to hold"))
                    })?;
                    let seconds = clip.source_start + (time - clip.start) * clip.speed;
                    Some(
                        media::freeze_still(session.path(), &media.path, clip_id, seconds)
                            .map_err(ApiError::failed)?,
                    )
                }
                _ => {
                    return Err(ApiError::invalid(format!(
                        "clip {clip_id} is not a picture: only a video or an image holds"
                    )));
                }
            }
        };
        self.apply(
            path,
            Command::FreezeFrame {
                clip_id: clip_id.to_owned(),
                time,
                duration: Some(duration.unwrap_or(1.0)),
                still,
            },
        )
    }

    /// [`Request::ClipsCutSilences`]: what the window's Cut silences does -
    /// the stretch of the file the clip shows heard by Silero, what to keep
    /// worked out by `concat_speech::silence::keep_spans`, and the
    /// `keepSpans` edit.
    fn cut_silences(
        &mut self,
        path: &str,
        clip_id: &str,
        min_silence: Option<f64>,
        pad: Option<f64>,
        ripple: Option<bool>,
    ) -> Result<EditorView, ApiError> {
        use concat_project::model::ClipKind;
        use concat_speech::silence;
        let (min_silence, pad) = (
            min_silence.unwrap_or(silence::MIN_SILENCE),
            pad.unwrap_or(silence::PAD),
        );
        if !(min_silence.is_finite() && pad.is_finite() && min_silence >= 0.0 && pad >= 0.0) {
            return Err(ApiError::invalid(
                "minSilence and pad are seconds, zero or more",
            ));
        }
        let listen = {
            let session = self.session(path)?;
            let project = session.project();
            let clip = project
                .active()
                .clip(clip_id)
                .ok_or_else(|| ApiError::invalid(format!("no clip {clip_id} on the timeline")))?;
            if !matches!(clip.kind, ClipKind::Video | ClipKind::Audio) {
                return Err(ApiError::invalid(format!(
                    "clip {clip_id} has no sound: only a video or sound clip is cut by its speech"
                )));
            }
            let media = project
                .media_by_id(&clip.media_id)
                .ok_or_else(|| ApiError::invalid(format!("clip {clip_id} has no file")))?;
            if !media.has_audio {
                return Err(ApiError::invalid(format!(
                    "clip {clip_id}'s file has no sound"
                )));
            }
            silence::Listen {
                path: media.path.clone().into(),
                audio_stream: clip.audio_stream,
                source_start: clip.source_start,
                window: clip.duration * clip.speed,
            }
        };
        let speech = silence::speech_spans_of(
            &self.dirs,
            &listen,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .map_err(|halt| ApiError::failed(halt.to_string()))?;
        let window = (listen.source_start, listen.source_start + listen.window);
        let spans = silence::keep_spans(&speech, window, min_silence, pad);
        self.apply(
            path,
            Command::KeepSpans {
                clip_id: clip_id.to_owned(),
                spans,
                ripple: ripple.unwrap_or(true),
            },
        )
    }

    /// [`Request::ClipsAutoDuck`]: what the window's Duck music under
    /// speech does - the clips heard with this one found by
    /// `concat_host::duck::voices`, their speech heard by Silero, and the
    /// dips `concat_host::duck::duck_keys` works out landed as one edit.
    fn auto_duck(
        &mut self,
        path: &str,
        clip_id: &str,
        level: Option<f64>,
        attack: Option<f64>,
        release: Option<f64>,
    ) -> Result<EditorView, ApiError> {
        use concat_host::duck::{self, Dip};
        use concat_project::model::ClipKind;
        let defaults = Dip::default();
        let dip = Dip {
            level: level.unwrap_or(defaults.level),
            attack: attack.unwrap_or(defaults.attack),
            release: release.unwrap_or(defaults.release),
        };
        let numbers = [dip.level, dip.attack, dip.release];
        if !numbers
            .iter()
            .all(|number| number.is_finite() && *number >= 0.0)
        {
            return Err(ApiError::invalid(
                "level is a gain and attack and release are seconds, each zero or more",
            ));
        }
        let (voices, place) = {
            let session = self.session(path)?;
            let project = session.project();
            let clip = project
                .active()
                .clip(clip_id)
                .ok_or_else(|| ApiError::invalid(format!("no clip {clip_id} on the timeline")))?;
            if clip.kind != ClipKind::Audio {
                return Err(ApiError::invalid(format!(
                    "clip {clip_id} is not a sound clip: only music or another sound is ducked under speech"
                )));
            }
            let loudest = duck::loudest(clip);
            if !dip.lowers(loudest) {
                return Err(ApiError::invalid(format!(
                    "clip {clip_id} plays at volume {loudest} at the loudest, no louder than level {}: there is nothing to lower",
                    dip.level
                )));
            }
            let voices = duck::voices(project, clip_id, (dip.release, dip.attack));
            (voices, (clip.start, clip.duration))
        };
        if voices.is_empty() {
            return Err(ApiError::invalid(format!(
                "nothing with sound plays with clip {clip_id}, so there is no speech to duck it under"
            )));
        }
        let speech = concat_speech::silence::speech_of_voices(
            &self.dirs,
            &voices,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .map_err(|halt| ApiError::failed(halt.to_string()))?;
        // Listening takes seconds and, live, the window may have moved on:
        // the clip is looked up again and the dips land only on the clip and
        // the voices they were worked out for.
        let clip = {
            let session = self.session(path)?;
            let project = session.project();
            let clip = project.active().clip(clip_id).cloned();
            let moved = clip.as_ref().is_none_or(|clip| {
                (clip.start - place.0).abs() > 1e-6
                    || (clip.duration - place.1).abs() > 1e-6
                    || duck::voices(project, clip_id, (dip.release, dip.attack)) != voices
            });
            if moved {
                return Err(ApiError::invalid(format!(
                    "clip {clip_id} or the clips heard with it changed while they were being listened to; nothing was ducked"
                )));
            }
            clip.expect("checked above")
        };
        let keys = duck::duck_clip(&speech, &clip, dip);
        if keys.is_empty() {
            return self.view_of(path);
        }
        self.apply(path, duck::duck_command(clip_id, &keys))
    }

    /// [`Request::ClipsReframe`]: what the window's Reframe to follow the
    /// person does -
    /// the clip sized up by `concat_host::reframe::shot`, the person found
    /// through it by the compiled-in selfie model, and the keys
    /// `concat_host::reframe::reframe_keys` works out landed as one edit.
    fn reframe(&mut self, path: &str, clip_id: &str) -> Result<EditorView, ApiError> {
        use concat_host::reframe::{self, Refusal};
        let refused = |refusal: Refusal| {
            ApiError::invalid(match refusal {
                Refusal::Missing => format!("no clip {clip_id} on the timeline"),
                Refusal::NotVideo => format!(
                    "clip {clip_id} is not a video: only footage is reframed to follow a person"
                ),
                Refusal::Unsized => format!("clip {clip_id}'s file has no known picture size"),
                Refusal::Narrow => format!(
                    "clip {clip_id} is no wider than the frame once it fills the frame's height, so there is nowhere to move it"
                ),
                Refusal::Animated => format!(
                    "clip {clip_id} is rotated or has keyframes on its scale, offsetY, rotation or stretch: straighten it or clear those keyframes first"
                ),
            })
        };
        let asked = {
            let session = self.session(path)?;
            reframe::shot(session.project(), clip_id).map_err(refused)?
        };
        let segmenter = self.cutouts.selfie().map_err(ApiError::failed)?;
        let looks = reframe::look(
            &segmenter,
            &asked,
            &std::sync::atomic::AtomicBool::new(false),
            &mut |_| {},
        )
        .map_err(|halt| ApiError::failed(halt.to_string()))?;
        // Looking takes seconds and, live, the window may have moved on:
        // the clip is looked up again and the keys land only on the footage
        // the person was found in.
        let now = {
            let session = self.session(path)?;
            match reframe::shot(session.project(), clip_id) {
                Ok(now) if now.same_footage(&asked) => now,
                _ => {
                    return Err(ApiError::invalid(format!(
                        "clip {clip_id} changed while the person was being looked for; nothing was reframed"
                    )));
                }
            }
        };
        let keys = reframe::reframe_keys(&looks, now.clip.duration, now.placement);
        if keys.is_empty() {
            return Err(ApiError::invalid(format!(
                "no person was found in clip {clip_id}, so there is no one to follow; nothing changed"
            )));
        }
        self.apply(path, reframe::reframe_command(&now, &keys))
    }

    /// [`Request::ClipsReplace`].
    fn replace(&mut self, path: &str, clip_id: &str, file: &str) -> Result<EditorView, ApiError> {
        let (start, covered) = {
            let session = self.session(path)?;
            let clip =
                session.project().active().clip(clip_id).ok_or_else(|| {
                    ApiError::invalid(format!("no clip {clip_id} on the timeline"))
                })?;
            (clip.source_start, clip.duration * clip.speed)
        };
        let summary = media::probe(file).map_err(ApiError::failed)?;
        // A still has no in-point; a file too short to show the clip's
        // span from its in-point shows it from its start.
        let from = match summary.duration {
            Some(length) if start + covered > length => 0.0,
            _ => start,
        };
        self.apply(
            path,
            Command::ReplaceClipMedia {
                clip_id: clip_id.to_owned(),
                item: summary.to_new_media(),
                source_start: Some(from),
                enhanced: false,
                offset: 0.0,
            },
        )
    }

    /// [`Request::ClipsReverse`]: the span the clip shows of its file -
    /// its in-point, and its length at its rate - written backwards on the
    /// scheduler's background lane, as the window's Reverse does. The run
    /// is stopped by its job's own flag, so a cancel of the job and a
    /// server stopping end it, and never a reverse of the window's sharing
    /// the slot.
    fn reverse(&mut self, path: &str, clip_id: &str) -> Result<Started, ApiError> {
        use concat_project::model::ClipKind;
        if self.reversers.is_busy() {
            return Err(ApiError::failed("a reverse is already running"));
        }
        let (request, project_path) = {
            let session = self.session(path)?;
            let project = session.project();
            let clip = project
                .active()
                .clip(clip_id)
                .ok_or_else(|| ApiError::invalid(format!("no clip {clip_id} on the timeline")))?;
            let audio_only = match clip.kind {
                ClipKind::Video => false,
                ClipKind::Audio => true,
                _ => {
                    return Err(ApiError::invalid(format!(
                        "clip {clip_id} is neither video nor sound: nothing to reverse"
                    )));
                }
            };
            let media = project.media_by_id(&clip.media_id).ok_or_else(|| {
                ApiError::invalid(format!("clip {clip_id} has no file to reverse"))
            })?;
            let start = clip.source_start;
            let covered = clip.duration * clip.speed;
            let target = concat_host::reverse::target_for(
                Path::new(session.path()),
                &media.path,
                start,
                covered,
                audio_only,
            )
            .ok_or_else(|| ApiError::failed(format!("could not read {}", media.path)))?;
            let request = concat_host::ReverseRequest {
                media_path: media.path.clone(),
                audio_only,
                start,
                duration: covered,
                target,
            };
            (request, session.path().to_owned())
        };
        let started = Started {
            job: self.jobs.mint(),
            path: project_path.clone(),
            output: String::new(),
        };
        let job = started.job.clone();
        let clip_id = clip_id.to_owned();
        let events = Arc::clone(&self.events);
        let reversers = Arc::clone(&self.reversers);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.background_stopped_by(started, "reverse", Arc::clone(&stop), move || {
            let mut last = -1.0f32;
            let mut progress = |fraction: f32| {
                if fraction - last >= 0.01 {
                    last = fraction;
                    events(Event::ReverseProgress {
                        job: job.clone(),
                        path: project_path.clone(),
                        clip_id: clip_id.clone(),
                        fraction,
                    });
                }
            };
            match reversers.reverse_stopped_by(&request, &mut progress, stop) {
                Ok(file) => Event::ReverseDone {
                    job,
                    path: project_path,
                    clip_id,
                    file: file.to_string_lossy().into_owned(),
                    source_start: request.start,
                    covered: request.duration,
                },
                Err(halt) => Event::ReverseFailed {
                    job,
                    path: project_path,
                    error: halt_error(halt, "The reverse was cancelled"),
                },
            }
        })
    }

    /// [`Request::ClipsUseReversed`]: the clip re-pointed at its reversed
    /// copy, unless it has moved on its file since the copy was asked for.
    fn use_reversed(
        &mut self,
        path: &str,
        clip_id: &str,
        file: &str,
        source_start: f64,
        covered: f64,
    ) -> Result<EditorView, ApiError> {
        let mut item = {
            let session = self.session(path)?;
            let project = session.project();
            let clip = project
                .active()
                .clip(clip_id)
                .ok_or_else(|| ApiError::invalid(format!("no clip {clip_id} on the timeline")))?;
            if (clip.source_start - source_start).abs() > 1e-6
                || (clip.duration * clip.speed - covered).abs() > 1e-6
            {
                return Err(ApiError::invalid(format!(
                    "clip {clip_id} changed while it was being reversed: reverse it again"
                )));
            }
            let mut item = media::probe(file).map_err(ApiError::failed)?.to_new_media();
            if let Some(original) = project.media_by_id(&clip.media_id) {
                item.name = format!("{} (reversed)", original.name);
            }
            item
        };
        item.origin = Some(concat_project::model::MediaOrigin::Processed);
        self.apply(
            path,
            Command::ReplaceClipMedia {
                clip_id: clip_id.to_owned(),
                item,
                source_start: Some(0.0),
                enhanced: false,
                offset: 0.0,
            },
        )
    }

    /// [`Request::ReverseCancel`]: the job's own stop flag, which the
    /// reverse holds the slot on, so a reverse of the window's sharing the
    /// slot is never the one stopped. A job still waiting its turn ends as
    /// it begins, with nothing written.
    fn cancel_reverse(&mut self, job: &str) -> Result<(), ApiError> {
        self.no_such_job(job, "reverse")?;
        self.book.cancel(job);
        Ok(())
    }

    /// [`Request::CaptionsCancel`]: this API's transcription, by its job's
    /// own flag, whether it runs or still waits its turn - never another
    /// server's holding the transcriber this API shares, nor the window's
    /// captions.
    fn cancel_transcription(&mut self, job: &str) -> Result<(), ApiError> {
        self.no_such_job(job, "transcription")?;
        self.book.cancel(job);
        Ok(())
    }

    /// The open project at `path`, read-only: for an embedder that shows it
    /// as well as editing it through requests - the phone app's preview,
    /// which draws and plays the edit this API holds, so the two never open
    /// the folder twice. An error when it is not open here: the window's
    /// project, lent to requests in live mode, is never handed out, since
    /// it lives on the window's thread. A reading that has ended since the
    /// last request is not in it yet: its voices land as the next request
    /// runs.
    pub fn open_session(&self, path: &str) -> Result<&Session, ApiError> {
        self.sessions
            .get(&key_of(path))
            .ok_or_else(|| not_open(path))
    }

    /// The open project's titles, captions and shapes as the pictures the
    /// compositor draws, for an embedder that shows the edit itself: each
    /// painted in memory at the timeline's own size - once, whatever size
    /// the preview is drawn at - and held in the process's reader pool
    /// under a name no file has, which any monitor of this process reads.
    /// Only the ones not painted yet are painted; an edit to one caption
    /// paints that one. Add them to [`Session::flattened_clips`], which
    /// leaves them out.
    pub fn title_pictures(&self, path: &str) -> Result<Vec<ExportClip>, ApiError> {
        self.title_pictures_in(self.open_session(path)?)
    }

    /// [`Api::title_pictures`] of a session in hand: one of this API's own,
    /// or a copy of the window's.
    fn title_pictures_in(&self, session: &Session) -> Result<Vec<ExportClip>, ApiError> {
        let settings = session.settings();
        let (width, height) = checked_size(settings.width, settings.height)?;
        Ok(self
            .titles
            .clips_live(session.project(), width, height)
            .into_iter()
            .map(|title| {
                if let Some(held) = title.held {
                    self.monitor.hold_sparse(Path::new(&title.clip.path), held);
                }
                title.clip
            })
            .collect())
    }

    /// [`Request::ProjectGet`]: the window's own view of a project it
    /// lends, since a copy has no history to say what undo would do.
    fn view_of(&self, path: &str) -> Result<EditorView, ApiError> {
        match self.live(path) {
            Some(window) => window.view(path),
            None => Ok(self.session(path)?.view()),
        }
    }

    fn session_mut(&mut self, path: &str) -> Result<&mut Session, ApiError> {
        self.sessions
            .get_mut(&key_of(path))
            .ok_or_else(|| not_open(path))
    }
}

/// [`Request::MediaFilmstrip`].
fn filmstrip(
    file: &str,
    from: Option<f64>,
    to: Option<f64>,
    count: u32,
    height: u32,
) -> Result<Picture, ApiError> {
    let strip = media::filmstrip_between(
        file,
        from.unwrap_or(0.0),
        to.unwrap_or(f64::INFINITY),
        count,
        height,
    )
    .map_err(ApiError::failed)?;
    let mut png = Vec::new();
    encode_png(&mut png, strip.width(), strip.height(), strip.pixels())
        .map_err(|error| ApiError::failed(format!("could not encode the strip: {error}")))?;
    Ok(Picture {
        width: strip.width(),
        height: strip.height(),
        png: base64::engine::general_purpose::STANDARD.encode(png),
    })
}

/// [`Request::MediaPeaks`]: the file's outline, gathered down to
/// `per_second` slices a second.
fn peaks(
    file: &str,
    stream: Option<u32>,
    project: Option<&str>,
    per_second: Option<f32>,
) -> Result<PeaksInfo, ApiError> {
    let peaks = media::peaks(file, stream, project).map_err(ApiError::failed)?;
    Ok(gather_peaks(
        &peaks.min,
        &peaks.max,
        peaks.buckets_per_second,
        per_second.unwrap_or(20.0),
    ))
}

/// Slices of `own` a second gathered into `wanted` a second, each the
/// lowest and highest of the slices it covers. Never finer than `own`.
fn gather_peaks(min: &[f32], max: &[f32], own: f32, wanted: f32) -> PeaksInfo {
    let wanted = wanted.clamp(1.0, own.max(1.0));
    let step = (own / wanted).max(1.0) as f64;
    let total = min.len().min(max.len());
    let slices = ((total as f64) / step).ceil() as usize;
    let mut out_min = Vec::with_capacity(slices);
    let mut out_max = Vec::with_capacity(slices);
    for slice in 0..slices {
        let first = (slice as f64 * step) as usize;
        let last = (((slice + 1) as f64 * step) as usize)
            .min(total)
            .max(first + 1);
        let low = min[first..last].iter().copied().fold(0.0_f32, f32::min);
        let high = max[first..last].iter().copied().fold(0.0_f32, f32::max);
        out_min.push(low);
        out_max.push(high);
    }
    PeaksInfo {
        min: out_min,
        max: out_max,
        per_second: (own as f64 / step) as f32,
    }
}

/// A job's halt as the error its failed event carries.
fn halt_error(halt: Halt, cancelled: &str) -> ApiError {
    match halt {
        Halt::Cancelled => ApiError::new(ErrorCode::Cancelled, cancelled),
        Halt::Failed(message) => ApiError::failed(message),
    }
}

/// [`Request::SoundsList`]: the sounds the app carries, in the shelf's
/// order.
fn builtin_sounds() -> Vec<SoundInfo> {
    concat_host::sounds::builtin_catalogue()
        .map(|catalogue| {
            catalogue
                .sounds
                .into_iter()
                .map(|sound| SoundInfo {
                    id: sound.id,
                    name: sound.name,
                    category: sound.category,
                    duration: sound.duration,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The word effect `name`d, or the one `chosen` on the window's Captions
/// sheet when none is, else none.
fn word_effect_named(
    name: Option<&str>,
    chosen: Option<concat_host::captions::WordEffect>,
) -> Result<concat_host::captions::WordEffect, ApiError> {
    use concat_host::captions::WordEffect;
    Ok(match name {
        None => chosen.unwrap_or(WordEffect::None),
        Some("none") => WordEffect::None,
        Some("highlight") => WordEffect::Highlight,
        Some("karaoke") => WordEffect::Karaoke,
        Some("box") => WordEffect::Box,
        Some("reveal") => WordEffect::Reveal,
        Some(other) => {
            return Err(ApiError::invalid(format!(
                "unknown word effect {other:?}: none, highlight, karaoke, box or reveal"
            )));
        }
    })
}

/// The speech model to hear `language` with, of the `installed` ones -
/// each an id and whether it hears English alone, in the models list's
/// order, fastest and roughest first: `chosen` while it is installed and
/// will do; else the most accurate that hears every language, or for
/// English any; else, with the language left to be heard, an English-only
/// one. An English-only model never does for another language asked for.
/// `None` when nothing installed will do.
fn pick_transcriber(
    installed: &[(&str, bool)],
    chosen: Option<&str>,
    language: Option<&str>,
) -> Option<String> {
    let code = language
        .map(str::trim)
        .filter(|code| !code.is_empty() && !code.eq_ignore_ascii_case("auto"));
    let english = code.is_some_and(|code| code.eq_ignore_ascii_case("en"));
    let will_do = |english_only: bool| !english_only || english || code.is_none();
    chosen
        .and_then(|chosen| {
            installed
                .iter()
                .find(|(id, english_only)| *id == chosen && will_do(*english_only))
        })
        .or_else(|| {
            installed
                .iter()
                .rev()
                .find(|(_, english_only)| !english_only || english)
        })
        .or_else(|| {
            installed
                .iter()
                .rev()
                .find(|(_, english_only)| will_do(*english_only))
        })
        .map(|(id, _)| (*id).to_owned())
}

/// The jobs the API has begun, by name, with the scheduler's ticket for
/// each.
#[derive(Default)]
struct Jobs {
    minted: u64,
    running: Vec<(String, concat_host::jobs::sched::Ticket)>,
    /// What each running job is - "export", "reverse", "transcription",
    /// "reading", "model download" - so a cancel of one kind never reaches
    /// a slot this API shares with a window on behalf of a job of another.
    kinds: HashMap<String, &'static str>,
}

impl Jobs {
    /// The next name.
    fn mint(&mut self) -> String {
        self.minted += 1;
        format!("j{}", self.minted)
    }

    /// A job begun: its name, its kind and its ticket.
    fn start(
        &mut self,
        name: String,
        kind: &'static str,
        ticket: concat_host::jobs::sched::Ticket,
    ) {
        self.kinds.insert(name.clone(), kind);
        self.running.push((name, ticket));
    }

    /// Whether `name` is a job of this API's, of `kind`, still running.
    fn runs(&self, name: &str, kind: &str) -> bool {
        self.kinds.get(name) == Some(&kind)
            && self.running.iter().any(|(running, _)| running == name)
    }

    /// Forgets the jobs that have ended. One that ended without its last
    /// event - a panic in the render - is booked as failed.
    fn reap(&mut self, book: &job::Book) {
        let kinds = &mut self.kinds;
        self.running.retain(|(name, ticket)| {
            let ended = ticket.is_finished();
            if ended {
                book.abandon(name);
                kinds.remove(name);
            }
            !ended
        });
    }

    /// Waits for the rest.
    fn finish(&mut self) {
        for (_, ticket) in self.running.drain(..) {
            while ticket.wait(std::time::Duration::from_secs(60)).is_none() {}
        }
        self.kinds.clear();
    }
}

/// What a cancelled reading says.
const READING_CANCELLED: &str = "The reading was cancelled";

/// Why a reading that names no model has nothing to read with: no
/// Vietnamese voice is downloaded, and no other voice stands in for one
/// ([`Api::reading_from`]). It sends the person only for what Settings >
/// Speech offers in this build, `offered`: the Vietnamese voices, on
/// Apple-silicon Macs and Linux; elsewhere, where there are none, the
/// models there are instead, which read only when named.
fn no_voice(offered: &[concat_speech::tts::ModelStatus]) -> ApiError {
    if offered
        .iter()
        .any(|model| model.family == concat_speech::tts::Family::Vits)
    {
        return ApiError::failed(
            "no Vietnamese voice is installed: download Vietnamese · Piper (it reads most clearly) or Vietnamese · Mimic 3 (its licence suits videos that sell) in Settings > Speech, then ask again",
        );
    }
    let others: Vec<String> = offered
        .iter()
        .map(|model| format!("{} ({})", model.id, model.label))
        .collect();
    ApiError::failed(if others.is_empty() {
        "no Vietnamese voice is installed, and this build has no voice to read with: the Vietnamese voices are on Apple-silicon Macs and Linux".to_owned()
    } else {
        format!(
            "no Vietnamese voice is installed, and this build has none (the Vietnamese voices are on Apple-silicon Macs and Linux): to read in another voice, ask again naming its model - {} - once it is downloaded in Settings > Speech",
            others.join(" or ")
        )
    })
}

/// What reads the lines of a reading, one read a request, telling how far
/// each has got as it goes: in the app, the voice, held for the whole
/// reading ([`Api::hold_voice`]).
type Speak = Box<
    dyn FnMut(
            &concat_speech::tts::SpeakRequest,
            Box<dyn FnMut(concat_speech::JobStage) + Send>,
        ) -> Result<concat_speech::tts::SpeakResult, Halt>
        + Send,
>;

/// The voice a reading is read in; see [`Api::reading_from`].
struct Reading {
    /// The speech model, which each read placed names.
    model: String,
    voice: i32,
    /// The pace, 1 being the voice's own.
    pace: f32,
    /// Whether the model honours a pace: the studio voice reads at its own.
    paced: bool,
}

/// What finished readings left for sessions of this API's own, each with
/// the project folder it is for; see [`Api::land`].
type Landings = Arc<Mutex<Vec<(String, Command)>>>;

/// Where a reading's edit lands once every line is read.
enum Landing {
    /// The project the window lends, through the window, whose link may be
    /// called from any thread, the job's own included.
    Window(Arc<dyn WindowLink>, String),
    /// A session of this API's, which only its thread may touch: left,
    /// with the project's folder, for [`Api::land`].
    Here(Landings, String),
}

impl Landing {
    fn land(&self, command: Command) -> Result<(), ApiError> {
        match self {
            Landing::Window(window, path) => window.apply(path, command).map(drop),
            Landing::Here(landings, folder) => {
                landings
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push((folder.clone(), command));
                Ok(())
            }
        }
    }
}

/// A reading in flight - titles or a script read aloud, then placed -
/// with everything its thread needs, owned.
struct ReadingJob {
    job: String,
    /// The project folder, where the reads are written.
    folder: String,
    lines: Vec<Line>,
    reading: Reading,
    events: EventSink,
    landing: Landing,
}

impl ReadingJob {
    /// Reads every line with `speak`, lets the voice go, then places them
    /// all: the job's last event.
    fn run(self, stop: &std::sync::atomic::AtomicBool, mut speak: Speak) -> Event {
        let read = self.read(stop, &mut speak);
        // Free for whoever is next while the reads land, which may wait on
        // the window.
        drop(speak);
        let placed = read.and_then(|(reads, files)| {
            let command = Command::PlaceFiles { files };
            if command.has_non_finite() {
                return Err(ApiError::failed(
                    "a read came back with no length to place it by",
                ));
            }
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(halt_error(Halt::Cancelled, READING_CANCELLED));
            }
            self.landing.land(command)?;
            Ok(reads)
        });
        match placed {
            Ok(reads) => Event::SpeechPlaced {
                job: self.job,
                path: self.folder,
                reads,
            },
            Err(error) => Event::SpeechFailed {
                job: self.job,
                path: self.folder,
                error,
            },
        }
    }

    /// Every line read to fit by `speak`, in order, each a read to report
    /// and a file to place; stopped, or failed, at the first line that is.
    /// A line is sped up no faster than the voice reads, so the rate each
    /// read reports is the one heard.
    fn read(
        &self,
        stop: &std::sync::atomic::AtomicBool,
        speak: &mut Speak,
    ) -> Result<(Vec<ReadPlaced>, Vec<FileCue>), ApiError> {
        let count = self.lines.len() as f32;
        let max_rate = if self.reading.paced {
            read_aloud::max_rate(self.reading.pace, concat_speech::tts::FASTEST)
        } else {
            1.0
        };
        let mut reads = Vec::with_capacity(self.lines.len());
        let mut files = Vec::with_capacity(self.lines.len());
        for (done, line) in self.lines.iter().enumerate() {
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(halt_error(Halt::Cancelled, READING_CANCELLED));
            }
            let through = done as f32 / count;
            let read = read_aloud::read_to_fit(line, max_rate, |rate| {
                let request = concat_speech::tts::SpeakRequest {
                    model_id: self.reading.model.clone(),
                    voice: self.reading.voice,
                    reference: None,
                    text: line.text.clone(),
                    speed: self.reading.pace * rate,
                    project: self.folder.clone(),
                };
                let progress = self.progress(through, count, rate > 1.0);
                let spoken = speak(&request, Box::new(progress))?;
                let seconds = spoken.duration;
                Ok::<_, Halt>((spoken, seconds))
            })
            .map_err(|halt| halt_error(halt, READING_CANCELLED))?;
            let mut item = media::probe(&read.spoken.path)
                .map_err(ApiError::failed)?
                .to_new_media();
            // Shelved in the bin under Generated › Speech, as the window's
            // reads are.
            item.origin = Some(MediaOrigin::Speech);
            reads.push(ReadPlaced {
                clip_id: line.clip_id.clone(),
                start: line.start,
                duration: read.spoken.duration,
                rate: read.rate,
                overflow: read.overflow,
                file: read.spoken.path,
                model: self.reading.model.clone(),
            });
            files.push(FileCue {
                item,
                start: line.start,
            });
        }
        Ok((reads, files))
    }

    /// What the read of a line `through` of the way into the reading says
    /// as it goes: the model loading, and how far the line's first read
    /// has got. A faster read `again` says nothing, since it would take
    /// the figure back.
    fn progress(
        &self,
        through: f32,
        count: f32,
        again: bool,
    ) -> impl FnMut(concat_speech::JobStage) + Send + 'static {
        let (events, job, folder) = (
            Arc::clone(&self.events),
            self.job.clone(),
            self.folder.clone(),
        );
        move |stage| {
            if again {
                return;
            }
            let (stage, fraction) = match stage {
                concat_speech::JobStage::Reading | concat_speech::JobStage::Loading => {
                    ("loading", through)
                }
                concat_speech::JobStage::Working { done, .. } => {
                    ("reading", through + done / count)
                }
            };
            events(Event::SpeechProgress {
                job: job.clone(),
                path: folder.clone(),
                stage: stage.to_owned(),
                fraction,
            });
        }
    }
}

/// Where an export is drawn.
enum Render {
    /// In this process, from the request made here.
    Here(Box<ExportRequest>),
    /// In a worker of [`concat_host::export_apart::program`], from the
    /// order it makes its request from; in this process if none starts.
    Apart(Box<concat_host::export_apart::Order>),
}

/// An export in flight: everything its thread needs, owned.
struct ExportJob {
    name: String,
    path: String,
    render: Render,
    width: u32,
    height: u32,
    masks: Vec<(String, AnalyseRequest)>,
    cutouts: Arc<Cutouts>,
    steadies: Vec<(String, StabilizeRequest)>,
    stabilizers: Arc<Stabilizers>,
    events: EventSink,
}

impl ExportJob {
    /// The whole job, start to end, on the thread it is called from. The
    /// slot is held until this returns, so the next export waits its turn.
    fn run(self, slot: concat_host::jobs::Job) {
        let outcome = self
            .masks(&slot)
            .and_then(|()| self.steadies(&slot))
            .and_then(|()| self.draw(&slot));
        let event = match outcome {
            Ok(output) => Event::ExportDone {
                job: self.name.clone(),
                path: self.path.clone(),
                output,
                width: self.width,
                height: self.height,
            },
            // Which of the two it was is the job's own answer: the flag
            // may be raised a moment after a failure, and a failure's words
            // may say anything.
            Err(halt) => Event::ExportFailed {
                job: self.name.clone(),
                path: self.path.clone(),
                error: match halt {
                    Halt::Cancelled => {
                        ApiError::new(ErrorCode::Cancelled, "The export was cancelled")
                    }
                    Halt::Failed(message) => ApiError::failed(message),
                },
            },
        };
        (self.events)(event);
    }

    /// The render itself, where [`Render`] says.
    fn draw(&self, slot: &concat_host::jobs::Job) -> Result<String, Halt> {
        let mut progress = |progress: export::Progress| {
            (self.events)(Event::progress(&self.name, &self.path, progress));
        };
        let order = match &self.render {
            Render::Here(request) => {
                return export::run(request, slot.cancel_flag(), progress);
            }
            Render::Apart(order) => order,
        };
        // The idle preview decoders let go first, as the window's export
        // does: the chip has few decoder sessions, and the worker's own
        // decoders need them.
        concat_host::scheduler()
            .pool()
            .close_idle(std::time::Duration::ZERO);
        if let Some(program) = concat_host::export_apart::program()
            && let Some(result) =
                concat_host::export_apart::run(program, order, slot.cancel_flag(), &mut progress)
        {
            return result;
        }
        concat_host::export_apart::run_here(order, slot.cancel_flag(), &mut progress)
    }

    /// Runs every cutout analysis the timeline still needs, one after the
    /// other, so the render that follows cuts every clip it should.
    fn masks(&self, slot: &concat_host::jobs::Job) -> Result<(), Halt> {
        for (media_id, request) in &self.masks {
            if slot.cancelled() {
                return Err(Halt::Cancelled);
            }
            self.cutouts.analyse(request, &mut |progress| {
                let (fetching, fraction) = match progress {
                    cutout::Progress::Fetching { received, total } => {
                        (true, received as f32 / total.max(1) as f32)
                    }
                    cutout::Progress::Analysing(fraction) => (false, fraction),
                };
                (self.events)(Event::CutoutProgress {
                    job: self.name.clone(),
                    path: self.path.clone(),
                    media_id: media_id.clone(),
                    fetching,
                    fraction,
                });
            })?;
        }
        Ok(())
    }
}

impl ExportJob {
    /// Measures every stabilized clip's media the timeline still needs,
    /// one after the other, so the render that follows steadies every
    /// clip it should.
    fn steadies(&self, slot: &concat_host::jobs::Job) -> Result<(), Halt> {
        for (media_id, request) in &self.steadies {
            if slot.cancelled() {
                return Err(Halt::Cancelled);
            }
            self.stabilizers.analyse(request, &mut |fraction| {
                (self.events)(Event::StabilizeProgress {
                    job: self.name.clone(),
                    path: self.path.clone(),
                    media_id: media_id.clone(),
                    fraction,
                });
            })?;
        }
        Ok(())
    }
}

/// The frame a project is shown by when it names no cover: a quarter of
/// the way in, and never past two seconds, so a long edit is known by its
/// opening rather than by some middle.
fn early_frame(length: f64) -> f64 {
    (length * 0.25).clamp(0.0, 2.0)
}

/// A picture from disk as a `width` × `height` cover: fitted to fill it,
/// cut at the edges that spill, as a card crops.
fn picture_cover(file: &str, width: u32, height: u32) -> Result<Vec<u8>, ApiError> {
    let summary = media::probe(file).map_err(ApiError::failed)?;
    let video = summary
        .video
        .ok_or_else(|| ApiError::invalid(format!("{file} has no picture")))?;
    let aspect = f64::from(video.width.max(1)) / f64::from(video.height.max(1));
    // Decoded just wide enough that its height covers the frame's too.
    let across = (f64::from(height) * aspect).ceil().max(f64::from(width)) as u32;
    let still = media::still_at(file, 0.0, across).map_err(ApiError::failed)?;
    let (sw, sh) = (still.width(), still.height());
    let scale = (f64::from(sw) / f64::from(width)).min(f64::from(sh) / f64::from(height));
    let left = (f64::from(sw) - f64::from(width) * scale) / 2.0;
    let top = (f64::from(sh) - f64::from(height) * scale) / 2.0;
    let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        let sy = ((top + (f64::from(y) + 0.5) * scale) as u32).min(sh - 1);
        for x in 0..width {
            let sx = ((left + (f64::from(x) + 0.5) * scale) as u32).min(sw - 1);
            pixels.extend_from_slice(&still.pixel(sx, sy).unwrap_or([0, 0, 0, 255]));
        }
    }
    Ok(pixels)
}

/// [`Request::ShapesList`]: every Stickers card with the look it places.
fn shape_cards() -> Vec<ShapeCard> {
    use concat_project::model::ShapeStyle;
    ShapeStyle::CARDS
        .into_iter()
        .filter_map(|id| {
            Some(ShapeCard {
                id: id.to_owned(),
                style: ShapeStyle::preset(id)?,
            })
        })
        .collect()
}

/// [`Request::CatalogueList`]: the built-in packages plus whatever
/// [`Catalogue::install`] added, in id order.
fn catalogue(kind: Option<&str>) -> Result<Vec<PackageInfo>, ApiError> {
    let kind = match kind {
        None => None,
        Some("effect") => Some(Kind::Effect),
        Some("filter") => Some(Kind::Filter),
        Some("audio") => Some(Kind::Audio),
        Some("transition") => Some(Kind::Transition),
        Some("generator") => Some(Kind::Generator),
        Some(other) => {
            return Err(ApiError::invalid(format!(
                "{other:?} is not a kind: effect, filter, audio, transition or generator"
            )));
        }
    };
    let mut packages: Vec<PackageInfo> = Catalogue::builtin()
        .packages()
        .filter(|package| kind.is_none_or(|kind| package.kind() == kind))
        .map(|package| {
            let meta = &package.manifest.effect;
            PackageInfo {
                id: meta.id.clone(),
                name: meta.name.clone(),
                kind: format!("{:?}", meta.kind).to_ascii_lowercase(),
                category: meta.category.clone(),
                description: meta.description.clone(),
                intensity: meta.intensity.clone(),
                params: package
                    .manifest
                    .params
                    .iter()
                    .map(|param| ParamInfo {
                        key: param.key.clone(),
                        label: param.label.clone(),
                        kind: format!("{:?}", param.kind).to_ascii_lowercase(),
                        min: param.min,
                        max: param.max,
                        default: param.default,
                        step: param.step,
                        unit: param.unit.clone(),
                        animate: param.animate,
                        values: param.values.clone(),
                        labels: param.labels.clone(),
                    })
                    .collect(),
            }
        })
        .collect();
    packages.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(packages)
}

/// The key a project folder is held under: its canonical path where the
/// folder exists, so `.` and an absolute spelling of it are one session,
/// and the path as given where it does not yet.
impl Drop for Api {
    /// The register is shared with an embedder that outlives this API:
    /// what it held open is given back.
    fn drop(&mut self) {
        for key in self.sessions.keys() {
            self.open.release(key);
        }
    }
}

/// A frame size a caller may ask for, or why not.
fn checked_size(width: u32, height: u32) -> Result<(u32, u32), ApiError> {
    if width == 0 || height == 0 {
        return Err(ApiError::invalid("A frame needs a width and a height"));
    }
    if width > MAX_SIDE || height > MAX_SIDE {
        return Err(ApiError::invalid(format!(
            "{width}×{height} is over {MAX_SIDE} a side"
        )));
    }
    Ok((width, height))
}

/// A frame rate a caller may ask for, or why not.
fn checked_rate(num: i64, den: i64) -> Result<(), ApiError> {
    if num <= 0 || den <= 0 {
        return Err(ApiError::invalid(
            "A frame rate needs a positive numerator and denominator",
        ));
    }
    if num as f64 / den as f64 > MAX_RATE {
        return Err(ApiError::invalid(format!(
            "{num}/{den} is over {MAX_RATE} frames a second"
        )));
    }
    Ok(())
}

/// `path` with its symlinks resolved as far as it exists: the deepest
/// ancestor that is there, canonicalised, with the rest appended. A file
/// not written yet still says where it would land.
fn resolved(path: &Path) -> PathBuf {
    let mut existing = path;
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(real) = existing.canonicalize() {
            let mut out = real;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
                rest.push(name.to_owned());
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

fn key_of(path: &str) -> String {
    std::fs::canonicalize(path)
        .map(|canonical| canonical.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_owned())
}

fn not_open(path: &str) -> ApiError {
    ApiError::new(
        ErrorCode::NotOpen,
        format!("{path} is not open - open it first"),
    )
}

/// The edit layer's no, as the code that says so.
fn refused(message: String) -> ApiError {
    ApiError::new(ErrorCode::Refused, message)
}

/// Writes RGBA pixels as a PNG, creating the folder above the file.
fn write_png(output: &Path, width: u32, height: u32, pixels: &[u8]) -> Result<(), ApiError> {
    let could_not = |error: &dyn std::fmt::Display| {
        ApiError::failed(format!("could not write {}: {error}", output.display()))
    };
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            ApiError::failed(format!("could not create {}: {error}", parent.display()))
        })?;
    }
    let file = std::fs::File::create(output).map_err(|error| could_not(&error))?;
    encode_png(std::io::BufWriter::new(file), width, height, pixels)
        .map_err(|error| could_not(&error))
}

/// Encodes RGBA pixels as a PNG into `sink`.
fn encode_png(
    sink: impl std::io::Write,
    width: u32,
    height: u32,
    pixels: &[u8],
) -> Result<(), png::EncodingError> {
    let mut encoder = png::Encoder::new(sink, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(pixels)?;
    writer.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use concat_project::commands::NewMedia;
    use concat_project::model::MediaKind;
    use serde_json::json;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// An API whose config and data live in a scratch folder that goes
    /// away with the test, and whose events pile up where a test can read
    /// them.
    fn api() -> (Api, tempfile::TempDir, Arc<Mutex<Vec<Event>>>) {
        let scratch = tempfile::tempdir().expect("scratch");
        let dirs = AppDirs {
            config: scratch.path().join("config"),
            data: scratch.path().join("data"),
        };
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let api = Api::with_dirs(
            dirs,
            Arc::new(move |event| sink.lock().expect("events").push(event)),
        );
        (api, scratch, events)
    }

    fn ok(response: Response) -> Reply {
        match response {
            Response::Result(reply) => reply,
            Response::Error(error) => panic!("refused: {error}"),
        }
    }

    fn err(response: Response) -> ApiError {
        match response {
            Response::Result(_) => panic!("worked, unexpectedly"),
            Response::Error(error) => error,
        }
    }

    fn view(reply: Reply) -> EditorView {
        match reply {
            Reply::View(view) => *view,
            _ => panic!("not a view"),
        }
    }

    fn still(path: &str) -> NewMedia {
        NewMedia {
            path: path.to_owned(),
            name: "still.png".to_owned(),
            duration: None,
            kind: MediaKind::Image,
            width: Some(640),
            height: Some(360),
            frame_rate: None,
            frame_rate_fraction: None,
            video_codec: None,
            audio_codec: None,
            has_audio: false,
            audio_tracks: Vec::new(),
            origin: None,
            color_space: Default::default(),
        }
    }

    /// Writes `seconds` of silence as a 16 kHz mono WAV at `path`; how long
    /// it is, to the sample.
    fn silence(path: &Path, seconds: f64) -> f64 {
        let samples = (seconds * 16_000.0).round() as u32;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + samples * 2).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        for field in [16u32.to_le_bytes(), [1, 0, 1, 0], 16_000u32.to_le_bytes()] {
            bytes.extend_from_slice(&field);
        }
        bytes.extend_from_slice(&32_000u32.to_le_bytes());
        bytes.extend_from_slice(&[2, 0, 16, 0]);
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(samples * 2).to_le_bytes());
        bytes.resize(44 + samples as usize * 2, 0);
        std::fs::write(path, bytes).expect("writes the wav");
        f64::from(samples) / 16_000.0
    }

    /// When a stand-in voice's reads end: each says on `begun` that it has
    /// begun, then waits for a word on `go`.
    struct Turn {
        begun: std::sync::mpsc::Sender<()>,
        go: std::sync::mpsc::Receiver<()>,
    }

    /// A [`Turn`], and the test's ends of it: where a read says it has
    /// begun, and where it is told to finish.
    fn turn() -> (
        Turn,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (begun, reading) = std::sync::mpsc::channel();
        let (finish, go) = std::sync::mpsc::channel();
        (Turn { begun, go }, reading, finish)
    }

    /// A voice for a reading where there is no model: a tenth of a second
    /// a character at its own pace, written as silence into the project's
    /// audio folder. Every pace it is asked to read at is kept in `asked`;
    /// with a [`Turn`], each read ends only when told to.
    fn stand_in(asked: &Arc<Mutex<Vec<f32>>>, turn: Option<Turn>) -> Speak {
        /// How many reads every stand-in has made: each its own file.
        static READS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let asked = Arc::clone(asked);
        Box::new(move |request, mut progress| {
            if let Some(turn) = &turn {
                let _ = turn.begun.send(());
                turn.go
                    .recv()
                    .map_err(|_| Halt::Failed("never told to finish".to_owned()))?;
            }
            asked.lock().expect("asked").push(request.speed);
            progress(concat_speech::JobStage::Working {
                done: 1.0,
                next: 1.0,
            });
            let folder = Path::new(&request.project).join("audio");
            std::fs::create_dir_all(&folder).expect("an audio folder");
            let file = folder.join(format!(
                "stand-in-{}.wav",
                READS.fetch_add(1, Ordering::Relaxed)
            ));
            let seconds = request.text.chars().count() as f64 * 0.1 / f64::from(request.speed);
            Ok(concat_speech::tts::SpeakResult {
                duration: silence(&file, seconds),
                path: file.to_string_lossy().into_owned(),
            })
        })
    }

    /// A reading in a Vietnamese voice at `pace`.
    fn read_at(pace: f32) -> Reading {
        Reading {
            model: concat_speech::vits::PIPER_ID.to_owned(),
            voice: 3100,
            pace,
            paced: true,
        }
    }

    /// The studio voice, which reads English.
    const STUDIO: &str = "chatterbox-turbo-q8";

    /// The speech models of a build with the studio voice and both
    /// Vietnamese voices, as `Speech::status` says them, those in
    /// `downloaded` downloaded; and their voices.
    fn speech_status(downloaded: &[&str]) -> concat_speech::tts::TtsStatus {
        use concat_speech::tts::{
            CHATTERBOX_VOICES, Family, ModelStatus, TtsStatus, VITS_VOICES, VoiceInfo,
        };
        let model = |id: &str, family: Family, label: &str| ModelStatus {
            id: id.to_owned(),
            family,
            label: label.to_owned(),
            blurb: String::new(),
            size_bytes: 0,
            downloaded: downloaded.contains(&id),
        };
        let studio = CHATTERBOX_VOICES.iter().map(|(id, name, _)| VoiceInfo {
            id: *id,
            name: (*name).to_owned(),
            family: Family::Chatterbox,
            model: None,
            avatar: None,
        });
        let vietnamese = VITS_VOICES.iter().map(|(id, name, model)| VoiceInfo {
            id: *id,
            name: (*name).to_owned(),
            family: Family::Vits,
            model: Some((*model).to_owned()),
            avatar: None,
        });
        let mongolian = concat_speech::orpheus::VOICES
            .iter()
            .map(|(id, name, _)| VoiceInfo {
                id: *id,
                name: (*name).to_owned(),
                family: Family::Orpheus,
                model: Some(concat_speech::orpheus::MODEL_ID.to_owned()),
                avatar: None,
            });
        TtsStatus {
            models_dir: String::new(),
            models: vec![
                model(STUDIO, Family::Chatterbox, "Studio voice"),
                model(
                    concat_speech::vits::PIPER_ID,
                    Family::Vits,
                    "Vietnamese · Piper",
                ),
                model(
                    concat_speech::vits::MIMIC_ID,
                    Family::Vits,
                    "Vietnamese · Mimic 3",
                ),
                model(
                    concat_speech::orpheus::MODEL_ID,
                    Family::Orpheus,
                    "Mongolian · Orpheus (Bataa)",
                ),
            ],
            voices: studio.chain(vietnamese).chain(mongolian).collect(),
        }
    }

    /// The title `clip_id`, `text` from `start` for `duration` seconds.
    fn title_line(clip_id: &str, start: f64, duration: f64, text: &str) -> Line {
        Line {
            clip_id: Some(clip_id.to_owned()),
            start,
            duration,
            text: text.to_owned(),
        }
    }

    /// A project named `name` under the scratch folder, open.
    fn project(api: &mut Api, scratch: &tempfile::TempDir, name: &str) -> String {
        let location = scratch.path().to_string_lossy().into_owned();
        ok(api.dispatch(Request::ProjectCreate {
            location: location.clone(),
            name: name.to_owned(),
            video: None,
        }));
        scratch.path().join(name).to_string_lossy().into_owned()
    }

    /// Slices gather to the asked resolution, each keeping the extremes of
    /// what it covers, and never finer than the file's own.
    #[test]
    fn peaks_gather_to_the_resolution_asked() {
        let min = [-0.1, -0.5, -0.2, -0.9, -0.3];
        let max = [0.2, 0.1, 0.8, 0.3, 0.4];
        let gathered = gather_peaks(&min, &max, 100.0, 50.0);
        assert_eq!(gathered.per_second, 50.0);
        assert_eq!(gathered.min, vec![-0.5, -0.9, -0.3]);
        assert_eq!(gathered.max, vec![0.2, 0.8, 0.4]);
        let same = gather_peaks(&min, &max, 100.0, 400.0);
        assert_eq!(same.min.len(), 5, "never finer than the file's own");
    }

    #[test]
    fn version_names_what_the_build_serves() {
        let (mut api, _scratch, _events) = api();
        let base = api.version();
        assert_eq!(base.api_version, API_VERSION);
        assert_eq!(
            base.capabilities,
            ["events", "captions", "models", "speech"].map(str::to_owned)
        );
        assert!(!base.capabilities.iter().any(|name| name == "gpu"));

        api.add_capability("json-rpc");
        api.add_capability("json-rpc");
        api.add_capability("grpc");
        let served = serde_json::to_value(ok(api.dispatch(Request::Version))).expect("JSON");
        assert_eq!(
            served["capabilities"],
            json!(["events", "captions", "models", "speech", "json-rpc", "grpc"]),
            "each name once, in the order added"
        );
    }

    #[test]
    fn a_request_parses_by_method_and_carries_a_command_verbatim() {
        let request: Request = serde_json::from_value(json!({
            "method": "edit.apply",
            "path": "/p",
            "command": { "op": "addTextClip", "start": 1.5 }
        }))
        .expect("parses");
        assert_eq!(
            request,
            Request::EditApply {
                path: "/p".to_owned(),
                command: Box::new(Command::AddTextClip {
                    above: false,
                    track_id: None,
                    start: 1.5,
                    style: None,
                    duration: None,
                    offset_y: None,
                }),
            }
        );
    }

    #[test]
    fn a_response_is_a_result_or_an_error_object() {
        let worked = serde_json::to_value(Response::Result(Reply::Done(Done {}))).expect("json");
        assert_eq!(worked, json!({ "result": {} }));
        let refused =
            serde_json::to_value(Response::Error(ApiError::new(ErrorCode::Refused, "no")))
                .expect("json");
        assert_eq!(
            refused,
            json!({ "error": { "code": "refused", "message": "no" } })
        );
    }

    #[test]
    fn create_edit_save_and_reopen_round_trip() {
        let (mut api, scratch, _) = api();
        let location = scratch.path().join("projects");
        std::fs::create_dir_all(&location).expect("location");
        let location = location.to_string_lossy().into_owned();

        let created = view(ok(api.dispatch(Request::ProjectCreate {
            location: location.clone(),
            name: "Round trip".to_owned(),
            video: Some(VideoSettings {
                canvas: [0, 0, 0, 255],
                width: 1080,
                height: 1920,
                rate_num: 60,
                rate_den: 1,
                color_space: Default::default(),
            }),
        })));
        assert_eq!(created.settings.width, 1080);
        assert_eq!(created.settings.height, 1920);
        assert_eq!(created.settings.rate_num, 60);
        let path = format!("{location}/Round trip");
        assert!(projects::is_project(Path::new(&path)));

        let added = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddMedia {
                item: still("/nowhere/still.png"),
            }),
        })));
        let media_id = added.created_id.expect("minted");
        let placed = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddClipAtFirstFree {
                media_id,
                start: 2.0,
            }),
        })));
        assert!(placed.can_undo);
        assert_eq!(placed.project.active().clips.len(), 1);

        ok(api.dispatch(Request::ProjectClose {
            path: path.clone(),
            save: true,
        }));
        assert_eq!(
            err(api.dispatch(Request::ProjectGet { path: path.clone() })),
            not_open(&path)
        );

        let reopened = view(ok(api.dispatch(Request::ProjectOpen { path: path.clone() })));
        assert_eq!(reopened.project.active().clips.len(), 1);
        assert_eq!(reopened.project.active().clips[0].start, 2.0);
        assert!(!reopened.can_undo, "history does not survive a save");

        let recents = match ok(api.dispatch(Request::ProjectList)) {
            Reply::Projects(list) => list,
            _ => panic!("not a list"),
        };
        assert_eq!(recents.len(), 1);
        assert_eq!(recents[0].name, "Round trip");
    }

    /// A clip's mask over the wire, as a caller writes it: put on through
    /// `updateClip`'s patch, its numbers keyed through `setClipKey`, and
    /// read back in the project the reply carries (#239).
    #[test]
    fn a_mask_is_set_and_keyed_through_the_api() {
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Masked");
        let added = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddMedia {
                item: still("/nowhere/still.png"),
            }),
        })));
        let placed = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddClipAtFirstFree {
                media_id: added.created_id.expect("minted"),
                start: 0.0,
            }),
        })));
        let clip_id = placed.project.active().clips[0].id.clone();
        for command in [
            json!({ "op": "updateClip", "clipId": clip_id,
                    "patch": { "masks": [{ "source": { "kind": "shape", "shape": "star" },
                                           "feather": 0.3, "invert": true }] } }),
            json!({ "op": "setMaskKey", "clipId": clip_id, "maskId": "mask-1",
                    "number": "width", "at": 0.0, "value": 0.2 }),
            json!({ "op": "setMaskKey", "clipId": clip_id, "maskId": "mask-1",
                    "number": "width", "at": 1.0, "value": 1.2 }),
        ] {
            let request: Request = serde_json::from_value(json!({
                "method": "edit.apply", "path": path, "command": command
            }))
            .expect("parses");
            ok(api.dispatch(request));
        }
        let got = view(ok(api.dispatch(Request::ProjectGet { path })));
        let clip = &got.project.active().clips[0];
        let mask = &clip.masks[0];
        assert_eq!(mask.shape(), Some(concat_project::model::MaskShape::Star));
        assert!(mask.invert && (mask.feather - 0.3).abs() < 1e-12);
        let width = mask.value_at("width", 0.5);
        assert!((width - 0.7).abs() < 1e-12, "the key rides: {width}");
    }

    /// A take with no speech in it is left whole by Cut silences - the
    /// detector runs on the clip's own file and hears nothing - and a clip
    /// with no sound, or one that is not there, is refused.
    #[test]
    fn cutting_the_silences_of_a_silent_take_leaves_it_whole() {
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Silent");
        // Ten seconds of digital silence, 16 kHz mono.
        let wav = scratch.path().join("silence.wav");
        let samples: u32 = 16_000 * 10;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + samples * 2).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        for field in [16u32.to_le_bytes(), [1, 0, 1, 0], 16_000u32.to_le_bytes()] {
            bytes.extend_from_slice(&field);
        }
        bytes.extend_from_slice(&32_000u32.to_le_bytes());
        bytes.extend_from_slice(&[2, 0, 16, 0]);
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(samples * 2).to_le_bytes());
        bytes.resize(44 + samples as usize * 2, 0);
        std::fs::write(&wav, bytes).expect("writes the wav");
        let mut sound = still(&wav.to_string_lossy());
        sound.name = "silence.wav".to_owned();
        sound.kind = MediaKind::Audio;
        sound.duration = Some(10.0);
        sound.width = None;
        sound.height = None;
        sound.audio_codec = Some("pcm_s16le".to_owned());
        sound.has_audio = true;
        let added = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddMedia { item: sound }),
        })));
        let placed = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddClipAtFirstFree {
                media_id: added.created_id.expect("minted"),
                start: 0.0,
            }),
        })));
        let clip_id = placed.project.active().clips[0].id.clone();
        let request: Request = serde_json::from_value(json!({
            "method": "clips.cutSilences", "path": path, "clipId": clip_id
        }))
        .expect("parses");
        let after = view(ok(api.dispatch(request)));
        let clips = &after.project.active().clips;
        assert_eq!(clips.len(), 1, "a take with no speech is not cut away");
        assert!((clips[0].duration - 10.0).abs() < 1e-9);

        err(api.dispatch(Request::ClipsCutSilences {
            path: path.clone(),
            clip_id: "no-such-clip".to_owned(),
            min_silence: None,
            pad: None,
            ripple: None,
        }));
        let picture = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddMedia {
                item: still("/nowhere/still.png"),
            }),
        })));
        let still_clip = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddClipAtFirstFree {
                media_id: picture.created_id.expect("minted"),
                start: 20.0,
            }),
        })))
        .created_id
        .expect("placed");
        err(api.dispatch(Request::ClipsCutSilences {
            path,
            clip_id: still_clip,
            min_silence: None,
            pad: None,
            ripple: None,
        }));
    }

    /// `seconds` of digital silence, 16 kHz mono, written to `wav`.
    fn silent_wav(wav: &std::path::Path, seconds: u32) {
        let samples: u32 = 16_000 * seconds;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + samples * 2).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        for field in [16u32.to_le_bytes(), [1, 0, 1, 0], 16_000u32.to_le_bytes()] {
            bytes.extend_from_slice(&field);
        }
        bytes.extend_from_slice(&32_000u32.to_le_bytes());
        bytes.extend_from_slice(&[2, 0, 16, 0]);
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(samples * 2).to_le_bytes());
        bytes.resize(44 + samples as usize * 2, 0);
        std::fs::write(wav, bytes).expect("writes the wav");
    }

    /// `file` imported into the project at `path` and laid at each of
    /// `starts` on the first lane free there: the clips' ids.
    fn lay(api: &mut Api, path: &str, file: &std::path::Path, starts: &[f64]) -> Vec<String> {
        let media_id = view(ok(api.dispatch(Request::MediaImport {
            path: path.to_owned(),
            file: file.to_string_lossy().into_owned(),
        })))
        .created_id
        .expect("imported");
        starts
            .iter()
            .map(|&start| {
                view(ok(api.dispatch(Request::EditApply {
                    path: path.to_owned(),
                    command: Box::new(Command::AddClipAtFirstFree {
                        media_id: media_id.clone(),
                        start,
                    }),
                })))
                .created_id
                .expect("placed")
            })
            .collect()
    }

    /// Music over a take with no speech in it is left as it was by Auto
    /// duck - the detector runs on the take's own file and hears nothing -
    /// and a clip that is not a sound clip, one nothing plays with, one
    /// already no louder than the level, one that is not there and a level
    /// below nothing are refused.
    #[test]
    fn ducking_music_over_a_silent_take_leaves_it_as_it_was() {
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Ducked");
        let wav = scratch.path().join("quiet.wav");
        silent_wav(&wav, 10);
        // The music, the take under it, and a sound on its own long after.
        let laid = lay(&mut api, &path, &wav, &[0.0, 0.0, 50.0]);
        let (music, alone) = (laid[0].clone(), laid[2].clone());
        let before = view(ok(api.dispatch(Request::ProjectGet { path: path.clone() })));
        let request: Request = serde_json::from_value(json!({
            "method": "clips.autoDuck", "path": path, "clipId": music, "level": 0.2
        }))
        .expect("parses");
        let after = view(ok(api.dispatch(request)));
        let clip = after.project.active().clip(&music).expect("still there");
        assert!(clip.keys.is_empty(), "no speech, no dips: {:?}", clip.keys);
        assert_eq!(after.project.active().clips, before.project.active().clips);

        let duck = |clip_id: &str, level: Option<f64>| Request::ClipsAutoDuck {
            path: path.clone(),
            clip_id: clip_id.to_owned(),
            level,
            attack: None,
            release: None,
        };
        let alone_refused = err(api.dispatch(duck(&alone, None)));
        assert!(
            alone_refused.message.contains("nothing with sound"),
            "{alone_refused}"
        );
        err(api.dispatch(duck("no-such-clip", None)));
        err(api.dispatch(duck(&music, Some(-1.0))));
        // The music plays as recorded: a dip to that is no dip.
        let level = err(api.dispatch(duck(&music, Some(1.0))));
        assert!(level.message.contains("nothing to lower"), "{level}");
        let picture = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddMedia {
                item: still("/nowhere/still.png"),
            }),
        })))
        .created_id
        .expect("minted");
        let still_clip = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddClipAtFirstFree {
                media_id: picture,
                start: 0.0,
            }),
        })))
        .created_id
        .expect("placed");
        let not_sound = err(api.dispatch(duck(&still_clip, None)));
        assert!(
            not_sound.message.contains("not a sound clip"),
            "{not_sound}"
        );
    }

    /// A take `width` by `height` of `file`, as the bin holds one.
    fn take(file: &str, width: u32, height: u32) -> NewMedia {
        NewMedia {
            name: "take.mp4".to_owned(),
            duration: Some(4.0),
            kind: MediaKind::Video,
            width: Some(width),
            height: Some(height),
            frame_rate: Some(30.0),
            video_codec: Some("h264".to_owned()),
            ..still(file)
        }
    }

    /// A wide take of an empty room is looked through by the compiled-in
    /// model, which finds no one, and nothing changes; a clip that is not
    /// there, a still, a take no wider than the frame and a turned take
    /// are refused before anything is looked at.
    #[test]
    fn reframing_refuses_what_it_cannot_follow_and_a_room_with_no_one_in_it() {
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Reframed");
        ok(api.dispatch(Request::ProjectSetVideo {
            path: path.clone(),
            video: VideoSettings {
                width: 1080,
                height: 1920,
                ..VideoSettings::default()
            },
        }));
        // An empty grey room, as a picture the decoder reads like a take: a
        // file of its own for each item, since the bin keeps one a file.
        let room = |name: &str| {
            let room = scratch.path().join(name);
            let file = std::fs::File::create(&room).expect("creates the room");
            encode_png(file, 64, 36, &[120u8; 64 * 36 * 4]).expect("writes the room");
            room.to_string_lossy().into_owned()
        };
        let place = |api: &mut Api, item: NewMedia| -> String {
            let media_id = view(ok(api.dispatch(Request::EditApply {
                path: path.clone(),
                command: Box::new(Command::AddMedia { item }),
            })))
            .created_id
            .expect("minted");
            view(ok(api.dispatch(Request::EditApply {
                path: path.clone(),
                command: Box::new(Command::AddClipAtFirstFree {
                    media_id,
                    start: 0.0,
                }),
            })))
            .created_id
            .expect("placed")
        };
        let wide = place(&mut api, take(&room("wide.png"), 1920, 1080));
        let before = view(ok(api.dispatch(Request::ProjectGet { path: path.clone() })));
        let request: Request = serde_json::from_value(json!({
            "method": "clips.reframe", "path": path, "clipId": wide
        }))
        .expect("parses");
        let nobody = err(api.dispatch(request));
        assert!(nobody.message.contains("no person"), "{nobody}");
        let after = view(ok(api.dispatch(Request::ProjectGet { path: path.clone() })));
        assert_eq!(after.project.active().clips, before.project.active().clips);

        let reframe = |clip_id: &str| Request::ClipsReframe {
            path: path.clone(),
            clip_id: clip_id.to_owned(),
        };
        let missing = err(api.dispatch(reframe("no-such-clip")));
        assert!(missing.message.contains("no clip"), "{missing}");
        let tall = place(&mut api, take(&room("tall.png"), 1080, 1920));
        let narrow = err(api.dispatch(reframe(&tall)));
        assert!(narrow.message.contains("no wider"), "{narrow}");
        let picture = place(&mut api, still(&room("still.png")));
        let not_video = err(api.dispatch(reframe(&picture)));
        assert!(not_video.message.contains("not a video"), "{not_video}");
        ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::SetClipTransform {
                clip_id: wide.clone(),
                scale: None,
                offset_x: None,
                offset_y: None,
                rotation: Some(90.0),
                stretch_x: None,
                stretch_y: None,
            }),
        }));
        let turned = err(api.dispatch(reframe(&wide)));
        assert!(turned.message.contains("rotated"), "{turned}");
    }

    /// Music under a voice-over made by macOS's own voice - two sentences
    /// with three seconds of silence between - dips under each sentence and
    /// plays as it was before the voice, in the pause and after it, and one
    /// undo takes the dips off. Ignored: it needs `say`, which only a Mac
    /// has, and `ffmpeg`.
    #[test]
    #[ignore = "needs macOS `say`"]
    fn music_under_a_voice_over_dips_where_the_words_are() {
        use concat_host::duck::{LEVEL, dips};
        use concat_project::model::{ClipKey, KeyProperty};
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Voiced");
        let file = |name: &str| scratch.path().join(name);
        let say = |text: &str, name: &str| {
            let status = std::process::Command::new("say")
                .arg("-o")
                .arg(file(name))
                .args(["--data-format=LEI16@16000", text])
                .status()
                .expect("runs say");
            assert!(status.success());
            media::probe(&file(name).to_string_lossy())
                .expect("probes")
                .duration
                .expect("a length")
        };
        let first = say("This is the first half of the take.", "a.wav");
        let second = say("And this is the second half of it.", "b.wav");
        silent_wav(&file("gap.wav"), 3);
        let status = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .arg("-i")
            .arg(file("a.wav"))
            .arg("-i")
            .arg(file("gap.wav"))
            .arg("-i")
            .arg(file("b.wav"))
            .args(["-filter_complex", "[0:a][1:a][2:a]concat=n=3:v=0:a=1"])
            .arg(file("voice.wav"))
            .status()
            .expect("runs ffmpeg");
        assert!(status.success());
        silent_wav(&file("music.wav"), 30);
        let music = lay(&mut api, &path, &file("music.wav"), &[0.0]).remove(0);
        // The voice-over from two seconds in, on a lane of its own.
        lay(&mut api, &path, &file("voice.wav"), &[2.0]);
        let request: Request = serde_json::from_value(json!({
            "method": "clips.autoDuck", "path": path, "clipId": music
        }))
        .expect("parses");
        let after = view(ok(api.dispatch(request)));
        let clip = after.project.active().clip(&music).expect("still there");
        let level =
            |time: f64| clip.value_at(KeyProperty::Volume, (time - clip.start) / clip.duration);
        let (pause, again) = (2.0 + first, 2.0 + first + 3.0);
        for (time, want, what) in [
            (1.0, 1.0, "before the voice"),
            (2.0 + first / 2.0, LEVEL, "under the first sentence"),
            (pause + 1.5, 1.0, "in the pause"),
            (again + second / 2.0, LEVEL, "under the second"),
            (again + second + 2.0, 1.0, "after it"),
        ] {
            let got = level(time);
            assert!((got - want).abs() < 1e-9, "{what}, at {time} s: {got}");
        }
        let keys: Vec<ClipKey> = clip.keys_on(KeyProperty::Volume).copied().collect();
        assert_eq!(dips(&keys, clip.volume), 2, "{keys:?}");
        let undone = view(ok(api.dispatch(Request::EditUndo { path: path.clone() })));
        let clip = undone.project.active().clip(&music).expect("still there");
        assert!(!clip.is_keyed(KeyProperty::Volume), "{:?}", clip.keys);
    }

    /// Heard words go on the timeline as one title each, where they were
    /// said over their clip, in one undo step; a request with no words, or
    /// for a clip that is not there, is refused.
    #[test]
    fn heard_words_are_placed_as_captions_over_their_clip() {
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Captioned");
        let added = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddMedia {
                item: still("/nowhere/still.png"),
            }),
        })));
        let placed = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddClipAtFirstFree {
                media_id: added.created_id.expect("minted"),
                start: 2.0,
            }),
        })));
        let clip_id = placed.project.active().clips[0].id.clone();
        let request: Request = serde_json::from_value(json!({
            "method": "captions.place", "path": path, "clipId": clip_id,
            "segments": [
                { "start": 0.0, "end": 1.5, "text": " Hello there " },
                { "start": 1.5, "end": 1.6, "text": "   " },
                { "start": 2.0, "end": 3.0, "text": "again" }
            ],
            "placement": "top"
        }))
        .expect("parses");
        let captioned = view(ok(api.dispatch(request)));
        let titles: Vec<_> = captioned
            .project
            .active()
            .clips
            .iter()
            .filter(|clip| clip.kind == concat_project::model::ClipKind::Text)
            .collect();
        assert_eq!(titles.len(), 2, "the silent stretch is left out");
        let first = titles
            .iter()
            .find(|clip| (clip.start - 2.0).abs() < 1e-9)
            .expect("the first caption where it was said");
        assert!((first.duration - 1.5).abs() < 1e-9);
        assert!(
            first.offset_y < 0.0,
            "top is above the middle (offsets run down): {}",
            first.offset_y
        );
        // One undo takes every caption away.
        let undone = view(ok(api.dispatch(Request::EditUndo { path: path.clone() })));
        assert!(
            undone
                .project
                .active()
                .clips
                .iter()
                .all(|clip| clip.kind != concat_project::model::ClipKind::Text)
        );
        err(api.dispatch(Request::CaptionsPlace {
            path: path.clone(),
            clip_id: clip_id.clone(),
            segments: Vec::new(),
            placement: None,
            size: None,
            length: None,
            word_effect: None,
            keywords: None,
        }));
        err(api.dispatch(Request::CaptionsPlace {
            path,
            clip_id: "no-such-clip".to_owned(),
            segments: vec![CaptionSegment {
                start: 0.0,
                end: 1.0,
                text: "hi".to_owned(),
                words: Vec::new(),
            }],
            placement: None,
            size: None,
            length: None,
            word_effect: None,
            keywords: None,
        }));
    }

    /// Heard words are cut as long as the request asks - short runs when
    /// it says nothing, as the window's sheet - and each caption is lit by
    /// the word effect asked for, keyed to when its own words were said; a
    /// length or an effect the API does not know is refused, and nothing
    /// is placed.
    #[test]
    fn heard_words_are_cut_and_lit_as_the_request_asks() {
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Karaoke");
        let added = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddMedia {
                item: still("/nowhere/still.png"),
            }),
        })));
        let placed = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddClipAtFirstFree {
                media_id: added.created_id.expect("minted"),
                start: 2.0,
            }),
        })));
        let clip_id = placed.project.active().clips[0].id.clone();
        let said = ["Mua", "ngay", "hôm", "nay", "nhé", "bạn"];
        let words: Vec<serde_json::Value> = said
            .iter()
            .enumerate()
            .map(|(index, text)| {
                let start = index as f64 * 0.5;
                json!({ "start": start, "end": start + 0.5, "text": text })
            })
            .collect();
        let place = |length: Option<&str>, effect: Option<&str>| -> Request {
            let mut request = json!({
                "method": "captions.place", "path": path, "clipId": clip_id,
                "segments": [{ "start": 0.0, "end": 3.0, "text": said.join(" "), "words": words }]
            });
            if let Some(length) = length {
                request["length"] = json!(length);
            }
            if let Some(effect) = effect {
                request["wordEffect"] = json!(effect);
            }
            serde_json::from_value(request).expect("parses")
        };
        let captions = |view: EditorView| {
            let mut titles: Vec<concat_project::model::Clip> = view
                .project
                .active()
                .clips
                .iter()
                .filter(|clip| clip.kind == concat_project::model::ClipKind::Text)
                .map(|clip| concat_project::model::Clip::clone(clip))
                .collect();
            titles.sort_by(|a, b| a.start.total_cmp(&b.start));
            titles
        };
        let words_of = |clip: &concat_project::model::Clip| {
            clip.text
                .as_ref()
                .map(|text| text.content.clone())
                .unwrap_or_default()
        };

        let short = captions(view(ok(api.dispatch(place(None, None)))));
        let texts: Vec<String> = short.iter().map(words_of).collect();
        assert_eq!(texts, ["Mua ngay hôm nay", "nhé bạn"], "four words at most");
        assert!(short.iter().all(|clip| clip.video_effects.is_empty()));
        ok(api.dispatch(Request::EditUndo { path: path.clone() }));

        let lit = captions(view(ok(api.dispatch(place(Some("word"), Some("karaoke"))))));
        assert_eq!(lit.len(), said.len(), "one word at a time");
        assert!(
            (lit[1].start - 2.5).abs() < 1e-9,
            "the second word is said half a second into the clip at 2 s"
        );
        for clip in &lit {
            assert_eq!(clip.video_effects.len(), 1, "{}", words_of(clip));
            assert_eq!(
                clip.video_effects[0].id,
                concat_host::captions::WORD_HIGHLIGHT
            );
            assert_eq!(clip.video_effects[0].params.get("mode"), Some(&1.0));
        }
        ok(api.dispatch(Request::EditUndo { path: path.clone() }));

        let line = captions(view(ok(
            api.dispatch(place(Some("line"), Some("highlight")))
        )));
        assert_eq!(line.len(), 1);
        let keys = &line[0].video_effects[0].keys["word"];
        assert_eq!(keys.len(), said.len() + 1, "a key a word, and the end");
        assert!(
            (keys[1].at - 0.5 / 3.0).abs() < 1e-9,
            "the second word's key where it was said: {keys:?}"
        );
        ok(api.dispatch(Request::EditUndo { path: path.clone() }));

        let mut asked = place(None, None);
        if let Request::CaptionsPlace { keywords, .. } = &mut asked {
            *keywords = Some(true);
        }
        let picked = captions(view(ok(api.dispatch(asked))));
        let runs: Vec<Vec<(usize, usize)>> = picked
            .iter()
            .map(|clip| {
                clip.text
                    .as_ref()
                    .map(|text| text.runs.iter().map(|run| (run.start, run.end)).collect())
                    .unwrap_or_default()
            })
            .collect();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].first(), Some(&(0, 8)), "\"Mua ngay\" picked out");
        assert!(runs[1].is_empty(), "nothing to pick out in \"nhé bạn\"");
        ok(api.dispatch(Request::EditUndo { path: path.clone() }));

        let wrong = err(api.dispatch(place(Some("paragraph"), None)));
        assert_eq!(wrong.code, ErrorCode::Invalid);
        assert!(wrong.message.contains("line, short or word"), "{wrong}");
        let wrong = err(api.dispatch(place(None, Some("sparkle"))));
        assert!(wrong.message.contains("karaoke"), "{wrong}");
        let project = view(ok(api.dispatch(Request::ProjectGet { path })));
        assert!(captions(project).is_empty(), "nothing placed");
    }

    /// Captions that name no placement or size come out as the window's
    /// Captions sheet would place them at the time: in its look, where and
    /// as large as it places them, with the font its preset brings
    /// installed then and registered in the same undo step. A placement or
    /// a size the request names wins, and a refused request installs
    /// nothing. With no window: the plain look, near the bottom, medium,
    /// and no font.
    #[test]
    fn captions_naming_no_look_are_placed_as_the_windows_sheet_would() {
        use concat_host::captions::{CAPTION_OFFSETS, CAPTION_SIZES};
        use concat_project::model::{CaptionLook, ClipKind, TextStyle};
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Looked");
        let added = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddMedia {
                item: still("/nowhere/still.png"),
            }),
        })));
        let placed = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddClipAtFirstFree {
                media_id: added.created_id.expect("minted"),
                start: 0.0,
            }),
        })));
        let clip_id = placed.project.active().clips[0].id.clone();
        let place = |placement: Option<&str>, size: Option<&str>| Request::CaptionsPlace {
            path: path.clone(),
            clip_id: clip_id.clone(),
            segments: vec![CaptionSegment {
                start: 0.0,
                end: 1.0,
                text: "Mua ngay".to_owned(),
                words: Vec::new(),
            }],
            placement: placement.map(str::to_owned),
            size: size.map(str::to_owned),
            length: None,
            word_effect: None,
            keywords: None,
        };
        // The lane's look, its caption's place and family, and the fonts
        // the project registers.
        let placed = |view: EditorView| {
            let lane = view.created_id.clone().expect("a caption lane");
            let timeline = view.project.active();
            let look: CaptionLook = timeline
                .track(&lane)
                .and_then(|track| track.captions.clone())
                .expect("the lane's look");
            let caption = timeline
                .clips
                .iter()
                .find(|clip| clip.kind == ClipKind::Text)
                .expect("a caption");
            let family = caption.text.as_ref().map(|text| text.font_family.clone());
            assert_eq!(
                caption.offset_y, look.offset_y,
                "the caption sits as its lane"
            );
            assert_eq!(family.as_ref(), Some(&look.style.font_family));
            let fonts: Vec<String> = view
                .project
                .fonts
                .iter()
                .map(|font| font.path.clone())
                .collect();
            (look, fonts)
        };

        let (look, fonts) = placed(view(ok(api.dispatch(place(None, None)))));
        assert_eq!(look.offset_y, CAPTION_OFFSETS[0], "near the bottom");
        assert_eq!(look.style.font_size, CAPTION_SIZES[1], "medium");
        assert_eq!(look.style.font_family, "Hanken Grotesk", "the plain look");
        assert!(fonts.is_empty());
        ok(api.dispatch(Request::EditUndo { path: path.clone() }));

        let installs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&installs);
        let captioning = DefaultCaptioning::default();
        api.caption_by_default(captioning.clone());
        captioning.set(Captioning {
            offset_y: Some(CAPTION_OFFSETS[2]),
            font_size: Some(CAPTION_SIZES[2]),
            style: Some(TextStyle {
                font_family: "Brand Sans".to_owned(),
                color: "#ffd400".to_owned(),
                ..TextStyle::default()
            }),
            font: Some(CaptionFont::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                Some(("Brand Sans".to_owned(), "/fonts/Brand.ttf".to_owned()))
            })),
            ..Captioning::default()
        });
        let (look, fonts) = placed(view(ok(api.dispatch(place(None, None)))));
        assert_eq!(look.offset_y, CAPTION_OFFSETS[2], "the sheet's top");
        assert_eq!(look.style.font_size, CAPTION_SIZES[2], "the sheet's large");
        assert_eq!(look.style.font_family, "Brand Sans", "the sheet's look");
        assert_eq!(look.style.color, "#ffd400");
        assert_eq!(fonts, ["/fonts/Brand.ttf"], "its font registered");
        assert_eq!(installs.load(Ordering::SeqCst), 1);
        let undone = view(ok(api.dispatch(Request::EditUndo { path: path.clone() })));
        assert!(
            undone.project.fonts.is_empty(),
            "one step with its captions"
        );
        assert!(
            undone
                .project
                .active()
                .clips
                .iter()
                .all(|clip| clip.kind != ClipKind::Text)
        );

        let (look, _) = placed(view(ok(api.dispatch(place(Some("middle"), Some("small"))))));
        assert_eq!(look.offset_y, CAPTION_OFFSETS[1], "a placement named wins");
        assert_eq!(look.style.font_size, CAPTION_SIZES[0], "a size named wins");
        assert_eq!(look.style.font_family, "Brand Sans", "in the sheet's look");
        ok(api.dispatch(Request::EditUndo { path: path.clone() }));
        let wrong = err(api.dispatch(place(Some("left"), None)));
        assert_eq!(wrong.code, ErrorCode::Invalid);
        assert_eq!(
            installs.load(Ordering::SeqCst),
            2,
            "a refusal installs nothing"
        );

        // Picked after the server began: the next captions are in it. A
        // font that cannot be installed is not registered.
        captioning.set(Captioning {
            offset_y: Some(CAPTION_OFFSETS[1]),
            font_size: None,
            style: None,
            font: Some(CaptionFont::new(|| None)),
            ..Captioning::default()
        });
        let (look, fonts) = placed(view(ok(api.dispatch(place(None, None)))));
        assert_eq!(look.offset_y, CAPTION_OFFSETS[1]);
        assert_eq!(look.style.font_size, CAPTION_SIZES[1]);
        assert_eq!(look.style.font_family, "Hanken Grotesk");
        assert!(fonts.is_empty());
        ok(api.dispatch(Request::EditUndo { path: path.clone() }));

        // The sheet's Length, Word effect and sales-word switch, where the
        // request names none: one word a caption, lit as karaoke, "Mua"
        // and "ngay" picked out as the halves of "mua ngay"; named ones win.
        captioning.set(Captioning {
            length: Some(concat_host::captions::Length::Word),
            effect: Some(concat_host::captions::WordEffect::Karaoke),
            keywords: Some(true),
            ..Captioning::default()
        });
        let texts = |view: &EditorView| -> Vec<(String, usize, usize)> {
            let mut captions: Vec<&concat_project::model::Clip> = view
                .project
                .active()
                .clips
                .iter()
                .map(|clip| clip.as_ref())
                .filter(|clip| clip.kind == ClipKind::Text)
                .collect();
            captions.sort_by(|a, b| a.start.total_cmp(&b.start));
            captions
                .iter()
                .map(|clip| {
                    let text = clip.text.as_ref().expect("words");
                    (
                        text.content.clone(),
                        clip.video_effects.len(),
                        text.runs.len(),
                    )
                })
                .collect()
        };
        let sheets = view(ok(api.dispatch(place(None, None))));
        assert_eq!(
            texts(&sheets),
            [("Mua".to_owned(), 1, 1), ("ngay".to_owned(), 1, 1)]
        );
        ok(api.dispatch(Request::EditUndo { path: path.clone() }));
        let mut named = place(None, None);
        if let Request::CaptionsPlace {
            length,
            word_effect,
            keywords,
            ..
        } = &mut named
        {
            *length = Some("line".to_owned());
            *word_effect = Some("none".to_owned());
            *keywords = Some(false);
        }
        assert_eq!(
            texts(&view(ok(api.dispatch(named)))),
            [("Mua ngay".to_owned(), 0, 0)],
            "what the request names wins"
        );
    }

    /// The sounds the app carries are listed as the Audio page lists them;
    /// one placed lands at its start, its file copied into the project's
    /// `audio` folder and brought into the bin, the two one undo step;
    /// placed again it reuses the bin's item and its copy; an unknown sound
    /// or a start before 0 is refused, nothing placed.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn a_built_in_sound_is_listed_and_placed_as_the_audio_page_places_it() {
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Sounds");
        let Reply::Sounds(listed) = ok(api.dispatch(Request::SoundsList)) else {
            panic!("a list of sounds");
        };
        let carried = concat_host::sounds::builtin_catalogue().expect("carried");
        assert_eq!(listed.len(), carried.sounds.len());
        let sound = listed
            .iter()
            .find(|sound| sound.category.eq_ignore_ascii_case("whoosh"))
            .unwrap_or(&listed[0])
            .clone();
        let place = |id: &str, start: f64| Request::SoundsPlace {
            path: path.clone(),
            sound_id: id.to_owned(),
            start,
        };

        let placed = view(ok(api.dispatch(place(&sound.id, 1.5))));
        let clip_id = placed.created_id.clone().expect("a clip");
        let clip = placed
            .project
            .active()
            .clip(&clip_id)
            .expect("on the timeline")
            .clone();
        assert_eq!(clip.start, 1.5);
        assert_eq!(placed.project.media.len(), 1);
        let item = &placed.project.media[0];
        assert_eq!(clip.media_id, item.id);
        assert!(
            Path::new(&item.path).starts_with(Path::new(&path).join("audio")),
            "{}",
            item.path
        );
        assert!(Path::new(&item.path).is_file(), "copied in");
        assert!(item.name.starts_with(&sound.name), "{}", item.name);

        let undone = view(ok(api.dispatch(Request::EditUndo { path: path.clone() })));
        assert!(undone.project.media.is_empty(), "one step with its clip");
        assert!(undone.project.active().clips.is_empty());
        ok(api.dispatch(Request::EditRedo { path: path.clone() }));

        let again = view(ok(api.dispatch(place(&sound.id, 6.0))));
        assert_eq!(again.project.media.len(), 1, "the bin's item reused");
        assert_eq!(again.project.active().clips.len(), 2);

        let unknown = err(api.dispatch(place("no-such-sound", 0.0)));
        assert_eq!(unknown.code, ErrorCode::Invalid);
        assert!(unknown.message.contains("sounds.list"), "{unknown}");
        assert_eq!(
            err(api.dispatch(place(&sound.id, -1.0))).code,
            ErrorCode::Invalid
        );
        let still = view(ok(api.dispatch(Request::ProjectGet { path })));
        assert_eq!(
            still.project.active().clips.len(),
            2,
            "a refusal places nothing"
        );
    }

    /// Captions written out whole that bring no look come out as the
    /// window's Captions sheet would set them: in its look, where and as
    /// large as it places them, with the font its preset brings registered
    /// in the same undo step, lit by its word effect and with its sales
    /// words picked out while its switch is on. A look, place, effect or
    /// switch the request brings wins, a look at its own size and with no
    /// font of the sheet's; a refused request installs nothing. With no
    /// window: the plain look, near the bottom, medium, and no font.
    #[test]
    fn written_captions_bringing_no_look_are_set_as_the_windows_sheet_would() {
        use concat_host::captions::{CAPTION_OFFSETS, CAPTION_SIZES, WordEffect};
        use concat_project::model::{CaptionLook, Clip, ClipKind, TextStyle};
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Written");
        let add = |style: Option<TextStyle>, offset_y: Option<f64>| Request::CaptionsAdd {
            path: path.clone(),
            captions: vec![
                WrittenCaption {
                    start: 2.0,
                    end: 3.5,
                    text: "Giảm giá 50%".to_owned(),
                },
                WrittenCaption {
                    start: 0.0,
                    end: 2.0,
                    text: " Xin chào ".to_owned(),
                },
            ],
            style,
            offset_y,
            word_effect: None,
            keywords: None,
        };
        // The lane's look, its captions in time order as (words, effects,
        // runs), and the fonts the project registers.
        let placed = |view: EditorView| {
            let lane = view.created_id.clone().expect("a caption lane");
            let timeline = view.project.active();
            let look: CaptionLook = timeline
                .track(&lane)
                .and_then(|track| track.captions.clone())
                .expect("the lane's look");
            let mut captions: Vec<&Clip> = timeline
                .clips
                .iter()
                .map(|clip| clip.as_ref())
                .filter(|clip| clip.kind == ClipKind::Text)
                .collect();
            captions.sort_by(|a, b| a.start.total_cmp(&b.start));
            for caption in &captions {
                assert_eq!(caption.offset_y, look.offset_y, "it sits as its lane");
                assert_eq!(caption.track_id, lane, "on the lane");
            }
            let said: Vec<(String, usize, usize)> = captions
                .iter()
                .map(|clip| {
                    let text = clip.text.as_ref().expect("words");
                    (
                        text.content.clone(),
                        clip.video_effects.len(),
                        text.runs.len(),
                    )
                })
                .collect();
            let fonts: Vec<String> = view
                .project
                .fonts
                .iter()
                .map(|font| font.path.clone())
                .collect();
            (look, said, fonts)
        };

        let (look, said, fonts) = placed(view(ok(api.dispatch(add(None, None)))));
        assert_eq!(look.offset_y, CAPTION_OFFSETS[0], "near the bottom");
        assert_eq!(look.style.font_size, CAPTION_SIZES[1], "medium");
        assert_eq!(look.style.font_family, "Hanken Grotesk", "the plain look");
        assert_eq!(
            said,
            [
                ("Xin chào".to_owned(), 0, 0),
                ("Giảm giá 50%".to_owned(), 0, 0)
            ],
            "each its own words, trimmed, at its own time"
        );
        assert!(fonts.is_empty());
        ok(api.dispatch(Request::EditUndo { path: path.clone() }));

        let installs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&installs);
        let captioning = DefaultCaptioning::default();
        api.caption_by_default(captioning.clone());
        captioning.set(Captioning {
            offset_y: Some(CAPTION_OFFSETS[2]),
            font_size: Some(CAPTION_SIZES[2]),
            style: Some(TextStyle {
                font_family: "Brand Sans".to_owned(),
                color: "#ffd400".to_owned(),
                ..TextStyle::default()
            }),
            font: Some(CaptionFont::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                Some(("Brand Sans".to_owned(), "/fonts/Brand.ttf".to_owned()))
            })),
            effect: Some(WordEffect::Karaoke),
            keywords: Some(true),
            ..Captioning::default()
        });
        let (look, said, fonts) = placed(view(ok(api.dispatch(add(None, None)))));
        assert_eq!(look.offset_y, CAPTION_OFFSETS[2], "the sheet's top");
        assert_eq!(look.style.font_size, CAPTION_SIZES[2], "the sheet's large");
        assert_eq!(look.style.font_family, "Brand Sans", "the sheet's look");
        assert_eq!(look.style.color, "#ffd400");
        assert_eq!(
            said,
            [
                ("Xin chào".to_owned(), 1, 0),
                ("Giảm giá 50%".to_owned(), 1, 2)
            ],
            "lit as karaoke, \"giảm giá\" and \"50%\" picked out"
        );
        assert_eq!(fonts, ["/fonts/Brand.ttf"], "its font registered");
        assert_eq!(installs.load(Ordering::SeqCst), 1);
        let undone = view(ok(api.dispatch(Request::EditUndo { path: path.clone() })));
        assert!(
            undone.project.fonts.is_empty(),
            "one step with its captions"
        );
        assert!(
            undone
                .project
                .active()
                .clips
                .iter()
                .all(|clip| clip.kind != ClipKind::Text)
        );

        // A look of the request's own, at its own size, with no font of the
        // sheet's; a place, effect and switch named win.
        let own = TextStyle {
            font_family: "Own Serif".to_owned(),
            font_size: 0.07,
            content: "ignored".to_owned(),
            ..TextStyle::default()
        };
        let mut named = add(Some(own), Some(0.1));
        if let Request::CaptionsAdd {
            word_effect,
            keywords,
            ..
        } = &mut named
        {
            *word_effect = Some("none".to_owned());
            *keywords = Some(false);
        }
        let (look, said, fonts) = placed(view(ok(api.dispatch(named))));
        assert_eq!(look.offset_y, 0.1, "the place named");
        assert_eq!(look.style.font_size, 0.07, "at its own size");
        assert_eq!(look.style.font_family, "Own Serif");
        assert_eq!(look.style.content, "", "each caption's words are its own");
        assert_eq!(
            said,
            [
                ("Xin chào".to_owned(), 0, 0),
                ("Giảm giá 50%".to_owned(), 0, 0)
            ]
        );
        assert!(fonts.is_empty(), "no font of the sheet's");
        assert_eq!(installs.load(Ordering::SeqCst), 1);
        ok(api.dispatch(Request::EditUndo { path: path.clone() }));

        // Refused before anything is installed or placed.
        let mut backwards = add(None, None);
        if let Request::CaptionsAdd { captions, .. } = &mut backwards {
            captions[0].end = 1.0;
        }
        let wrong = err(api.dispatch(backwards));
        assert_eq!(wrong.code, ErrorCode::Invalid);
        assert!(wrong.message.contains("caption 0"), "{wrong}");
        let mut unknown = add(None, None);
        if let Request::CaptionsAdd { word_effect, .. } = &mut unknown {
            *word_effect = Some("sparkle".to_owned());
        }
        assert_eq!(err(api.dispatch(unknown)).code, ErrorCode::Invalid);
        assert_eq!(
            err(api.dispatch(add(None, Some(4.0)))).code,
            ErrorCode::Invalid,
            "no place for a caption"
        );
        let mut blank = add(None, None);
        if let Request::CaptionsAdd { captions, .. } = &mut blank {
            for caption in captions.iter_mut() {
                caption.text = "  ".to_owned();
            }
        }
        assert_eq!(err(api.dispatch(blank)).code, ErrorCode::Invalid);
        assert_eq!(
            installs.load(Ordering::SeqCst),
            1,
            "a refusal installs nothing"
        );
        let project = view(ok(api.dispatch(Request::ProjectGet { path })));
        assert!(
            project
                .project
                .active()
                .clips
                .iter()
                .all(|clip| clip.kind != ClipKind::Text),
            "nothing placed"
        );
    }

    /// A transcription that names no model is heard by the one the window
    /// chose while it is installed and will do, else by the most accurate
    /// installed one that hears the language; an English-only model never
    /// hears another language asked for.
    #[test]
    fn a_transcription_naming_no_model_takes_the_windows_or_the_best_that_hears_it() {
        let installed = [
            ("base.en", true),
            ("small", false),
            ("large-v3-turbo-q5_0", false),
        ];
        let pick = |chosen, language| pick_transcriber(&installed, chosen, language);
        assert_eq!(pick(Some("small"), Some("vi")).as_deref(), Some("small"));
        assert_eq!(
            pick(None, Some("vi")).as_deref(),
            Some("large-v3-turbo-q5_0")
        );
        assert_eq!(
            pick(Some("base.en"), Some("vi")).as_deref(),
            Some("large-v3-turbo-q5_0"),
            "English alone does not hear Vietnamese"
        );
        assert_eq!(
            pick(Some("base.en"), None).as_deref(),
            Some("base.en"),
            "by ear, as the window's sheet would"
        );
        assert_eq!(
            pick(Some("base.en"), Some("en")).as_deref(),
            Some("base.en")
        );
        assert_eq!(
            pick(Some("medium"), Some("auto")).as_deref(),
            Some("large-v3-turbo-q5_0"),
            "a choice no longer installed"
        );
        let english = [("tiny.en", true), ("base.en", true)];
        assert_eq!(
            pick_transcriber(&english, None, None).as_deref(),
            Some("base.en")
        );
        assert_eq!(pick_transcriber(&english, None, Some("vi")), None);
        assert_eq!(pick_transcriber(&[], None, None), None);
    }

    /// The window's language reaches a transcription that names none, as
    /// the window has it at the time: with only an English model
    /// installed, Vietnamese - the window's - finds nothing to hear it
    /// with and says where models are downloaded, and a language the
    /// window picks after its server began is the one asked for next.
    #[test]
    fn a_transcription_naming_no_language_is_heard_in_the_windows() {
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Heard");
        let added = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddMedia {
                item: still("/nowhere/still.png"),
            }),
        })));
        let placed = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddClipAtFirstFree {
                media_id: added.created_id.expect("minted"),
                start: 0.0,
            }),
        })));
        let clip_id = placed.project.active().clips[0].id.clone();
        let transcribe = || Request::CaptionsTranscribe {
            path: path.clone(),
            clip_id: clip_id.clone(),
            model: None,
            language: None,
        };
        let none = err(api.dispatch(transcribe()));
        assert_eq!(none.code, ErrorCode::NotFound);
        assert!(none.message.contains("Settings > Transcriber"), "{none}");

        let models = scratch.path().join("data").join("whisper-models");
        std::fs::create_dir_all(&models).expect("a models folder");
        std::fs::write(models.join("ggml-base.en.bin"), b"").expect("an English model");
        let hearing = DefaultHearing::default();
        api.hear_by_default(hearing.clone());
        let window = |language: &str| Hearing {
            model: Some("base.en".to_owned()),
            language: Some(language.to_owned()),
        };
        hearing.set(window("vi"));
        let english = err(api.dispatch(transcribe()));
        assert_eq!(english.code, ErrorCode::NotFound);
        assert!(english.message.contains("hears vi"), "{english}");
        hearing.set(window("fr"));
        let later = err(api.dispatch(transcribe()));
        assert!(later.message.contains("hears fr"), "{later}");
    }

    /// A hearing this API began stops when its job is cancelled, and when
    /// the server around it stops - as one does when the assistant's
    /// conversation ends - wherever the run had got to: here, reading the
    /// clip's sound. Each ends as cancelled, not heard to its end.
    #[test]
    fn a_hearing_ends_when_its_job_is_cancelled_or_its_server_stops() {
        let scratch = tempfile::tempdir().expect("scratch");
        let dirs = AppDirs {
            config: scratch.path().join("config"),
            data: scratch.path().join("data"),
        };
        // Each hearing waits as it begins to read, until the test has
        // stopped it.
        let (reading, read) = std::sync::mpsc::channel::<String>();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        let patience = std::time::Duration::from_secs(60);
        let mut api = Api::with_dirs(
            dirs,
            Arc::new(move |event| {
                if let Event::CaptionsProgress { job, stage, .. } = &event
                    && stage == "reading"
                {
                    let _ = reading.send(job.clone());
                    let _ = wait.lock().expect("the wait").recv_timeout(patience);
                }
            }),
        );
        let path = project(&mut api, &scratch, "Stopped");
        // A second of silence, 16 kHz mono.
        let take = scratch.path().join("take.wav");
        let data: u32 = 16_000 * 2;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        for field in [16u32.to_le_bytes(), [1, 0, 1, 0], 16_000u32.to_le_bytes()] {
            bytes.extend_from_slice(&field);
        }
        bytes.extend_from_slice(&32_000u32.to_le_bytes());
        bytes.extend_from_slice(&[2, 0, 16, 0]);
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data.to_le_bytes());
        bytes.resize(44 + data as usize, 0);
        std::fs::write(&take, bytes).expect("writes the take");
        let mut sound = still(&take.to_string_lossy());
        sound.kind = MediaKind::Audio;
        sound.duration = Some(1.0);
        sound.has_audio = true;
        let added = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddMedia { item: sound }),
        })));
        let placed = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddClipAtFirstFree {
                media_id: added.created_id.expect("minted"),
                start: 0.0,
            }),
        })));
        let clip_id = placed.project.active().clips[0].id.clone();
        // Never loaded: each hearing is stopped before it would be.
        let models = scratch.path().join("data").join("whisper-models");
        std::fs::create_dir_all(&models).expect("a models folder");
        std::fs::write(models.join("ggml-base.en.bin"), b"stand-in").expect("a model");
        let hear = |api: &mut Api| match ok(api.dispatch(Request::CaptionsTranscribe {
            path: path.clone(),
            clip_id: clip_id.clone(),
            model: Some("base.en".to_owned()),
            language: None,
        })) {
            Reply::Started(started) => started.job,
            _ => panic!("not a job"),
        };
        let ended = |api: &mut Api, job: &str| match ok(api.dispatch(Request::ExportStatus {
            job: job.to_owned(),
        })) {
            Reply::Job(status) => status.state,
            _ => panic!("not a job's status"),
        };

        let first = hear(&mut api);
        assert_eq!(read.recv_timeout(patience).as_deref(), Ok(first.as_str()));
        ok(api.dispatch(Request::CaptionsCancel { job: first.clone() }));
        go.send(()).expect("reads on");
        api.finish();
        assert_eq!(ended(&mut api, &first), JobState::Cancelled);

        let second = hear(&mut api);
        assert_eq!(read.recv_timeout(patience).as_deref(), Ok(second.as_str()));
        assert_eq!(api.stopper().cancel_all(), 1);
        go.send(()).expect("reads on");
        api.finish();
        assert_eq!(ended(&mut api, &second), JobState::Cancelled);
    }

    /// A reverse of this API's ends when its job is cancelled, or when the
    /// server around it stops - as the window's Automation server does when
    /// it restarts - wherever it had got to: here, about to write. Each
    /// ends as cancelled, not written to its end, with nothing of it left
    /// in the cache, and the slot it shares with the window is free at once
    /// for the window's own Reverse.
    #[test]
    fn a_reverse_ends_when_its_job_is_cancelled_or_its_server_stops() {
        let scratch = tempfile::tempdir().expect("scratch");
        let dirs = AppDirs {
            config: scratch.path().join("config"),
            data: scratch.path().join("data"),
        };
        // Each reverse waits as it begins to write, until the test has
        // stopped it.
        let (writing, written) = std::sync::mpsc::channel::<String>();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        let patience = std::time::Duration::from_secs(60);
        let mut api = Api::with_dirs(
            dirs,
            Arc::new(move |event| {
                if let Event::ReverseProgress { job, fraction, .. } = &event
                    && *fraction <= 0.0
                {
                    let _ = writing.send(job.clone());
                    let _ = wait.lock().expect("the wait").recv_timeout(patience);
                }
            }),
        );
        // The window's slot, shared as the window shares it.
        let windows = Arc::new(concat_host::Reversers::new());
        api.share_reversers(Arc::clone(&windows));
        let path = project(&mut api, &scratch, "Backwards");
        let take = scratch.path().join("take.wav");
        let mut sound = still(&take.to_string_lossy());
        sound.kind = MediaKind::Audio;
        sound.duration = Some(silence(&take, 1.0));
        sound.has_audio = true;
        let added = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddMedia { item: sound }),
        })));
        let placed = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddClipAtFirstFree {
                media_id: added.created_id.expect("minted"),
                start: 0.0,
            }),
        })));
        let clip_id = placed.project.active().clips[0].id.clone();
        let reverse = |api: &mut Api| match ok(api.dispatch(Request::ClipsReverse {
            path: path.clone(),
            clip_id: clip_id.clone(),
        })) {
            Reply::Started(started) => started.job,
            _ => panic!("not a job"),
        };
        let ended = |api: &mut Api, job: &str| match ok(api.dispatch(Request::ExportStatus {
            job: job.to_owned(),
        })) {
            Reply::Job(status) => (status.state, status.error.map(|error| error.code)),
            _ => panic!("not a job's status"),
        };
        let cancelled = (JobState::Cancelled, Some(ErrorCode::Cancelled));
        // The copy and every partial of it are named for the reverse.
        let cache = Path::new(&path).join("cache");
        let left = || -> Vec<String> {
            std::fs::read_dir(&cache)
                .map(|dir| {
                    dir.flatten()
                        .map(|entry| entry.file_name().to_string_lossy().into_owned())
                        .filter(|name| name.starts_with("reverse-"))
                        .collect()
                })
                .unwrap_or_default()
        };

        let first = reverse(&mut api);
        assert_eq!(
            written.recv_timeout(patience).as_deref(),
            Ok(first.as_str())
        );
        ok(api.dispatch(Request::ReverseCancel { job: first.clone() }));
        go.send(()).expect("writes on");
        api.finish();
        assert_eq!(ended(&mut api, &first), cancelled);
        assert!(!windows.is_busy(), "the window may reverse at once");
        assert!(left().is_empty(), "{:?}", left());

        let second = reverse(&mut api);
        assert_eq!(
            written.recv_timeout(patience).as_deref(),
            Ok(second.as_str())
        );
        assert_eq!(api.stopper().cancel_all(), 1);
        go.send(()).expect("writes on");
        api.finish();
        assert_eq!(ended(&mut api, &second), cancelled);
        assert!(!windows.is_busy(), "the window may reverse at once");
        assert!(left().is_empty(), "{:?}", left());
    }

    /// A model download of this API's ends when the server around it
    /// stops, wherever it had got to: here, taking in a copy the person
    /// chose, so nothing is asked of the network. It ends as cancelled,
    /// leaves nothing that could be taken for the model, and lets go of
    /// the slot it shares with the window, whose Settings may download at
    /// once.
    #[test]
    fn a_model_download_ends_when_its_server_stops() {
        let scratch = tempfile::tempdir().expect("scratch");
        let dirs = AppDirs {
            config: scratch.path().join("config"),
            data: scratch.path().join("data"),
        };
        // The download waits as it counts its first bytes, until the test
        // has stopped it.
        let (fetching, fetched) = std::sync::mpsc::channel::<String>();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        let patience = std::time::Duration::from_secs(60);
        let mut api = Api::with_dirs(
            dirs.clone(),
            Arc::new(move |event| {
                if let Event::ModelsProgress {
                    job, received: 0, ..
                } = &event
                {
                    let _ = fetching.send(job.clone());
                    let _ = wait.lock().expect("the wait").recv_timeout(patience);
                }
            }),
        );
        // The window's transcriber, shared as the window shares it.
        let windows = Arc::new(concat_speech::Transcriber::new());
        api.share_transcriber(Arc::clone(&windows));
        let model = "tiny.en";
        let (file, _) = concat_speech::Transcriber::model_sources(model).expect("a known model");
        // A copy of the model's file as the person hands one over, which
        // a download takes in before it asks any host.
        let choose = |name: &str| {
            let chosen = scratch.path().join(name);
            std::fs::write(&chosen, vec![0u8; 3 << 20]).expect("a chosen file");
            concat_host::models::supply(&file, chosen);
        };
        choose("chosen.bin");
        let job = match ok(api.dispatch(Request::ModelsDownload {
            kind: "transcriber".to_owned(),
            id: model.to_owned(),
        })) {
            Reply::Started(started) => started.job,
            _ => panic!("not a job"),
        };
        assert_eq!(fetched.recv_timeout(patience).as_deref(), Ok(job.as_str()));
        assert_eq!(api.stopper().cancel_all(), 1);
        go.send(()).expect("copies on");
        api.finish();
        let status = match ok(api.dispatch(Request::ExportStatus { job })) {
            Reply::Job(status) => status,
            _ => panic!("not a job's status"),
        };
        assert_eq!(status.state, JobState::Cancelled);
        assert_eq!(
            status.error.map(|error| error.code),
            Some(ErrorCode::Cancelled)
        );
        let left: Vec<_> = std::fs::read_dir(dirs.data.join("whisper-models"))
            .expect("the models folder")
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert!(left.is_empty(), "{left:?}");
        // The window's Settings may download now: what refuses its copy is
        // the copy, not a download still holding the slot.
        choose("another.bin");
        let refused = windows
            .download_model(&dirs, model, |_| {})
            .expect_err("not the model");
        assert!(refused.to_string().contains("sha256"), "{refused}");
    }

    /// A reading's parameters are its words and where they go; the voice,
    /// its model and its pace are the API's to choose when left out.
    #[test]
    fn a_reading_needs_only_what_to_read_and_the_rest_is_left_to_the_api() {
        let read = |request: serde_json::Value| -> Request {
            serde_json::from_value(request).expect("parses")
        };
        assert_eq!(
            read(json!({ "method": "speech.readTitles", "path": "/p", "trackId": "t3" })),
            Request::SpeechReadTitles {
                path: "/p".to_owned(),
                clip_ids: Vec::new(),
                track_id: Some("t3".to_owned()),
                model: None,
                voice: None,
                speed: None,
            }
        );
        assert_eq!(
            read(json!({
                "method": "speech.readTitles", "path": "/p", "clipIds": ["c1", "c4"],
                "model": "vits-mimic3-vi_VN-vais1000_low", "voice": 3101, "speed": 1.2,
            })),
            Request::SpeechReadTitles {
                path: "/p".to_owned(),
                clip_ids: vec!["c1".to_owned(), "c4".to_owned()],
                track_id: None,
                model: Some("vits-mimic3-vi_VN-vais1000_low".to_owned()),
                voice: Some(3101),
                speed: Some(1.2),
            }
        );
        assert_eq!(
            read(
                json!({ "method": "speech.narrate", "path": "/p", "text": "Mua ngay", "start": 2.5 })
            ),
            Request::SpeechNarrate {
                path: "/p".to_owned(),
                text: "Mua ngay".to_owned(),
                start: 2.5,
                model: None,
                voice: None,
                speed: None,
            }
        );
        for incomplete in [
            json!({ "method": "speech.narrate", "path": "/p", "text": "Mua ngay" }),
            json!({ "method": "speech.narrate", "path": "/p", "start": 0.0 }),
            json!({ "method": "speech.readTitles", "clipIds": ["c1"] }),
        ] {
            assert!(
                serde_json::from_value::<Request>(incomplete.clone()).is_err(),
                "{incomplete}"
            );
        }
    }

    /// A reading names what it reads and is refused, before any job
    /// starts, for what it cannot read; with no speech model on the
    /// machine, it says no Vietnamese voice is installed.
    #[test]
    fn a_reading_is_refused_for_what_it_cannot_read_and_for_want_of_a_voice() {
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Spoken");
        let title = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddTextClip {
                track_id: None,
                above: true,
                start: 1.0,
                style: Some(concat_project::model::TextStyle {
                    content: "Giá chỉ 199k".to_owned(),
                    ..Default::default()
                }),
                duration: Some(2.0),
                offset_y: None,
            }),
        })));
        let title_id = title.created_id.expect("minted");
        let lane = title
            .project
            .active()
            .clip(&title_id)
            .expect("placed")
            .track_id
            .clone();
        let added = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddMedia {
                item: still("/nowhere/still.png"),
            }),
        })));
        let still_id = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddClipAtFirstFree {
                media_id: added.created_id.expect("minted"),
                start: 0.0,
            }),
        })))
        .created_id
        .expect("minted");
        let refusal = |api: &mut Api, request: serde_json::Value| {
            let request: Request = serde_json::from_value(request).expect("parses");
            err(api.dispatch(request))
        };
        for (request, why) in [
            (
                json!({ "method": "speech.readTitles", "path": path }),
                "name the titles",
            ),
            (
                json!({ "method": "speech.readTitles", "path": path, "clipIds": ["c404"] }),
                "no clip c404",
            ),
            (
                json!({ "method": "speech.readTitles", "path": path, "trackId": "t404" }),
                "no lane t404",
            ),
            (
                json!({ "method": "speech.readTitles", "path": path, "clipIds": [still_id] }),
                "no words to read",
            ),
            (
                json!({ "method": "speech.readTitles", "path": path, "clipIds": [title_id], "speed": 3.0 }),
                "not a pace",
            ),
            (
                json!({ "method": "speech.readTitles", "path": path, "clipIds": [title_id], "model": "nope" }),
                "unknown speech model",
            ),
            (
                json!({ "method": "speech.narrate", "path": path, "text": "  ", "start": 1.0 }),
                "no text to read",
            ),
            (
                json!({ "method": "speech.narrate", "path": path, "text": "Mua ngay", "start": -1.0 }),
                "not a time",
            ),
        ] {
            let refused = refusal(&mut api, request);
            assert_eq!(refused.code, ErrorCode::Invalid, "{refused}");
            assert!(refused.message.contains(why), "{refused}");
        }
        // Said for what this build offers to download.
        let offered = concat_speech::Speech::status(api.dirs())
            .expect("status")
            .models;
        for request in [
            json!({ "method": "speech.readTitles", "path": path, "clipIds": [title_id] }),
            json!({ "method": "speech.readTitles", "path": path, "trackId": lane }),
            json!({ "method": "speech.narrate", "path": path, "text": "Giảm 50% hôm nay", "start": 0.5 }),
        ] {
            let refused = refusal(&mut api, request);
            assert_eq!(refused.code, ErrorCode::Failed, "{refused}");
            assert!(
                refused.message.contains("no Vietnamese voice is installed"),
                "{refused}"
            );
            assert_eq!(refused.message, no_voice(&offered).message);
        }
        let closed = refusal(
            &mut api,
            json!({ "method": "speech.narrate", "path": scratch.path().join("Elsewhere"), "text": "hi", "start": 0.0 }),
        );
        assert_eq!(closed.code, ErrorCode::NotOpen, "{closed}");
        assert_eq!(api.running(), 0, "no reading was started");
    }

    /// With no Vietnamese voice downloaded, a reading is sent only for what
    /// Settings > Speech offers in the build it runs in: the Vietnamese
    /// voices where there are any, and elsewhere the models there are, to
    /// be named to read in another voice - asked again without one, it
    /// would only be refused again.
    #[test]
    fn a_reading_with_no_voice_is_sent_only_for_what_the_build_offers() {
        use concat_speech::tts::{Family, ModelStatus};
        let model = |id: &str, family: Family, label: &str| ModelStatus {
            id: id.to_owned(),
            family,
            label: label.to_owned(),
            blurb: String::new(),
            size_bytes: 0,
            downloaded: false,
        };
        let studio = model("chatterbox-turbo-q8", Family::Chatterbox, "Studio voice");
        let vietnamese = [
            studio.clone(),
            model(
                concat_speech::vits::PIPER_ID,
                Family::Vits,
                "Vietnamese · Piper",
            ),
            model(
                concat_speech::vits::MIMIC_ID,
                Family::Vits,
                "Vietnamese · Mimic 3",
            ),
        ];
        let said = no_voice(&vietnamese).message;
        assert!(said.contains("no Vietnamese voice is installed"), "{said}");
        assert!(
            said.contains("Vietnamese · Piper") && said.contains("Settings > Speech"),
            "{said}"
        );
        let said = no_voice(&[studio]).message;
        assert!(said.contains("no Vietnamese voice is installed"), "{said}");
        assert!(
            said.contains("naming its model - chatterbox-turbo-q8 (Studio voice) -")
                && said.contains("Settings > Speech"),
            "{said}"
        );
        assert!(!said.contains("then ask again"), "{said}");
        assert!(!said.contains("Piper") && !said.contains("Mimic"), "{said}");
        let said = no_voice(&[]).message;
        assert!(said.contains("no Vietnamese voice is installed"), "{said}");
        assert!(
            !said.contains("Settings > Speech"),
            "nothing to get there: {said}"
        );
    }

    /// With no model named, a reading is read in a Vietnamese voice and in
    /// no other. On a machine with only the studio voice, which reads
    /// English, it is refused up front and sent to download a Vietnamese
    /// one - the studio voice, downloaded and maybe still loaded from the
    /// last read, does not stand in - as is a voice of the studio's named
    /// without its model. Downloaded, Piper reads, else Mimic 3; and a
    /// Vietnamese voice named reads in its own model, or not at all.
    #[test]
    fn a_reading_that_names_no_model_is_read_in_a_vietnamese_voice_or_refused() {
        use concat_speech::vits::{MIMIC_ID, PIPER_ID};
        let english = speech_status(&[STUDIO]);
        let refused = Api::reading_from(&english, None, None, 1.0)
            .err()
            .expect("no Vietnamese voice");
        assert_eq!(refused.code, ErrorCode::Failed, "{refused}");
        assert_eq!(refused.message, no_voice(&english.models).message);
        assert!(
            refused.message.contains("download Vietnamese · Piper"),
            "{refused}"
        );
        let refused = Api::reading_from(&english, None, Some(2000), 1.0)
            .err()
            .expect("a voice of the studio's");
        assert_eq!(refused.code, ErrorCode::Invalid, "{refused}");
        assert!(
            refused
                .message
                .contains("voice 2000 is not a voice of one model's own"),
            "{refused}"
        );

        for (downloaded, model, voice) in [
            (&[STUDIO, MIMIC_ID][..], MIMIC_ID, 3101),
            (&[MIMIC_ID, STUDIO, PIPER_ID][..], PIPER_ID, 3100),
        ] {
            let reading = Api::reading_from(&speech_status(downloaded), None, None, 1.0)
                .unwrap_or_else(|error| panic!("{downloaded:?}: {error}"));
            assert_eq!((reading.model.as_str(), reading.voice), (model, voice));
            assert!(reading.paced, "a Vietnamese voice keeps the pace");
        }
        let all = speech_status(&[STUDIO, PIPER_ID, MIMIC_ID]);
        let reading = Api::reading_from(&all, None, Some(3101), 1.0)
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!((reading.model.as_str(), reading.voice), (MIMIC_ID, 3101));
        let refused = Api::reading_from(&speech_status(&[STUDIO, PIPER_ID]), None, Some(3101), 1.0)
            .err()
            .expect("Mimic 3 is not downloaded");
        assert_eq!(refused.code, ErrorCode::Failed, "{refused}");
        assert!(refused.message.contains(MIMIC_ID), "{refused}");

        // A Mongolian voice named alone is read by Orpheus, at its own
        // pace; never by a Vietnamese model, nor while Orpheus is not on
        // disk.
        let orpheus = concat_speech::orpheus::MODEL_ID;
        let with_orpheus = speech_status(&[STUDIO, PIPER_ID, orpheus]);
        let reading = Api::reading_from(&with_orpheus, None, Some(3400), 1.0)
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!((reading.model.as_str(), reading.voice), (orpheus, 3400));
        assert!(!reading.paced, "Orpheus reads at its own pace");
        let refused = Api::reading_from(&with_orpheus, Some(PIPER_ID.to_owned()), Some(3400), 1.0)
            .err()
            .expect("Piper does not read with Bataa");
        assert_eq!(refused.code, ErrorCode::Invalid, "{refused}");
        let refused = Api::reading_from(&speech_status(&[STUDIO, PIPER_ID]), None, Some(3400), 1.0)
            .err()
            .expect("Orpheus is not on disk");
        assert!(refused.message.contains(orpheus), "{refused}");
        // Nothing named, a Vietnamese voice still reads.
        let reading = Api::reading_from(&with_orpheus, None, None, 1.0)
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(reading.model, PIPER_ID);
    }

    /// A model named is read with whatever its language, in its own voice
    /// unless one is named too: asked for, the studio voice reads though a
    /// Vietnamese voice is downloaded.
    #[test]
    fn a_model_named_is_read_with_whatever_its_language() {
        let both = speech_status(&[STUDIO, concat_speech::vits::PIPER_ID]);
        let reading = Api::reading_from(&both, Some(STUDIO.to_owned()), None, 1.0)
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(reading.model, STUDIO);
        assert_eq!(
            reading.voice,
            concat_speech::tts::CHATTERBOX_VOICES[0].0,
            "its own voice"
        );
        assert!(!reading.paced, "the studio voice reads at its own pace");
        let reading = Api::reading_from(&both, Some(STUDIO.to_owned()), Some(2001), 1.0)
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!((reading.model.as_str(), reading.voice), (STUDIO, 2001));
        let refused = Api::reading_from(&speech_status(&[]), Some(STUDIO.to_owned()), None, 1.0)
            .err()
            .expect("not downloaded");
        assert!(refused.message.contains("is not downloaded"), "{refused}");
    }

    /// Each read placed names the model that read it - in the job's status,
    /// in the event the job ends with, and so in what a tool returns: the
    /// one a reading that names none chose, or the one named.
    #[test]
    fn each_read_placed_names_the_model_that_read_it() {
        let (mut api, scratch, events) = api();
        let path = project(&mut api, &scratch, "Named");
        let chosen = Api::reading_from(
            &speech_status(&[STUDIO, concat_speech::vits::MIMIC_ID]),
            None,
            None,
            1.0,
        )
        .unwrap_or_else(|error| panic!("{error}"));
        let named = Api::reading_from(
            &speech_status(&[STUDIO]),
            Some(STUDIO.to_owned()),
            None,
            1.0,
        )
        .unwrap_or_else(|error| panic!("{error}"));
        for (reading, model) in [(chosen, concat_speech::vits::MIMIC_ID), (named, STUDIO)] {
            let started = api
                .start_reading(
                    &path,
                    vec![
                        title_line("c1", 0.0, 2.0, "Một"),
                        title_line("c2", 2.0, 2.0, "Hai"),
                    ],
                    reading,
                    Arc::default(),
                    stand_in(&Arc::default(), None),
                )
                .expect("begun");
            api.finish();
            let ended = api.job_status(&started.job).expect("known");
            assert_eq!(ended.state, JobState::Done, "{ended:?}");
            let models: Vec<&str> = ended.reads.iter().map(|read| read.model.as_str()).collect();
            assert_eq!(models, [model, model]);
            let written = serde_json::to_value(&ended).expect("writes");
            assert_eq!(written["reads"][1]["model"], model);
            let said = events.lock().expect("events");
            assert!(said.iter().any(|event| matches!(
                event,
                Event::SpeechPlaced { job, reads, .. }
                    if *job == started.job && reads.iter().all(|read| read.model == model)
            )));
        }
    }

    /// The voice is held from a reading's request to its last line: one
    /// asked for while another holds it - the window's Read aloud, a
    /// reading of another server sharing the voice - is busy, and nothing
    /// begins; one taken lets the voice go when it ends.
    #[test]
    fn a_reading_asked_for_while_the_voice_is_held_is_busy() {
        let (mut beside, elsewhere, _) = api();
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Twice");
        beside.share_speech(Arc::clone(&api.speech));
        let beside_path = project(&mut beside, &elsewhere, "Beside");

        let window = api.speech.lease().expect("the voice is free");
        let busy = api
            .read_aloud(&path, vec![Line::script(0.0, "Mua ngay")], read_at(1.0))
            .expect_err("busy");
        assert_eq!(busy.code, ErrorCode::Busy, "{busy}");
        let busy = err(api.dispatch(Request::SpeechSpeak {
            path: path.clone(),
            text: "Mua ngay".to_owned(),
            model: concat_speech::vits::PIPER_ID.to_owned(),
            voice: 3100,
            speed: None,
        }));
        assert_eq!(busy.code, ErrorCode::Busy, "{busy}");
        let busy = beside
            .read_aloud(
                &beside_path,
                vec![Line::script(0.0, "Xin chào")],
                read_at(1.0),
            )
            .expect_err("busy beside");
        assert_eq!(busy.code, ErrorCode::Busy, "{busy}");
        assert_eq!(api.running() + beside.running(), 0, "nothing began");

        drop(window);
        let started = api
            .read_aloud(&path, vec![Line::script(0.0, "Mua ngay")], read_at(1.0))
            .expect("the voice is free again");
        api.finish();
        let ended = api.job_status(&started.job).expect("known");
        assert_eq!(ended.state, JobState::Failed, "no model to read with here");
        assert!(!api.speech.is_busy(), "let go as the reading ended");
    }

    /// A cancel of a reading raises its own stop flag, never the voice's
    /// for a read of the window's - which the voice may be busy with while
    /// the reading waits its turn or lands - and the reading stops before
    /// its next line, placing nothing.
    #[test]
    fn a_reading_s_cancel_never_stops_a_read_of_the_window_s() {
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Shared");
        let (turn, reading, finish) = turn();
        let (stop, asked) = (Arc::new(AtomicBool::new(false)), Arc::default());
        let started = api
            .start_reading(
                &path,
                vec![
                    title_line("c1", 0.0, 2.0, "Một"),
                    title_line("c2", 2.0, 2.0, "Hai"),
                ],
                read_at(1.0),
                Arc::clone(&stop),
                stand_in(&asked, Some(turn)),
            )
            .expect("begun");
        reading.recv().expect("the first line is being read");
        let window = api.speech.lease().expect("the window's read");
        ok(api.dispatch(Request::SpeechCancel {
            job: started.job.clone(),
        }));
        assert!(stop.load(Ordering::Relaxed), "the reading's own flag");
        assert!(
            !window.stop().load(Ordering::Relaxed),
            "the window reads on"
        );
        finish.send(()).expect("the first line is waiting");
        api.finish();
        let ended = api.job_status(&started.job).expect("known");
        assert_eq!(ended.state, JobState::Cancelled, "{ended:?}");
        assert_eq!(asked.lock().expect("asked").len(), 1, "no second line");
        let after = view(ok(api.dispatch(Request::ProjectGet { path })));
        assert!(after.project.media.is_empty(), "nothing placed");
    }

    /// A reading whose wait ran out is followed with `export.status`, and
    /// `export.cancel` stops it as `speech.cancel` does.
    #[test]
    fn export_cancel_stops_a_reading_as_speech_cancel_does() {
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Long");
        let (turn, reading, finish) = turn();
        let (stop, asked) = (Arc::new(AtomicBool::new(false)), Arc::default());
        let started = api
            .start_reading(
                &path,
                vec![
                    title_line("c1", 0.0, 2.0, "Một"),
                    title_line("c2", 2.0, 2.0, "Hai"),
                ],
                read_at(1.0),
                Arc::clone(&stop),
                stand_in(&asked, Some(turn)),
            )
            .expect("begun");
        reading.recv().expect("the first line is being read");
        ok(api.dispatch(Request::ExportCancel {
            job: started.job.clone(),
        }));
        assert!(stop.load(Ordering::Relaxed));
        finish.send(()).expect("the first line is waiting");
        api.finish();
        let ended = api.job_status(&started.job).expect("known");
        assert_eq!(ended.state, JobState::Cancelled, "{ended:?}");
        let gone = err(api.dispatch(Request::ExportCancel { job: started.job }));
        assert_eq!(gone.code, ErrorCode::NotFound, "{gone}");
    }

    /// A read is sped up to fit its title no faster than the voice reads:
    /// near the voice's fastest pace by what is left, the rate each read
    /// reports being the one it was read at; at the fastest, read once.
    #[test]
    fn a_reading_reports_the_rate_its_voice_read_at() {
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Quick");
        let text = "Mua ngay hôm nay giảm giá sốc!";
        let alone = text.chars().count() as f64 * 0.1;
        for pace in [1.8_f32, concat_speech::tts::FASTEST] {
            let asked = Arc::default();
            let started = api
                .start_reading(
                    &path,
                    vec![title_line("c1", 0.0, 1.0, text)],
                    read_at(pace),
                    Arc::default(),
                    stand_in(&asked, None),
                )
                .expect("begun");
            api.finish();
            let ended = api.job_status(&started.job).expect("known");
            assert_eq!(ended.state, JobState::Done, "{ended:?}");
            let read = &ended.reads[0];
            let asked = asked.lock().expect("asked").clone();
            assert!(
                asked
                    .iter()
                    .all(|speed| *speed <= concat_speech::tts::FASTEST + 1e-5),
                "{asked:?}"
            );
            let heard = asked.last().copied().expect("read") / pace;
            assert!((read.rate - heard).abs() < 1e-5, "{read:?}, {asked:?}");
            assert!(read.overflow > 0.0, "it runs over even so: {read:?}");
            if pace < concat_speech::tts::FASTEST {
                assert_eq!(asked.len(), 2, "{asked:?}");
                assert!(
                    read.rate > 1.0 && read.rate < read_aloud::MAX_RATE,
                    "{read:?}"
                );
            } else {
                assert_eq!(asked, [pace], "read once");
                assert_eq!(read.rate, 1.0);
            }
            let expected = alone / f64::from(pace * read.rate);
            assert!((read.duration - expected).abs() < 1e-3, "{read:?}");
        }
    }

    /// A whole reading of a project of the API's own: each line read to
    /// fit its title, the voices left to land as the next request runs -
    /// its files and clips one undo step - and a project closed before its
    /// reading ended given nothing, then or on any later request.
    #[test]
    fn a_reading_lands_before_the_next_request_as_one_undo_step() {
        let (mut api, scratch, events) = api();
        let path = project(&mut api, &scratch, "Voiced");
        let asked = Arc::default();
        let started = api
            .start_reading(
                &path,
                vec![
                    title_line("c1", 1.0, 1.0, "Giá chỉ 199k"),
                    title_line("c2", 3.0, 2.0, "Mua ngay"),
                ],
                read_at(1.0),
                Arc::default(),
                stand_in(&asked, None),
            )
            .expect("begun");
        api.finish();
        assert!(
            api.open_session(&path)
                .expect("open")
                .project()
                .media
                .is_empty(),
            "not until the next request"
        );
        let landed = view(ok(api.dispatch(Request::ProjectGet { path: path.clone() })));
        assert_eq!(landed.project.media.len(), 2);
        let clips = &landed.project.active().clips;
        let starts: Vec<f64> = clips.iter().map(|clip| clip.start).collect();
        assert_eq!(starts, [1.0, 3.0]);
        assert!(
            clips
                .iter()
                .all(|clip| clip.kind == concat_project::model::ClipKind::Audio)
        );
        let speeds = asked.lock().expect("asked").clone();
        assert_eq!(speeds.len(), 3, "the first title read again: {speeds:?}");
        assert!((speeds[1] - 1.2).abs() < 1e-5, "{speeds:?}");
        let ended = api.job_status(&started.job).expect("known");
        assert_eq!(ended.state, JobState::Done);
        let clip_ids: Vec<Option<&str>> = ended
            .reads
            .iter()
            .map(|read| read.clip_id.as_deref())
            .collect();
        assert_eq!(clip_ids, [Some("c1"), Some("c2")]);
        assert!(
            (ended.reads[0].rate - 1.2).abs() < 1e-5,
            "{:?}",
            ended.reads
        );
        assert_eq!(ended.reads[0].overflow, 0.0, "it fits sped up");
        assert_eq!(ended.reads[1].rate, 1.0, "it fits as it is");
        let said = events.lock().expect("events");
        assert!(said.iter().any(|event| matches!(
            event,
            Event::SpeechPlaced { job, reads, .. } if *job == started.job && reads.len() == 2
        )));
        drop(said);
        let undone = view(ok(api.dispatch(Request::EditUndo { path: path.clone() })));
        assert!(
            undone.project.media.is_empty() && undone.project.active().clips.is_empty(),
            "one undo takes the files and the clips back"
        );

        let (turn, reading, finish) = turn();
        let late = api
            .start_reading(
                &path,
                vec![Line::script(0.0, "Xin chào")],
                read_at(1.0),
                Arc::default(),
                stand_in(&asked, Some(turn)),
            )
            .expect("begun");
        reading.recv().expect("the script is being read");
        ok(api.dispatch(Request::ProjectClose {
            path: path.clone(),
            save: false,
        }));
        finish.send(()).expect("the reading is waiting");
        api.finish();
        assert_eq!(
            api.job_status(&late.job).expect("known").state,
            JobState::Done
        );
        ok(api.dispatch(Request::ProjectOpen { path: path.clone() }));
        let later = view(ok(api.dispatch(Request::ProjectGet { path })));
        assert!(
            later.project.media.is_empty(),
            "nowhere to land, then or later"
        );
    }

    /// Freeze splits a picture and holds it in one undo step; reverse and
    /// replace refuse what they cannot do before touching anything.
    #[test]
    fn a_clip_is_frozen_and_reverse_and_replace_refuse_what_they_cannot_do() {
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Held");
        let added = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddMedia {
                item: still("/nowhere/still.png"),
            }),
        })));
        let placed = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddClipAtFirstFree {
                media_id: added.created_id.expect("minted"),
                start: 0.0,
            }),
        })));
        let clip = placed.project.active().clips[0].clone();
        let request: Request = serde_json::from_value(json!({
            "method": "clips.freeze", "path": path, "clipId": clip.id,
            "time": clip.duration / 2.0, "duration": 2.0
        }))
        .expect("parses");
        let frozen = view(ok(api.dispatch(request)));
        let clips = &frozen.project.active().clips;
        assert_eq!(clips.len(), 3, "the clip, the hold, the rest of the clip");
        let hold = clips
            .iter()
            .find(|held| (held.start - clip.duration / 2.0).abs() < 1e-9)
            .expect("a hold where the playhead was");
        assert!((hold.duration - 2.0).abs() < 1e-9);
        let undone = view(ok(api.dispatch(Request::EditUndo { path: path.clone() })));
        assert_eq!(undone.project.active().clips.len(), 1, "one undo step");

        let refused = err(api.dispatch(Request::ClipsReverse {
            path: path.clone(),
            clip_id: clip.id.clone(),
        }));
        assert!(refused.message.contains("nothing to reverse"), "{refused}");
        let moved = err(api.dispatch(Request::ClipsUseReversed {
            path: path.clone(),
            clip_id: clip.id.clone(),
            file: "/nowhere/reversed.mp4".to_owned(),
            source_start: clip.source_start + 1.0,
            covered: clip.duration * clip.speed,
        }));
        assert!(moved.message.contains("changed"), "{moved}");
        err(api.dispatch(Request::ClipsReplace {
            path: path.clone(),
            clip_id: clip.id.clone(),
            file: "/nowhere/else.mp4".to_owned(),
        }));
        err(api.dispatch(Request::ClipsFreeze {
            path,
            clip_id: "no-such-clip".to_owned(),
            time: 0.5,
            duration: None,
        }));
    }

    #[test]
    fn a_refusal_is_the_command_layers_sentence_with_its_code() {
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Refused");
        let created = view(ok(api.dispatch(Request::ProjectGet { path: path.clone() })));
        let track_id = created.project.active().tracks[0].id.clone();
        let refused = err(api.dispatch(Request::EditApply {
            path,
            command: Box::new(Command::AddClip {
                media_id: "m999".to_owned(),
                track_id,
                start: 0.0,
                ripple: false,
            }),
        }));
        assert_eq!(refused.code, ErrorCode::Refused);
        assert_eq!(refused.message, "That media is no longer in the bin.");
    }

    #[test]
    fn creating_over_a_project_is_refused() {
        let (mut api, scratch, _) = api();
        let location = scratch.path().to_string_lossy().into_owned();
        let create = || Request::ProjectCreate {
            location: location.clone(),
            name: "Twice".to_owned(),
            video: None,
        };
        ok(api.dispatch(create()));
        let again = err(api.dispatch(create()));
        assert_eq!(again.code, ErrorCode::Failed);
        assert!(again.message.contains("already exists"));
    }

    #[test]
    fn the_catalogue_lists_packages_with_their_knobs() {
        let packages = catalogue(Some("filter")).expect("kind");
        assert!(!packages.is_empty());
        assert!(packages.iter().all(|package| package.kind == "filter"));
        assert!(packages.windows(2).all(|pair| pair[0].id < pair[1].id));
        assert_eq!(
            catalogue(Some("look")).expect_err("not a kind").code,
            ErrorCode::Invalid
        );
        let all = catalogue(None).expect("all");
        assert!(all.len() > packages.len());
        assert!(all.iter().any(|package| !package.params.is_empty()));
    }

    #[test]
    fn a_method_on_a_closed_project_says_so() {
        let (mut api, _scratch, _) = api();
        let refused = err(api.dispatch(Request::EditUndo {
            path: "/never".to_owned(),
        }));
        assert_eq!(refused, not_open("/never"));
        assert_eq!(refused.code, ErrorCode::NotOpen);
    }

    #[test]
    fn undo_and_redo_step_the_history() {
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "History");
        ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddTextClip {
                above: false,
                track_id: None,
                start: 0.0,
                style: None,
                duration: Some(3.0),
                offset_y: None,
            }),
        }));
        let undone = view(ok(api.dispatch(Request::EditUndo { path: path.clone() })));
        assert!(undone.project.active().clips.is_empty());
        assert!(undone.can_redo);
        let redone = view(ok(api.dispatch(Request::EditRedo { path })));
        assert_eq!(redone.project.active().clips.len(), 1);
    }

    #[test]
    fn the_document_is_what_a_save_writes() {
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Doc");
        let document = match ok(api.dispatch(Request::ProjectDocument { path: path.clone() })) {
            Reply::Document(document) => document,
            _ => panic!("not a document"),
        };
        ok(api.dispatch(Request::ProjectSave {
            path: path.clone(),
            name: None,
        }));
        assert_eq!(
            projects::read_document(&path)
                .expect("saved")
                .expect("a document"),
            document
        );
    }

    #[test]
    fn an_empty_timeline_has_nothing_to_export_and_no_job_to_cancel() {
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Empty");
        let refused = err(api.dispatch(Request::ExportRun {
            path,
            spec: ExportSpec {
                output: scratch
                    .path()
                    .join("out.mp4")
                    .to_string_lossy()
                    .into_owned(),
                ..ExportSpec::default()
            },
        }));
        assert_eq!(refused.code, ErrorCode::Refused);
        let missing = err(api.dispatch(Request::ExportCancel {
            job: "j1".to_owned(),
        }));
        assert_eq!(missing.code, ErrorCode::NotFound);
        assert_eq!(api.running(), 0);
    }

    #[test]
    fn an_export_is_a_job_that_reports_how_it_ended() {
        let (mut api, scratch, events) = api();
        let path = project(&mut api, &scratch, "Job");
        // A still that does not exist: the job starts, since the timeline
        // has a clip, and fails in the render, which is an event.
        let added = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddMedia {
                item: still("/nowhere/still.png"),
            }),
        })));
        ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddClipAtFirstFree {
                media_id: added.created_id.expect("minted"),
                start: 0.0,
            }),
        }));
        let started = match ok(api.dispatch(Request::ExportRun {
            path: path.clone(),
            spec: ExportSpec {
                output: scratch
                    .path()
                    .join("out.mp4")
                    .to_string_lossy()
                    .into_owned(),
                ..ExportSpec::default()
            },
        })) {
            Reply::Started(started) => started,
            _ => panic!("not a job"),
        };
        assert_eq!(started.job, "j1");
        api.finish();
        let events = events.lock().expect("events");
        let last = events.last().expect("the job said how it ended");
        assert_eq!(last.job(), "j1");
        match last {
            Event::ExportFailed {
                path: at, error, ..
            } => {
                assert_eq!(at, &path);
                assert_eq!(error.code, ErrorCode::Failed);
            }
            other => panic!("ended with {other:?}"),
        }
        drop(events);
        assert_eq!(api.running(), 0);
        // Asked afterwards, by a caller who was not listening, the job
        // says the same.
        let status = match ok(api.dispatch(Request::ExportStatus {
            job: "j1".to_owned(),
        })) {
            Reply::Job(status) => status,
            _ => panic!("not a job's status"),
        };
        assert_eq!(status.state, JobState::Failed);
        assert_eq!(status.path, path);
        assert_eq!(
            status.error.map(|error| error.code),
            Some(ErrorCode::Failed)
        );
        let unknown = err(api.dispatch(Request::ExportStatus {
            job: "j9".to_owned(),
        }));
        assert_eq!(unknown.code, ErrorCode::NotFound);
        assert_eq!(api.stopper().cancel_all(), 0, "nothing left to stop");
    }

    #[test]
    fn an_export_that_fails_on_a_file_under_a_folder_named_cancelled_ends_as_failed() {
        let (mut api, scratch, events) = api();
        let path = project(&mut api, &scratch, "Word");
        let added = view(ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddMedia {
                item: still("/nowhere/cancelled/still.png"),
            }),
        })));
        ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::AddClipAtFirstFree {
                media_id: added.created_id.expect("minted"),
                start: 0.0,
            }),
        }));
        ok(api.dispatch(Request::ExportRun {
            path,
            spec: ExportSpec {
                output: scratch
                    .path()
                    .join("out.mp4")
                    .to_string_lossy()
                    .into_owned(),
                ..ExportSpec::default()
            },
        }));
        api.finish();
        let events = events.lock().expect("events");
        match events.last().expect("the job said how it ended") {
            Event::ExportFailed { error, .. } => {
                assert_eq!(error.code, ErrorCode::Failed, "{error}");
                assert!(
                    error.message.contains("/nowhere/cancelled/still.png"),
                    "the failure names the file, folder and all: {error}"
                );
            }
            other => panic!("ended with {other:?}"),
        }
    }

    #[test]
    fn a_frame_comes_back_inline_when_no_output_is_named() {
        let (mut api, scratch, _) = api();
        let path = project(&mut api, &scratch, "Frame");
        let picture = match ok(api.dispatch(Request::PreviewFrame {
            path: path.clone(),
            time: 0.0,
            output: None,
            width: Some(16),
            height: Some(9),
        })) {
            Reply::Picture(picture) => picture,
            _ => panic!("not a picture"),
        };
        assert_eq!((picture.width, picture.height), (16, 9));
        let png = base64::engine::general_purpose::STANDARD
            .decode(picture.png)
            .expect("base64");
        let decoder = png::Decoder::new(std::io::Cursor::new(png));
        let reader = decoder.read_info().expect("a PNG");
        assert_eq!((reader.info().width, reader.info().height), (16, 9));

        let refused = err(api.dispatch(Request::PreviewFrame {
            path,
            time: 0.0,
            output: None,
            width: Some(0),
            height: Some(9),
        }));
        assert_eq!(refused.code, ErrorCode::Invalid);
    }

    #[test]
    fn writes_stay_under_the_roots() {
        let (mut api, scratch, _events) = api();
        let allowed = scratch.path().join("allowed");
        std::fs::create_dir_all(&allowed).expect("allowed");
        api.restrict_writes_to(vec![allowed.clone()]);
        let outside = scratch
            .path()
            .join("elsewhere")
            .to_string_lossy()
            .into_owned();
        let refused = err(api.dispatch(Request::ProjectCreate {
            location: outside.clone(),
            name: "Out".to_owned(),
            video: None,
        }));
        assert_eq!(refused.code, ErrorCode::Refused);
        assert!(!scratch.path().join("elsewhere").exists(), "nothing made");
        let inside = allowed.to_string_lossy().into_owned();
        ok(api.dispatch(Request::ProjectCreate {
            location: inside.clone(),
            name: "In".to_owned(),
            video: None,
        }));
        // Confined to the project folder itself, the project is still made
        // in the folder above it, and a sibling is not.
        let own = scratch.path().join("jobs").join("Own");
        std::fs::create_dir_all(&own).expect("own");
        api.restrict_writes_to(vec![own.clone()]);
        let jobs = scratch.path().join("jobs").to_string_lossy().into_owned();
        ok(api.dispatch(Request::ProjectCreate {
            location: jobs.clone(),
            name: "Own".to_owned(),
            video: None,
        }));
        let refused = err(api.dispatch(Request::ProjectCreate {
            location: jobs,
            name: "Other".to_owned(),
            video: None,
        }));
        assert_eq!(refused.code, ErrorCode::Refused);
        assert!(!scratch.path().join("jobs").join("Other").exists());
        api.restrict_writes_to(vec![allowed.clone()]);
        let path = format!("{inside}/In");
        for output in [
            format!("{inside}/../elsewhere/frame.png"),
            format!("{outside}/frame.png"),
        ] {
            let refused = err(api.dispatch(Request::PreviewFrame {
                path: path.clone(),
                time: 0.0,
                output: Some(output.clone()),
                width: None,
                height: None,
            }));
            assert_eq!(refused.code, ErrorCode::Refused, "{output}");
        }
        // Under the root, into a folder not there yet, is fine.
        let written = serde_json::to_value(ok(api.dispatch(Request::PreviewFrame {
            path,
            time: 0.0,
            output: Some(format!("{inside}/frames/first.png")),
            width: Some(16),
            height: Some(9),
        })))
        .expect("JSON");
        assert!(
            written["path"]
                .as_str()
                .is_some_and(|written| written.ends_with("first.png"))
        );
    }

    #[test]
    fn a_frame_over_8k_a_side_is_invalid() {
        let (mut api, scratch, _events) = api();
        let path = project(&mut api, &scratch, "Big");
        let refused = err(api.dispatch(Request::PreviewFrame {
            path,
            time: 0.0,
            output: None,
            width: Some(65_535),
            height: Some(65_535),
        }));
        assert_eq!(refused.code, ErrorCode::Invalid);
    }

    #[test]
    fn a_project_the_window_holds_is_refused_and_the_other_way_round() {
        let (mut api, scratch, _events) = api();
        let path = project(&mut api, &scratch, "Mine");
        ok(api.dispatch(Request::ProjectClose {
            path: path.clone(),
            save: false,
        }));
        let open = OpenProjects::default();
        api.share_open_projects(open.clone());
        open.claim(&path, Holder::Window)
            .expect("the window has it");
        let refused = err(api.dispatch(Request::ProjectOpen { path: path.clone() }));
        assert_eq!(refused.code, ErrorCode::Refused);
        open.release(&path);
        ok(api.dispatch(Request::ProjectOpen { path: path.clone() }));
        assert_eq!(open.holder(&path), Some(Holder::Api));
        assert_eq!(
            open.claim(&path, Holder::Window),
            Err(Refusal::Here(Holder::Api)),
            "and the window is refused in turn"
        );
        assert!(
            Path::new(&path).join(lock::FILE).exists(),
            "and every other process by the lock"
        );
        ok(api.dispatch(Request::ProjectClose {
            path: path.clone(),
            save: false,
        }));
        assert_eq!(open.holder(&path), None, "closing gives it back");
        assert!(!Path::new(&path).join(lock::FILE).exists(), "lock and all");
    }

    /// Two registers are two processes as far as the lock goes: an API
    /// that does not share the window's register - `concat --mcp` on its
    /// own - is kept off a folder the window has, and told the way in.
    #[test]
    fn a_project_another_process_holds_is_refused_with_the_way_in() {
        let (mut other, _other_scratch, _other_events) = api();
        let (mut api, scratch, _events) = api();
        let path = project(&mut api, &scratch, "Held");
        ok(api.dispatch(Request::ProjectClose {
            path: path.clone(),
            save: false,
        }));
        let window = lock::ProjectLock::acquire(Path::new(&path), "window").expect("the window");
        let refused = err(api.dispatch(Request::ProjectOpen { path: path.clone() }));
        assert_eq!(refused.code, ErrorCode::Refused);
        assert!(
            refused.message.contains("an editor window (process"),
            "{}",
            refused.message
        );
        assert!(
            refused
                .message
                .contains("start the agent's MCP server with `--mcp window`"),
            "{}",
            refused.message
        );
        drop(window);
        ok(api.dispatch(Request::ProjectOpen { path: path.clone() }));

        let refused = err(other.dispatch(Request::ProjectOpen { path: path.clone() }));
        assert!(
            refused.message.contains("another editor process"),
            "{}",
            refused.message
        );
    }

    /// The window as the API sees it: a session it alone edits, and the
    /// switch on its Automation page.
    struct WindowStandIn {
        session: Mutex<Session>,
        live: AtomicBool,
        /// The window closing, or the server it lends through stopping:
        /// every call is [`live::gone`] from then on.
        gone: AtomicBool,
        /// How many copies of the session were taken to read from.
        snapshots: std::sync::atomic::AtomicUsize,
        /// How many edits reached the session.
        edits: std::sync::atomic::AtomicUsize,
        /// How many saves the window was asked for.
        saves: std::sync::atomic::AtomicUsize,
    }

    impl WindowStandIn {
        /// Opens `path` as the window does, claiming it in `open`.
        fn open(path: &str, open: &OpenProjects, live: bool) -> Arc<WindowStandIn> {
            open.claim(path, Holder::Window).expect("the window has it");
            let info = projects::open(path).expect("a project");
            Arc::new(WindowStandIn {
                session: Mutex::new(Session::open_info(&info).expect("opens")),
                live: AtomicBool::new(live),
                gone: AtomicBool::new(false),
                snapshots: Default::default(),
                edits: Default::default(),
                saves: Default::default(),
            })
        }

        fn session(&self) -> std::sync::MutexGuard<'_, Session> {
            self.session.lock().expect("session")
        }

        fn tracks(&self) -> usize {
            self.session().project().active().tracks.len()
        }

        /// Runs `body` on the window's session, as long as it is still the
        /// project asked about.
        fn with<T>(
            &self,
            path: &str,
            body: impl FnOnce(&mut Session) -> Result<T, ApiError>,
        ) -> Result<T, ApiError> {
            if self.gone.load(Ordering::SeqCst) {
                return Err(live::gone());
            }
            let mut session = self.session();
            if key_of(session.path()) != key_of(path) {
                return Err(not_open(path));
            }
            body(&mut session)
        }

        fn count(counter: &std::sync::atomic::AtomicUsize) -> usize {
            counter.load(Ordering::SeqCst)
        }
    }

    impl WindowLink for WindowStandIn {
        fn live(&self) -> bool {
            self.live.load(Ordering::Relaxed)
        }
        fn view(&self, path: &str) -> Result<EditorView, ApiError> {
            self.with(path, |session| Ok(session.view()))
        }
        fn snapshot(&self, path: &str) -> Result<Session, ApiError> {
            self.with(path, |session| {
                self.snapshots.fetch_add(1, Ordering::SeqCst);
                Ok(session.snapshot())
            })
        }
        fn apply(&self, path: &str, command: Command) -> Result<EditorView, ApiError> {
            self.with(path, |session| {
                self.edits.fetch_add(1, Ordering::SeqCst);
                session.apply(command).map_err(refused)
            })
        }
        fn set_video(&self, path: &str, video: VideoSettings) -> Result<EditorView, ApiError> {
            self.with(path, |session| session.set_video(video).map_err(refused))
        }
        fn undo(&self, path: &str) -> Result<EditorView, ApiError> {
            self.with(path, |session| Ok(session.undo()))
        }
        fn redo(&self, path: &str) -> Result<EditorView, ApiError> {
            self.with(path, |session| Ok(session.redo()))
        }
        fn save(&self, path: &str) -> Result<(), ApiError> {
            self.with(path, |session| {
                self.saves.fetch_add(1, Ordering::SeqCst);
                session.save(None).map_err(ApiError::failed)
            })
        }
    }

    /// A project made through `api` and closed again, then opened by a
    /// window that shares its register with `api`, its switch `live`.
    fn handed_to_window(
        api: &mut Api,
        scratch: &tempfile::TempDir,
        name: &str,
        live: bool,
    ) -> (String, OpenProjects, Arc<WindowStandIn>) {
        let path = project(api, scratch, name);
        ok(api.dispatch(Request::ProjectClose {
            path: path.clone(),
            save: false,
        }));
        let open = OpenProjects::default();
        api.share_open_projects(open.clone());
        let window = WindowStandIn::open(&path, &open, live);
        api.share_window(Arc::clone(&window) as Arc<dyn WindowLink>);
        (path, open, window)
    }

    fn add_track(path: &str) -> Request {
        Request::EditApply {
            path: path.to_owned(),
            command: Box::new(Command::AddTrack { bottom: false }),
        }
    }

    #[test]
    fn a_project_the_window_holds_is_refused_as_before_while_its_switch_is_off() {
        let (mut api, scratch, _events) = api();
        let (path, open, window) = handed_to_window(&mut api, &scratch, "Off", false);

        let refused = err(api.dispatch(Request::ProjectOpen { path: path.clone() }));
        assert_eq!(refused.code, ErrorCode::Refused);
        assert!(
            refused
                .message
                .contains("Let scripts edit the project that's open"),
            "and says where the switch is: {}",
            refused.message
        );
        let refused = err(api.dispatch(add_track(&path)));
        assert_eq!(refused.code, ErrorCode::NotOpen);
        assert!(
            !window.session().can_undo(),
            "the window's project untouched"
        );
        assert_eq!(open.holder(&path), Some(Holder::Window));
    }

    #[test]
    fn edits_to_the_window_s_project_land_in_its_session_and_history() {
        let (mut api, scratch, _events) = api();
        let (path, open, window) = handed_to_window(&mut api, &scratch, "Edits", true);
        let before = window.tracks();

        let opened = view(ok(api.dispatch(Request::ProjectOpen { path: path.clone() })));
        assert_eq!(opened.project.active().tracks.len(), before);
        assert_eq!(open.holder(&path), Some(Holder::Window), "nothing claimed");

        let edited = view(ok(api.dispatch(add_track(&path))));
        assert_eq!(window.tracks(), before + 1, "the edit is the window's");
        assert!(edited.can_undo, "and in its history");
        let got = view(ok(api.dispatch(Request::ProjectGet { path: path.clone() })));
        assert!(got.can_undo, "which a read sees too");

        ok(api.dispatch(Request::EditUndo { path: path.clone() }));
        assert_eq!(window.tracks(), before);
        ok(api.dispatch(Request::EditRedo { path: path.clone() }));
        assert_eq!(window.tracks(), before + 1);

        let mut video = window.session().video();
        video.width = 1280;
        ok(api.dispatch(Request::ProjectSetVideo { path, video }));
        assert_eq!(window.session().video().width, 1280);
    }

    #[test]
    fn reads_and_renders_of_the_window_s_project_see_its_session() {
        let (mut api, scratch, _events) = api();
        let (path, _open, window) = handed_to_window(&mut api, &scratch, "Reads", true);
        ok(api.dispatch(add_track(&path)));

        let document = match ok(api.dispatch(Request::ProjectDocument { path: path.clone() })) {
            Reply::Document(document) => document,
            _ => panic!("not a document"),
        };
        assert_eq!(document, window.session().document());

        let picture = match ok(api.dispatch(Request::PreviewFrame {
            path: path.clone(),
            time: 0.0,
            output: None,
            width: Some(16),
            height: Some(9),
        })) {
            Reply::Picture(picture) => picture,
            _ => panic!("not a picture"),
        };
        assert_eq!((picture.width, picture.height), (16, 9));

        let output = scratch.path().join("out.mp4");
        let export = err(api.dispatch(Request::ExportRun {
            path,
            spec: ExportSpec {
                output: output.to_string_lossy().into_owned(),
                ..ExportSpec::default()
            },
        }));
        assert!(
            export.message.contains("nothing on the timeline"),
            "an export reads the window's project, not a missing one: {}",
            export.message
        );
    }

    #[test]
    fn the_window_saves_and_keeps_the_project_it_lends() {
        let (mut api, scratch, _events) = api();
        let (path, open, window) = handed_to_window(&mut api, &scratch, "Keeps", true);
        ok(api.dispatch(add_track(&path)));

        ok(api.dispatch(Request::ProjectSave {
            path: path.clone(),
            name: None,
        }));
        let saved = projects::read_document(&path)
            .expect("reads")
            .expect("saved");
        assert_eq!(saved, window.session().document());

        let renamed = err(api.dispatch(Request::ProjectSave {
            path: path.clone(),
            name: Some("Other".to_owned()),
        }));
        assert_eq!(renamed.code, ErrorCode::Refused, "a rename is the window's");

        // A close lets the caller go and leaves the project to the
        // window, saved first when asked.
        ok(api.dispatch(add_track(&path)));
        ok(api.dispatch(Request::ProjectClose {
            path: path.clone(),
            save: true,
        }));
        assert_eq!(open.holder(&path), Some(Holder::Window));
        assert_eq!(WindowStandIn::count(&window.saves), 2);
        let saved = projects::read_document(&path)
            .expect("reads")
            .expect("saved");
        assert_eq!(saved, window.session().document(), "saved as it closed");
        assert!(window.session().can_undo(), "and still open in the window");
    }

    #[test]
    fn the_switch_is_read_at_every_call() {
        let (mut api, scratch, _events) = api();
        let (path, _open, window) = handed_to_window(&mut api, &scratch, "Switch", true);
        ok(api.dispatch(add_track(&path)));

        window.live.store(false, Ordering::Relaxed);
        let refused = err(api.dispatch(add_track(&path)));
        assert_eq!(refused.code, ErrorCode::NotOpen);

        window.live.store(true, Ordering::Relaxed);
        ok(api.dispatch(add_track(&path)));
    }

    #[test]
    fn a_window_that_has_moved_on_says_the_project_is_not_open() {
        let (mut api, scratch, _events) = api();
        let (path, open, _window) = handed_to_window(&mut api, &scratch, "First", true);
        let other = project(&mut api, &scratch, "Second");
        ok(api.dispatch(Request::ProjectClose {
            path: other.clone(),
            save: false,
        }));
        // The register still says the window has the first, but the
        // window's session is the second by the time the call lands.
        let moved = WindowStandIn::open(&other, &open, true);
        api.share_window(Arc::clone(&moved) as Arc<dyn WindowLink>);

        let refused = err(api.dispatch(add_track(&path)));
        assert_eq!(refused.code, ErrorCode::NotOpen);
        assert!(
            !moved.session().can_undo(),
            "and the edit did not land on the project the window has now"
        );
    }

    #[test]
    fn a_window_says_it_lends_its_project_in_the_version_only_while_it_does() {
        let (mut api, scratch, _events) = api();
        let live = || "project.live".to_owned();
        assert!(!api.version().capabilities.contains(&live()));
        let (_path, _open, window) = handed_to_window(&mut api, &scratch, "Version", false);
        assert!(
            !api.version().capabilities.contains(&live()),
            "a window whose switch is off lends nothing"
        );
        window.live.store(true, Ordering::SeqCst);
        assert!(api.version().capabilities.contains(&live()));
        window.live.store(false, Ordering::SeqCst);
        assert!(!api.version().capabilities.contains(&live()));
    }

    /// A still placed on the window's timeline through `api`: the clip.
    fn a_still_on_the_window_s_timeline(api: &mut Api, path: &str) -> concat_project::model::Clip {
        let added = view(ok(api.dispatch(Request::EditApply {
            path: path.to_owned(),
            command: Box::new(Command::AddMedia {
                item: still("/nowhere/still.png"),
            }),
        })));
        let placed = view(ok(api.dispatch(Request::EditApply {
            path: path.to_owned(),
            command: Box::new(Command::AddClipAtFirstFree {
                media_id: added.created_id.expect("minted"),
                start: 0.0,
            }),
        })));
        (*placed.project.active().clips[0]).clone()
    }

    #[test]
    fn project_open_attaches_without_claiming_and_close_lets_go() {
        let (mut api, scratch, _events) = api();
        let (path, open, window) = handed_to_window(&mut api, &scratch, "Attach", true);
        // An edit the window has not saved yet.
        window
            .session()
            .apply(Command::AddTrack { bottom: false })
            .expect("the person's edit");

        let opened = view(ok(api.dispatch(Request::ProjectOpen { path: path.clone() })));
        assert_eq!(
            opened.project,
            window.session().project().clone(),
            "the project as the window has it, unsaved edits included"
        );
        assert!(opened.can_undo, "with the window's history");
        assert_eq!(open.holder(&path), Some(Holder::Window), "nothing claimed");
        assert!(api.sessions.is_empty(), "and no session of the API's own");

        ok(api.dispatch(Request::ProjectClose {
            path: path.clone(),
            save: false,
        }));
        assert_eq!(
            open.holder(&path),
            Some(Holder::Window),
            "still the window's"
        );
        assert!(
            window.session().can_undo(),
            "its unsaved edit kept, not dropped"
        );
        assert_eq!(WindowStandIn::count(&window.saves), 0);
        ok(api.dispatch(Request::ProjectOpen { path }));
    }

    #[test]
    fn a_batch_is_one_undo_step_in_the_window() {
        let (mut api, scratch, _events) = api();
        let (path, _open, window) = handed_to_window(&mut api, &scratch, "Batch", true);
        let before = window.tracks();
        ok(api.dispatch(Request::EditApply {
            path: path.clone(),
            command: Box::new(Command::Batch {
                commands: vec![
                    Command::AddTrack { bottom: false },
                    Command::AddTrack { bottom: true },
                ],
            }),
        }));
        assert_eq!(window.tracks(), before + 2);
        assert_eq!(WindowStandIn::count(&window.edits), 1, "one call, one edit");
        ok(api.dispatch(Request::EditUndo { path }));
        assert_eq!(window.tracks(), before, "one undo takes both back");
        assert!(!window.session().can_undo());
    }

    #[test]
    fn import_freeze_replace_captions_go_through_the_window() {
        let (mut api, scratch, _events) = api();
        let (path, _open, window) = handed_to_window(&mut api, &scratch, "Through", true);
        // A frame of the window's project, written to bring back in below.
        let frame = scratch.path().join("frame.png");
        let frame = frame.to_string_lossy().into_owned();
        ok(api.dispatch(Request::PreviewFrame {
            path: path.clone(),
            time: 0.0,
            output: Some(frame.clone()),
            width: Some(32),
            height: Some(18),
        }));
        let clip = a_still_on_the_window_s_timeline(&mut api, &path);
        let edits = || WindowStandIn::count(&window.edits);
        assert_eq!(edits(), 2);

        ok(api.dispatch(Request::CaptionsPlace {
            path: path.clone(),
            clip_id: clip.id.clone(),
            segments: vec![CaptionSegment {
                start: 0.0,
                end: 1.0,
                text: "hello".to_owned(),
                words: Vec::new(),
            }],
            placement: None,
            size: None,
            length: None,
            word_effect: None,
            keywords: None,
        }));
        assert_eq!(edits(), 3, "captions");
        ok(api.dispatch(Request::ClipsFreeze {
            path: path.clone(),
            clip_id: clip.id.clone(),
            time: clip.duration / 2.0,
            duration: None,
        }));
        assert_eq!(edits(), 4, "a freeze");

        ok(api.dispatch(Request::MediaImport {
            path: path.clone(),
            file: frame.clone(),
        }));
        assert_eq!(edits(), 5, "an import");
        ok(api.dispatch(Request::ClipsReplace {
            path: path.clone(),
            clip_id: clip.id.clone(),
            file: frame,
        }));
        assert_eq!(edits(), 6, "a replace");
        assert!(api.sessions.is_empty());
        let session = window.session();
        assert!(
            session.project().media.len() >= 2,
            "the import is the window's"
        );
        assert!(
            session
                .project()
                .active()
                .clips
                .iter()
                .any(|clip| clip.kind == concat_project::model::ClipKind::Text),
            "and so are the captions"
        );
    }

    /// A reading of the project the window lends is asked of the window's
    /// session, and a whole reading lands through the window, from its
    /// own thread, in the window's history as one edit: nothing is left
    /// for this API's sessions.
    #[test]
    fn a_reading_of_the_window_s_project_lands_through_the_window() {
        let (mut api, scratch, events) = api();
        let (path, _open, window) = handed_to_window(&mut api, &scratch, "Read here", true);
        let refused = err(api.dispatch(Request::SpeechNarrate {
            path: path.clone(),
            text: "Xin chào".to_owned(),
            start: 0.0,
            model: None,
            voice: None,
            speed: None,
        }));
        assert_eq!(refused.code, ErrorCode::Failed, "{refused}");
        assert!(refused.message.contains("no Vietnamese voice"), "{refused}");

        let asked = Arc::default();
        let started = api
            .start_reading(
                &path,
                vec![Line::script(2.0, "Xin chào các bạn")],
                read_at(1.0),
                Arc::default(),
                stand_in(&asked, None),
            )
            .expect("begun");
        api.finish();
        assert_eq!(WindowStandIn::count(&window.edits), 1, "one edit");
        {
            let session = window.session();
            assert_eq!(session.project().media.len(), 1);
            let clip = &session.project().active().clips[0];
            assert_eq!(clip.start, 2.0);
            assert_eq!(clip.kind, concat_project::model::ClipKind::Audio);
            assert!(session.can_undo());
        }
        assert!(
            api.landings.lock().expect("landings").is_empty(),
            "nothing left to land here"
        );
        let ended = api.job_status(&started.job).expect("known");
        assert_eq!(ended.state, JobState::Done, "{ended:?}");
        assert_eq!(
            (ended.reads[0].clip_id.as_deref(), ended.reads[0].start),
            (None, 2.0)
        );
        assert!(events.lock().expect("events").iter().any(|event| matches!(
            event,
            Event::SpeechPlaced { job, .. } if *job == started.job
        )));
    }

    #[test]
    fn no_request_naming_the_live_project_answers_not_open() {
        let (mut api, scratch, _events) = api();
        let (path, _open, window) = handed_to_window(&mut api, &scratch, "Every", true);
        let clip = a_still_on_the_window_s_timeline(&mut api, &path);
        let file = |name: &str| scratch.path().join(name).to_string_lossy().into_owned();
        let video = window.session().video();
        let requests = vec![
            Request::ProjectOpen { path: path.clone() },
            Request::ProjectGet { path: path.clone() },
            Request::ProjectDocument { path: path.clone() },
            Request::ProjectSave {
                path: path.clone(),
                name: None,
            },
            Request::ProjectSetVideo {
                path: path.clone(),
                video,
            },
            add_track(&path),
            Request::EditUndo { path: path.clone() },
            Request::EditRedo { path: path.clone() },
            Request::MediaImport {
                path: path.clone(),
                file: file("missing.mp4"),
            },
            Request::ClipsBounds { path: path.clone() },
            Request::ProjectCover {
                path: path.clone(),
                output: file("cover.png"),
                width: Some(32),
                height: Some(18),
            },
            Request::TemplateSave {
                path: path.clone(),
                name: "From the window".to_owned(),
            },
            Request::CaptionsPlace {
                path: path.clone(),
                clip_id: clip.id.clone(),
                segments: vec![CaptionSegment {
                    start: 0.0,
                    end: 1.0,
                    text: "hi".to_owned(),
                    words: Vec::new(),
                }],
                placement: None,
                size: None,
                length: None,
                word_effect: None,
                keywords: None,
            },
            Request::SpeechReadTitles {
                path: path.clone(),
                clip_ids: vec![clip.id.clone()],
                track_id: None,
                model: None,
                voice: None,
                speed: None,
            },
            Request::SpeechNarrate {
                path: path.clone(),
                text: "Xin chào".to_owned(),
                start: 0.0,
                model: None,
                voice: None,
                speed: None,
            },
            Request::MediaPeaks {
                path: Some(path.clone()),
                file: file("missing.wav"),
                stream: None,
                per_second: None,
            },
            Request::ClipsFreeze {
                path: path.clone(),
                clip_id: clip.id.clone(),
                time: clip.duration / 2.0,
                duration: None,
            },
            Request::ClipsAutoDuck {
                path: path.clone(),
                clip_id: clip.id.clone(),
                level: None,
                attack: None,
                release: None,
            },
            Request::ClipsReframe {
                path: path.clone(),
                clip_id: clip.id.clone(),
            },
            Request::ClipsReplace {
                path: path.clone(),
                clip_id: clip.id.clone(),
                file: file("missing.mp4"),
            },
            Request::ClipsReverse {
                path: path.clone(),
                clip_id: clip.id.clone(),
            },
            Request::ClipsUseReversed {
                path: path.clone(),
                clip_id: clip.id.clone(),
                file: file("missing.mp4"),
                source_start: 0.0,
                covered: 1.0,
            },
            Request::PreviewFrame {
                path: path.clone(),
                time: 0.0,
                output: None,
                width: Some(16),
                height: Some(9),
            },
            Request::ExportRun {
                path: path.clone(),
                spec: ExportSpec {
                    output: file("missing/out.mp4"),
                    ..ExportSpec::default()
                },
            },
            Request::ProjectClose {
                path: path.clone(),
                save: false,
            },
        ];
        for request in requests {
            let asked = format!("{request:?}");
            if let Response::Error(error) = api.dispatch(request) {
                assert_ne!(error.code, ErrorCode::NotOpen, "{asked}: {error}");
            }
        }
        // Whatever an export left running, finished before the scratch goes.
        api.stopper().cancel_all();
        api.finish();
    }

    #[test]
    fn a_read_takes_one_snapshot() {
        let (mut api, scratch, _events) = api();
        let (path, _open, window) = handed_to_window(&mut api, &scratch, "Once", true);
        let taken = || WindowStandIn::count(&window.snapshots);
        ok(api.dispatch(Request::PreviewFrame {
            path: path.clone(),
            time: 0.0,
            output: None,
            width: Some(16),
            height: Some(9),
        }));
        assert_eq!(taken(), 1, "a frame and its titles from one copy");
        let cover = scratch.path().join("cover.png");
        ok(api.dispatch(Request::ProjectCover {
            path: path.clone(),
            output: cover.to_string_lossy().into_owned(),
            width: Some(16),
            height: Some(9),
        }));
        assert_eq!(taken(), 2, "and the cover");
        ok(api.dispatch(Request::ProjectDocument { path: path.clone() }));
        assert_eq!(taken(), 3);
        ok(api.dispatch(Request::ClipsBounds { path: path.clone() }));
        assert_eq!(taken(), 4);
        // A request that needs only the project's folder takes no copy.
        let _ = api.dispatch(Request::MediaPeaks {
            path: Some(path),
            file: scratch
                .path()
                .join("none.wav")
                .to_string_lossy()
                .into_owned(),
            stream: None,
            per_second: None,
        });
        assert_eq!(taken(), 4, "the folder needs no copy of the session");
    }

    #[test]
    fn open_session_never_lends_the_window_s_session() {
        let (mut api, scratch, _events) = api();
        let (path, _open, window) = handed_to_window(&mut api, &scratch, "Mine", true);
        let code = |error: Option<ApiError>| error.map(|error| error.code);
        assert_eq!(
            code(api.open_session(&path).err()),
            Some(ErrorCode::NotOpen)
        );
        assert_eq!(
            code(api.title_pictures(&path).err()),
            Some(ErrorCode::NotOpen)
        );
        assert_eq!(
            WindowStandIn::count(&window.snapshots),
            0,
            "nothing asked of it"
        );
    }

    #[test]
    fn a_live_only_api_refuses_other_projects() {
        let (mut api, scratch, _events) = api();
        let other = project(&mut api, &scratch, "Other");
        ok(api.dispatch(Request::ProjectClose {
            path: other.clone(),
            save: false,
        }));
        let (path, open, window) = handed_to_window(&mut api, &scratch, "Screen", true);
        api.live_only();
        assert!(
            api.version()
                .capabilities
                .contains(&"project.liveOnly".to_owned())
        );

        let refused = err(api.dispatch(Request::ProjectOpen {
            path: other.clone(),
        }));
        assert_eq!(refused.code, ErrorCode::Refused, "{refused}");
        assert_eq!(open.holder(&other), None, "nothing claimed");
        let location = scratch.path().to_string_lossy().into_owned();
        let refused = err(api.dispatch(Request::ProjectCreate {
            location: location.clone(),
            name: "Fresh".to_owned(),
            video: None,
        }));
        assert_eq!(refused.code, ErrorCode::Refused);
        assert!(!scratch.path().join("Fresh").exists(), "and nothing made");
        let refused = err(api.dispatch(Request::TemplateInstantiate {
            template: "anything".to_owned(),
            location,
            name: "From a template".to_owned(),
            fills: Vec::new(),
        }));
        assert_eq!(refused.code, ErrorCode::Refused);

        ok(api.dispatch(Request::ProjectOpen { path: path.clone() }));
        ok(api.dispatch(add_track(&path)));
        assert_eq!(
            WindowStandIn::count(&window.edits),
            1,
            "the window's still works"
        );
    }

    #[test]
    fn a_live_only_api_leaves_the_speech_models_and_templates_alone() {
        let (mut api, scratch, _events) = api();
        let (path, _open, _window) = handed_to_window(&mut api, &scratch, "Screen", true);
        api.live_only();
        let refused = err(api.dispatch(Request::TemplateSave {
            path,
            name: "Mine".to_owned(),
        }));
        assert_eq!(refused.code, ErrorCode::Refused, "{refused}");
        assert!(
            templates::list(&api.dirs().config)
                .iter()
                .all(|template| template.built_in),
            "and nothing saved"
        );
        for kind in ["transcriber", "speech"] {
            let refused = err(api.dispatch(Request::ModelsDownload {
                kind: kind.to_owned(),
                id: "anything".to_owned(),
            }));
            assert_eq!(refused.code, ErrorCode::Refused, "{refused}");
            let refused = err(api.dispatch(Request::ModelsDelete {
                kind: kind.to_owned(),
                id: "anything".to_owned(),
            }));
            assert_eq!(refused.code, ErrorCode::Refused, "{refused}");
        }
        assert_eq!(api.running(), 0, "no download was started");
        ok(api.dispatch(Request::ModelsList));
    }

    /// The templates the app ships are listed with an empty library, and
    /// one makes a project by its id, its slots filled with a picture
    /// probed on the way in: an upright project, open.
    #[test]
    fn a_built_in_template_makes_a_project_by_its_id() {
        let (mut api, scratch, _events) = api();
        let Reply::Templates(listed) = ok(api.dispatch(Request::TemplateList)) else {
            panic!("not the template list");
        };
        assert!(!listed.is_empty() && listed.iter().all(|template| template.built_in));
        let template = &listed[0];
        let picture = scratch.path().join("product.png");
        write_png(&picture, 90, 160, &[180; 90 * 160 * 4]).expect("a picture");
        let fills = template
            .slots
            .iter()
            .map(|slot| Fill {
                media_id: slot.media_id.clone(),
                file: picture.to_string_lossy().into_owned(),
            })
            .collect();
        let made = view(ok(api.dispatch(Request::TemplateInstantiate {
            template: template.path.clone(),
            location: scratch.path().to_string_lossy().into_owned(),
            name: "Bán hàng".to_owned(),
            fills,
        })));
        assert_eq!((made.settings.width, made.settings.height), (1080, 1920));
        assert_eq!(made.settings.name, "Bán hàng");
        assert!(made.project.media.iter().all(|item| !item.placeholder));
    }

    #[test]
    fn export_of_the_live_project_is_busy_while_the_window_exports() {
        let (mut api, scratch, _events) = api();
        let (path, _open, _window) = handed_to_window(&mut api, &scratch, "Slot", true);
        let windows = Exporter::new();
        api.share_exporter(windows.clone());
        a_still_on_the_window_s_timeline(&mut api, &path);
        let _exporting = windows.begin().expect("the window's own export");
        let busy = err(api.dispatch(Request::ExportRun {
            path,
            spec: ExportSpec {
                output: scratch
                    .path()
                    .join("out.mp4")
                    .to_string_lossy()
                    .into_owned(),
                ..ExportSpec::default()
            },
        }));
        assert_eq!(busy.code, ErrorCode::Busy, "{busy}");
    }

    #[test]
    fn a_window_that_is_gone_answers_at_once_with_a_code() {
        let (mut api, scratch, _events) = api();
        let (path, open, window) = handed_to_window(&mut api, &scratch, "Gone", true);
        window.gone.store(true, Ordering::SeqCst);
        for request in [
            add_track(&path),
            Request::ProjectOpen { path: path.clone() },
            Request::ProjectGet { path: path.clone() },
            Request::PreviewFrame {
                path: path.clone(),
                time: 0.0,
                output: None,
                width: Some(16),
                height: Some(9),
            },
            Request::ProjectSave {
                path: path.clone(),
                name: None,
            },
        ] {
            let refused = err(api.dispatch(request));
            assert_eq!(refused.code, ErrorCode::NotOpen, "{refused}");
            assert!(refused.message.contains("nothing was changed"), "{refused}");
        }
        assert_eq!(open.holder(&path), Some(Holder::Window));
        assert!(!window.session().can_undo());
    }
}
