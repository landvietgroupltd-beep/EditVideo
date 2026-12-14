// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! What the window remembers between runs, as one small JSON file in the
//! app's config directory. None of it is project state: the theme, which
//! models are chosen, which languages. A missing file is the defaults,
//! never an error. One that is there and will not read - held a moment by
//! an antivirus or a sync client, most often on Windows - is waited on
//! briefly, and if it still will not read this run is on the defaults and
//! writes nothing over it until it has read it: a passing lock used to put
//! every setting back to its default, and the next save made that stick.
//!
//! A save writes what this run changed and leaves the rest as the file has
//! it now, so two windows open at once each keep what the other chose
//! rather than the last to save putting back everything the other changed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use concat_host::AppDirs;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

const FILE: &str = "settings.json";

/// The pauses between tries at a settings file that is there and will not
/// read: about a second in all, which outlasts the scan of an antivirus or
/// the upload of a sync client, and costs nothing when the file reads.
const PATIENCE: [Duration; 5] = [
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(300),
    Duration::from_millis(350),
];

/// A load in this process has waited the whole of [`PATIENCE`] on the file
/// and given up. A launch loads the settings three times before the window
/// is up; a file that will not read at all - a folder in its place, no
/// permission - would cost a second each time, so the loads after the
/// first that gave up try once.
static GAVE_UP: AtomicBool = AtomicBool::new(false);

/// Keys an older build wrote that mean nothing now. A save leaves other
/// keys it does not know as the file has them - a newer build's settings
/// outlive a run of an older one - but these it lets go; see
/// [`Preferences::software_gpu`].
const RETIRED: [&str; 1] = ["softwareGpu"];

/// The keys whose value is a set of choices made one at a time - the
/// voiceover panel's, the server's, each rebound shortcut - which a save
/// merges entry by entry. Every other value goes whole, the layout above
/// all: half of one window's docks and half of another's is neither.
const BY_ENTRY: [&str; 3] = ["voiceover", "server", "keybinds"];

/// The interface scales Settings > Appearance offers, smallest first, as
/// percents of the display's own scale. Nothing on the list - and no value
/// at all - leaves the window at the scale the platform hands it. 110 is
/// for a 1x desk where 100 reads small and 125 is a size too far.
/// https://github.com/jub0t/Concat/issues/320
pub const UI_SCALES: [u32; 6] = [100, 110, 125, 150, 175, 200];

/// The workspace as the last session left it: each dock, and the window.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SavedLayout {
    /// The dock a wide window shows.
    pub wide: Option<crate::dock::SavedDock>,
    /// The dock a narrow one shows; see `studio::COMPACT_WIDTH`.
    pub compact: Option<crate::dock::SavedDock>,
    /// The window's size in logical pixels when it was last not maximised,
    /// so a maximised window restored comes back to that size.
    pub width: Option<f32>,
    pub height: Option<f32>,
    pub maximized: bool,
}

/// How the window opens a project: in the light chat-first layout (batch tabs
/// and the Claude assistant, with the editor uninstantiated) or straight into
/// the full manual timeline editor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UiMode {
    #[default]
    Chat,
    Editor,
}

/// Remembered preferences.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Preferences {
    /// Whether the window starts in the light chat-first layout (`chat`, the
    /// default) or straight in the full timeline editor (`editor`).
    pub ui_mode: UiMode,
    /// The dark theme. `None` is the app's default, which is dark.
    pub dark: Option<bool>,
    /// The parent folder of the last project created successfully.
    pub last_project_location: Option<String>,
    /// The accent, by the lower-cased name the theme lists it under —
    /// "lime", "sky", ... — or as "#rrggbb" for a colour picked by hand.
    /// `None`, or a name no longer on the list, is the first one, which is
    /// Lime.
    pub accent: Option<String>,
    /// The playhead's colour the accent's way: the lower-cased name of one
    /// of the accents - "sky", ... - worn as each palette has it, or
    /// "#rrggbb" for a colour picked by hand in Settings > Appearance.
    /// `None`, or a name no longer on the list, is the palette's own, which
    /// is Lime.
    pub playhead: Option<String>,
    /// The interface scale, as a percent from [`UI_SCALES`]: the window and
    /// everything in it are drawn this much larger than the display's own
    /// scale says. `None` - or a value the list no longer has - follows the
    /// display. Settings > Appearance picks it, and it is remembered here
    /// for the window a launch makes; the window that is open is rescaled in
    /// place the moment the choice is made.
    /// https://github.com/jub0t/Concat/issues/320
    pub ui_scale: Option<u32>,
    /// The chosen transcriber model id, e.g. "base.en".
    pub transcriber_model: Option<String>,
    /// The language the captions sheet last asked the transcriber for, by
    /// whisper's code ("id", "de", ...). `None` is whisper's to hear, and
    /// so is a code whisper no longer knows.
    pub caption_language: Option<String>,
    /// Whether the person has picked a caption language, Auto-detect
    /// included: what tells an Auto-detect they chose from the never-asked
    /// `None` a Vietnamese window opens the sheet on Vietnamese for.
    pub caption_language_chosen: bool,
    /// The text preset captions are set in, by id; `None`, "default" and
    /// an id no longer on the list are the plain look.
    pub caption_style: Option<String>,
    /// The chosen speech model id.
    pub tts_model: Option<String>,
    /// The chosen voice id.
    pub tts_voice: Option<i32>,
    /// The interface's locale code ("de", "pt-BR", ...); absent follows
    /// the system's language (`i18n::system`).
    pub locale: Option<String>,
    /// Package ids starred in the effect libraries, in no order. One list
    /// across all three shelves: a star is a fact about a package, and which
    /// library it happens to be filed in is not part of it.
    #[serde(default)]
    pub favourites: Vec<String>,
    /// The playhead stops at the end of the content instead of going where
    /// it is put. Off by default: a click past the last clip lands there, so
    /// a clip can be dropped at the playhead beyond everything else.
    pub playhead_stops_at_end: bool,
    /// A click on a clip or on an empty lane sends the playhead there, as
    /// a click on the ruler does. `None` is on, the way the timeline has
    /// always answered a click. Off, the ruler alone moves the playhead and
    /// a click in the lanes only selects: for whoever picks clips all over
    /// the cut and wants the monitor left where it was. Read it through
    /// [`Preferences::click_moves_playhead`].
    pub click_moves_playhead: Option<bool>,
    /// The playhead snaps as it is scrubbed: within a few pixels of the
    /// timeline's start, a clip's edge, a beat or a key of the selected
    /// clip, it lands on it. `None` is on. Its own switch on the timeline's
    /// toolbar, apart from the one for clips: a hand placing the playhead
    /// frame by frame beside a cut wants it off while clips still snap.
    /// Read it through [`Preferences::playhead_snaps`].
    pub playhead_snap: Option<bool>,
    /// Scrub copies: every video gets a small copy written in the
    /// background, every frame of it a keyframe, which a scrub reads so the
    /// picture keeps up with the hand, and playback at Half and Quarter
    /// too; see concat_host::proxy. `None` is the platform's default -
    /// on for a desktop, where the copy is a 540p software encode of about
    /// 48 MB a minute; off for a phone, whose copies go through its chip
    /// and are not every frame a keyframe yet.
    ///
    /// Stored as `scrubCopies`. It was `proxies`, off by default when a
    /// proxy was a full re-encode of every file larger than HD and helped
    /// playback only; the `false` saved under that name was that default,
    /// not anyone's choice, so it is left behind with the old name.
    pub scrub_copies: Option<bool>,
    /// Drawing in software: the window and the compositor on the
    /// platform's software rasteriser (WARP, lavapipe) instead of the GPU,
    /// as the person chose in Settings > General or with `concat
    /// --software`. Kept until they turn it back. Read at launch.
    ///
    /// Not the `softwareGpu` key 0.2.8 wrote: that one a safe start also
    /// set, for good, and nothing can tell the two apart. Left behind, it
    /// gives every machine a safe start trapped on the CPU one more go on
    /// its GPU - a hover drew a 14700K at "Very High" power (#476) - and
    /// a GPU that still dies starting puts it back in software by itself.
    #[serde(rename = "drawInSoftware")]
    pub software_gpu: bool,
    /// The build whose launch died while starting, which put the window in
    /// software by itself (see `safe_start`): until another build starts,
    /// or the person turns the GPU back on. A crash that an update fixed -
    /// the stray dxcompiler.dll of #418 - or a driver that a later one did
    /// would otherwise leave Concat on the CPU for good.
    pub software_after_crash: Option<String>,
    /// The magnetic timeline: a delete and a trim close the gap they would
    /// leave, on the lane they happen on. Off by default on a desk, because
    /// a gap is sometimes the point; ⇧⌫ ripples either way. Read it through
    /// [`Preferences::magnetic`], which knows the phone's default.
    /// https://github.com/jub0t/Concat/issues/106
    pub magnetic: bool,
    /// Whether the person has set the magnetic timeline, either way. Every
    /// phone has saved `magnetic: false` without anyone choosing it, so
    /// this is what tells a phone's chosen Off from the default it got.
    pub magnetic_chosen: bool,
    /// Trim follow: while a clip's edge is dragged, the playhead rides the
    /// edge, so the monitor shows the exact frame the cut lands on. Off by
    /// default; the tray's button beside the hand turns it on.
    pub trim_follow: bool,
    /// The preview axis: the monitor shows the frame under the pointer as
    /// it crosses the lanes, the playhead staying where it is. Off by
    /// default: a monitor that jumps with the pointer startles whoever has
    /// not asked for it, and the tray's button is where they ask.
    pub preview_axis: bool,
    /// The preview axis plays the sound under the pointer too. Off by
    /// default: a burst of sound on every pass of the pointer is a lot to
    /// ask of a room.
    pub preview_axis_audio: bool,
    /// The VU meters at the timeline's right edge. `None` is shown: how
    /// loud the cut plays is worth seeing before anyone thinks to ask, and
    /// the tray's meter button puts them away.
    pub vu_meters: Option<bool>,
    /// The TikTok / Reels safe zones over the monitor of a 9:16 timeline:
    /// where those apps' own buttons and words cover the picture, and the
    /// outline of what they leave. Off by default: they are a check made
    /// before posting, not something every edit wants over its picture,
    /// and the monitor's own button is where they are asked for.
    pub safe_zones: bool,
    /// Where model downloads look first: a `SourcePreference` by name.
    /// Absent is automatic.
    pub download_source: Option<String>,
    /// The base URL a custom download source appends a model's file to.
    pub download_base: Option<String>,
    /// The person's ElevenLabs API key, which ElevenLabs' online Mongolian
    /// voices read with (concat-speech's elevenlabs.rs). Kept here as the
    /// custom download address is, but sealed by `concat_host::secrets`;
    /// read it through `unprotect`. Never logged.
    pub elevenlabs_key: Option<String>,
    /// The person's Gemini API key, which batch localize reads videos and
    /// writes scripts with. Sealed like `elevenlabs_key`; never logged.
    pub gemini_key: Option<String>,
    /// The Gemini model batch localize uses; absent is its default.
    pub gemini_model: Option<String>,
    /// Which AI batch localize asks: Antigravity, the Gemini API key, or
    /// the first with the second behind it; absent is that last.
    pub ai_backend: Option<concat_batch::job::AiBackend>,
    /// The Antigravity model batch localize uses; absent is its default.
    pub agy_model: Option<String>,
    /// The Facebook `cookies.txt` yt-dlp is given for private videos.
    pub facebook_cookies: Option<PathBuf>,
    /// Where batch jobs keep their projects; absent is `<Videos>/PAO Batch`.
    pub batch_dir: Option<PathBuf>,
    /// How many batch jobs run at once; absent is 1, a video at a time.
    pub batch_concurrency: Option<u8>,
    /// Settings › Batch's "Re-check with AI": each job exports a draft and
    /// asks the AI what old text still shows (up to 2 rounds), fixing any
    /// leftovers before the final export. On by default.
    pub batch_verify: Option<bool>,
    /// Settings › Batch's "One voice for the whole video": each job reads
    /// all its lines in one ElevenLabs call, so the accent never changes
    /// between lines. Off by default.
    pub batch_single_take: bool,
    /// Settings › Batch's "Ad-safe mode (Facebook ad policy)": rewrites
    /// unsafe health/body claims, time promises, fake scarcity and
    /// phone-number prompts in voice, on-screen text and caption. Off by
    /// default.
    pub batch_ad_safe: bool,
    /// Settings › Batch's default voice preset key (e.g. `"lyn-en"`,
    /// `"lyn-taglish"`, `"boy-en"`, `"boy-taglish"`). `None` keeps the
    /// legacy gender + Taglish default.
    #[serde(default)]
    pub batch_voice: Option<String>,
    /// The Concat API on a socket while the window is open.
    #[serde(default)]
    pub server: ServerPrefs,
    /// The Claude assistant: which model, and where Claude Code is.
    #[serde(default)]
    pub assistant: AssistantPrefs,
    /// The look new titles start from and generated captions are set in,
    /// kept from a title by the Text panel's "Use for new titles"; its
    /// words are empty. None starts titles in the bundled face.
    pub title_style: Option<concat_project::model::TextStyle>,
    /// What the log records, by the name concat_host::logs reads: `info`
    /// unless the Settings sheet was asked for more or less. CONCAT_LOG in
    /// the environment overrides it for one run.
    pub log_level: Option<String>,
    /// How the voiceover panel was last set up.
    #[serde(default)]
    pub voiceover: VoiceoverPrefs,
    /// Settings > General's "Remember layout": the next launch opens with
    /// the panels where this one left them, and the window at its size.
    /// `None` is on; read it through [`Preferences::remembers_layout`].
    pub remember_layout: Option<bool>,
    /// The arrangement that is remembered, while the switch is on.
    pub layout: Option<SavedLayout>,
    /// Rebound shortcuts, by action id: the chord each was given, or ""
    /// for an action a rebind left with none. Absent is the shipped
    /// chord — the file holds what moved, not the whole table. Written
    /// by Settings › Shortcuts; resolved in [`crate::keymap`].
    #[serde(default)]
    pub keybinds: BTreeMap<String, String>,
    /// Export › Browse destinations remembered per project path. Absent
    /// means the project's own folder (#750 / #836).
    #[serde(default)]
    pub export_folders: BTreeMap<String, String>,
    /// The folder the last Browse pick chose, in whichever project: where a
    /// project with no pick of its own exports to, so a folder chosen once
    /// is the next export's too, after a restart as well (#627).
    pub last_export_folder: Option<String>,
    /// What this run knows of the file; see [`OnDisk`].
    #[serde(skip)]
    disk: OnDisk,
}

/// What a run knows of the settings file: how the settings stood when it
/// last read or wrote it, so a save can tell this run's changes from
/// another window's, and whether it has managed to read it at all.
#[derive(Default)]
struct OnDisk(Mutex<Seen>);

#[derive(Clone, Default)]
struct Seen {
    /// The settings as last read from the file or written to it, in the
    /// file's own shape. `None` for preferences that never came from the
    /// file, whose starting point is the defaults.
    last: Option<Map<String, Value>>,
    /// The file was there and would not read, so this run is on the
    /// defaults, and nothing it saves may go over the file until a save
    /// has read it.
    unread: bool,
}

impl OnDisk {
    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Clone for OnDisk {
    fn clone(&self) -> Self {
        OnDisk(Mutex::new(self.seen().clone()))
    }
}

impl std::fmt::Debug for OnDisk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let seen = self.seen();
        f.debug_struct("OnDisk")
            .field("read", &seen.last.is_some())
            .field("unread", &seen.unread)
            .finish()
    }
}

/// The voiceover panel's choices, kept from one take to the next and one
/// run to the next: a microphone picked once stays picked.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct VoiceoverPrefs {
    /// The microphone, by the name the system gives it. None, or one that
    /// is no longer plugged in, is the system's default.
    pub device: Option<String>,
    /// Three seconds counted in before a take starts. On by default: the
    /// breath before the first word is what a count-in is for.
    pub countdown: bool,
    /// The timeline is silent while a take records, so the speakers do not
    /// bleed into the microphone. On by default; off is for headphones.
    pub mute: bool,
    /// The input gain, in decibels.
    pub gain_db: f32,
    /// How fast the teleprompter scrolls: 0 slow, 1 steady, 2 fast.
    pub prompt_speed: u8,
}

impl Default for VoiceoverPrefs {
    fn default() -> Self {
        VoiceoverPrefs {
            device: None,
            countdown: true,
            mute: true,
            gain_db: 0.0,
            prompt_speed: 1,
        }
    }
}

impl Preferences {
    /// Whether the timeline shows its VU meters; see `vu_meters`.
    pub fn meters_shown(&self) -> bool {
        self.vu_meters.unwrap_or(true)
    }

    /// Whether a click in the lanes moves the playhead; see the field of
    /// the same name.
    pub fn click_moves_playhead(&self) -> bool {
        self.click_moves_playhead.unwrap_or(true)
    }

    /// Whether a scrubbed playhead snaps; see `playhead_snap`.
    pub fn playhead_snaps(&self) -> bool {
        self.playhead_snap.unwrap_or(true)
    }

    /// Whether videos get scrub copies; see `scrub_copies`.
    pub fn scrub_copies(&self) -> bool {
        self.scrub_copies.unwrap_or(!cfg!(target_os = "ios"))
    }

    /// Whether batch jobs re-check covers with AI before final export; on by default.
    pub fn batch_verify(&self) -> bool {
        self.batch_verify.unwrap_or(true)
    }

    /// Which of `names` — the theme's accents, in its order — the remembered
    /// accent is. The first when nothing is remembered, and the first when
    /// the name is one the list no longer has: it is the default, and a
    /// choice that has gone away should fall back to the default rather
    /// than to whatever happens to sit at its old position.
    pub fn accent_index(&self, names: impl IntoIterator<Item = impl AsRef<str>>) -> usize {
        let Some(wanted) = self.accent.as_deref().map(str::trim) else {
            return 0;
        };
        names
            .into_iter()
            .position(|name| Self::accent_id(name.as_ref()) == wanted.to_lowercase())
            .unwrap_or(0)
    }

    /// The id an accent is remembered under: its name, lower-cased, so the
    /// file reads `"accent": "sky"` and a hand-typed capital still matches.
    pub fn accent_id(name: &str) -> String {
        name.trim().to_lowercase()
    }

    /// The remembered accent when it is a colour rather than a name: the
    /// hex, for the caller to parse. A hash is what tells the two apart,
    /// and no name on the list starts with one.
    pub fn custom_accent(&self) -> Option<&str> {
        self.accent
            .as_deref()
            .map(str::trim)
            .filter(|text| text.starts_with('#'))
    }

    /// The scale index the Settings row shows: 0 follows the display, then
    /// one per [`UI_SCALES`]. A remembered percent the list no longer has
    /// reads as 0, the way a name the accent list no longer has falls back
    /// to the default rather than to whatever sits at its old position.
    pub fn scale_index(&self) -> usize {
        self.ui_scale
            .and_then(|percent| UI_SCALES.iter().position(|&scale| scale == percent))
            .map_or(0, |row| row + 1)
    }

    /// The percent a remembered row names: `None` at 0, which is the
    /// display's own, and `None` for a row past the list.
    pub fn scale_at(index: usize) -> Option<u32> {
        index
            .checked_sub(1)
            .and_then(|row| UI_SCALES.get(row).copied())
    }

    /// The multiplier the window backend takes for a percent: the percent
    /// over a hundred, which is what `SLINT_SCALE_FACTOR` parses.
    // A phone sets its size the system's way and never scales by this.
    pub fn scale_factor(percent: u32) -> f64 {
        f64::from(percent) / 100.0
    }
}

/// The Settings sheet's Automation page: whether the API is served while the
/// window is open, where, and behind which token.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ServerPrefs {
    /// Serve while the window is open.
    pub enabled: bool,
    /// The TCP address JSON-RPC lines are served on.
    pub listen: String,
    /// What a connection presents first. Empty means none chosen: the
    /// server makes one up each time it starts. Only ever a token that
    /// passed the check, since Apply refuses one that does not.
    pub token: String,
    /// Let a caller edit the project on screen, through the window (#337).
    /// Off, it edits projects of its own only.
    pub live: bool,
}

impl Default for ServerPrefs {
    fn default() -> Self {
        ServerPrefs {
            enabled: false,
            listen: DEFAULT_LISTEN.to_owned(),
            token: String::new(),
            live: false,
        }
    }
}

/// Where the window's server listens unless told otherwise: loopback, on
/// the port `concat-cli serve` uses too.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:7420";

/// The Settings sheet's assistant rows. Nothing of the sign-in: Claude
/// Code keeps that, and the assistant's server mints its token afresh for
/// each conversation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AssistantPrefs {
    /// One of Claude Code's model aliases the assistant offers
    /// (`crate::panes::assistant::MODELS`): `sonnet`, `opus`,
    /// `haiku`, `fable` or `default`. Empty, or one no longer offered, is
    /// Sonnet, which spends the plan's limit slowest of those that edit
    /// well.
    pub model: String,
    /// A full model ID typed in Settings (`claude-sonnet-5`), used in place
    /// of `model` while it holds one. Empty uses `model`.
    pub model_id: String,
    /// The `claude` program to run. Empty looks for it where it installs.
    pub claude_path: String,
}

impl Preferences {
    /// The remembered parent folder, if it is still a directory - unless it
    /// is the folder upstream Concat makes its projects in, `Concat` on the
    /// desktop: a settings file Concat.app shares, or one an earlier build
    /// wrote, would otherwise send every new PAO project there. The file is
    /// left as it is, since Concat.app writes it back whenever it makes a
    /// project; PAO's own default, `PAO` on the desktop, is used instead.
    pub fn project_location(&self) -> Option<&str> {
        let desktop = dirs::desktop_dir();
        let home = dirs::home_dir();
        self.last_project_location
            .as_deref()
            .filter(|location| std::path::Path::new(location).is_dir())
            .filter(|location| !concat_default(location, desktop.as_deref(), home.as_deref()))
    }

    /// Where the project at `project` exports to until the sheet is told
    /// otherwise: the Browse pick remembered for it (#836), else the last
    /// folder a Browse picked in any project (#627), else the project's own
    /// folder. A remembered folder that is no longer one - a drive
    /// unplugged, a folder deleted - is passed over, so an export is never
    /// sent where it cannot be written.
    pub fn export_folder_for(&self, project: &str) -> String {
        [
            self.export_folders.get(project),
            self.last_export_folder.as_ref(),
        ]
        .into_iter()
        .flatten()
        .find(|folder| std::path::Path::new(folder.as_str()).is_dir())
        .cloned()
        .unwrap_or_else(|| project.to_owned())
    }

    /// Remembers a Browse pick made in the project at `project`: as that
    /// project's destination, and as every other project's that has none
    /// of its own.
    pub fn remember_export_folder(&mut self, project: &str, folder: &str) {
        self.export_folders
            .insert(project.to_owned(), folder.to_owned());
        self.last_export_folder = Some(folder.to_owned());
    }

    /// Whether the magnet shows as on. On a phone, until the person says
    /// otherwise: the phone editors close the gap a delete leaves on the
    /// main picture's lane, a Split and Delete there left a black hole in
    /// the picture and the export (#497), and the phone shell has no magnet
    /// in sight to turn on. What that default closes is
    /// `Studio::closes_gap`'s to say; the field alone is the desk's magnet,
    /// which closes every lane.
    pub fn magnetic(&self) -> bool {
        self.magnetic || (crate::platform::phone() && !self.magnetic_chosen)
    }

    /// Whether a launch opens on the last session's layout.
    pub fn remembers_layout(&self) -> bool {
        self.remember_layout.unwrap_or(true)
    }

    /// Whether the window starts directly in the full manual editor.
    pub fn starts_in_editor(&self) -> bool {
        self.ui_mode == UiMode::Editor
    }

    /// Sets the magnetic timeline by the person's choice.
    pub fn set_magnetic(&mut self, on: bool) {
        self.magnetic = on;
        self.magnetic_chosen = true;
    }

    /// Whether this launch draws in software, by choice or after a crash.
    pub fn draws_in_software(&self) -> bool {
        self.software_gpu || self.software_after_crash.is_some()
    }

    /// Settles how this launch draws, from whether the last one died while
    /// starting and which build this is; whether anything changed and
    /// wants saving. A death puts the window in software for this build. A
    /// different build tries the GPU again, and a death on it puts the
    /// window back.
    pub fn settle_start(&mut self, died_starting: bool, build: &str) -> bool {
        if self.software_gpu {
            return false;
        }
        match &self.software_after_crash {
            Some(crashed) if crashed != build => {
                log::info!(
                    "start: back on the GPU · {crashed} closed while starting and drew in software, and {build} tries the GPU again"
                );
                self.software_after_crash = None;
                true
            }
            None if died_starting => {
                log::warn!(
                    "start: the last launch closed while starting; this build draws in software until the next one, or until Draw on the GPU is turned back on"
                );
                self.software_after_crash = Some(build.to_owned());
                true
            }
            _ => false,
        }
    }

    /// Reads the file, or the defaults when there is none or it will not
    /// read; see the module's notes.
    pub fn load(dirs: &AppDirs) -> Self {
        let patience: &[Duration] = if GAVE_UP.load(Ordering::Relaxed) {
            &[]
        } else {
            &PATIENCE
        };
        let preferences = Self::load_reading(dirs, |path| std::fs::read(path), patience);
        if preferences.disk.seen().unread {
            GAVE_UP.store(true, Ordering::Relaxed);
        }
        preferences
    }

    /// [`Preferences::load`] through `read`, pausing `patience` between
    /// tries at a file that is there and will not read.
    fn load_reading(
        dirs: &AppDirs,
        read: impl Fn(&Path) -> std::io::Result<Vec<u8>>,
        patience: &[Duration],
    ) -> Self {
        let path = dirs.config.join(FILE);
        let mut waits = patience.iter();
        let mut tries = 1;
        let bytes = loop {
            match read(&path) {
                Ok(bytes) => break bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Self::default().seen_as(false);
                }
                Err(error) => match waits.next() {
                    Some(wait) => {
                        if tries == 1 {
                            log::info!(
                                "settings: the saved settings in {} would not read ({error}); trying again for a second",
                                path.display()
                            );
                        }
                        std::thread::sleep(*wait);
                        tries += 1;
                    }
                    None => {
                        log::warn!(
                            "settings: wanted the saved settings in {} and they would not read ({error}); this run uses the defaults and saves nothing over the file until it reads",
                            path.display()
                        );
                        return Self::default().seen_as(true);
                    }
                },
            }
        };
        if tries > 1 {
            log::info!("settings: the saved settings read on try {tries}");
        }
        if let Ok(preferences) = serde_json::from_slice::<Self>(&bytes) {
            return preferences.seen_as(false);
        }
        // One value of the wrong shape - a field an older or newer build
        // wrote differently, a hand edit - failed the whole file, and every
        // setting went back to its default at once. The ones that still
        // read are kept, and the file as it was is set aside rather than
        // overwritten by the next save.
        let _ = std::fs::copy(&path, path.with_extension("json.unreadable"));
        let preferences = match serde_json::from_slice(&bytes) {
            Ok(Value::Object(found)) => salvage(found),
            _ => Self::default(),
        };
        log::warn!(
            "settings: wanted the saved settings in {} and only part of them read; the rest are back to their defaults, and the file is kept beside it as .json.unreadable",
            path.display()
        );
        preferences.seen_as(false)
    }

    /// These preferences as the file holds them now; `unread` when it
    /// would not read and they are the defaults in its place.
    fn seen_as(self, unread: bool) -> Self {
        *self.disk.seen() = Seen {
            last: as_map(&self),
            unread,
        };
        self
    }

    /// Writes the file. Best effort: a preference that did not stick is
    /// not worth interrupting anyone over. Written beside the file and
    /// moved over it, so a crash or a second window saving at the same
    /// moment leaves one whole file, never half of one; and readable by
    /// this account alone where the platform has the notion, since it
    /// holds the remote API's token.
    ///
    /// The file is read first and only what this run changed since it last
    /// read or wrote it is laid over it: a second window's choices stay,
    /// and so do keys a newer build wrote. A file that would not read when
    /// this run loaded and still will not is left alone; this run's
    /// changes go out with the first save that reads it.
    pub fn save(&self, dirs: &AppDirs) {
        self.save_reading(dirs, |path| std::fs::read(path));
    }

    /// [`Preferences::save`] through `read`; whether the file was written.
    fn save_reading(
        &self,
        dirs: &AppDirs,
        read: impl Fn(&Path) -> std::io::Result<Vec<u8>>,
    ) -> bool {
        let Some(now) = as_map(self) else {
            return false;
        };
        let path = dirs.config.join(FILE);
        // Held to the end: a clone saving at the same moment waits, rather
        // than both laying their changes over the same reading.
        let mut seen = self.disk.seen();
        let mut merged = match read(&path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(Value::Object(mut found)) => {
                    let last = seen
                        .last
                        .clone()
                        .or_else(|| as_map(&Self::default()))
                        .unwrap_or_default();
                    lay_changes(&mut found, &last, &now, true);
                    found
                }
                // Not settings at all: the load that met it set it aside.
                _ => now.clone(),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => now.clone(),
            Err(error) if seen.unread => {
                log::debug!(
                    "settings: the saved settings still would not read ({error}); this run's changes wait for a save that can read them"
                );
                return false;
            }
            // It read when this run loaded it, so this run's settings are
            // the file's plus what it changed: written as they are rather
            // than the change dropped.
            Err(error) => {
                log::warn!(
                    "settings: wanted the saved settings read before saving over them and they would not read ({error}); saved as this window has them"
                );
                now.clone()
            }
        };
        for key in RETIRED {
            merged.remove(key);
        }
        // A value of the wrong shape the file had and this run did not
        // touch would fail the whole file at the next load: the file is
        // written as the values that read.
        if serde_json::from_value::<Self>(Value::Object(merged.clone())).is_err() {
            match as_map(&salvage(merged)) {
                Some(salvaged) => merged = salvaged,
                None => return false,
            }
        }
        let _ = std::fs::create_dir_all(&dirs.config);
        let Ok(encoded) = serde_json::to_vec_pretty(&merged) else {
            return false;
        };
        let staging = dirs
            .config
            .join(format!("{FILE}.{}.part", std::process::id()));
        if write_private(&staging, &encoded).is_err() || std::fs::rename(&staging, &path).is_err() {
            let _ = std::fs::remove_file(&staging);
            return false;
        }
        *seen = Seen {
            last: Some(now),
            unread: false,
        };
        true
    }
}

/// Preferences in the file's shape: a key per setting.
fn as_map(preferences: &Preferences) -> Option<Map<String, Value>> {
    match serde_json::to_value(preferences) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

/// Lays over `file` what changed from `last` to `now`: a key changed is
/// set, a key gone is removed, and the rest are left as `file` has them.
/// At the top level the values under [`BY_ENTRY`] are merged an entry at a
/// time; everything else goes whole.
fn lay_changes(
    file: &mut Map<String, Value>,
    last: &Map<String, Value>,
    now: &Map<String, Value>,
    top: bool,
) {
    let keys: BTreeSet<&String> = last.keys().chain(now.keys()).collect();
    let none = Map::new();
    for key in keys {
        let was = last.get(key);
        let is = now.get(key);
        if was == is {
            continue;
        }
        match is {
            None => {
                file.remove(key);
            }
            Some(Value::Object(is)) if top && BY_ENTRY.contains(&key.as_str()) => {
                let was = match was {
                    Some(Value::Object(was)) => was,
                    _ => &none,
                };
                match file.get_mut(key) {
                    Some(Value::Object(there)) => lay_changes(there, was, is, false),
                    _ => {
                        file.insert(key.clone(), Value::Object(is.clone()));
                    }
                }
            }
            Some(is) => {
                file.insert(key.clone(), is.clone());
            }
        }
    }
}

/// The fields of a settings file that read, on the defaults: each top-level
/// value is laid over them in turn and kept only if the whole still reads.
fn salvage(found: Map<String, Value>) -> Preferences {
    let Some(mut kept) = as_map(&Preferences::default()) else {
        return Preferences::default();
    };
    for (key, value) in found {
        let before = kept.insert(key.clone(), value);
        if serde_json::from_value::<Preferences>(Value::Object(kept.clone())).is_err() {
            match before {
                Some(before) => kept.insert(key, before),
                None => kept.remove(&key),
            };
        }
    }
    serde_json::from_value(Value::Object(kept)).unwrap_or_default()
}

/// Writes a new file only this account can read, on Unix; elsewhere as
/// the platform makes files, which on Windows is the profile's own folder.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Whether `location` is where upstream Concat makes new projects: a
/// folder named `Concat` on the desktop, in the home's Desktop or, as on an
/// iPhone, in its Documents.
fn concat_default(location: &str, desktop: Option<&Path>, home: Option<&Path>) -> bool {
    let path = Path::new(location);
    if path.file_name().and_then(|name| name.to_str()) != Some("Concat") {
        return false;
    }
    path.parent().is_some_and(|parent| {
        desktop == Some(parent)
            || home.is_some_and(|home| {
                parent == home.join("Desktop") || parent == home.join("Documents")
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A settings file that says nothing about clicks in the lanes moves
    /// the playhead with them, as the timeline always has; the switch's Off
    /// is written as `clickMovesPlayhead` and read back.
    #[test]
    fn a_click_moves_the_playhead_until_it_is_switched_off() {
        let untouched: Preferences = serde_json::from_str("{}").unwrap();
        assert!(untouched.click_moves_playhead());

        let off = Preferences {
            click_moves_playhead: Some(false),
            ..Preferences::default()
        };
        let text = serde_json::to_string(&off).unwrap();
        assert!(text.contains("\"clickMovesPlayhead\":false"), "{text}");
        let back: Preferences = serde_json::from_str(&text).unwrap();
        assert!(!back.click_moves_playhead());
    }

    /// The playhead snaps as it is scrubbed until its toolbar button says
    /// otherwise, and the Off is kept.
    #[test]
    fn the_playhead_snaps_until_it_is_switched_off() {
        let untouched: Preferences = serde_json::from_str("{}").unwrap();
        assert!(untouched.playhead_snaps());
        let back: Preferences = serde_json::from_str(r#"{"playheadSnap":false}"#).unwrap();
        assert!(!back.playhead_snaps());
    }

    /// A choice made is kept, whatever the platform's default: a phone
    /// that turned the magnet off stays off, and a desk that turned it on
    /// stays on.
    #[test]
    fn a_chosen_magnetic_timeline_outranks_the_default() {
        let mut prefs = Preferences::default();
        assert!(!prefs.magnetic_chosen);
        prefs.set_magnetic(false);
        assert!(!prefs.magnetic());
        prefs.set_magnetic(true);
        assert!(prefs.magnetic());
        // A file saved before the choice was recorded reads as unchosen.
        let old: Preferences = serde_json::from_str(r#"{"magnetic":false}"#).expect("old prefs");
        assert!(!old.magnetic_chosen);
        assert_eq!(old.magnetic(), crate::platform::phone());
    }

    /// One value of the wrong shape costs that value, not every setting,
    /// and the file is set aside before anything writes over it.
    #[test]
    fn a_settings_file_that_does_not_read_whole_keeps_what_does() {
        let root =
            std::env::temp_dir().join(format!("concat-settings-salvage-{}", std::process::id()));
        let dirs = AppDirs {
            config: root.join("config"),
            data: root.join("data"),
        };
        std::fs::create_dir_all(&dirs.config).expect("a config folder");
        std::fs::write(
            dirs.config.join(FILE),
            r#"{"magnetic": true, "dark": "very", "lastProjectLocation": "/films"}"#,
        )
        .expect("a settings file");
        let prefs = Preferences::load(&dirs);
        assert!(prefs.magnetic);
        assert_eq!(prefs.last_project_location.as_deref(), Some("/films"));
        assert_eq!(
            prefs.dark, None,
            "the value that did not read is the default"
        );
        assert!(dirs.config.join("settings.json.unreadable").is_file());

        prefs.save(&dirs);
        assert!(Preferences::load(&dirs).magnetic);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dirs.config.join(FILE))
                .expect("saved")
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "nobody else reads it");
        }
        let leftovers = std::fs::read_dir(&dirs.config)
            .expect("listed")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".part"))
            .count();
        assert_eq!(leftovers, 0);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Concat's own new-project folder, `Concat` on the desktop, is never
    /// offered for a PAO project; a folder of that name anywhere else, or
    /// any other folder, is.
    #[test]
    fn concat_s_new_project_folder_is_passed_over() {
        let desktop = Path::new("/Users/me/Desktop");
        let home = Path::new("/Users/me");
        assert!(concat_default(
            "/Users/me/Desktop/Concat",
            Some(desktop),
            Some(home)
        ));
        assert!(concat_default("/Users/me/Desktop/Concat", None, Some(home)));
        assert!(concat_default(
            "/Users/me/Documents/Concat",
            None,
            Some(home)
        ));
        assert!(concat_default(
            "/Users/me/OneDrive/Desktop/Concat",
            Some(Path::new("/Users/me/OneDrive/Desktop")),
            Some(home)
        ));
        assert!(!concat_default(
            "/Users/me/Desktop/PAO",
            Some(desktop),
            Some(home)
        ));
        assert!(!concat_default(
            "/Users/me/Films/Concat",
            Some(desktop),
            Some(home)
        ));
        assert!(!concat_default(
            "/Users/me/Desktop/Concat videos",
            Some(desktop),
            Some(home)
        ));
    }

    #[test]
    fn the_last_project_location_survives_loading_and_saving() {
        let root =
            std::env::temp_dir().join(format!("concat-project-location-{}", std::process::id()));
        let location = root.join("my projects");
        std::fs::create_dir_all(&location).unwrap();
        let dirs = AppDirs::under(&root);
        let location = location.to_string_lossy().into_owned();
        std::fs::write(
            dirs.config.join(FILE),
            serde_json::to_vec(&serde_json::json!({
                "dark": false,
                "lastProjectLocation": location,
            }))
            .unwrap(),
        )
        .unwrap();
        let prefs = Preferences::load(&dirs);
        assert_eq!(prefs.dark, Some(false));
        assert_eq!(prefs.project_location(), Some(location.as_str()));
        prefs.save(&dirs);
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dirs.config.join(FILE)).unwrap()).unwrap();
        assert_eq!(saved["lastProjectLocation"], location);
        assert_eq!(
            Preferences::load(&dirs).project_location(),
            Some(location.as_str())
        );
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn a_missing_or_non_directory_project_location_uses_the_default() {
        let root = std::env::temp_dir().join(format!(
            "concat-project-location-fallback-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let location = root.join("projects");
        let prefs = Preferences {
            last_project_location: Some(location.to_string_lossy().into_owned()),
            ..Preferences::default()
        };
        assert_eq!(prefs.project_location(), None);
        std::fs::create_dir(&location).unwrap();
        assert_eq!(prefs.project_location(), location.to_str());
        std::fs::remove_dir(&location).unwrap();
        assert_eq!(prefs.project_location(), None);
        std::fs::write(&location, "a file, not a folder").unwrap();
        assert_eq!(prefs.project_location(), None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn older_settings_have_no_remembered_project_location() {
        let prefs: Preferences = serde_json::from_str(r#"{"dark": false}"#).unwrap();
        assert_eq!(prefs.dark, Some(false));
        assert_eq!(prefs.last_project_location, None);
        assert_eq!(prefs.project_location(), None);
    }

    /// A settings file from before keys were sealed holds the key as typed;
    /// it still reads, and a sealed one reads back through `unprotect`.
    #[test]
    fn a_plain_key_from_an_older_file_still_loads() {
        let old: Preferences =
            serde_json::from_str(r#"{"elevenlabsKey": "sk_old", "geminiKey": "g_old"}"#).unwrap();
        let read =
            |stored: &Option<String>| stored.as_deref().and_then(concat_host::secrets::unprotect);
        assert_eq!(read(&old.elevenlabs_key).as_deref(), Some("sk_old"));
        assert_eq!(read(&old.gemini_key).as_deref(), Some("g_old"));
        let sealed = Preferences {
            elevenlabs_key: Some(concat_host::secrets::protect("sk_new")),
            ..Preferences::default()
        };
        let text = serde_json::to_string(&sealed).unwrap();
        assert!(!text.contains("sk_new") || !cfg!(windows), "{text}");
        let back: Preferences = serde_json::from_str(&text).unwrap();
        assert_eq!(read(&back.elevenlabs_key).as_deref(), Some("sk_new"));
    }

    /// A folder picked with Browse in one project is where the next project
    /// exports to, after a restart as well; a project's own pick still comes
    /// before it, and a remembered folder that has gone falls back to the
    /// project's own (#627, #836).
    #[test]
    fn the_last_export_folder_is_the_next_exports_default() {
        let dirs = scratch("export-folder");
        let root = dirs.config.parent().expect("a root").to_path_buf();
        let folder = |name: &str| {
            let path = root.join(name);
            std::fs::create_dir_all(&path).expect("a folder");
            path.to_string_lossy().into_owned()
        };
        let (first, second, third) = (folder("first"), folder("second"), folder("third"));
        let (sales, archive) = (folder("sales clips"), folder("archive"));

        let mut prefs = Preferences::load(&dirs);
        assert_eq!(
            prefs.export_folder_for(&first),
            first,
            "nothing picked yet: the project's own"
        );
        prefs.remember_export_folder(&first, &sales);
        prefs.save(&dirs);
        assert_eq!(on_disk(&dirs)["lastExportFolder"], sales.as_str());

        // The next run: a project that never picked goes where the last
        // pick went.
        let mut prefs = Preferences::load(&dirs);
        assert_eq!(prefs.export_folder_for(&second), sales);
        assert_eq!(prefs.export_folder_for(&first), sales);

        // A later pick in another project moves the default, not a
        // project's own pick.
        prefs.remember_export_folder(&second, &archive);
        assert_eq!(prefs.export_folder_for(&third), archive);
        assert_eq!(prefs.export_folder_for(&first), sales);

        // Gone, and the project's own folder is next in line.
        std::fs::remove_dir(&archive).expect("removed");
        assert_eq!(prefs.export_folder_for(&third), third);
        assert_eq!(prefs.export_folder_for(&second), second);
        assert_eq!(prefs.export_folder_for(&first), sales);
        let _ = std::fs::remove_dir_all(root);
    }

    /// The safe zones, once shown, are shown again after a restart, and put
    /// away stay away; a file from before they existed has them off.
    #[test]
    fn the_safe_zones_switch_survives_a_restart() {
        let dirs = scratch("safe-zones");
        let mut prefs = Preferences::load(&dirs);
        assert!(!prefs.safe_zones, "off until asked for");
        prefs.safe_zones = true;
        prefs.save(&dirs);
        assert_eq!(on_disk(&dirs)["safeZones"], true);

        let mut prefs = Preferences::load(&dirs);
        assert!(prefs.safe_zones, "the next run shows them");
        prefs.safe_zones = false;
        prefs.save(&dirs);
        assert!(!Preferences::load(&dirs).safe_zones);

        let older: Preferences = serde_json::from_str(r#"{"vuMeters": false}"#).unwrap();
        assert!(!older.safe_zones);
        let _ = std::fs::remove_dir_all(dirs.config.parent().expect("a root"));
    }
    const NAMES: [&str; 3] = ["Lime", "Sky", "Violet"];

    /// Nothing remembered is the first accent, which is the default.
    #[test]
    fn no_accent_is_the_first() {
        assert_eq!(Preferences::default().accent_index(NAMES), 0);
    }

    /// A remembered name finds its row whatever its case or spacing, since
    /// the file is plain JSON somebody may have edited.
    #[test]
    fn accent_matches_by_name_not_by_case() {
        for spelled in ["violet", "Violet", "VIOLET", "  violet\n"] {
            let prefs = Preferences {
                accent: Some(spelled.to_owned()),
                ..Preferences::default()
            };
            assert_eq!(prefs.accent_index(NAMES), 2, "{spelled:?}");
        }
    }

    /// A name the list no longer has falls back to the default rather than
    /// to a position, and an empty list cannot be indexed into at all.
    #[test]
    fn unknown_or_empty_accent_falls_back() {
        let prefs = Preferences {
            accent: Some("chartreuse".to_owned()),
            ..Preferences::default()
        };
        assert_eq!(prefs.accent_index(NAMES), 0);
        assert_eq!(prefs.accent_index(Vec::<String>::new()), 0);
        let blank = Preferences {
            accent: Some(String::new()),
            ..Preferences::default()
        };
        assert_eq!(blank.accent_index(NAMES), 0);
    }

    /// The id is what gets written and what gets matched, so the two have
    /// to agree on one spelling.
    #[test]
    fn accent_id_round_trips_through_the_file() {
        let prefs = Preferences {
            accent: Some(Preferences::accent_id("Sky")),
            ..Preferences::default()
        };
        let text = serde_json::to_string(&prefs).unwrap();
        assert!(text.contains("\"accent\":\"sky\""), "{text}");
        let back: Preferences = serde_json::from_str(&text).unwrap();
        assert_eq!(back.accent_index(NAMES), 1);
    }

    /// A hex is a picked colour and a word is not, whatever else is around
    /// it; and a picked colour is no name, so the index falls back to the
    /// default until the caller has parsed it.
    #[test]
    fn a_hash_means_a_picked_colour() {
        let picked = Preferences {
            accent: Some("  #FF00AA ".to_owned()),
            ..Preferences::default()
        };
        assert_eq!(picked.custom_accent(), Some("#FF00AA"));
        assert_eq!(picked.accent_index(NAMES), 0);
        let named = Preferences {
            accent: Some("sky".to_owned()),
            ..Preferences::default()
        };
        assert_eq!(named.custom_accent(), None);
        assert_eq!(Preferences::default().custom_accent(), None);
        let blank = Preferences {
            accent: Some(String::new()),
            ..Preferences::default()
        };
        assert_eq!(blank.custom_accent(), None);
    }

    /// A file from before the accent existed still loads, and reads as the
    /// default.
    #[test]
    fn older_file_without_an_accent_is_the_default() {
        let back: Preferences = serde_json::from_str(r#"{"dark": false}"#).unwrap();
        assert_eq!(back.dark, Some(false));
        assert_eq!(back.accent, None);
        assert_eq!(back.accent_index(NAMES), 0);
    }

    /// A picked playhead colour is written as its hex and read back as
    /// one, and a file from before it existed reads as the palette's own.
    #[test]
    fn a_picked_playhead_round_trips_and_an_older_file_has_none() {
        let prefs = Preferences {
            playhead: Some("#ff453a".to_owned()),
            ..Preferences::default()
        };
        let text = serde_json::to_string(&prefs).unwrap();
        assert!(text.contains("\"playhead\":\"#ff453a\""), "{text}");
        let back: Preferences = serde_json::from_str(&text).unwrap();
        assert_eq!(back.playhead.as_deref(), Some("#ff453a"));
        let older: Preferences = serde_json::from_str(r#"{"dark": true}"#).unwrap();
        assert_eq!(older.playhead, None);
    }

    /// The scale reaches its row by the percent the file holds, and a
    /// percent nobody offers falls back to the display's own - row 0 - as
    /// an unknown accent falls back to the default.
    #[test]
    fn a_remembered_scale_finds_its_row() {
        let at = |percent: Option<u32>| {
            Preferences {
                ui_scale: percent,
                ..Preferences::default()
            }
            .scale_index()
        };
        assert_eq!(at(None), 0);
        assert_eq!(at(Some(100)), 1);
        assert_eq!(at(Some(110)), 2);
        assert_eq!(at(Some(200)), 6);
        assert_eq!(at(Some(133)), 0);
    }

    /// The row finds the percent back, row 0 is the display's own, and a
    /// row past the list is none of the app's.
    #[test]
    fn a_row_finds_its_scale() {
        assert_eq!(Preferences::scale_at(0), None);
        assert_eq!(Preferences::scale_at(1), Some(100));
        assert_eq!(Preferences::scale_at(2), Some(110));
        assert_eq!(Preferences::scale_at(6), Some(200));
        assert_eq!(Preferences::scale_at(7), None);
    }

    /// A scale reads as the multiplier the backend's `SLINT_SCALE_FACTOR`
    /// wants: the percent over a hundred.
    #[test]
    fn a_scale_reads_as_a_multiplier() {
        assert_eq!(Preferences::scale_factor(100), 1.0);
        assert_eq!(Preferences::scale_factor(110), 1.1);
        assert_eq!(Preferences::scale_factor(150), 1.5);
        assert_eq!(Preferences::scale_factor(200), 2.0);
    }

    /// A scale is written as its percent and read back, and a file from
    /// before the scale existed follows the display.
    #[test]
    fn a_scale_round_trips_and_an_older_file_follows_the_display() {
        let prefs = Preferences {
            ui_scale: Some(150),
            ..Preferences::default()
        };
        let text = serde_json::to_string(&prefs).unwrap();
        assert!(text.contains("\"uiScale\":150"), "{text}");
        let back: Preferences = serde_json::from_str(&text).unwrap();
        assert_eq!(back.scale_index(), 4);
        let older: Preferences = serde_json::from_str(r#"{"dark": true}"#).unwrap();
        assert_eq!(older.ui_scale, None);
        assert_eq!(older.scale_index(), 0);
    }

    /// The shortcuts a person rebound ride along, one chord per action,
    /// and a file from before the shortcuts page existed loads with the
    /// table as it ships.
    #[test]
    fn rebound_shortcuts_round_trip_and_an_older_file_has_none() {
        let mut prefs = Preferences {
            dark: Some(true),
            ..Preferences::default()
        };
        prefs.keybinds.insert("delete-left".into(), "j".into());
        prefs.keybinds.insert("mute".into(), String::new());
        let text = serde_json::to_string(&prefs).unwrap();
        assert!(text.contains("\"keybinds\""), "{text}");
        let back: Preferences = serde_json::from_str(&text).unwrap();
        assert_eq!(
            back.keybinds.get("delete-left").map(String::as_str),
            Some("j")
        );
        assert_eq!(back.keybinds.get("mute").map(String::as_str), Some(""));
        let older: Preferences = serde_json::from_str(r#"{"dark": false}"#).unwrap();
        assert!(older.keybinds.is_empty());
    }

    /// A launch that died while starting puts the window in software for
    /// its build only: the next build tries the GPU again, and a death on
    /// that one puts it back. The person's own choice is never touched.
    #[test]
    fn a_crash_draws_in_software_until_another_build() {
        let mut prefs = Preferences::default();
        assert!(!prefs.settle_start(false, "a"));
        assert!(!prefs.draws_in_software());

        assert!(prefs.settle_start(true, "a"));
        assert!(prefs.draws_in_software());
        assert!(
            !prefs.settle_start(false, "a"),
            "same build stays in software"
        );
        assert!(
            !prefs.settle_start(true, "a"),
            "a death in software changes nothing"
        );
        assert!(prefs.draws_in_software());

        assert!(prefs.settle_start(false, "b"));
        assert!(!prefs.draws_in_software(), "a new build tries the GPU");
        assert!(prefs.settle_start(true, "b"));
        assert_eq!(prefs.software_after_crash.as_deref(), Some("b"));

        let mut chosen = Preferences {
            software_gpu: true,
            ..Preferences::default()
        };
        assert!(!chosen.settle_start(true, "a"));
        assert!(!chosen.settle_start(false, "b"));
        assert!(chosen.draws_in_software());
        assert_eq!(chosen.software_after_crash, None);
    }

    /// The `softwareGpu` key 0.2.8 wrote is let go, safe start's and the
    /// person's alike, so the GPU gets one more go; the new key round-trips.
    #[test]
    fn the_old_software_key_is_let_go() {
        let older: Preferences = serde_json::from_str(r#"{"softwareGpu": true}"#).unwrap();
        assert!(!older.draws_in_software());
        let prefs = Preferences {
            software_gpu: true,
            ..Preferences::default()
        };
        let text = serde_json::to_string(&prefs).unwrap();
        assert!(text.contains("\"drawInSoftware\":true"), "{text}");
        let back: Preferences = serde_json::from_str(&text).unwrap();
        assert!(back.software_gpu);
    }

    /// A config folder of its own under the temp dir, empty.
    fn scratch(name: &str) -> AppDirs {
        let root = std::env::temp_dir().join(format!("concat-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dirs = AppDirs {
            config: root.join("config"),
            data: root.join("data"),
        };
        std::fs::create_dir_all(&dirs.config).expect("a config folder");
        dirs
    }

    fn locked(_: &Path) -> std::io::Result<Vec<u8>> {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "held by another process",
        ))
    }

    fn on_disk(dirs: &AppDirs) -> Value {
        serde_json::from_slice(&std::fs::read(dirs.config.join(FILE)).expect("a settings file"))
            .expect("settings that read")
    }

    /// A file that is there and will not read - an antivirus holding it -
    /// is the defaults for the run and is never saved over, however many
    /// saves the run makes; the first save that can read it lays this
    /// run's change over what it holds.
    #[test]
    fn a_file_that_would_not_read_is_never_saved_over() {
        let dirs = scratch("settings-locked");
        let written = br#"{"magnetic": true, "magneticChosen": true, "drawInSoftware": true}"#;
        std::fs::write(dirs.config.join(FILE), written).expect("a settings file");

        let prefs = Preferences::load_reading(&dirs, locked, &[Duration::ZERO; 3]);
        assert!(!prefs.magnetic, "the run is on the defaults");
        assert!(!prefs.software_gpu);
        assert!(prefs.disk.seen().unread);

        let mut prefs = prefs;
        prefs.dark = Some(false);
        assert!(!prefs.save_reading(&dirs, locked));
        assert!(!prefs.save_reading(&dirs, locked), "nor the next save");
        assert_eq!(
            std::fs::read(dirs.config.join(FILE)).expect("still there"),
            written.to_vec(),
            "the file is as it was"
        );

        // The lock lets go: the choice made meanwhile lands, and nothing
        // the run never touched goes back to its default.
        assert!(prefs.save_reading(&dirs, |path| std::fs::read(path)));
        let saved = on_disk(&dirs);
        assert_eq!(saved["dark"], false);
        assert_eq!(saved["magnetic"], true);
        assert_eq!(saved["drawInSoftware"], true);
        let _ = std::fs::remove_dir_all(dirs.config.parent().expect("a root"));
    }

    /// A lock that lets go while the load waits on it costs nothing: the
    /// settings read on a later try and the run is on them.
    #[test]
    fn a_file_that_reads_on_a_later_try_is_loaded() {
        let dirs = scratch("settings-later");
        std::fs::write(dirs.config.join(FILE), br#"{"magnetic": true}"#).expect("written");
        let tries = std::cell::Cell::new(0);
        let prefs = Preferences::load_reading(
            &dirs,
            |path| {
                tries.set(tries.get() + 1);
                if tries.get() < 3 {
                    locked(path)
                } else {
                    std::fs::read(path)
                }
            },
            &[Duration::ZERO; 5],
        );
        assert_eq!(tries.get(), 3);
        assert!(prefs.magnetic);
        assert!(!prefs.disk.seen().unread);
        let _ = std::fs::remove_dir_all(dirs.config.parent().expect("a root"));
    }

    /// No file is a first run: the defaults, and the first save makes the
    /// file.
    #[test]
    fn no_file_is_the_defaults_and_a_save_makes_one() {
        let dirs = scratch("settings-none");
        let mut prefs = Preferences::load(&dirs);
        assert!(!prefs.disk.seen().unread);
        assert_eq!(prefs.dark, None);
        prefs.set_magnetic(true);
        prefs.save(&dirs);
        assert_eq!(on_disk(&dirs)["magnetic"], true);
        assert!(Preferences::load(&dirs).magnetic);
        let _ = std::fs::remove_dir_all(dirs.config.parent().expect("a root"));
    }

    /// Two windows open at once, each changing something else: both
    /// choices survive whichever saves last, down to one panel setting
    /// each and one shortcut each. The same setting changed in both is the
    /// last one's.
    #[test]
    fn two_windows_keep_each_others_changes() {
        let dirs = scratch("settings-two");
        std::fs::write(
            dirs.config.join(FILE),
            br#"{"accent": "sky", "keybinds": {"mute": "m"}}"#,
        )
        .expect("written");
        let mut first = Preferences::load(&dirs);
        let mut second = Preferences::load(&dirs);

        first.dark = Some(false);
        first.voiceover.countdown = false;
        first.keybinds.insert("split".into(), "s".into());
        first.save(&dirs);

        second.set_magnetic(true);
        second.voiceover.gain_db = 6.0;
        second.keybinds.remove("mute");
        second.save(&dirs);

        let both = Preferences::load(&dirs);
        assert_eq!(both.dark, Some(false), "the first window's theme");
        assert!(both.magnetic, "the second window's magnet");
        assert!(!both.voiceover.countdown);
        assert_eq!(both.voiceover.gain_db, 6.0);
        assert_eq!(both.keybinds.get("split").map(String::as_str), Some("s"));
        assert!(!both.keybinds.contains_key("mute"));
        assert_eq!(both.accent.as_deref(), Some("sky"), "untouched by either");

        // The first saves again over the second's work: still only its own
        // changes, which now include the accent both chose.
        first.accent = Some("violet".into());
        first.save(&dirs);
        second.accent = Some("lime".into());
        second.save(&dirs);
        let last = Preferences::load(&dirs);
        assert!(last.magnetic);
        assert_eq!(last.dark, Some(false));
        assert_eq!(last.accent.as_deref(), Some("lime"), "the last to choose");
        let _ = std::fs::remove_dir_all(dirs.config.parent().expect("a root"));
    }

    /// A newer build's keys outlive a save by this one; the key 0.2.8 wrote
    /// does not.
    #[test]
    fn a_save_keeps_keys_it_does_not_know_but_lets_the_retired_one_go() {
        let dirs = scratch("settings-unknown");
        std::fs::write(
            dirs.config.join(FILE),
            br#"{"softwareGpu": true, "fromANewerBuild": {"on": true}}"#,
        )
        .expect("written");
        let prefs = Preferences::load(&dirs);
        prefs.save(&dirs);
        let saved = on_disk(&dirs);
        assert_eq!(saved["fromANewerBuild"]["on"], true);
        assert!(saved.get("softwareGpu").is_none());
        let _ = std::fs::remove_dir_all(dirs.config.parent().expect("a root"));
    }

    /// A write that fails half way leaves the file as it was and nothing
    /// beside it: the new settings go to a file of their own first, and
    /// only a whole one is moved over the old.
    #[test]
    fn a_save_that_cannot_finish_leaves_the_file_whole() {
        let dirs = scratch("settings-atomic");
        let written = br#"{"magnetic": true}"#;
        std::fs::write(dirs.config.join(FILE), written).expect("written");
        let mut prefs = Preferences::load(&dirs);
        prefs.dark = Some(true);
        // Something in the way of the staging file: it cannot be written.
        let staging = dirs
            .config
            .join(format!("{FILE}.{}.part", std::process::id()));
        std::fs::create_dir(&staging).expect("in the way");
        assert!(!prefs.save_reading(&dirs, |path| std::fs::read(path)));
        assert_eq!(
            std::fs::read(dirs.config.join(FILE)).expect("still there"),
            written.to_vec()
        );
        std::fs::remove_dir(&staging).expect("out of the way");
        // And the change was not counted as saved: the next save has it.
        prefs.save(&dirs);
        assert_eq!(on_disk(&dirs)["dark"], true);
        assert_eq!(on_disk(&dirs)["magnetic"], true);
        let leftovers = std::fs::read_dir(&dirs.config)
            .expect("listed")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".part"))
            .count();
        assert_eq!(leftovers, 0);
        let _ = std::fs::remove_dir_all(dirs.config.parent().expect("a root"));
    }

    #[test]
    fn ui_mode_defaults_to_chat_and_roundtrips() {
        let dirs = scratch("settings-ui-mode");
        // Missing file and old file without uiMode both default to Chat.
        assert_eq!(Preferences::load(&dirs).ui_mode, UiMode::Chat);
        assert!(!Preferences::load(&dirs).starts_in_editor());
        std::fs::write(dirs.config.join(FILE), br#"{"dark": true}"#).expect("written");
        let mut prefs = Preferences::load(&dirs);
        assert_eq!(prefs.ui_mode, UiMode::Chat);

        prefs.ui_mode = UiMode::Editor;
        prefs.save(&dirs);
        assert_eq!(on_disk(&dirs)["uiMode"], "editor");
        let loaded = Preferences::load(&dirs);
        assert_eq!(loaded.ui_mode, UiMode::Editor);
        assert!(loaded.starts_in_editor());

        let mut back = loaded;
        back.ui_mode = UiMode::Chat;
        back.save(&dirs);
        assert_eq!(on_disk(&dirs)["uiMode"], "chat");
        assert_eq!(Preferences::load(&dirs).ui_mode, UiMode::Chat);
        let _ = std::fs::remove_dir_all(dirs.config.parent().expect("a root"));
    }
}
