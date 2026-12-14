// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! The step pipeline: one job, from a link to an exported video and its
//! caption (spec section 5.3).
//!
//! Each [`Step`] leaves its marker file in `<project>/batch/`, written
//! through a `.part` file and a rename, so a marker is there only once its
//! step is whole. A run skips every step whose marker exists, which is how
//! a stopped or crashed job resumes. `cancel` is looked at between steps
//! and handed to every long call inside one.
//!
//! What a person must look at is gathered at the end from what the steps
//! kept: foreign currency in the script, lines that do not fit, covers
//! that cannot be placed and text still showing after the checks. A job
//! with any of those ends [`JobState::NeedsReview`], never `Done`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use concat_api::{Api, ExportSpec, JobState as ApiJobState, Reply, Request, Response};
use concat_core::{Halt, Rational};
use concat_host::session::EditorView;
use concat_media::{DecodeOptions, Decoder, FrameSource, SeekableSource};
use concat_project::Command;
use concat_project::model::VideoSettings;
use concat_speech::elevenlabs::{self, Voice};
use concat_speech::isolate::{self, Stems};
use concat_speech::tts::ReadError;
use regex::Regex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::adsafe;
use crate::ai::{Ai, AiFile};
use crate::analysis::{self, Analysis, ScreenText, TextKind};
use crate::cover::{self, Cover};
use crate::cover_fit;
use crate::download::{self, DownloadError};
use crate::edges;
use crate::fit::{self, Fit, Slot};
use crate::gemini::GeminiError;
use crate::job::{JobSpec, JobState, Progress, Source, Step};
use crate::lang::LanguageProfile;
use crate::prompts;
use crate::scene;
use crate::script::{self, Script};
use crate::wav;

/// What a job runs with.
pub struct Env {
    /// The editing API the project is built and exported through.
    pub api: Api,
    /// The AI that reads the video and writes: Antigravity, the Gemini API,
    /// or the first with the second behind it.
    pub ai: Box<dyn Ai>,
    /// The output language.
    pub profile: LanguageProfile,
    /// PAO's config folder, where the prompts live.
    pub config_dir: PathBuf,
    /// yt-dlp, when known; otherwise it is looked for.
    pub ytdlp: Option<PathBuf>,
    /// The user's Facebook `cookies.txt`.
    pub cookies: Option<PathBuf>,
    /// Set to stop the job.
    pub cancel: Arc<AtomicBool>,
}

/// The steps, in order.
const STEPS: [Step; 9] = [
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

/// Share of a leftover's time inside a cover in its slot above which it is
/// that cover's text peeking out rather than text no cover is on.
const SAME_COVER_SHARE: f64 = 0.5;
/// Two captions whose boxes overlap by more than this share of the smaller
/// one sit in one caption slot: one ends before the next starts, and they
/// share a colour.
const SLOT_OVERLAP: f64 = 0.3;
/// The least area ratio, smaller over larger, at which a box that is not a
/// caption shares a caption's slot: a sticker inside a long caption's plate
/// is not the next caption.
const SLOT_SIZE: f64 = 0.4;
/// Plates in one slot whose edges are all this close, in per-mille, are
/// one plate: both covers take the box around the two.
const SNAP: u16 = 20;
/// How much a cover grows when text still peeks out of it.
const GROW_LEFTOVER: f64 = 0.12;
/// A box over this much of the frame, in per-mille squared, cannot be
/// covered without hiding the picture (spec section 5.7).
const MAX_COVER_AREA: u32 = 500_000;
/// Width of the draft the check exports.
const DRAFT_WIDTH: u32 = 720;
/// Width every export has (spec global constraints).
const OUTPUT_WIDTH: u32 = 1080;
/// Width the caption-edge search decodes frames at.
const SCAN_WIDTH: u32 = 240;
/// Frames the caption-edge search keeps decoded.
const SCAN_CACHE: usize = 240;
/// Review notes produced while placing covers.
const GROW_NOTE: &str = "ô chữ đã nới cho vừa chữ mới";
const NO_ROOM_NOTE: &str = "ô chữ không đủ chỗ để nới";
const UNMEASURED_NOTE: &str = "không đo được cỡ chữ trong ô";
/// The voice may end this many seconds before the video without a note.
const VOICE_GAP: f64 = 1.5;
/// Width the scene-cut search decodes frames at.
const CUT_WIDTH: u32 = 64;
/// Plate luminance (0..255) over which the new words are dark.
const LIGHT_PLATE: f64 = 150.0;
/// The editor's files in a project folder that an earlier build left: the
/// document and the copy kept as it was opened. Build removes them so it
/// always starts from a new project (see [`Job::create_project`]).
const PROJECT_FILES: [&str; 2] = ["concat.json", "concat.opened.json"];

/// Why a step did not finish.
#[derive(Debug)]
enum Stop {
    /// The user cancelled.
    Cancelled,
    /// The link could not be downloaded.
    NeedsSource,
    /// Anything else, for the person.
    Failed(String),
}

impl From<String> for Stop {
    fn from(message: String) -> Self {
        Stop::Failed(message)
    }
}

impl From<GeminiError> for Stop {
    fn from(error: GeminiError) -> Self {
        Stop::Failed(error.to_string())
    }
}

type Done = Result<(), Stop>;

/// Runs `spec` to its end, or to the first step that cannot finish,
/// reporting progress as it goes.
pub fn run(spec: &JobSpec, env: &mut Env, report: &mut dyn FnMut(Progress)) -> JobState {
    let state = run_steps(spec, env, report);
    // Uploads and scratch copies are the job's alone.
    env.ai.finish();
    state
}

fn run_steps(spec: &JobSpec, env: &mut Env, report: &mut dyn FnMut(Progress)) -> JobState {
    let batch = spec.project_dir.join("batch");
    if let Err(e) = std::fs::create_dir_all(&batch) {
        return JobState::Failed(format!("{}: {e}", batch.display()));
    }
    let mut job = Job {
        spec,
        env,
        report,
        batch,
    };
    let mut review = Vec::new();
    for step in STEPS {
        if job.cancelled() {
            return JobState::Cancelled;
        }
        if job.is_done(step) {
            log::info!("job {}: {step:?} was done before", spec.id);
            job.tell(step, 1.0, "done earlier");
        } else {
            log::info!("job {}: {step:?}", spec.id);
            job.tell(step, 0.0, "starting");
            let began = Instant::now();
            let done = job.step(step);
            log::info!(
                "job {}: {step:?} took {:.1} s",
                spec.id,
                began.elapsed().as_secs_f64()
            );
            match done {
                Ok(()) => job.tell(step, 1.0, "done"),
                Err(stop) => {
                    let state = match stop {
                        _ if job.cancelled() => JobState::Cancelled,
                        Stop::Cancelled => JobState::Cancelled,
                        Stop::NeedsSource => JobState::NeedsSource,
                        Stop::Failed(message) => JobState::Failed(message),
                    };
                    log::warn!("job {} stopped at {step:?}: {state:?}", spec.id);
                    return state;
                }
            }
        }
        if step == Step::Script {
            match (job.analysis(), job.script()) {
                (Ok(a), Ok(s)) => {
                    review.extend(currency_review(&a, &s));
                    if spec.ad_safe {
                        review.extend(adsafe_script_review(&a, &s));
                    }
                }
                (Err(e), _) | (_, Err(e)) => return JobState::Failed(e),
            }
        }
        if step == Step::Caption
            && spec.ad_safe
            && let (Ok(a), Ok(cap)) = (
                job.analysis(),
                std::fs::read_to_string(job.file(Step::Caption.file())),
            )
        {
            for line in adsafe::offending_lines(&cap, &[&a.product]) {
                review.push(adsafe::review_note(&line));
            }
        }
    }
    let review = merge_reviews(
        review,
        job.kept_review(Step::Voice),
        job.kept_review(Step::Build),
        job.kept_review_file(Step::Verify),
    );
    if review.is_empty() {
        JobState::Done
    } else {
        JobState::NeedsReview(review)
    }
}

fn is_grow_note(note: &str) -> bool {
    note.ends_with(GROW_NOTE)
}

fn is_placement_note(note: &str) -> bool {
    note.ends_with(GROW_NOTE) || note.ends_with(NO_ROOM_NOTE) || note.ends_with(UNMEASURED_NOTE)
}

/// Combines step review notes: when `verify` re-placed the covers, its
/// placement notes supersede `build`'s; duplicate grow notes are dropped
/// while distinct leftover (and other) notes are all kept.
fn merge_reviews(
    mut review: Vec<String>,
    voice: Vec<String>,
    mut build: Vec<String>,
    verify: ReviewFile,
) -> Vec<String> {
    if verify.replaced_covers {
        build.retain(|note| !is_placement_note(note));
    }
    review.extend(voice);
    review.extend(build);
    review.extend(verify.review);
    let mut seen_grow = std::collections::HashSet::new();
    review.retain(|note| !is_grow_note(note) || seen_grow.insert(note.clone()));
    review
}

/// One run of one job.
struct Job<'a> {
    spec: &'a JobSpec,
    env: &'a mut Env,
    report: &'a mut dyn FnMut(Progress),
    batch: PathBuf,
}

/// What `vo.json` holds.
#[derive(Debug, Default, Serialize, Deserialize)]
struct VoiceFile {
    /// One per voice segment; with a single take, the take alone.
    lines: Vec<PlacedLine>,
    /// Lines that did not fit.
    review: Vec<String>,
    /// With a single take: where each segment's line starts inside it,
    /// as timeline seconds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    marks: Vec<LineMark>,
}

/// Where one line of a single take starts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct LineMark {
    /// Index into the analysis' voice.
    seg: usize,
    /// Timeline second the line starts at.
    start: f64,
    /// What it says.
    text: String,
}

/// One spoken line, read and fitted.
#[derive(Debug, Serialize, Deserialize)]
struct PlacedLine {
    /// Index into the analysis' voice.
    seg: usize,
    /// Timeline second it starts at.
    start: f64,
    /// Its file, under `batch/`.
    file: String,
    /// What it says, after any rewrite.
    text: String,
}

/// What `build.done` and `verify.json` hold.
#[derive(Debug, Default, Serialize, Deserialize)]
struct ReviewFile {
    review: Vec<String>,
    /// Whether `verify` re-placed the covers (so its placement notes
    /// supersede `build`'s).
    #[serde(default)]
    replaced_covers: bool,
}

/// What `covers.json` holds: the covers on the timeline and their clips.
#[derive(Debug, Default, Serialize, Deserialize)]
struct CoverFile {
    covers: Vec<CoverEntry>,
    clips: Vec<String>,
}

fn default_caption_kind() -> TextKind {
    TextKind::Caption
}

/// A [`Cover`] as stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct CoverEntry {
    start: f64,
    end: f64,
    box_permille: [u16; 4],
    bg: String,
    fg: String,
    text: String,
    text_original: String,
    #[serde(default = "default_caption_kind")]
    kind: TextKind,
}

impl From<&CoverEntry> for Cover {
    fn from(c: &CoverEntry) -> Cover {
        Cover {
            start: c.start,
            end: c.end,
            box_permille: c.box_permille,
            bg: c.bg.clone(),
            fg: c.fg.clone(),
            text: c.text.clone(),
            text_original: c.text_original.clone(),
        }
    }
}

/// The source video as the build needs it.
struct SourceInfo {
    width: u32,
    height: u32,
    rate_num: i64,
    rate_den: i64,
    duration: f64,
}

impl SourceInfo {
    fn fps(&self) -> f64 {
        self.rate_num as f64 / self.rate_den.max(1) as f64
    }
}

impl Job<'_> {
    fn cancelled(&self) -> bool {
        self.env.cancel.load(Ordering::Relaxed)
    }

    fn tell(&mut self, step: Step, fraction: f32, message: &str) {
        (self.report)(Progress {
            step,
            fraction: fraction_of(fraction),
            message: message.to_owned(),
        });
    }

    fn file(&self, name: &str) -> PathBuf {
        self.batch.join(name)
    }

    fn is_done(&self, step: Step) -> bool {
        self.file(step.file()).is_file()
    }

    /// The project folder, as the API names it.
    fn project(&self) -> String {
        self.spec.project_dir.to_string_lossy().into_owned()
    }

    /// The name exports are named after.
    fn name(&self) -> String {
        self.spec
            .project_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.spec.id.clone())
    }

    fn analysis(&self) -> Result<Analysis, String> {
        read_json(&self.file(Step::Analyze.file()))
    }

    fn script(&self) -> Result<Script, String> {
        read_json(&self.file(Step::Script.file()))
    }

    /// The review list a finished step kept; a file that cannot be read
    /// is logged and counts as none.
    fn kept_review(&self, step: Step) -> Vec<String> {
        let path = self.file(step.file());
        let read = match step {
            Step::Voice => read_json::<VoiceFile>(&path).map(|f| f.review),
            _ => read_json::<ReviewFile>(&path).map(|f| f.review),
        };
        read.unwrap_or_else(|e| {
            log::warn!("no review list in {}: {e}", path.display());
            Vec::new()
        })
    }

    /// The full [`ReviewFile`] a finished step kept; a file that cannot be
    /// read is logged and counts as empty.
    fn kept_review_file(&self, step: Step) -> ReviewFile {
        let path = self.file(step.file());
        read_json(&path).unwrap_or_else(|e| {
            log::warn!("no review list in {}: {e}", path.display());
            ReviewFile::default()
        })
    }

    fn step(&mut self, step: Step) -> Done {
        match step {
            Step::Download => self.download(),
            Step::Analyze => self.analyze(),
            Step::Script => self.write_script(),
            Step::Isolate => self.isolate(),
            Step::Voice => self.voice(),
            Step::Build => self.build(),
            Step::Verify => self.verify(),
            Step::Export => self.export(),
            Step::Caption => self.caption(),
        }
    }

    /// The prompt `name` with `vars` filled in.
    fn prompt(&self, name: &str, vars: &[(&str, &str)]) -> String {
        prompts::fill(&prompts::load(&self.env.config_dir, name), vars)
    }

    fn download(&mut self) -> Done {
        let out = self.file(Step::Download.file());
        match &self.spec.source {
            Source::File(path) => {
                let part = part_of(&out);
                std::fs::copy(path, &part).map_err(|e| format!("{}: {e}", path.display()))?;
                std::fs::rename(&part, &out).map_err(|e| format!("{}: {e}", out.display()))?;
                Ok(())
            }
            Source::Url(link) => {
                let program = self
                    .env
                    .ytdlp
                    .clone()
                    .or_else(download::ytdlp_program)
                    .ok_or("yt-dlp was not found beside PAO or on PATH".to_owned())?;
                let cookies = self.env.cookies.clone();
                let cancel = Arc::clone(&self.env.cancel);
                let report = &mut *self.report;
                let mut progress = |f: f32| {
                    report(Progress {
                        step: Step::Download,
                        fraction: fraction_of(f),
                        message: "downloading".into(),
                    })
                };
                download::ytdlp(
                    &program,
                    link,
                    cookies.as_deref(),
                    &out,
                    &cancel,
                    &mut progress,
                )
                .map_err(|e| match e {
                    DownloadError::NeedsSource(why) => {
                        log::warn!("the link needs its page source: {why}");
                        Stop::NeedsSource
                    }
                    DownloadError::Cancelled => Stop::Cancelled,
                    DownloadError::Other(why) => Stop::Failed(format!("download failed: {why}")),
                })
            }
        }
    }

    /// Makes `file` ready for the AI (an upload, or a copy beside
    /// Antigravity); a cancel during or after is a cancel.
    fn upload(&mut self, file: &Path) -> Result<AiFile, Stop> {
        let env = &mut *self.env;
        let uploaded = env.ai.prepare(file, "video/mp4", &env.cancel);
        if self.cancelled() {
            return Err(Stop::Cancelled);
        }
        Ok(uploaded?)
    }

    /// Asks the AI for JSON shaped by `schema`; a cancel during is a cancel.
    fn ask_json(
        &mut self,
        prompt: &str,
        files: &[AiFile],
        schema: &serde_json::Value,
    ) -> Result<serde_json::Value, Stop> {
        let env = &mut *self.env;
        let reply = env.ai.generate_json(prompt, files, schema, &env.cancel);
        if self.cancelled() {
            return Err(Stop::Cancelled);
        }
        Ok(reply?)
    }

    /// Asks the AI for JSON from a prompt that reads no file, on the
    /// backend's fast model; a cancel during is a cancel.
    fn ask_json_fast(
        &mut self,
        prompt: &str,
        schema: &serde_json::Value,
    ) -> Result<serde_json::Value, Stop> {
        let env = &mut *self.env;
        let reply = env.ai.generate_json_fast(prompt, schema, &env.cancel);
        if self.cancelled() {
            return Err(Stop::Cancelled);
        }
        Ok(reply?)
    }

    fn analyze(&mut self) -> Done {
        let source = self.file(Step::Download.file());
        let ai = self.env.ai.name().to_owned();
        self.tell(Step::Analyze, 0.1, &format!("sending the video to {ai}"));
        let began = Instant::now();
        let video = self.upload(&source)?;
        log::info!(
            "analyze: the video was handed to {ai} in {:.1} s",
            began.elapsed().as_secs_f64()
        );
        // The backend may have changed on the way (quota, sign-in).
        let ai = self.env.ai.name().to_owned();
        self.tell(Step::Analyze, 0.4, &format!("{ai} is reading the video"));
        let prompt = self.prompt(
            "analyze",
            &[("text_language", &self.env.profile.gemini_text_language)],
        );
        let schema = analysis::schema();
        let began = Instant::now();
        let reply = self.ask_json(&prompt, std::slice::from_ref(&video), &schema)?;
        log::info!(
            "analyze: {ai} read the video in {:.1} s",
            began.elapsed().as_secs_f64()
        );
        let duration = probe(&source)?.duration;
        let analysis = analysis::parse(reply, duration)?;
        log::info!(
            "analyze: {} voice segment(s), {} text(s) ({} to cover)",
            analysis.voice.len(),
            analysis.texts.len(),
            analysis.texts.iter().filter(|t| !t.keep).count()
        );
        write_json(&self.file(Step::Analyze.file()), &analysis)
    }

    fn write_script(&mut self) -> Done {
        let mut analysis = self.analysis()?;
        let shown = serde_json::to_string_pretty(&analysis).map_err(|e| e.to_string())?;
        let seconds = script::segment_seconds(&analysis);
        let resolved = self
            .env
            .profile
            .resolve_voice(self.spec.voice.as_deref(), self.spec.gender);
        let profile = &self.env.profile;
        let prompt_name = if self.spec.ad_safe {
            "script-adsafe"
        } else {
            "script"
        };
        let prompt = self.prompt(
            prompt_name,
            &[
                ("voice_language", &resolved.voice_language),
                ("text_language", &profile.gemini_text_language),
                ("seconds", &seconds),
                ("analysis", &shown),
            ],
        );
        let schema = script::schema();
        let reply = self.ask_json_fast(&prompt, &schema)?;
        let before_keeps: Vec<bool> = analysis.texts.iter().map(|t| t.keep).collect();
        let script = if self.spec.ad_safe {
            let first = script::parse_ad_safe(reply, &mut analysis)?;
            let bad = adsafe_script_offenders(&analysis, &first);
            if bad.is_empty() {
                first
            } else {
                log::warn!(
                    "ad-safe: {} offending line(s) in Script; retrying once",
                    bad.len()
                );
                let retry_prompt = format!(
                    "{prompt}\n\n## Correction required\nYour previous answer broke Facebook ad policy in these lines:\n{}\nRewrite those lines to be 100% policy-safe while keeping every other line compliant.",
                    bad.join("\n")
                );
                let mut retry_analysis = self.analysis()?;
                match self.ask_json_fast(&retry_prompt, &schema).and_then(|r| {
                    script::parse_ad_safe(r, &mut retry_analysis).map_err(Stop::Failed)
                }) {
                    Ok(fixed) => {
                        analysis = retry_analysis;
                        fixed
                    }
                    Err(e) => {
                        log::warn!("ad-safe: Script retry failed ({e:?}); keeping first answer");
                        first
                    }
                }
            }
        } else {
            script::parse(reply, &analysis)?
        };
        if self.spec.ad_safe && analysis.texts.iter().map(|t| t.keep).ne(before_keeps) {
            write_json(&self.file(Step::Analyze.file()), &analysis)?;
        }
        write_json(&self.file(Step::Script.file()), &script)
    }

    fn isolate(&mut self) -> Done {
        let source = self.file(Step::Download.file());
        let stems = Stems {
            voice: self.file("voice.wav"),
            rest: self.file(Step::Isolate.file()),
        };
        let cancel = Arc::clone(&self.env.cancel);
        let fraction = AtomicU32::new(0);
        let report = &mut *self.report;
        let result = std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut progress = |f: f32| fraction.store(f.to_bits(), Ordering::Relaxed);
                isolate::isolate(
                    &source,
                    None,
                    &stems,
                    isolate::workers_for(None),
                    &cancel,
                    &mut progress,
                )
            });
            while !worker.is_finished() {
                std::thread::sleep(Duration::from_millis(250));
                report(Progress {
                    step: Step::Isolate,
                    fraction: fraction_of(f32::from_bits(fraction.load(Ordering::Relaxed))),
                    message: "separating the music from the voice".into(),
                });
            }
            worker
                .join()
                .unwrap_or_else(|_| Err(Halt::Failed("the voice splitter crashed".into())))
        });
        result.map_err(|halt| match halt {
            Halt::Cancelled => Stop::Cancelled,
            Halt::Failed(why) => Stop::Failed(format!("separating the voice failed: {why}")),
        })
    }

    fn voice(&mut self) -> Done {
        let profile = &self.env.profile;
        let resolved = profile.resolve_voice(self.spec.voice.as_deref(), self.spec.gender);
        let voice_id = resolved.voice_id;
        let which = resolved.field_name;
        if voice_id.trim().is_empty() || voice_id.starts_with("TODO") {
            return Err(Stop::Failed(format!(
                "the {} language has no ElevenLabs voice yet: set {which} in batch-languages.json",
                profile.id
            )));
        }
        let language = resolved.elevenlabs_language_code;
        let model = profile.elevenlabs_model.clone();
        let mut analysis = self.analysis()?;
        let script = self.script()?;
        let duration = probe(&self.file(Step::Download.file()))?.duration;
        self.time_voice_by_ear(&mut analysis, duration);
        std::fs::create_dir_all(self.file("vo")).map_err(|e| e.to_string())?;
        let count = analysis.voice.len();
        let mut texts = Vec::with_capacity(count);
        let mut slots = Vec::with_capacity(count);
        for (i, seg) in analysis.voice.iter().enumerate() {
            let text = script
                .voice
                .iter()
                .find(|l| l.seg == i)
                .map(|l| l.text.clone())
                .ok_or(format!("the script has no line for segment {i}"))?;
            let next = analysis.voice.get(i + 1).map_or(duration, |n| n.start);
            texts.push(text);
            slots.push(Slot {
                start: seg.start,
                end: seg.end,
                room_after: (next - seg.end).max(0.0),
            });
        }
        let voice = Voice {
            voice_id: &voice_id,
            language_code: &language,
            model_id: &model,
        };
        if self.spec.voice_single_take {
            if let Some(out) = self.single_take(&voice, &texts, &slots, duration)? {
                return write_json(&self.file(Step::Voice.file()), &out);
            }
            log::info!("voice: the single take does not fit; reading line by line");
        }
        let fitted = fit_lines(
            &mut JobLines {
                job: &mut *self,
                voice,
                analysis: &analysis,
                read: 0,
                count,
                retrying: None,
            },
            texts,
            &slots,
        )?;
        let mut out = VoiceFile::default();
        // Where the line placed last ends: a line that does not fit may
        // reach back to it, never over it unless the video ends first.
        let mut prev_end = 0.0_f64;
        for (i, (line, slot)) in fitted.into_iter().zip(&slots).enumerate() {
            let spoken = line.samples.len() as f64 / f64::from(elevenlabs::SAMPLE_RATE);
            let next = analysis.voice.get(i + 1).map_or(duration, |n| n.start);
            let start = if line.too_long {
                // The line as it is beats no video: a person looks at it.
                out.review
                    .push(format!("{} line does not fit", mmss(slot.start)));
                review_start(slot, spoken, prev_end, next, duration)
            } else {
                slot.start
            };
            prev_end = start + spoken;
            let file = format!("vo/{i}.wav");
            write_file(
                &self.file(&file),
                &wav_bytes(&line.samples, elevenlabs::SAMPLE_RATE),
            )?;
            out.lines.push(PlacedLine {
                seg: i,
                start,
                file,
                text: line.text,
            });
        }
        out.review.extend(voice_gap_note(prev_end, duration));
        write_json(&self.file(Step::Voice.file()), &out)
    }

    /// Every line of `texts` read in one ElevenLabs call, so the accent
    /// stays the same throughout, with each line's start found at the
    /// pauses between them ([`wav::line_spans`]): the take as `vo/0.wav`
    /// and a [`VoiceFile`] whose marks say where each line starts. `None`
    /// when the lines cannot be told apart, or the take neither fits the
    /// lines' windows nor ends inside the video ([`take_start`]).
    fn single_take(
        &mut self,
        voice: &Voice,
        texts: &[String],
        slots: &[Slot],
        duration: f64,
    ) -> Result<Option<VoiceFile>, Stop> {
        if texts.is_empty() {
            return Ok(None);
        }
        let lines: Vec<String> = texts.iter().map(|t| sentence(t)).collect();
        let joined = lines.join("\n\n");
        self.tell(Step::Voice, 0.1, "reading every line in one take");
        let mut samples = self.speak(&joined, voice, 1.0)?;
        let rate = elevenlabs::SAMPLE_RATE;
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let Some(spans) = wav::line_spans(&samples, rate, &refs) else {
            log::info!(
                "voice: the single take's {} line(s) could not be told apart at its pauses",
                lines.len()
            );
            return Ok(None);
        };
        let Some(start) = take_start(&spans, slots, duration) else {
            return Ok(None);
        };
        // Nothing of the take runs past the video.
        let room = ((duration - start).max(0.0) * f64::from(rate)) as usize;
        samples.truncate(room);
        let file = "vo/0.wav".to_owned();
        write_file(&self.file(&file), &wav_bytes(&samples, rate))?;
        let marks: Vec<LineMark> = spans
            .iter()
            .zip(lines)
            .enumerate()
            .map(|(seg, (span, text))| LineMark {
                seg,
                start: start + span.0,
                text,
            })
            .collect();
        log::info!(
            "voice: one take of {:.1} s at {start:.2} s for {} line(s)",
            samples.len() as f64 / f64::from(rate),
            marks.len()
        );
        let spoken_end = spans.last().map_or(start, |s| start + s.1).min(duration);
        Ok(Some(VoiceFile {
            lines: vec![PlacedLine {
                seg: 0,
                start,
                file,
                text: joined,
            }],
            review: voice_gap_note(spoken_end, duration).into_iter().collect(),
            marks,
        }))
    }

    /// Sets the AI's voice times on the speech the separated voice stem
    /// (Isolate's `voice.wav`) really holds: the model reads a video about
    /// once a second, and its times can be a second off (see
    /// [`wav::align_voice`]). Without a readable stem the times stand.
    fn time_voice_by_ear(&self, analysis: &mut Analysis, duration: f64) {
        let stem = self.file("voice.wav");
        let Some((samples, rate)) = std::fs::read(&stem)
            .ok()
            .and_then(|b| wav::mono_samples(&b))
        else {
            log::info!("voice: no readable voice stem; the AI's times stand");
            return;
        };
        let spans = wav::speech_spans(&samples, rate);
        let given: Vec<(f64, f64)> = analysis.voice.iter().map(|s| (s.start, s.end)).collect();
        let heard = wav::align_voice(&given, &spans, duration);
        let moved = given
            .iter()
            .zip(&heard)
            .map(|(g, h)| (g.0 - h.0).abs())
            .fold(0.0_f64, f64::max);
        log::info!(
            "voice: {} segment(s) set on {} stretch(es) of speech, starts moved up to {moved:.2} s",
            heard.len(),
            spans.len()
        );
        for (seg, (start, end)) in analysis.voice.iter_mut().zip(heard) {
            seg.start = start;
            seg.end = end;
        }
    }

    fn speak(&self, text: &str, voice: &Voice, speed: f32) -> Result<Vec<f32>, Stop> {
        elevenlabs::speak_voice(
            elevenlabs::ENDPOINT,
            text,
            voice,
            speed,
            &self.env.cancel,
            &mut |_| {},
        )
        .map_err(|e| match e {
            ReadError::Cancelled => Stop::Cancelled,
            other => Stop::Failed(format!("ElevenLabs: {other}")),
        })
    }

    /// The segments of `long`, each with the seconds it must be said in,
    /// written again shorter in one question on the fast model: the new
    /// lines, by segment.
    fn rewrite_all(
        &mut self,
        analysis: &Analysis,
        long: &[(usize, f64)],
    ) -> Result<Vec<(usize, String)>, Stop> {
        let mut some = analysis.clone();
        some.voice = long
            .iter()
            .map(|&(seg, _)| {
                analysis
                    .voice
                    .get(seg)
                    .cloned()
                    .ok_or(format!("no voice segment {seg}"))
            })
            .collect::<Result<_, _>>()?;
        some.texts.clear();
        let shown = serde_json::to_string_pretty(&some).map_err(|e| e.to_string())?;
        // The segments asked about are segments 0, 1, ... of `some`.
        let seconds = long
            .iter()
            .enumerate()
            .map(|(n, &(_, s))| format!("seg {n}: {s:.1} s"))
            .collect::<Vec<_>>()
            .join("\n");
        let resolved = self
            .env
            .profile
            .resolve_voice(self.spec.voice.as_deref(), self.spec.gender);
        let profile = &self.env.profile;
        let prompt_name = if self.spec.ad_safe {
            "script-adsafe"
        } else {
            "script"
        };
        let prompt = self.prompt(
            prompt_name,
            &[
                ("voice_language", &resolved.voice_language),
                ("text_language", &profile.gemini_text_language),
                ("seconds", &seconds),
                ("analysis", &shown),
            ],
        );
        let schema = script::schema();
        let reply = self.ask_json_fast(&prompt, &schema)?;
        let kept = parse_rewrites(&reply, long)?;
        log::info!(
            "{} of {} segment(s) rewritten shorter in one question",
            kept.len(),
            long.len()
        );
        Ok(kept)
    }

    fn build(&mut self) -> Done {
        let source = self.file(Step::Download.file());
        let info = probe(&source)?;
        let (width, height) = output_size(info.width, info.height);
        let project = self.project();
        let video = VideoSettings {
            width,
            height,
            rate_num: info.rate_num,
            rate_den: info.rate_den,
            ..VideoSettings::default()
        };
        self.create_project(video)?;
        self.tell(Step::Build, 0.1, "placing the video and music");
        let music = self.file(Step::Isolate.file());
        fit_music(&music, info.duration)?;
        let voices: VoiceFile = read_json(&self.file(Step::Voice.file()))?;
        let api = &mut self.env.api;
        let video_media = import(api, &project, &source)?;
        let video_clip = add_clip(api, &project, &video_media, 0.0)?;
        // The old voice goes: its sound is detached, then removed.
        let view = apply(
            api,
            &project,
            Command::DetachAudio {
                clip_id: video_clip.clone(),
            },
        )?;
        let detached: Vec<String> = view
            .project
            .active()
            .clips
            .iter()
            .filter(|c| c.detached_from.as_deref() == Some(video_clip.as_str()))
            .map(|c| c.id.clone())
            .collect();
        if !detached.is_empty() {
            apply(
                api,
                &project,
                Command::RemoveClips {
                    clip_ids: detached,
                    ripple: false,
                },
            )?;
        }
        let music_media = import(api, &project, &music)?;
        let music_clip = add_clip(api, &project, &music_media, 0.0)?;
        for line in &voices.lines {
            let media = import(api, &project, &self.batch.join(&line.file))?;
            add_clip(api, &project, &media, line.start)?;
        }
        let mut duck_review = None;
        if !voices.lines.is_empty() {
            let duck = Request::ClipsAutoDuck {
                path: project.clone(),
                clip_id: music_clip,
                level: None,
                attack: None,
                release: None,
            };
            if let Err(e) = call(api, duck) {
                log::warn!("the music was not ducked under the voice: {e}");
                duck_review = Some("00:00 không giảm được nhạc nền".to_owned());
            }
        }
        self.tell(Step::Build, 0.4, "finding where the old text shows");
        let analysis = self.analysis()?;
        let script = self.script()?;
        let mut frames = FrameReader::open(&source, &info);
        let mut review: Vec<String> = duck_review.into_iter().collect();
        let cancel = &*self.env.cancel;
        let cuts = scene_cuts(&source, &info, cancel);
        let mut covers = covers_for(
            &analysis,
            &script,
            &info,
            &cuts,
            &mut |t| frame_unless_cancelled(&mut frames, cancel, t),
            cancel,
            &mut review,
        )?;
        close_slot_gaps(&mut covers);
        self.tell(Step::Build, 0.8, "covering the old text");
        let (clips, grown) = place_covers(&mut self.env.api, &project, &covers, (width, height))?;
        review.extend(grown);
        save(&mut self.env.api, &project)?;
        write_json(&self.file("covers.json"), &CoverFile { covers, clips })?;
        write_json(
            &self.file(Step::Build.file()),
            &ReviewFile {
                review,
                replaced_covers: false,
            },
        )
    }

    /// Creates the project afresh. What an earlier build left in the folder
    /// goes first ([`PROJECT_FILES`]): a rerun from the Voice step writes
    /// new voice files under the same `batch/vo/N.wav` paths, and a bin
    /// that already holds a path keeps the length it was probed at, which
    /// cut every new line to the old one's length. A project that still
    /// cannot be created is opened and its timeline emptied.
    fn create_project(&mut self, video: VideoSettings) -> Done {
        let dir = &self.spec.project_dir;
        let location = dir
            .parent()
            .ok_or(format!("{} has no parent folder", dir.display()))?
            .to_string_lossy()
            .into_owned();
        let name = self.name();
        let project = self.project();
        let api = &mut self.env.api;
        // A session this API still holds on the folder goes, unsaved, so
        // nothing of the old project is written back over the new one. Not
        // open is the usual answer and nothing to stop for.
        let _ = call(
            api,
            Request::ProjectClose {
                path: project.clone(),
                save: false,
            },
        );
        for stale in PROJECT_FILES {
            let path = dir.join(stale);
            match std::fs::remove_file(&path) {
                Ok(()) => log::info!("removed {} an earlier build left", path.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(Stop::Failed(format!("{}: {e}", path.display()))),
            }
        }
        let create = Request::ProjectCreate {
            location,
            name,
            video: Some(video),
        };
        let Err(refused) = call(api, create) else {
            return Ok(());
        };
        log::info!("the project could not be made afresh ({refused}); reopening it");
        let view = view_of(call(
            api,
            Request::ProjectOpen {
                path: project.clone(),
            },
        )?)?;
        let clip_ids: Vec<String> = view
            .project
            .active()
            .clips
            .iter()
            .map(|c| c.id.clone())
            .collect();
        if !clip_ids.is_empty() {
            apply(
                api,
                &project,
                Command::RemoveClips {
                    clip_ids,
                    ripple: false,
                },
            )?;
        }
        call(
            api,
            Request::ProjectSetVideo {
                path: project,
                video,
            },
        )?;
        Ok(())
    }

    /// Opens the project when an earlier run built it.
    fn open_project(&mut self) -> Done {
        let path = self.project();
        call(&mut self.env.api, Request::ProjectOpen { path })?;
        Ok(())
    }

    fn verify(&mut self) -> Done {
        if !self.spec.verify {
            // The re-check is off: no draft and no question. The build's own
            // review notes, kept in build.done, are the whole review.
            log::info!(
                "job {}: the AI re-check is off; the build's review stands",
                self.spec.id
            );
            return write_json(&self.file(Step::Verify.file()), &ReviewFile::default());
        }
        self.open_project()?;
        let source = self.file(Step::Download.file());
        let info = probe(&source)?;
        let size = output_size(info.width, info.height);
        let project = self.project();
        let covers_path = self.file("covers.json");
        let mut kept: CoverFile = read_json(&covers_path)?;
        let analysis = self.analysis()?;
        let script = self.script()?;
        let mut frames = FrameReader::open(&source, &info);
        let draft = self.file("draft.mp4");
        let draft_height = even(f64::from(DRAFT_WIDTH) * f64::from(size.1) / f64::from(size.0));
        let mut review = Vec::new();
        // What the placing said of covers that had to grow or had no room.
        let mut grown_notes = Vec::new();
        let mut replaced_covers = false;
        // Up to two rounds: export a fast draft, ask the AI what old text is
        // still visible, grow/add covers to hide it, and re-check once if
        // anything had to be fixed.
        for round in 0..2 {
            let base = if round == 0 { 0.0 } else { 0.5 };
            self.tell(Step::Verify, base, "exporting a draft to check");
            let _ = std::fs::remove_file(&draft);
            let spec = ExportSpec {
                output: draft.to_string_lossy().into_owned(),
                width: Some(DRAFT_WIDTH),
                height: Some(draft_height),
                codec: Some("h264".into()),
                preset: Some("veryfast".into()),
                crf: Some(28),
                ..ExportSpec::default()
            };
            let began = Instant::now();
            self.export_and_wait(spec, Step::Verify)?;
            log::info!(
                "verify round {round}: draft exported in {:.1} s",
                began.elapsed().as_secs_f64()
            );
            let ai = self.env.ai.name().to_owned();
            self.tell(
                Step::Verify,
                base + 0.25,
                &format!("asking {ai} what old text is left"),
            );
            let video = self.upload(&draft)?;
            let prompt = self.prompt(
                "verify",
                &[("text_language", &self.env.profile.gemini_text_language)],
            );
            let schema = analysis::texts_schema();
            let began = Instant::now();
            let reply = self.ask_json(&prompt, std::slice::from_ref(&video), &schema)?;
            log::info!(
                "verify round {round}: {ai} answered in {:.1} s",
                began.elapsed().as_secs_f64()
            );
            let leftovers = leftovers(analysis::parse(reply, info.duration)?, round);
            if leftovers.is_empty() {
                log::info!("no old text left after verify round {round}");
                break;
            }
            log::info!("{} leftover text(s) in round {round}", leftovers.len());
            let began = Instant::now();
            let placed_before = kept.covers.len();
            let mut grown = std::collections::BTreeSet::new();
            for fix in plan_fixes(&kept.covers, &leftovers) {
                match fix {
                    Fix::Grow(i) => {
                        if grown.insert(i) {
                            let c = &mut kept.covers[i];
                            c.box_permille = grow(c.box_permille, GROW_LEFTOVER);
                        }
                    }
                    Fix::Add(t) => {
                        if area(t.box_permille) > MAX_COVER_AREA {
                            review.push(format!("{} chữ phủ quá nửa khung", mmss(t.start)));
                            continue;
                        }
                        let words = words_for(&t, &analysis, &script);
                        let cancel = &*self.env.cancel;
                        let mut frame = |s| frame_unless_cancelled(&mut frames, cancel, s);
                        let placed: Vec<ScreenText> =
                            kept.covers.iter().enumerate().map(text_of).collect();
                        let known = colours_near(&t, placed.iter());
                        let t = locate_text(&mut frame, &t, &known);
                        let (lower, upper) = added_bounds(&t, &placed, &leftovers, info.duration);
                        let (start, end) = refine_text(&mut frame, info.fps(), &t, lower, upper);
                        if self.cancelled() {
                            return Err(Stop::Cancelled);
                        }
                        if end - start < 0.5 / info.fps() {
                            // No room between the covers already in its
                            // slot: grow the ones on it instead of stacking.
                            for (i, c) in placed.iter().enumerate() {
                                if same_slot(c, &t)
                                    && c.start < t.end
                                    && t.start < c.end
                                    && grown.insert(i)
                                {
                                    let c = &mut kept.covers[i];
                                    c.box_permille = grow(c.box_permille, GROW_LEFTOVER);
                                }
                            }
                            continue;
                        }
                        kept.covers.push(entry_of(&t, start, end, words));
                    }
                }
            }
            // A text found again near where a cover already is, within a
            // second, is that cover's text moving: one moving cover.
            let added: Vec<CoverEntry> = kept.covers.drain(placed_before..).collect();
            for entry in added {
                kept.covers.push(entry);
                let at = kept.covers.len() - 1;
                join_added(&mut kept.covers, at);
            }
            let api = &mut self.env.api;
            apply(
                api,
                &project,
                Command::RemoveClips {
                    clip_ids: std::mem::take(&mut kept.clips),
                    ripple: false,
                },
            )?;
            (kept.clips, grown_notes) = place_covers(api, &project, &kept.covers, size)?;
            replaced_covers = true;
            save(api, &project)?;
            write_json(&covers_path, &kept)?;
            log::info!(
                "verify round {round}: covers fixed in {:.1} s",
                began.elapsed().as_secs_f64()
            );
        }
        let _ = std::fs::remove_file(&draft);
        review.extend(grown_notes);
        write_json(
            &self.file(Step::Verify.file()),
            &ReviewFile {
                review,
                replaced_covers,
            },
        )
    }

    /// Starts an export and waits for it, reporting its progress under
    /// `step`; a cancel stops it.
    fn export_and_wait(&mut self, spec: ExportSpec, step: Step) -> Done {
        let path = self.project();
        let started = match call(&mut self.env.api, Request::ExportRun { path, spec })? {
            Reply::Started(started) => started,
            _ => return Err(Stop::Failed("the export did not start".into())),
        };
        loop {
            std::thread::sleep(Duration::from_millis(500));
            if self.cancelled() {
                let job = started.job.clone();
                let _ = call(&mut self.env.api, Request::ExportCancel { job });
                return Err(Stop::Cancelled);
            }
            let status = self
                .env
                .api
                .job_status(&started.job)
                .map_err(|e| e.message)?;
            match status.state {
                ApiJobState::Running => {
                    let stage = status.stage.unwrap_or_else(|| "rendering".into());
                    self.tell(step, status.fraction as f32, &stage);
                }
                ApiJobState::Done => return Ok(()),
                ApiJobState::Cancelled => return Err(Stop::Cancelled),
                ApiJobState::Failed => {
                    let why = status.error.map(|e| e.message).unwrap_or_default();
                    return Err(Stop::Failed(format!("the export failed: {why}")));
                }
            }
        }
    }

    fn export(&mut self) -> Done {
        self.open_project()?;
        let info = probe(&self.file(Step::Download.file()))?;
        let (width, height) = output_size(info.width, info.height);
        let exports = self.spec.project_dir.join("exports");
        std::fs::create_dir_all(&exports).map_err(|e| format!("{}: {e}", exports.display()))?;
        let output = exports.join(format!("{}-ph.mp4", self.name()));
        let spec = ExportSpec {
            output: output.to_string_lossy().into_owned(),
            width: Some(width),
            height: Some(height),
            rate_num: Some(info.rate_num),
            rate_den: Some(info.rate_den),
            codec: Some("h264".into()),
            ..ExportSpec::default()
        };
        self.export_and_wait(spec, Step::Export)?;
        let written = probe(&output)?;
        let frame = 1.0 / info.fps();
        if (written.duration - info.duration).abs() > frame + 1e-6 {
            return Err(Stop::Failed(format!(
                "the export lasts {:.3} s, the source {:.3} s: more than a frame apart",
                written.duration, info.duration
            )));
        }
        write_file(
            &self.file(Step::Export.file()),
            output.to_string_lossy().as_bytes(),
        )
    }

    fn caption(&mut self) -> Done {
        let analysis = self.analysis()?;
        let script = self.script()?;
        let offers = analysis.offers.join("\n");
        let mut said: Vec<String> = script.voice.iter().map(|l| l.text.clone()).collect();
        said.extend(script.texts.iter().map(|l| l.text.clone()));
        let said = said.join("\n");
        let prompt_name = if self.spec.ad_safe {
            "caption-adsafe"
        } else {
            "caption"
        };
        let prompt = self.prompt(
            prompt_name,
            &[
                ("text_language", &self.env.profile.gemini_text_language),
                ("product", &analysis.product),
                ("offers", &offers),
                ("script", &said),
            ],
        );
        let text = {
            let env = &mut *self.env;
            let first = env.ai.generate_text_fast(&prompt, &env.cancel);
            if self.cancelled() {
                return Err(Stop::Cancelled);
            }
            let first = first?;
            if self.spec.ad_safe {
                let bad = adsafe::offending_lines(&first, &[&analysis.product]);
                if bad.is_empty() {
                    first
                } else {
                    log::warn!(
                        "ad-safe: {} offending line(s) in Caption; retrying once",
                        bad.len()
                    );
                    let retry_prompt = format!(
                        "{prompt}\n\n## Correction required\nYour previous post broke Facebook ad policy in these lines:\n{}\nRewrite the post cleanly without any banned claims, timeframes, fake scarcity, or phone-number prompts.",
                        bad.iter()
                            .map(|l| format!("- {l}"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    );
                    let env = &mut *self.env;
                    let second = env.ai.generate_text_fast(&retry_prompt, &env.cancel);
                    if self.cancelled() {
                        return Err(Stop::Cancelled);
                    }
                    match second {
                        Ok(fixed) if !fixed.trim().is_empty() => fixed,
                        Ok(_) => first,
                        Err(e) => {
                            log::warn!("ad-safe: Caption retry failed ({e}); keeping first answer");
                            first
                        }
                    }
                }
            } else {
                first
            }
        };
        let text = text.trim();
        let exports = self.spec.project_dir.join("exports");
        std::fs::create_dir_all(&exports).map_err(|e| format!("{}: {e}", exports.display()))?;
        write_file(
            &exports.join(format!("{}-caption.txt", self.name())),
            text.as_bytes(),
        )?;
        let script_txt = format_script_export(&script);
        if !script_txt.is_empty() {
            write_file(
                &exports.join(format!("{}-script.txt", self.name())),
                script_txt.as_bytes(),
            )?;
        }
        write_file(&self.file(Step::Caption.file()), text.as_bytes())
    }
}

/// Readable voiceover script (with Vietnamese translation when present) and
/// on-screen texts saved beside the export.
fn format_script_export(script: &Script) -> String {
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

/// Offending lines in `script` for the one-shot ad-safe retry prompt.
fn adsafe_script_offenders(analysis: &Analysis, script: &Script) -> Vec<String> {
    let allow = [analysis.product.as_str()];
    let mut bad = Vec::new();
    for line in &script.voice {
        let found = adsafe::hits(&line.text, &allow);
        if !found.is_empty() {
            bad.push(format!(
                "- voice seg {}: {:?} (matched: {})",
                line.seg,
                line.text,
                found.join(", ")
            ));
        }
    }
    for line in &script.texts {
        let found = adsafe::hits(&line.text, &allow);
        if !found.is_empty() {
            bad.push(format!(
                "- text {}: {:?} (matched: {})",
                line.id,
                line.text,
                found.join(", ")
            ));
        }
    }
    bad
}

/// Review notes for any line in `script` that still hits a banned ad-policy
/// pattern after the one-shot retry.
fn adsafe_script_review(analysis: &Analysis, script: &Script) -> Vec<String> {
    let allow = [analysis.product.as_str()];
    let mut notes = Vec::new();
    for line in &script.voice {
        if !adsafe::hits(&line.text, &allow).is_empty() {
            notes.push(adsafe::review_note(&line.text));
        }
    }
    for line in &script.texts {
        if !adsafe::hits(&line.text, &allow).is_empty() {
            notes.push(adsafe::review_note(&line.text));
        }
    }
    notes
}

/// `line` ending in a full stop (or its own `.`, `!`, `?` or `…`), so a
/// single take pauses after it.
fn sentence(line: &str) -> String {
    let line = line.trim();
    if line.ends_with(['.', '!', '?', '…']) {
        line.to_owned()
    } else {
        format!("{line}.")
    }
}

/// Where a single take whose lines are said at `spans` (seconds into the
/// take) starts on the timeline: its first line on the first slot. `None`
/// when it is no use: its lines miss their windows (each must start no
/// more than 0.3 s before its slot and end before the next slot starts)
/// and its speech also runs past the video's end.
fn take_start(spans: &[(f64, f64)], slots: &[Slot], duration: f64) -> Option<f64> {
    let (first, last) = (spans.first()?, spans.last()?);
    let start = (slots.first()?.start - first.0).max(0.0);
    let fits = spans.len() == slots.len()
        && spans.iter().zip(slots).all(|(span, slot)| {
            let window_end = slot.end + slot.room_after;
            start + span.0 >= slot.start - 0.3 && start + span.1 <= window_end + 0.05
        });
    let inside = start + last.1 <= duration;
    if fits || inside {
        Some(start)
    } else {
        log::info!(
            "voice: the single take's lines miss their windows and its speech runs {:.1} s past the video",
            start + last.1 - duration
        );
        None
    }
}

/// The review note for a voice whose last line ends at `spoken_end`, more
/// than [`VOICE_GAP`] before the video's `duration`: the video is not cut,
/// a person decides.
fn voice_gap_note(spoken_end: f64, duration: f64) -> Option<String> {
    let gap = duration - spoken_end;
    (gap > VOICE_GAP).then(|| {
        format!(
            "{} video dài hơn giọng {} giây",
            mmss(spoken_end),
            format!("{gap:.1}").replace('.', ",")
        )
    })
}

/// The colour the new words are set in on a plate of colour `bg`: dark on
/// a light plate (luminance over [`LIGHT_PLATE`]), white otherwise.
fn readable_on(bg: [u8; 3]) -> &'static str {
    let luminance = 0.299 * f64::from(bg[0]) + 0.587 * f64::from(bg[1]) + 0.114 * f64::from(bg[2]);
    if luminance > LIGHT_PLATE {
        "#111111"
    } else {
        "#ffffff"
    }
}

/// The scene cuts of `path`, read from small frames in order (see
/// [`scene::cuts`]); none, logged, when it cannot be read.
fn scene_cuts(path: &Path, info: &SourceInfo, cancel: &AtomicBool) -> Vec<f64> {
    let width = CUT_WIDTH.min(info.width.max(2)) & !1;
    let height = even(f64::from(width) * f64::from(info.height) / f64::from(info.width.max(1)));
    let options = DecodeOptions::default().scaled_to(width, height);
    let mut decoder = match Decoder::open(path, &options) {
        Ok(decoder) => decoder,
        Err(e) => {
            log::warn!(
                "cannot read the frames of {} for scene cuts: {e}",
                path.display()
            );
            return Vec::new();
        }
    };
    let began = Instant::now();
    let fps = info.fps().max(1.0);
    let mut count = 0_u64;
    let frames = std::iter::from_fn(|| {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let frame = match decoder.next_frame() {
            Ok(Some(frame)) => frame,
            Ok(None) => return None,
            Err(e) => {
                log::warn!("decoding a frame for scene cuts failed: {e}");
                return None;
            }
        };
        let time = decoder
            .position()
            .map_or(count as f64 / fps, |p| p.as_f64());
        count += 1;
        let rgb = if frame.bytes_per_pixel() == 4 {
            frame
                .pixels()
                .chunks_exact(4)
                .flat_map(|p| [p[0], p[1], p[2]])
                .collect()
        } else {
            Vec::new()
        };
        Some((
            time,
            edges::Frame {
                width: frame.width(),
                height: frame.height(),
                rgb,
            },
        ))
    });
    let cuts = scene::cuts(frames);
    log::info!(
        "build: {} scene cut(s) in {count} frames, found in {:.1} s",
        cuts.len(),
        began.elapsed().as_secs_f64()
    );
    cuts
}

/// Makes the music stem at `music` last exactly `seconds`, padded with
/// silence or cut: a stem a frame longer than the video made the export
/// longer than the source, which the Export step refuses.
fn fit_music(music: &Path, seconds: f64) -> Done {
    let bytes = std::fs::read(music).map_err(|e| format!("{}: {e}", music.display()))?;
    let Some(fitted) = wav::fit_length(&bytes, seconds) else {
        return Ok(());
    };
    log::info!(
        "build: the music lasted {:.3} s; made {seconds:.3} s to match the video",
        wav::seconds_of(&bytes).unwrap_or(0.0)
    );
    write_file(music, &fitted)
}

/// Where a line that does not fit, `spoken` seconds long, starts. It is
/// never cut: it starts at its slot unless that runs it past `next` (the
/// next line's start, or the video's end), then earlier, into the silence
/// before it but not before `prev_end`; and if it still runs past
/// `duration`, early enough to end with the video, over the line before
/// if it must.
fn review_start(slot: &Slot, spoken: f64, prev_end: f64, next: f64, duration: f64) -> f64 {
    let mut start = slot.start;
    if start + spoken > next {
        start = (next - spoken).max(prev_end).min(slot.start);
    }
    if start + spoken > duration {
        start = duration - spoken;
    }
    start.max(0.0)
}

/// What the voice step asks of the world: ElevenLabs to read a line, and
/// the AI to write lines shorter.
trait Lines {
    /// Segment `seg`'s line read aloud as `text`.
    fn speak(&mut self, seg: usize, text: &str) -> Result<Vec<f32>, Stop>;
    /// The segments of `long` (each with the seconds it must be said in)
    /// written again shorter, all in one question: the new lines, by
    /// segment.
    fn rewrite(&mut self, long: &[(usize, f64)]) -> Result<Vec<(usize, String)>, Stop>;
}

/// The voice step's [`Lines`]: ElevenLabs in the profile's voice at its
/// own pace, and the job's AI for the one rewrite.
struct JobLines<'j, 'a> {
    job: &'j mut Job<'a>,
    voice: Voice<'j>,
    analysis: &'j Analysis,
    /// First-pass reads started so far, for the progress bar.
    read: usize,
    /// Lines in all.
    count: usize,
    /// Once the rewrite starts: `(re-reads started, long lines)`.
    retrying: Option<(usize, usize)>,
}

/// Voice step progress across the first reads (`0..0.7`), the batched
/// rewrite (`0.7`) and the second reads (`0.75..0.95`): stays under `1.0`
/// until the step finishes.
fn voice_progress(read: usize, count: usize, retrying: Option<(usize, usize)>) -> f32 {
    match retrying {
        None => 0.7 * (read.min(count) as f32 / count.max(1) as f32),
        Some((done, total)) => 0.75 + 0.2 * (done.min(total) as f32 / total.max(1) as f32),
    }
}

impl Lines for JobLines<'_, '_> {
    fn speak(&mut self, seg: usize, text: &str) -> Result<Vec<f32>, Stop> {
        if self.job.cancelled() {
            return Err(Stop::Cancelled);
        }
        let fraction = voice_progress(self.read, self.count, self.retrying);
        let label = match &mut self.retrying {
            None => {
                self.read += 1;
                format!("reading line {} of {}", seg + 1, self.count)
            }
            Some((done, _)) => {
                *done += 1;
                format!("re-reading line {} of {}", seg + 1, self.count)
            }
        };
        self.job.tell(Step::Voice, fraction, &label);
        self.job.speak(text, &self.voice, 1.0)
    }

    fn rewrite(&mut self, long: &[(usize, f64)]) -> Result<Vec<(usize, String)>, Stop> {
        if self.job.cancelled() {
            return Err(Stop::Cancelled);
        }
        self.retrying = Some((0, long.len()));
        self.job.tell(
            Step::Voice,
            0.7,
            &format!("writing {} line(s) shorter", long.len()),
        );
        self.job.rewrite_all(self.analysis, long)
    }
}

/// Reads the batched rewrite reply: keeps every line whose `seg` maps to a
/// requested entry in `long` and whose `text` is non-empty, ignoring bad,
/// empty, duplicate or unknown entries so one bad line does not lose the
/// rest. Fails only when the reply holds no `voice` array at all.
fn parse_rewrites(
    reply: &serde_json::Value,
    long: &[(usize, f64)],
) -> Result<Vec<(usize, String)>, String> {
    let items = reply
        .get("voice")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "the rewrite reply has no voice array".to_owned())?;
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(items.len().min(long.len()));
    for item in items {
        let Some(index) = item
            .get("seg")
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
        else {
            log::warn!("ignoring rewrite line with invalid seg: {item}");
            continue;
        };
        let Some(&(seg, _)) = long.get(index) else {
            log::warn!("ignoring rewrite line for unrequested index {index}");
            continue;
        };
        let Some(text) = item
            .get("text")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
        else {
            log::warn!("ignoring empty rewrite line for segment {seg}");
            continue;
        };
        if !seen.insert(seg) {
            log::warn!("ignoring duplicate rewrite line for segment {seg}");
            continue;
        }
        out.push((seg, text.to_owned()));
    }
    out.sort_by_key(|(seg, _)| *seg);
    Ok(out)
}

/// A line read and fitted to its slot.
#[derive(Debug)]
struct FittedLine {
    /// What it says, after any rewrite.
    text: String,
    /// Its sound, sped up where it had to be.
    samples: Vec<f32>,
    /// Too long even at [`fit::MAX_TEMPO`]: kept, for a person to look at.
    too_long: bool,
}

/// Reads `texts` and fits each to its slot of `slots` without loops: every
/// line read once; every line that is too long rewritten in one question
/// and read again; what is still too long sped up by at most
/// [`fit::MAX_TEMPO`], and past that kept as it is at that pace and
/// marked. No line is read more than twice and the AI is asked at most
/// once. A failed rewrite keeps the lines as they were.
fn fit_lines(
    lines: &mut dyn Lines,
    texts: Vec<String>,
    slots: &[Slot],
) -> Result<Vec<FittedLine>, Stop> {
    let spoken = |samples: &[f32]| samples.len() as f64 / f64::from(elevenlabs::SAMPLE_RATE);
    let mut out = Vec::with_capacity(texts.len());
    for (i, text) in texts.into_iter().enumerate() {
        let samples = lines.speak(i, &text)?;
        out.push(FittedLine {
            text,
            samples,
            too_long: false,
        });
    }
    // Asked for a little under the room, as a rewrite tends to run over.
    let long: Vec<(usize, f64)> = out
        .iter()
        .zip(slots)
        .enumerate()
        .filter(|(_, (line, slot))| spoken(&line.samples) > fit::budget(slot))
        .map(|(i, (_, slot))| (i, (fit::budget(slot) - 0.5).max(0.5)))
        .collect();
    if !long.is_empty() {
        match lines.rewrite(&long) {
            Ok(shorter) => {
                let mut seen = std::collections::HashSet::new();
                for (i, text) in shorter {
                    let asked = long.iter().any(|&(seg, _)| seg == i);
                    if asked
                        && seen.insert(i)
                        && let Some(line) = out.get_mut(i).filter(|l| l.text != text)
                    {
                        let samples = lines.speak(i, &text)?;
                        if samples.len() < line.samples.len() {
                            line.samples = samples;
                            line.text = text;
                        }
                    }
                }
            }
            Err(Stop::Cancelled) => return Err(Stop::Cancelled),
            Err(why) => log::warn!("rewriting {} long line(s) failed: {why:?}", long.len()),
        }
    }
    for (line, slot) in out.iter_mut().zip(slots) {
        match fit::fit_after_rewrite(slot, spoken(&line.samples)) {
            Fit::Fits => {}
            Fit::SpeedUp { tempo } => line.samples = shorten(&line.samples, 1.0 / tempo),
            Fit::TooLong => {
                line.samples = shorten(&line.samples, 1.0 / fit::MAX_TEMPO);
                line.too_long = true;
            }
        }
    }
    Ok(out)
}

/// A fraction a progress bar can show: NaN and infinities are 0.
fn fraction_of(f: f32) -> f32 {
    if f.is_finite() {
        f.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// `path` with `.part` appended.
fn part_of(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".part");
    PathBuf::from(name)
}

/// Writes `bytes` to `path` through `path.part` and a rename.
fn write_file(path: &Path, bytes: &[u8]) -> Done {
    let part = part_of(path);
    std::fs::write(&part, bytes).map_err(|e| format!("{}: {e}", part.display()))?;
    std::fs::rename(&part, path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(())
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Done {
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    write_file(path, text.as_bytes())
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Seconds as `mm:ss`.
fn mmss(seconds: f64) -> String {
    let total = if seconds.is_finite() {
        seconds.max(0.0) as u64
    } else {
        0
    };
    format!("{:02}:{:02}", total / 60, total % 60)
}

/// What a video file is, for the build: its picture, rate and length.
fn probe(path: &Path) -> Result<SourceInfo, String> {
    let summary = concat_host::media::probe(&path.to_string_lossy())?;
    let video = summary
        .video
        .ok_or(format!("{} has no picture", path.display()))?;
    let (rate_num, rate_den) = rate_of(&video.frame_rate_fraction)
        .or_else(|| {
            let rate = Rational::approximate(video.frame_rate)?;
            Some((rate.numerator(), rate.denominator()))
        })
        .ok_or(format!("{} has no frame rate", path.display()))?;
    let duration = summary
        .duration
        .filter(|d| d.is_finite() && *d > 0.0)
        .ok_or(format!("{} has no duration", path.display()))?;
    Ok(SourceInfo {
        width: video.width,
        height: video.height,
        rate_num,
        rate_den,
        duration,
    })
}

/// `"30000/1001"` as its two numbers.
fn rate_of(fraction: &str) -> Option<(i64, i64)> {
    let (num, den) = fraction.split_once('/')?;
    let (num, den) = (num.trim().parse().ok()?, den.trim().parse().ok()?);
    (num > 0 && den > 0).then_some((num, den))
}

/// Rounded to the nearest even number, at least 2.
fn even(value: f64) -> u32 {
    ((value / 2.0).round() as u32).max(1) * 2
}

/// The export size: 1080x1920 for a 9:16 source, otherwise width 1080
/// with the source's shape. Never cropped, never letterboxed.
fn output_size(width: u32, height: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (OUTPUT_WIDTH, 1920);
    }
    // Exactly 9:16, give or take a pixel of the source's own rounding:
    // anything else keeps its shape, so nothing is ever letterboxed.
    if (i64::from(width) * 16 - i64::from(height) * 9).abs() <= 16 {
        return (OUTPUT_WIDTH, 1920);
    }
    (
        OUTPUT_WIDTH,
        even(f64::from(OUTPUT_WIDTH) * f64::from(height) / f64::from(width)),
    )
}

/// The currency amounts the target market does not use: a number beside a
/// currency sign or code that is not the peso's.
fn foreign_money() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        let money = r"(?:[$€£¥₮₩₫₹₽฿₺₴₦₡₲₵₸₼₾¢]|\b(?:USD|EUR|GBP|JPY|CNY|RMB|KRW|VND|MNT|THB|IDR|MYR|SGD|INR|RUB|AUD|CAD|HKD|TWD)\b|tugriks?|төгрөг\w*|đồng|đ\b)";
        Regex::new(&format!(r"(?i)(?:{money}\s*\d|\d[\d.,]*\s*{money})"))
            .expect("the currency pattern is valid")
    })
}

/// One review entry per script line holding a foreign currency amount,
/// at the time its segment or text starts.
fn currency_review(analysis: &Analysis, script: &Script) -> Vec<String> {
    let money = foreign_money();
    let voice = script.voice.iter().filter_map(|l| {
        let at = analysis.voice.get(l.seg).map_or(0.0, |s| s.start);
        money.is_match(&l.text).then_some(at)
    });
    let texts = script.texts.iter().filter_map(|l| {
        let at = analysis
            .texts
            .iter()
            .find(|t| t.id == l.id)
            .map_or(0.0, |t| t.start);
        money.is_match(&l.text).then_some(at)
    });
    // A price Gemini kept as it was is still on screen.
    let kept = analysis
        .texts
        .iter()
        .filter(|t| t.keep && money.is_match(&t.text_original))
        .map(|t| t.start);
    voice
        .chain(texts)
        .chain(kept)
        .map(|at| format!("{} giá tiền ngoại tệ", mmss(at)))
        .collect()
}

/// A box's area, in per-mille squared.
fn area(b: [u16; 4]) -> u32 {
    u32::from(b[2]) * u32::from(b[3])
}

/// `b` grown by `share` of its size, half on each side, inside the frame.
fn grow(b: [u16; 4], share: f64) -> [u16; 4] {
    let [x, y, w, h] = b.map(f64::from);
    let (dw, dh) = (w * share / 2.0, h * share / 2.0);
    let x0 = (x - dw).max(0.0);
    let y0 = (y - dh).max(0.0);
    let x1 = (x + w + dw).min(1000.0);
    let y1 = (y + h + dh).min(1000.0);
    [x0, y0, x1 - x0, y1 - y0].map(|v| v.round() as u16)
}

/// The verify reply's texts that still need covering, with ids of their
/// own (`r<round>-<n>`) so they never collide with the analysis' `t<n>`.
fn leftovers(found: Analysis, round: usize) -> Vec<ScreenText> {
    found
        .texts
        .into_iter()
        .filter(|t| !t.keep)
        .enumerate()
        .map(|(n, mut t)| {
            t.id = format!("r{round}-{}", n + 1);
            t
        })
        .collect()
}

/// What to do about one leftover text.
#[derive(Debug, Clone, PartialEq)]
enum Fix {
    /// The cover at this index is on it already: grow it.
    Grow(usize),
    /// No cover is on it: add one.
    Add(ScreenText),
}

/// One fix per leftover: grow every cover it is on (its box in the
/// cover's slot, see [`slot_overlap`], and over half its time inside the
/// cover's), otherwise a new cover. A cover is grown once per round however
/// many leftovers it has. A cover is never stacked on a cover: the box a
/// verify reads for words on a plate is often a part of the plate.
fn plan_fixes(covers: &[CoverEntry], leftovers: &[ScreenText]) -> Vec<Fix> {
    let mut fixes = Vec::new();
    for t in leftovers {
        let length = t.end - t.start;
        let on: Vec<Fix> = covers
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                let inside = (c.end.min(t.end) - c.start.max(t.start)).max(0.0);
                let mostly = if length > 0.0 {
                    inside > SAME_COVER_SHARE * length
                } else {
                    c.start <= t.start && t.start < c.end
                };
                mostly && slot_overlap(c.box_permille, t.box_permille) > SLOT_OVERLAP
            })
            .map(|(i, _)| Fix::Grow(i))
            .collect();
        let found = if on.is_empty() {
            vec![Fix::Add(t.clone())]
        } else {
            on
        };
        for fix in found {
            if !fixes.contains(&fix) {
                fixes.push(fix);
            }
        }
    }
    fixes
}

/// The new words for a leftover the build had no cover for: the
/// translation of the analysis text that read the same, or none (a plain
/// plate) when there is no such text.
fn words_for(t: &ScreenText, analysis: &Analysis, script: &Script) -> String {
    let same = |a: &str| a.trim().to_lowercase() == t.text_original.trim().to_lowercase();
    analysis
        .texts
        .iter()
        .filter(|a| same(&a.text_original))
        .find_map(|a| script.texts.iter().find(|l| l.id == a.id))
        .map(|l| l.text.clone())
        .unwrap_or_else(|| {
            log::warn!(
                "no translation for leftover {:?}; covering it with a plain box",
                t.text_original
            );
            String::new()
        })
}

/// `#rrggbb` as its channels.
fn rgb_of(hex: &str) -> Option<[u8; 3]> {
    let hex = hex.trim().strip_prefix('#')?;
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let channel = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    Some([channel(0)?, channel(2)?, channel(4)?])
}

fn hex_of(rgb: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2])
}

/// `t` with the box and colour the source shows for it, from the frame in
/// the middle of its time: Gemini's boxes miss the plate and its colours
/// are guesses. The plate is looked for (see [`edges::locate_box`]) in
/// Gemini's colour, then in the colour on the box's border, then in
/// `known`'s colours (other captions' plates, latest first); the colour
/// kept is the found plate's own, sampled from its border. With no plate
/// found, Gemini's box stays, in Gemini's colour when the frame shows it
/// there, otherwise in the colour sampled there; with no frame, Gemini's
/// box and colour, or black.
fn locate_text(
    frames: &mut dyn FnMut(f64) -> Option<edges::Frame>,
    t: &ScreenText,
    known: &[[u8; 3]],
) -> ScreenText {
    let mut out = t.clone();
    let given = rgb_of(&t.bg_color);
    let Some(frame) = frames((t.start + t.end) / 2.0) else {
        out.bg_color = hex_of(given.unwrap_or([0, 0, 0]));
        return out;
    };
    let sampled = edges::sample_bg(&frame, t.box_permille);
    if is_platform_mark(t) {
        // No plate to find: the mark sits on the picture, which the cover
        // takes the colour of.
        out.bg_color = hex_of(sampled);
        return out;
    }
    let colours = given
        .into_iter()
        .chain([sampled])
        .chain(known.iter().rev().copied());
    for colour in colours {
        if let Some(found) = edges::locate_box(&frame, t.box_permille, colour) {
            out.box_permille = found;
            out.bg_color = hex_of(edges::sample_bg(&frame, found));
            return out;
        }
    }
    let bg = match given {
        Some(bg) if edges::box_present(&frame, t.box_permille, bg) => bg,
        _ => sampled,
    };
    out.bg_color = hex_of(bg);
    out
}

/// Makes captions in one slot (see [`slot_overlap`]) agree, in order: a
/// colour one shade off an earlier one's becomes it, and plates whose
/// edges are all within [`SNAP`] both take the box around the two, so
/// the slot's covers neither change shade nor jitter.
fn settle_slots(texts: &mut [ScreenText]) {
    for i in 1..texts.len() {
        for j in 0..i {
            let (a, b) = (texts[j].box_permille, texts[i].box_permille);
            if !same_slot(&texts[j], &texts[i]) {
                continue;
            }
            if let (Some(earlier), Some(this)) =
                (rgb_of(&texts[j].bg_color), rgb_of(&texts[i].bg_color))
                && edges::same_colour(earlier, this)
            {
                texts[i].bg_color = texts[j].bg_color.clone();
            }
            let close = a.iter().zip(b).all(|(&p, q)| p.abs_diff(q) <= SNAP)
                && (a[0] + a[2]).abs_diff(b[0] + b[2]) <= SNAP
                && (a[1] + a[3]).abs_diff(b[1] + b[3]) <= SNAP;
            if close {
                let union = union(a, b);
                texts[i].box_permille = union;
                texts[j].box_permille = union;
            }
        }
    }
}

/// The box around both `a` and `b`.
fn union(a: [u16; 4], b: [u16; 4]) -> [u16; 4] {
    let (x0, y0) = (a[0].min(b[0]), a[1].min(b[1]));
    let (x1, y1) = (
        (a[0] + a[2]).max(b[0] + b[2]),
        (a[1] + a[3]).max(b[1] + b[3]),
    );
    [x0, y0, x1 - x0, y1 - y0]
}

/// How much two `[x, y, w, h]` boxes overlap, over the smaller one's area:
/// a short caption inside a long one's plate is in its slot, though their
/// IoU is small.
fn slot_overlap(a: [u16; 4], b: [u16; 4]) -> f64 {
    let [ax, ay, aw, ah] = a.map(f64::from);
    let [bx, by, bw, bh] = b.map(f64::from);
    let w = ((ax + aw).min(bx + bw) - ax.max(bx)).max(0.0);
    let h = ((ay + ah).min(by + bh) - ay.max(by)).max(0.0);
    let smaller = (aw * ah).min(bw * bh);
    if smaller > 0.0 { w * h / smaller } else { 0.0 }
}

/// A located text's (see [`locate_text`]) frame-accurate span, inside
/// `lower..=upper`.
fn refine_text(
    frames: &mut dyn FnMut(f64) -> Option<edges::Frame>,
    fps: f64,
    t: &ScreenText,
    lower: f64,
    upper: f64,
) -> (f64, f64) {
    let bg = rgb_of(&t.bg_color).unwrap_or([0, 0, 0]);
    edges::refine(
        frames,
        fps,
        t.start,
        t.end,
        t.box_permille,
        bg,
        lower,
        upper,
    )
}

/// A located text's (see [`locate_text`]) cover.
fn entry_of(t: &ScreenText, start: f64, end: f64, text: String) -> CoverEntry {
    let bg = rgb_of(&t.bg_color).unwrap_or([0, 0, 0]);
    // Readable on its plate whatever colour the old words were.
    let fg = readable_on(bg).to_owned();
    // A platform's mark is hidden, never translated.
    let text = if is_platform_mark(t) {
        String::new()
    } else {
        text
    };
    CoverEntry {
        start,
        end,
        box_permille: t.box_permille,
        bg: hex_of(bg),
        fg,
        text,
        text_original: t.text_original.clone(),
        kind: t.kind,
    }
}

/// Video platforms and apps whose names show as watermarks, lower case.
const PLATFORMS: &[&str] = &[
    "快手",
    "抖音",
    "小红书",
    "西瓜视频",
    "视频号",
    "剪映",
    "kwai",
    "kuaishou",
    "tiktok",
    "douyin",
    "capcut",
    "xiaohongshu",
    "rednote",
    "likee",
    "snack video",
    "instagram",
    "youtube",
    "facebook",
    "reels",
];

/// Whole word/token pieces of `text`, split on anything other than letters,
/// digits and underscores.
fn platform_tokens(text: &str) -> Vec<&str> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty())
        .collect()
}

/// Whether `text_original` of `kind` is a platform's watermark or logo:
/// words that are a platform's name, or a graphic of a few words that holds
/// one as whole tokens (a handle beside the logo). A caption that only
/// mentions an app is not one.
fn is_platform_mark_parts(text_original: &str, kind: TextKind) -> bool {
    let words = text_original.trim().to_lowercase();
    let words = words.trim_matches(|c: char| !c.is_alphanumeric());
    if PLATFORMS.contains(&words) {
        return true;
    }
    if kind != TextKind::Graphic || words.split_whitespace().count() > 3 {
        return false;
    }
    let tokens = platform_tokens(words);
    PLATFORMS.iter().any(|name| {
        let wanted = platform_tokens(name);
        !wanted.is_empty() && tokens.windows(wanted.len()).any(|w| w == wanted)
    })
}

/// Whether `t` is a platform's watermark or logo; see
/// [`is_platform_mark_parts`].
fn is_platform_mark(t: &ScreenText) -> bool {
    is_platform_mark_parts(&t.text_original, t.kind)
}

/// Pieces of one moving mark starting this close, in seconds, are
/// simultaneous and never unioned into a static box.
const MOVE_SAME_START: f64 = 0.07;

/// Whether `c` is a platform mark or graphic eligible to join across
/// verify sightings.
fn is_joinable_mark(c: &CoverEntry) -> bool {
    c.kind == TextKind::Graphic || is_platform_mark_parts(&c.text_original, c.kind)
}

/// Joins the cover at `added`, one the check just added, with nearby
/// touching or overlapping covers of the same platform mark or graphic: a
/// moving mark the check saw in several places. Centres must lie within the
/// larger box's own width and height, same-start pieces at different places
/// are never unioned, and time gaps are never bridged (each piece keeps its
/// own end, trimmed only where an overlapping next piece starts, so
/// [`cover::merge_moving`] keys every sampled position).
fn join_added(covers: &mut Vec<CoverEntry>, added: usize) {
    if !is_joinable_mark(&covers[added]) {
        return;
    }
    let same = |c: &CoverEntry| c.text_original.trim().to_lowercase();
    let near = |a: &CoverEntry, b: &CoverEntry| {
        let [ax, ay, aw, ah] = a.box_permille.map(f64::from);
        let [bx, by, bw, bh] = b.box_permille.map(f64::from);
        is_joinable_mark(a)
            && is_joinable_mark(b)
            && same(a) == same(b)
            && b.start <= a.end + cover::TOUCH
            && a.start <= b.end + cover::TOUCH
            && ((ax + aw / 2.0) - (bx + bw / 2.0)).abs() <= aw.max(bw)
            && ((ay + ah / 2.0) - (by + bh / 2.0)).abs() <= ah.max(bh)
    };
    let mut group = vec![added];
    let mut cursor = 0;
    while cursor < group.len() {
        let cur = group[cursor];
        cursor += 1;
        for i in 0..covers.len() {
            if !group.contains(&i) && near(&covers[i], &covers[cur]) {
                group.push(i);
            }
        }
    }
    group.sort_unstable();
    if group.len() < 2 {
        return;
    }
    let mut pieces: Vec<CoverEntry> = group.iter().rev().map(|&i| covers.remove(i)).collect();
    pieces.sort_by(|a, b| a.start.total_cmp(&b.start).then(a.end.total_cmp(&b.end)));
    let mut chained: Vec<CoverEntry> = Vec::new();
    let mut separate: Vec<CoverEntry> = Vec::new();
    let mut tail: Option<CoverEntry> = None;
    for piece in pieces {
        // If an earlier longer piece's remaining tail fills the span up to
        // `piece.start`, emit that tail without ever extending past its own end.
        if let Some(last) = chained.last()
            && piece.start > last.end + cover::TOUCH
            && let Some(mut t) = tail.take()
        {
            t.start = t.start.max(last.end);
            if t.start <= last.end + cover::TOUCH && t.end > t.start {
                if t.end > piece.start {
                    let rest = CoverEntry {
                        start: piece.end,
                        ..t.clone()
                    };
                    t.end = piece.start;
                    if rest.end > rest.start {
                        tail = Some(rest);
                    }
                }
                chained.push(t);
            }
        }
        if let Some(last) = chained.last_mut() {
            if piece.start - last.start <= MOVE_SAME_START {
                // Never union same-start pieces at different places.
                separate.push(piece);
                continue;
            }
            if last.end > piece.start {
                if last.end > piece.end {
                    let next_tail = CoverEntry {
                        start: piece.end,
                        ..last.clone()
                    };
                    if tail.as_ref().is_none_or(|t| next_tail.end > t.end) {
                        tail = Some(next_tail);
                    }
                }
                last.end = piece.start;
            }
        }
        chained.push(piece);
    }
    if let Some(mut t) = tail
        && let Some(last) = chained.last()
    {
        t.start = t.start.max(last.end);
        if t.end > t.start + MOVE_SAME_START && t.start <= last.end + cover::TOUCH {
            chained.push(t);
        }
    }
    // Normalise text/colours within each contiguous touching run so
    // `cover::merge_moving` keys every sampled position of the run.
    let mut run_start = 0;
    while run_start < chained.len() {
        let mut run_end = run_start + 1;
        while run_end < chained.len()
            && (chained[run_end].start - chained[run_end - 1].end).abs() <= cover::TOUCH
        {
            run_end += 1;
        }
        if run_end - run_start >= 2 {
            let first = chained[run_start].clone();
            for piece in &mut chained[run_start..run_end] {
                piece.text_original = first.text_original.clone();
                piece.text = first.text.clone();
                piece.fg = first.fg.clone();
            }
        }
        run_start = run_end;
    }
    covers.extend(chained);
    covers.extend(separate);
}

/// The covers for every translated text: each on the plate the source
/// shows, in the plate's colour, and frame-accurate spans that stop at the
/// neighbouring caption in the same slot, so a slot never holds two covers
/// at once. A box too large to cover goes to `review` instead.
fn covers_for(
    analysis: &Analysis,
    script: &Script,
    info: &SourceInfo,
    cuts: &[f64],
    frames: &mut dyn FnMut(f64) -> Option<edges::Frame>,
    cancel: &AtomicBool,
    review: &mut Vec<String>,
) -> Result<Vec<CoverEntry>, Stop> {
    let texts: Vec<(&ScreenText, &str)> = analysis
        .texts
        .iter()
        .filter(|t| !t.keep)
        .filter_map(|t| {
            let line = script.texts.iter().find(|l| l.id == t.id)?;
            Some((t, line.text.as_str()))
        })
        .collect();
    let mut located: Vec<(ScreenText, &str)> = Vec::new();
    for &(t, words) in &texts {
        if cancel.load(Ordering::Relaxed) {
            return Err(Stop::Cancelled);
        }
        if area(t.box_permille) > MAX_COVER_AREA {
            review.push(format!("{} chữ phủ quá nửa khung", mmss(t.start)));
            continue;
        }
        let known = colours_near(t, located.iter().map(|(n, _)| n));
        located.push((locate_text(frames, t, &known), words));
    }
    let (mut slots, words): (Vec<ScreenText>, Vec<&str>) = located.into_iter().unzip();
    settle_slots(&mut slots);
    let mut covers = Vec::new();
    for (t, words) in slots.iter().zip(words) {
        if cancel.load(Ordering::Relaxed) {
            return Err(Stop::Cancelled);
        }
        let (lower, upper) = neighbour_bounds(t, slots.iter(), info.duration);
        let (start, end) = refine_text(frames, info.fps(), t, lower, upper);
        // Onto the shot's own cuts: a plate never runs into the next shot.
        let bg = rgb_of(&t.bg_color).unwrap_or([0, 0, 0]);
        let (start, end) = scene::snap(
            start,
            end,
            cuts,
            lower,
            upper,
            info.fps(),
            (t.start + t.end) / 2.0,
            &mut |at| frames(at).is_some_and(|f| edges::box_present(&f, t.box_permille, bg)),
        );
        if end - start < 0.5 / info.fps() {
            log::warn!(
                "{} starts with another caption in its place; the other one is shown",
                t.id
            );
            continue;
        }
        covers.push(entry_of(t, start, end, words.to_owned()));
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(Stop::Cancelled);
    }
    Ok(covers)
}

/// The frame at `t`, or none once the job is cancelled, so the edge
/// search ends at once.
fn frame_unless_cancelled(
    frames: &mut Option<FrameReader>,
    cancel: &AtomicBool,
    t: f64,
) -> Option<edges::Frame> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    frames.as_mut()?.frame(t)
}

/// The limits [`edges::refine`] may not cross for `t`: where each caption
/// in its slot (see [`same_slot`]) hands the slot over (see [`handover`]);
/// 0 and `duration` when there is none. Two captions in one slot are never
/// covered at once: the earlier one's upper limit is the later one's lower.
fn neighbour_bounds<'a>(
    t: &ScreenText,
    all: impl Iterator<Item = &'a ScreenText>,
    duration: f64,
) -> (f64, f64) {
    let (mut lower, mut upper) = (0.0_f64, duration);
    for n in all {
        if n.id == t.id || !same_slot(n, t) {
            continue;
        }
        let first = n
            .start
            .total_cmp(&t.start)
            .then_with(|| n.id.cmp(&t.id))
            .is_lt();
        if first {
            lower = lower.max(handover(n, t));
        } else {
            upper = upper.min(handover(t, n));
        }
    }
    (lower, upper)
}

/// When `earlier`'s cover gives its slot to `later`'s: halfway through the
/// gap between Gemini's spans, or `later`'s start when they overlap.
fn handover(earlier: &ScreenText, later: &ScreenText) -> f64 {
    if earlier.end < later.start {
        (earlier.end + later.start) / 2.0
    } else {
        later.start
    }
}

/// The limits for a cover the verify adds: [`neighbour_bounds`] among the
/// leftovers, and inside the gap between the covers already placed in its
/// slot, which do not move. An empty span when that gap misses `t`'s time.
fn added_bounds(
    t: &ScreenText,
    placed: &[ScreenText],
    leftovers: &[ScreenText],
    duration: f64,
) -> (f64, f64) {
    let (mut lower, mut upper) = neighbour_bounds(t, leftovers.iter(), duration);
    for c in placed.iter().filter(|c| same_slot(c, t)) {
        if c.start <= t.start {
            lower = lower.max(c.end);
        } else {
            upper = upper.min(c.start);
        }
    }
    if lower >= t.end || upper <= t.start {
        // The gap left misses `t`'s own time: no room.
        return (lower, lower);
    }
    (lower, upper)
}

/// Whether `a` and `b` share a caption slot: their boxes overlap by over
/// [`SLOT_OVERLAP`] of the smaller one, and the smaller is a caption or at
/// least [`SLOT_SIZE`] of the larger.
fn same_slot(a: &ScreenText, b: &ScreenText) -> bool {
    if slot_overlap(a.box_permille, b.box_permille) <= SLOT_OVERLAP {
        return false;
    }
    let (area_a, area_b) = (area(a.box_permille), area(b.box_permille));
    let smaller = if area_a <= area_b { a } else { b };
    let ratio = f64::from(area_a.min(area_b)) / f64::from(area_a.max(area_b).max(1));
    ratio >= SLOT_SIZE || smaller.kind == TextKind::Caption
}

/// The colours of the plates in `others` that lie in `t`'s search area
/// (see [`edges::search_area`]): the colours worth looking for its plate
/// in, latest last.
fn colours_near<'a>(t: &ScreenText, others: impl Iterator<Item = &'a ScreenText>) -> Vec<[u8; 3]> {
    let area = edges::search_area(t.box_permille);
    others
        .filter(|n| slot_overlap(area, n.box_permille) > SLOT_OVERLAP)
        .filter_map(|n| rgb_of(&n.bg_color))
        .collect()
}

/// Closes short gaps (<= 0.8 s) between consecutive covers in the same slot
/// by extending the earlier cover's end to the later cover's start, so old
/// burned-in text never flashes between back-to-back captions.
fn close_slot_gaps(covers: &mut [CoverEntry]) {
    const MAX_GAP: f64 = 0.8;
    let texts: Vec<ScreenText> = covers.iter().enumerate().map(text_of).collect();
    for i in 0..covers.len() {
        let mut next_start: Option<f64> = None;
        for j in 0..covers.len() {
            if i == j || !same_slot(&texts[i], &texts[j]) {
                continue;
            }
            if covers[j].start > covers[i].end {
                let gap = covers[j].start - covers[i].end;
                if gap <= MAX_GAP {
                    next_start =
                        Some(next_start.map_or(covers[j].start, |s| s.min(covers[j].start)));
                }
            }
        }
        if let Some(end) = next_start {
            covers[i].end = end;
        }
    }
}

/// A placed cover as a screen text, for the slot rules.
fn text_of((i, c): (usize, &CoverEntry)) -> ScreenText {
    ScreenText {
        id: format!("cover-{i}"),
        start: c.start,
        end: c.end,
        box_permille: c.box_permille,
        bg_color: c.bg.clone(),
        text_color: c.fg.clone(),
        text_original: c.text_original.clone(),
        kind: c.kind,
        keep: false,
    }
}

/// Places `covers` as text clips, the pieces of a moving caption as one
/// keyed clip: the clips' ids, and a review note for each cover whose box
/// had to grow, had no room to grow without overlapping another cover, or
/// could not be measured.
fn place_covers(
    api: &mut Api,
    project: &str,
    covers: &[CoverEntry],
    (width, height): (u32, u32),
) -> Result<(Vec<String>, Vec<String>), Stop> {
    let moving = cover::merge_moving(covers.iter().map(Cover::from).collect());
    let mut boxes: Vec<Vec<cover_fit::SpanBox>> = moving
        .iter()
        .map(|m| cover::span_boxes(m, None, width, height))
        .collect();
    let mut ids = Vec::with_capacity(moving.len());
    let mut notes = Vec::new();
    for (i, m) in moving.iter().enumerate() {
        let others: Vec<cover_fit::SpanBox> = boxes
            .iter()
            .enumerate()
            .filter(|&(j, _)| j != i)
            .flat_map(|(_, bs)| bs.iter().copied())
            .collect();
        let placement = m.commands_avoiding(&others, width, height);
        boxes[i] = cover::span_boxes(m, Some(placement.size), width, height);
        if placement.grew {
            log::info!(
                "the cover at {:.2} s grew to fit {:?}",
                m.cover.start,
                m.cover.text
            );
            notes.push(format!("{} {GROW_NOTE}", mmss(m.cover.start)));
        }
        if let Some(issue) = placement.issue {
            let why = match issue {
                cover_fit::FitIssue::NoRoom => NO_ROOM_NOTE,
                cover_fit::FitIssue::Unmeasured => UNMEASURED_NOTE,
            };
            log::warn!(
                "the cover at {:.2} s needs review ({issue:?}): {:?}",
                m.cover.start,
                m.cover.text
            );
            notes.push(format!("{} {why}", mmss(m.cover.start)));
        }
        let id = apply(api, project, placement.add)?
            .created_id
            .ok_or("a cover was not placed".to_owned())?;
        for command in (placement.then)(id.clone()) {
            apply(api, project, command)?;
        }
        ids.push(id);
    }
    Ok((ids, notes))
}

/// One request, its reply or the refusal's sentence.
fn call(api: &mut Api, request: Request) -> Result<Reply, String> {
    match api.dispatch(request) {
        Response::Result(reply) => Ok(reply),
        Response::Error(error) => Err(error.message),
    }
}

fn view_of(reply: Reply) -> Result<Box<EditorView>, String> {
    match reply {
        Reply::View(view) => Ok(view),
        _ => Err("the API answered without the project".into()),
    }
}

fn apply(api: &mut Api, project: &str, command: Command) -> Result<Box<EditorView>, String> {
    view_of(call(
        api,
        Request::EditApply {
            path: project.to_owned(),
            command: Box::new(command),
        },
    )?)
}

fn save(api: &mut Api, project: &str) -> Done {
    call(
        api,
        Request::ProjectSave {
            path: project.to_owned(),
            name: None,
        },
    )?;
    Ok(())
}

/// Puts `file` in the project's bin; its media id.
fn import(api: &mut Api, project: &str, file: &Path) -> Result<String, String> {
    let name = file.to_string_lossy().into_owned();
    let view = view_of(call(
        api,
        Request::MediaImport {
            path: project.to_owned(),
            file: name.clone(),
        },
    )?)?;
    if let Some(id) = view.created_id {
        return Ok(id);
    }
    // Already in the bin, from a build that stopped part way.
    view.project
        .media
        .iter()
        .find(|m| Path::new(&m.path) == file)
        .map(|m| m.id.clone())
        .ok_or(format!("{name} did not go into the project"))
}

/// A clip of `media` at `start` on the lowest free lane; its id.
fn add_clip(api: &mut Api, project: &str, media: &str, start: f64) -> Result<String, String> {
    apply(
        api,
        project,
        Command::AddClipAtFirstFree {
            media_id: media.to_owned(),
            start,
        },
    )?
    .created_id
    .ok_or(format!("no clip of {media} was placed"))
}

/// `samples` made `ratio` times as long (under 1: shorter) at the same
/// pitch.
fn shorten(samples: &[f32], ratio: f64) -> Vec<f32> {
    if !(ratio.is_finite() && ratio > 0.0) || samples.is_empty() {
        return samples.to_vec();
    }
    let mut given = false;
    let source = |into: &mut Vec<f32>| {
        if given {
            return false;
        }
        given = true;
        into.extend_from_slice(samples);
        true
    };
    let mut stretch = concat_stretch::Stretch::new(
        elevenlabs::SAMPLE_RATE,
        1,
        concat_stretch::Constant(1.0 / ratio),
        source,
        Some(samples.len() as u64),
    );
    let mut out = vec![0.0; (samples.len() as f64 * ratio).floor() as usize];
    stretch.render(&mut out);
    out
}

/// Mono samples as a 16-bit PCM WAV file.
fn wav_bytes(samples: &[f32], rate: u32) -> Vec<u8> {
    let data = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data.to_le_bytes());
    for s in samples {
        let v = (s.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// The source's frames, small, for the caption-edge search: decoded in
/// order and kept, so the search's walk frame by frame either way costs a
/// seek a second rather than one a frame.
struct FrameReader {
    decoder: Decoder,
    fps: f64,
    cache: BTreeMap<u64, edges::Frame>,
    /// The last frame decoded.
    at: Option<u64>,
}

impl FrameReader {
    /// A reader of `path`, or `None` (logged) when it cannot be opened: the
    /// search then keeps Gemini's times, widened.
    fn open(path: &Path, info: &SourceInfo) -> Option<FrameReader> {
        let width = SCAN_WIDTH.min(info.width.max(2)) & !1;
        let height = even(f64::from(width) * f64::from(info.height) / f64::from(info.width.max(1)));
        let options = DecodeOptions::default().scaled_to(width, height);
        match Decoder::open(path, &options) {
            Ok(decoder) => Some(FrameReader {
                decoder,
                fps: info.fps(),
                cache: BTreeMap::new(),
                at: None,
            }),
            Err(e) => {
                log::warn!("cannot read the frames of {}: {e}", path.display());
                None
            }
        }
    }

    /// The frame shown at `t`, or `None` past the end.
    fn frame(&mut self, t: f64) -> Option<edges::Frame> {
        if !(t.is_finite() && t >= 0.0) {
            return None;
        }
        let want = (t * self.fps).round() as u64;
        if let Some(frame) = self.cache.get(&want) {
            return Some(frame.clone());
        }
        let near = (self.fps * 2.0) as u64;
        let ahead = self.at.is_some_and(|at| at < want && want - at <= near);
        if !ahead {
            // A second back, so a walk backward finds its frames kept.
            let from = want.saturating_sub(self.fps as u64) as f64 / self.fps;
            let to = Rational::approximate(from).unwrap_or(Rational::ZERO);
            if let Err(e) = self.decoder.seek(to) {
                log::warn!("seek to {from:.2} s failed: {e}");
                return None;
            }
            self.at = None;
        }
        loop {
            match self.decoder.next_frame() {
                Ok(Some(frame)) => {
                    let index = match self.decoder.position() {
                        Some(p) => (p.as_f64() * self.fps).round() as u64,
                        None => self.at.map_or(0, |at| at + 1),
                    };
                    self.at = Some(index);
                    if frame.bytes_per_pixel() == 4 {
                        let rgb = frame
                            .pixels()
                            .chunks_exact(4)
                            .flat_map(|p| [p[0], p[1], p[2]])
                            .collect();
                        self.cache.insert(
                            index,
                            edges::Frame {
                                width: frame.width(),
                                height: frame.height(),
                                rgb,
                            },
                        );
                    }
                    if index >= want {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    log::warn!("decoding a frame failed: {e}");
                    break;
                }
            }
        }
        while self.cache.len() > SCAN_CACHE {
            let first = *self.cache.keys().next()?;
            let last = *self.cache.keys().next_back()?;
            let far = if want.abs_diff(first) > want.abs_diff(last) {
                first
            } else {
                last
            };
            self.cache.remove(&far);
        }
        self.cache.get(&want).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::ApiAi;
    use crate::analysis::{Analysis, VoiceSeg};
    use crate::gemini::Client;
    use crate::job::{AiBackend, Gender, Source, Step};
    use crate::script::{Script, VoiceLine};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::Ordering;

    /// A reply: status, extra headers, body.
    type Reply = (u16, Vec<(String, String)>, String);

    /// A stand-in for Google that answers every request with `answer`
    /// (given the request line and the server's base URL) and keeps each
    /// request line. It runs until the test process ends.
    fn stand_in(
        answer: impl Fn(&str, &str) -> Reply + Send + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (kept, own) = (Arc::clone(&seen), base.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0u8; length];
                reader.read_exact(&mut body).unwrap();
                kept.lock().unwrap().push(first.trim().to_owned());
                let (status, headers, body) = answer(first.trim(), &own);
                let mut text = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in headers {
                    text.push_str(&format!("{k}: {v}\r\n"));
                }
                text.push_str("\r\n");
                text.push_str(&body);
                let _ = stream.write_all(text.as_bytes());
            }
        });
        (base, seen)
    }

    fn refuse() -> Reply {
        (400, Vec::new(), r#"{"error":{"message":"no"}}"#.to_owned())
    }

    fn env(dir: &Path, base: &str) -> Env {
        let api = Api::with_dirs(
            concat_api::AppDirs::under(&dir.join("app")),
            Arc::new(|_| {}),
        );
        let config_dir = dir.join("config");
        let profile = crate::lang::load(&config_dir).unwrap().remove(0);
        Env {
            api,
            ai: Box::new(ApiAi::new(Client::new(
                base,
                "KEY".into(),
                "gemini-x".into(),
            ))),
            profile,
            config_dir,
            ytdlp: None,
            cookies: None,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    fn spec(dir: &Path) -> JobSpec {
        JobSpec {
            id: "j1".into(),
            source: Source::File(dir.join("in.mp4")),
            language: "ph".into(),
            gender: Gender::Female,
            project_dir: dir.join("projects").join("j1"),
            gemini_model: "gemini-x".into(),
            ai_backend: AiBackend::ApiKey,
            agy_model: "gemini-4-carbon-medium".into(),
            verify: false,
            voice_single_take: false,
            ad_safe: false,
            voice: None,
        }
    }

    /// Writes the marker of each of `steps` in the job's batch folder.
    fn done(spec: &JobSpec, steps: &[(Step, String)]) {
        let batch = spec.project_dir.join("batch");
        std::fs::create_dir_all(&batch).unwrap();
        for (step, text) in steps {
            std::fs::write(batch.join(step.file()), text).unwrap();
        }
    }

    fn analysis() -> Analysis {
        Analysis {
            language_source: "Mongolian".into(),
            product: "X".into(),
            offers: Vec::new(),
            voice: vec![VoiceSeg {
                start: 0.0,
                end: 2.0,
                text_original: "a".into(),
                meaning: "a".into(),
            }],
            texts: Vec::new(),
        }
    }

    fn script(line: &str) -> String {
        serde_json::to_string(&Script {
            voice: vec![VoiceLine {
                seg: 0,
                text: line.into(),
                vi: None,
            }],
            texts: Vec::new(),
        })
        .unwrap()
    }

    fn run_collecting(spec: &JobSpec, env: &mut Env) -> (JobState, Vec<Progress>) {
        let mut seen = Vec::new();
        let state = run(spec, env, &mut |p| seen.push(p));
        (state, seen)
    }

    #[test]
    fn partial_step_file_is_redone() {
        let tmp = tempfile::tempdir().unwrap();
        let (base, seen) = stand_in(|_, _| refuse());
        let spec = spec(tmp.path());
        done(&spec, &[(Step::Download, "not a video".into())]);
        let batch = spec.project_dir.join("batch");
        std::fs::write(batch.join("analysis.json.part"), "{").unwrap();
        let mut env = env(tmp.path(), &base);
        let (state, reports) = run_collecting(&spec, &mut env);
        assert!(matches!(state, JobState::Failed(_)), "{state:?}");
        assert!(
            reports
                .iter()
                .any(|p| p.step == Step::Analyze && p.fraction < 1.0),
            "Analyze was skipped: {reports:?}"
        );
        // Progress names the backend that is asked.
        assert!(
            reports
                .iter()
                .any(|p| p.message == "sending the video to Gemini API"),
            "{reports:?}"
        );
        let seen = seen.lock().unwrap();
        assert!(seen[0].contains("/upload/v1beta/files"), "{seen:?}");
        assert!(!batch.join("analysis.json").exists());
    }

    #[test]
    fn done_steps_are_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let (base, seen) = stand_in(|_, _| refuse());
        let spec = spec(tmp.path());
        done(
            &spec,
            &[
                (Step::Download, "not a video".into()),
                (Step::Analyze, serde_json::to_string(&analysis()).unwrap()),
                (Step::Script, script("Hello po")),
            ],
        );
        let mut env = env(tmp.path(), &base);
        let (state, reports) = run_collecting(&spec, &mut env);
        // The fake source cannot be split, so the run stops at Isolate.
        assert!(matches!(state, JobState::Failed(_)), "{state:?}");
        assert_eq!(reports.last().map(|p| p.step), Some(Step::Isolate));
        assert!(
            !reports.iter().any(|p| matches!(
                p.step,
                Step::Download | Step::Analyze | Step::Script
            ) && p.fraction < 1.0),
            "{reports:?}"
        );
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn foreign_currency_needs_review() {
        let tmp = tempfile::tempdir().unwrap();
        let (base, seen) = stand_in(|_, _| refuse());
        let spec = spec(tmp.path());
        done(
            &spec,
            &[
                (Step::Download, "not a video".into()),
                (Step::Analyze, serde_json::to_string(&analysis()).unwrap()),
                (Step::Script, script("50000₮ lang po!")),
                (Step::Isolate, "wav".into()),
                (Step::Voice, r#"{"lines":[],"review":[]}"#.into()),
                (Step::Build, r#"{"review":[]}"#.into()),
                (Step::Verify, r#"{"review":[]}"#.into()),
                (Step::Export, "exports/j1-ph.mp4".into()),
                (Step::Caption, "Buy now".into()),
            ],
        );
        let mut env = env(tmp.path(), &base);
        let (state, _) = run_collecting(&spec, &mut env);
        assert_eq!(
            state,
            JobState::NeedsReview(vec!["00:00 giá tiền ngoại tệ".into()])
        );
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn cancel_stops_between_steps() {
        let tmp = tempfile::tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let (base, seen) = stand_in(move |line, base| {
            if line.contains("/upload/v1beta/files") {
                // The user stops the job while the video uploads.
                flag.store(true, Ordering::Relaxed);
                let url = vec![("X-Goog-Upload-URL".to_owned(), format!("{base}/up"))];
                (200, url, "{}".to_owned())
            } else if line.starts_with("POST /up") {
                let file =
                    r#"{"file":{"name":"files/a","uri":"https://x/files/a","state":"ACTIVE"}}"#;
                (200, Vec::new(), file.to_owned())
            } else {
                refuse()
            }
        });
        let spec = spec(tmp.path());
        done(&spec, &[(Step::Download, "not a video".into())]);
        let mut env = env(tmp.path(), &base);
        env.cancel = cancel;
        let (state, _) = run_collecting(&spec, &mut env);
        assert_eq!(state, JobState::Cancelled);
        let seen = seen.lock().unwrap();
        assert!(
            !seen.iter().any(|l| l.contains("generateContent")),
            "{seen:?}"
        );
        // The video uploaded before the cancel is not left with Google.
        assert!(
            seen.iter()
                .any(|l| l.starts_with("DELETE /v1beta/files/a ")),
            "{seen:?}"
        );
        assert!(!spec.project_dir.join("batch/analysis.json").exists());
    }

    #[test]
    fn a_cancel_while_the_caption_is_written_is_a_cancel() {
        let tmp = tempfile::tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let (base, _seen) = stand_in(move |line, _| {
            if line.contains("generateContent") {
                // The user stops the job while the caption is asked for.
                flag.store(true, Ordering::Relaxed);
                let body =
                    serde_json::json!({"candidates":[{"content":{"parts":[{"text":"Buy now"}]}}]});
                (200, Vec::new(), body.to_string())
            } else {
                refuse()
            }
        });
        let spec = spec(tmp.path());
        done(
            &spec,
            &[
                (Step::Download, "not a video".into()),
                (Step::Analyze, serde_json::to_string(&analysis()).unwrap()),
                (Step::Script, script("Hello po")),
                (Step::Isolate, "wav".into()),
                (Step::Voice, r#"{"lines":[],"review":[]}"#.into()),
                (Step::Build, r#"{"review":[]}"#.into()),
                (Step::Verify, r#"{"review":[]}"#.into()),
                (Step::Export, "exports/j1-ph.mp4".into()),
            ],
        );
        let mut env = env(tmp.path(), &base);
        env.cancel = cancel;
        let (state, _) = run_collecting(&spec, &mut env);
        assert_eq!(state, JobState::Cancelled);
        assert!(!spec.project_dir.join("batch/caption.txt").exists());
    }

    fn text(id: &str, start: f64, end: f64, b: [u16; 4]) -> ScreenText {
        ScreenText {
            id: id.into(),
            start,
            end,
            box_permille: b,
            bg_color: "#ffffff".into(),
            text_color: "#000000".into(),
            text_original: "Сайн".into(),
            kind: crate::analysis::TextKind::Caption,
            keep: false,
        }
    }

    fn entry(start: f64, end: f64, b: [u16; 4]) -> CoverEntry {
        entry_of(&text("t1", start, end, b), start, end, "Hi".into())
    }

    /// f032's 快手: a platform's moving watermark.
    fn mark(start: f64, end: f64, b: [u16; 4]) -> ScreenText {
        let mut t = text("t6", start, end, b);
        t.text_original = "快手".into();
        t.kind = crate::analysis::TextKind::Graphic;
        t.bg_color = "#1b1917".into();
        t
    }

    #[test]
    fn a_platform_mark_is_covered_without_words() {
        let t = mark(3.0, 4.0, [650, 630, 46, 23]);
        assert_eq!(entry_of(&t, 3.0, 4.0, "Kwai".into()).text, "");
        for name in ["TikTok", "抖音", "CapCut", "小红书", "Kwai", "douyin"] {
            let mut t = t.clone();
            t.text_original = name.into();
            assert_eq!(entry_of(&t, 3.0, 4.0, name.into()).text, "", "{name}");
        }
        // A caption that only mentions an app keeps its words.
        let mut said = text("t1", 0.0, 1.0, [100, 700, 800, 80]);
        said.text_original = "Mua trên TikTok Shop ngay".into();
        assert_eq!(entry_of(&said, 0.0, 1.0, "Buy now".into()).text, "Buy now");
    }

    #[test]
    fn added_pieces_of_one_mark_become_one_moving_cover() {
        // A moving watermark sampled at three successive positions within
        // box size: every sampled position is keyed and no union static box
        // is held.
        let positions = [
            (2.5, 4.5, [617, 615, 53, 25]),
            (3.0, 4.0, [640, 630, 46, 23]),
            (3.5, 4.5, [620, 645, 54, 24]),
        ];
        let mut covers = vec![
            entry(0.0, 1.0, [150, 725, 700, 69]),
            entry_of(
                &mark(positions[1].0, positions[1].1, positions[1].2),
                positions[1].0,
                positions[1].1,
                "Kwai".into(),
            ),
        ];
        for (start, end, b) in [positions[0], positions[2]] {
            covers.push(entry_of(&mark(start, end, b), start, end, "Kwai".into()));
            let added = covers.len() - 1;
            join_added(&mut covers, added);
        }
        let moving = cover::merge_moving(covers.iter().map(Cover::from).collect());
        let marks: Vec<_> = moving
            .iter()
            .filter(|m| m.cover.text_original == "快手")
            .collect();
        assert_eq!(marks.len(), 1, "{moving:#?}");
        let one = marks[0];
        assert_eq!((one.cover.start, one.cover.end), (2.5, 4.5));
        assert!(one.cover.text.is_empty());
        // Box size is the largest single sighting, not a union static box.
        assert_eq!(one.cover.box_permille[2], 54);
        assert_eq!(one.cover.box_permille[3], 25);
        // Every sampled position is keyed.
        for (_, _, [x, y, w, h]) in positions {
            let want_x = (f64::from(x) + f64::from(w) / 2.0) / 1000.0 - 0.5;
            let want_y = (f64::from(y) + f64::from(h) / 2.0) / 1000.0 - 0.5;
            assert!(
                one.keys.iter().any(|k| {
                    (k.offset_x - want_x).abs() < 1e-9 && (k.offset_y - want_y).abs() < 1e-9
                }),
                "missing key for [{x},{y},{w},{h}] in {:?}",
                one.keys
            );
        }
        // The caption elsewhere is left alone.
        assert_eq!(moving.len(), 2);
    }

    #[test]
    fn join_added_keeps_wide_captions_same_start_and_gaps_apart() {
        // 1. Real 700-950-wide caption boxes are never joined (not Graphic /
        // platform marks), even when sharing text and overlapping in time.
        let mut wide = vec![
            entry(1.0, 3.0, [50, 120, 900, 80]),
            entry(2.0, 4.0, [25, 720, 950, 90]),
        ];
        join_added(&mut wide, 1);
        assert_eq!(wide.len(), 2);
        assert_eq!((wide[0].start, wide[0].end), (1.0, 3.0));
        assert_eq!((wide[1].start, wide[1].end), (2.0, 4.0));
        assert_eq!(
            cover::merge_moving(wide.iter().map(Cover::from).collect()).len(),
            2
        );

        let mut close_captions = vec![
            entry(1.0, 2.5, [150, 700, 700, 80]),
            entry(2.0, 3.5, [150, 710, 700, 80]),
        ];
        join_added(&mut close_captions, 1);
        assert_eq!(close_captions[0].end, 2.5);
        assert_eq!(close_captions[1].start, 2.0);

        // 2. Graphic marks whose centres are farther apart than the larger
        // box's own height (dy = 40 > 25, though <= 2*50) are not joined.
        let mut too_far = vec![
            entry_of(&mark(1.0, 3.0, [600, 600, 50, 25]), 1.0, 3.0, "".into()),
            entry_of(&mark(2.0, 4.0, [600, 640, 50, 25]), 2.0, 4.0, "".into()),
        ];
        join_added(&mut too_far, 1);
        assert_eq!(too_far.len(), 2);
        assert_eq!(too_far[0].end, 3.0);
        assert_eq!(
            cover::merge_moving(too_far.iter().map(Cover::from).collect()).len(),
            2
        );

        // 3. Same-start Graphic marks at different places are never unioned.
        let mut same_start = vec![
            entry_of(&mark(3.0, 4.0, [600, 600, 50, 25]), 3.0, 4.0, "".into()),
            entry_of(&mark(3.0, 4.0, [630, 610, 50, 25]), 3.0, 4.0, "".into()),
        ];
        join_added(&mut same_start, 1);
        assert_eq!(same_start.len(), 2);
        let boxes: Vec<[u16; 4]> = same_start.iter().map(|c| c.box_permille).collect();
        assert!(boxes.contains(&[600, 600, 50, 25]), "{boxes:?}");
        assert!(boxes.contains(&[630, 610, 50, 25]), "{boxes:?}");

        // 4. A time gap between nearby Graphic marks is never bridged.
        let mut gapped = vec![
            entry_of(&mark(1.0, 2.0, [600, 600, 50, 25]), 1.0, 2.0, "".into()),
            entry_of(&mark(2.5, 3.5, [620, 610, 50, 25]), 2.5, 3.5, "".into()),
        ];
        join_added(&mut gapped, 1);
        assert_eq!(gapped.len(), 2);
        assert_eq!((gapped[0].start, gapped[0].end), (1.0, 2.0));
        assert_eq!((gapped[1].start, gapped[1].end), (2.5, 3.5));
        assert_eq!(
            cover::merge_moving(gapped.iter().map(Cover::from).collect()).len(),
            2
        );
    }

    #[test]
    fn platform_marks_match_whole_tokens_only() {
        let graphic = |s: &str| {
            let mut t = mark(1.0, 2.0, [600, 600, 80, 30]);
            t.text_original = s.into();
            t
        };
        for yes in ["TikTok @shop", "Snack Video @abc", "抖音 @user", "#CapCut"] {
            assert!(is_platform_mark(&graphic(yes)), "should match: {yes}");
        }
        for no in [
            "Showreels 2026",
            "Kwaidan",
            "likee_fan",
            "快手菜",
            "unreels",
        ] {
            assert!(!is_platform_mark(&graphic(no)), "substring matched: {no}");
        }
    }

    #[test]
    fn review_merge_keeps_distinct_leftovers_and_drops_stale_build_grow() {
        let grow = format!("00:05 {GROW_NOTE}");
        let leftover = "00:03 chữ cũ còn sót".to_owned();
        let duck = "00:00 không giảm được nhạc nền".to_owned();

        // Distinct leftover notes at the same second are both kept; duplicate
        // grow notes are collapsed to one.
        let merged = merge_reviews(
            Vec::new(),
            Vec::new(),
            vec![duck.clone(), grow.clone()],
            ReviewFile {
                review: vec![leftover.clone(), leftover.clone(), grow.clone()],
                replaced_covers: false,
            },
        );
        assert_eq!(
            merged,
            vec![
                duck.clone(),
                grow.clone(),
                leftover.clone(),
                leftover.clone()
            ]
        );

        // When verify re-placed covers without growing 00:05, build's stale
        // grow note is dropped while build's duck note stays.
        let replaced = merge_reviews(
            Vec::new(),
            Vec::new(),
            vec![duck.clone(), grow],
            ReviewFile {
                review: vec![leftover.clone(), leftover.clone()],
                replaced_covers: true,
            },
        );
        assert_eq!(replaced, vec![duck, leftover.clone(), leftover]);
    }

    #[test]
    fn copies_of_a_caption_far_apart_are_not_joined() {
        let mut covers = vec![entry(1.0, 3.0, [100, 100, 200, 60])];
        covers.push(entry(1.0, 3.0, [100, 800, 200, 60]));
        join_added(&mut covers, 1);
        assert_eq!(covers.len(), 2);
        assert_eq!(
            cover::merge_moving(covers.iter().map(Cover::from).collect()).len(),
            2
        );
    }

    #[test]
    fn foreign_money_is_found_and_pesos_are_not() {
        let money = foreign_money();
        for yes in [
            "50000₮",
            "₮ 50 000",
            "only 10 USD",
            "$5 off",
            "100 MNT",
            "20 000 төгрөг",
            "99.000đ",
            "50.000 đồng",
        ] {
            assert!(money.is_match(yes), "{yes}");
        }
        for no in [
            "₱500",
            "PHP 500",
            "50% off",
            "Buy 3 take 1",
            "USD",
            "Call 0917",
        ] {
            assert!(!money.is_match(no), "{no}");
        }
    }

    #[test]
    fn currency_review_names_each_line_at_its_time() {
        let mut a = analysis();
        a.texts.push(text("t1", 3.2, 5.0, [100, 700, 800, 80]));
        let s = Script {
            voice: vec![VoiceLine {
                seg: 0,
                text: "₱500 lang".into(),
                vi: None,
            }],
            texts: vec![crate::script::TextLine {
                id: "t1".into(),
                text: "Only 50000₮".into(),
            }],
        };
        assert_eq!(currency_review(&a, &s), ["00:03 giá tiền ngoại tệ"]);
    }

    #[test]
    fn leftover_on_a_cover_grows_it_and_others_are_added() {
        let covers = vec![entry(1.0, 3.0, [100, 700, 800, 80])];
        let on = text("r0-1", 1.2, 3.0, [110, 700, 790, 85]);
        let again = text("r0-2", 1.0, 2.9, [100, 705, 800, 80]);
        let elsewhere = text("r0-3", 1.0, 3.0, [100, 100, 300, 80]);
        let later = text("r0-4", 6.0, 8.0, [100, 700, 800, 80]);
        let fixes = plan_fixes(&covers, &[on, again, elsewhere.clone(), later.clone()]);
        assert_eq!(fixes, [Fix::Grow(0), Fix::Add(elsewhere), Fix::Add(later)]);
    }

    #[test]
    fn overlaps_and_growth() {
        assert!((slot_overlap([0, 0, 100, 100], [50, 0, 100, 100]) - 0.5).abs() < 1e-9);
        assert!((slot_overlap([0, 0, 100, 100], [25, 25, 50, 50]) - 1.0).abs() < 1e-9);
        assert_eq!(grow([100, 100, 500, 100], 0.04), [90, 98, 520, 104]);
        assert_eq!(grow([0, 0, 1000, 1000], 0.04), [0, 0, 1000, 1000]);
    }

    #[test]
    fn verify_texts_get_ids_of_their_own_and_kept_ones_go() {
        let mut found = analysis();
        let mut kept = text("t1", 0.0, 1.0, [0, 0, 100, 100]);
        kept.keep = true;
        found.texts = vec![
            text("t1", 0.0, 1.0, [0, 0, 100, 100]),
            kept,
            text("t2", 1.0, 2.0, [0, 0, 100, 100]),
        ];
        let ids: Vec<String> = leftovers(found, 1).into_iter().map(|t| t.id).collect();
        assert_eq!(ids, ["r1-1", "r1-2"]);
    }

    #[test]
    fn overlapping_spans_in_one_plate_hand_over_at_the_later_start() {
        // Gemini's t29 runs on past t30's start.
        let got = f032_covers(15.2);
        assert_eq!(got.len(), 4, "{got:#?}");
        for pair in got.windows(2) {
            assert!(
                pair[0].end <= pair[1].start + 1e-9,
                "two captions at once: {:?}",
                spans(&got)
            );
        }
        assert!((got[1].end - 14.8).abs() < 1e-9, "{:?}", spans(&got));
        assert!((got[2].start - 14.8).abs() < 1e-9, "{:?}", spans(&got));
    }

    #[test]
    fn a_leftover_on_a_settled_plate_grows_it() {
        // Verify's box for t30's words, inside the cover on the plate.
        let mut cover = entry(14.8, 18.8, [66, 692, 868, 135]);
        cover.bg = "#227800".into();
        let leftover = text("r1-1", 14.9, 18.7, [238, 754, 524, 93]);
        assert_eq!(plan_fixes(&[cover], &[leftover]), [Fix::Grow(0)]);
    }

    #[test]
    fn an_added_cover_fits_between_the_placed_ones() {
        let placed = [
            entry(0.0, 3.0, [66, 692, 868, 135]),
            entry(5.0, 8.0, [66, 692, 868, 135]),
        ];
        let placed: Vec<ScreenText> = placed.iter().enumerate().map(text_of).collect();
        let t = text("r1-1", 2.5, 6.0, [100, 700, 800, 110]);
        assert_eq!(
            added_bounds(&t, &placed, std::slice::from_ref(&t), 10.0),
            (3.0, 5.0)
        );
        // Inside a placed cover there is no room: the caller grows it.
        let inside = text("r1-2", 1.0, 2.0, [100, 700, 800, 110]);
        let (lower, upper) = added_bounds(&inside, &placed, &[], 10.0);
        assert_eq!(lower, upper);
        // Plate colours come only from plates where its plate is looked for.
        let mut far = text("t9", 0.0, 1.0, [100, 100, 300, 80]);
        far.bg_color = "#0000ff".into();
        let mut near = text("t8", 0.0, 1.0, [66, 692, 868, 135]);
        near.bg_color = "#227800".into();
        let lost = text("t10", 2.0, 3.0, [132, 845, 736, 97]);
        assert_eq!(
            colours_near(&lost, [far, near].iter()),
            [[0x22, 0x78, 0x00]]
        );
    }

    #[test]
    fn a_sticker_inside_a_caption_plate_does_not_cut_it() {
        let caption = text("t1", 0.0, 10.0, [66, 692, 868, 135]);
        let mut sticker = text("t2", 3.0, 4.0, [400, 720, 60, 30]);
        sticker.kind = crate::analysis::TextKind::Graphic;
        let all = [caption.clone(), sticker.clone()];
        assert_eq!(neighbour_bounds(&caption, all.iter(), 20.0), (0.0, 20.0));
        // A short caption in the plate is in its slot.
        sticker.kind = crate::analysis::TextKind::Caption;
        let all = [caption.clone(), sticker];
        assert_eq!(neighbour_bounds(&caption, all.iter(), 20.0), (0.0, 3.0));
    }

    #[test]
    fn one_slot_keeps_one_shade_and_one_box() {
        let mut a = text("t1", 0.0, 1.0, [66, 692, 868, 135]);
        a.bg_color = "#227800".into();
        let mut b = text("t2", 1.0, 2.0, [75, 701, 850, 119]);
        b.bg_color = "#237902".into();
        let mut c = text("t3", 1.0, 2.0, [650, 100, 46, 23]);
        c.bg_color = "#227800".into();
        let mut texts = [a, b, c];
        settle_slots(&mut texts);
        assert_eq!(texts[1].bg_color, "#227800");
        assert_eq!(texts[0].box_permille, [66, 692, 868, 135]);
        assert_eq!(texts[1].box_permille, [66, 692, 868, 135]);
        // Another place keeps its own box.
        assert_eq!(texts[2].box_permille, [650, 100, 46, 23]);
        // A short caption inside a long one's plate is in its slot.
        assert!(slot_overlap([238, 754, 524, 93], [110, 714, 780, 95]) > SLOT_OVERLAP);
    }

    #[test]
    fn neighbours_in_the_same_box_bound_the_search() {
        let b = [100, 700, 800, 80];
        let all = [
            text("t1", 0.0, 2.0, b),
            text("t2", 2.5, 4.0, b),
            text("t3", 3.0, 3.5, [100, 100, 300, 80]),
            text("t4", 6.0, 8.0, b),
        ];
        // Each gap is split halfway.
        assert_eq!(neighbour_bounds(&all[1], all.iter(), 10.0), (2.25, 5.0));
        assert_eq!(neighbour_bounds(&all[0], all.iter(), 10.0), (0.0, 2.25));
        assert_eq!(neighbour_bounds(&all[2], all.iter(), 10.0), (0.0, 10.0));
    }

    #[test]
    fn export_size_keeps_the_shape_at_width_1080() {
        assert_eq!(output_size(720, 1280), (1080, 1920));
        assert_eq!(output_size(1920, 1080), (1080, 608));
        assert_eq!(output_size(1080, 1080), (1080, 1080));
        assert_eq!(output_size(1080, 1350), (1080, 1350));
        assert_eq!(rate_of("30000/1001"), Some((30000, 1001)));
        assert_eq!(rate_of("0/0"), None);
    }

    #[test]
    fn wav_and_progress_helpers() {
        let wav = wav_bytes(&[0.0, 1.0, -1.0], 24_000);
        assert_eq!(wav.len(), 44 + 6);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(i16::from_le_bytes([wav[46], wav[47]]), i16::MAX);
        assert_eq!(fraction_of(f32::NAN), 0.0);
        assert_eq!(fraction_of(f32::INFINITY), 0.0);
        assert_eq!(fraction_of(1.5), 1.0);
        assert_eq!(
            part_of(Path::new("a/b.json")),
            PathBuf::from("a/b.json.part")
        );
        assert_eq!(rgb_of("#0a0B0c"), Some([10, 11, 12]));
        assert_eq!(rgb_of("white"), None);
    }

    #[test]
    fn a_voice_without_an_id_is_refused_before_elevenlabs() {
        let tmp = tempfile::tempdir().unwrap();
        let (base, seen) = stand_in(|_, _| refuse());
        let spec = spec(tmp.path());
        done(
            &spec,
            &[
                (Step::Download, "not a video".into()),
                (Step::Analyze, serde_json::to_string(&analysis()).unwrap()),
                (Step::Script, script("Hello po")),
                (Step::Isolate, "wav".into()),
            ],
        );
        let mut env = env(tmp.path(), &base);
        env.profile.voice_female = "TODO pick a voice".into();
        let (state, _) = run_collecting(&spec, &mut env);
        match state {
            JobState::Failed(why) => assert!(why.contains("voice_female"), "{why}"),
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(seen.lock().unwrap().is_empty());
    }

    /// With the re-check off (the default), Verify exports no draft and
    /// asks no AI: verify.json is written at once and the build's own
    /// review notes are the review.
    #[test]
    fn verify_off_exports_nothing_and_asks_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let (base, seen) = stand_in(|_, _| refuse());
        let spec = spec(tmp.path());
        assert!(!spec.verify);
        let duck = "00:00 không giảm được nhạc nền";
        done(
            &spec,
            &[
                (Step::Download, "not a video".into()),
                (Step::Analyze, serde_json::to_string(&analysis()).unwrap()),
                (Step::Script, script("Hello po")),
                (Step::Isolate, "wav".into()),
                (Step::Voice, r#"{"lines":[],"review":[]}"#.into()),
                (Step::Build, format!(r#"{{"review":["{duck}"]}}"#)),
                (Step::Export, "exports/j1-ph.mp4".into()),
                (Step::Caption, "Buy now".into()),
            ],
        );
        let mut env = env(tmp.path(), &base);
        let began = Instant::now();
        let (state, reports) = run_collecting(&spec, &mut env);
        assert!(began.elapsed() < Duration::from_secs(5));
        assert_eq!(state, JobState::NeedsReview(vec![duck.into()]));
        assert!(
            reports
                .iter()
                .any(|p| p.step == Step::Verify && p.fraction >= 1.0),
            "{reports:?}"
        );
        let batch = spec.project_dir.join("batch");
        let kept: ReviewFile = read_json(&batch.join(Step::Verify.file())).unwrap();
        assert!(kept.review.is_empty() && !kept.replaced_covers);
        assert!(!batch.join("draft.mp4").exists());
        // No request reached the AI.
        assert!(seen.lock().unwrap().is_empty());
    }

    /// A job rerun from the Voice step: the new `vo/0.wav` is longer than
    /// the one the first build placed, under the same path. Build starts
    /// from a new project, so the line goes in at its new length, not at the
    /// length the old project's bin probed.
    #[test]
    fn a_rebuild_places_a_replaced_voice_at_its_new_length() {
        let tmp = tempfile::tempdir().unwrap();
        let spec = spec(tmp.path());
        let batch = spec.project_dir.join("batch");
        std::fs::create_dir_all(batch.join("vo")).unwrap();
        let voice = batch.join("vo").join("0.wav");
        let rate = elevenlabs::SAMPLE_RATE;
        let wav_of = |seconds: usize| wav_bytes(&vec![0.0; seconds * rate as usize], rate);
        std::fs::write(&voice, wav_of(1)).unwrap();
        let mut env = env(tmp.path(), "http://127.0.0.1:9");
        let mut report = |_: Progress| {};
        let mut job = Job {
            spec: &spec,
            env: &mut env,
            report: &mut report,
            batch: batch.clone(),
        };
        let project = job.project();
        let video = VideoSettings::default();

        // The first build: the one-second line placed, saved, and the
        // project let go as the process ends.
        job.create_project(video).unwrap();
        let api = &mut job.env.api;
        let media = import(api, &project, &voice).unwrap();
        add_clip(api, &project, &media, 0.0).unwrap();
        save(api, &project).unwrap();
        call(
            api,
            Request::ProjectClose {
                path: project.clone(),
                save: false,
            },
        )
        .unwrap();
        assert!(spec.project_dir.join("concat.json").is_file());

        // The voice is read again, three seconds long, to the same file,
        // and Build runs again.
        std::fs::write(&voice, wav_of(3)).unwrap();
        job.create_project(video).unwrap();
        let api = &mut job.env.api;
        let media = import(api, &project, &voice).unwrap();
        let clip = add_clip(api, &project, &media, 0.0).unwrap();
        let view = view_of(
            call(
                api,
                Request::ProjectGet {
                    path: project.clone(),
                },
            )
            .unwrap(),
        )
        .unwrap();
        // Nothing of the old project's bin is left.
        assert_eq!(view.project.media.len(), 1, "{:?}", view.project.media);
        let length = view
            .project
            .media
            .iter()
            .find(|m| m.id == media)
            .and_then(|m| m.duration)
            .unwrap();
        assert!(
            (length - 3.0).abs() < 0.05,
            "the new voice is placed as {length} s long, not 3 s"
        );
        let clips = &view.project.active().clips;
        assert_eq!(clips.len(), 1);
        assert_eq!(clips[0].id, clip);
    }

    /// One second of sound per word, and the rewrite's answers by segment;
    /// every call counted.
    struct FakeLines {
        speaks: Vec<usize>,
        rewrites: Vec<Vec<(usize, f64)>>,
        fail_rewrite: bool,
    }

    impl Lines for FakeLines {
        fn speak(&mut self, seg: usize, text: &str) -> Result<Vec<f32>, Stop> {
            self.speaks.push(seg);
            let words = text.split_whitespace().count();
            Ok(vec![0.0; words * elevenlabs::SAMPLE_RATE as usize])
        }

        fn rewrite(&mut self, long: &[(usize, f64)]) -> Result<Vec<(usize, String)>, Stop> {
            self.rewrites.push(long.to_vec());
            if self.fail_rewrite {
                return Err(Stop::Failed("no".into()));
            }
            Ok(long
                .iter()
                .map(|&(seg, _)| {
                    let text = match seg {
                        1 => "a b c d e",
                        2 => "a b c d e f g",
                        _ => "a b",
                    };
                    (seg, text.to_owned())
                })
                .collect())
        }
    }

    fn fake_lines(fail_rewrite: bool) -> FakeLines {
        FakeLines {
            speaks: Vec::new(),
            rewrites: Vec::new(),
            fail_rewrite,
        }
    }

    #[test]
    fn long_lines_are_rewritten_in_one_question_then_sped_up() {
        let slots: Vec<Slot> = (0..4)
            .map(|i| Slot {
                start: f64::from(i) * 5.0,
                end: f64::from(i) * 5.0 + 4.0,
                room_after: 0.0,
            })
            .collect();
        let texts = ["a b", "a b c d e f", "a b c d e f g h", "a b c d e"]
            .map(String::from)
            .to_vec();
        let mut lines = fake_lines(false);
        let got = fit_lines(&mut lines, texts.clone(), &slots).unwrap();
        // One question for the three long lines, each asked a little under
        // its four seconds.
        assert_eq!(lines.rewrites, vec![vec![(1, 3.5), (2, 3.5), (3, 3.5)]]);
        // Never more than two reads a line.
        for seg in 0..4 {
            let reads = lines.speaks.iter().filter(|&&s| s == seg).count();
            assert!(reads <= 2, "segment {seg} read {reads} times");
        }
        assert_eq!(lines.speaks, [0, 1, 2, 3, 1, 2, 3]);
        let rate = elevenlabs::SAMPLE_RATE as usize;
        // Fits as written.
        assert_eq!((got[0].samples.len(), got[0].too_long), (2 * rate, false));
        // Five seconds rewritten into four: a quarter faster fits.
        assert_eq!(got[1].text, "a b c d e");
        assert_eq!((got[1].samples.len(), got[1].too_long), (4 * rate, false));
        // Seven seconds: a quarter faster is not enough; kept and marked.
        assert!(got[2].too_long);
        assert_eq!(got[2].samples.len(), 7 * rate * 4 / 5);
        // Rewritten short enough to fit.
        assert_eq!((got[3].samples.len(), got[3].too_long), (2 * rate, false));

        // Nothing too long: no question at all.
        let mut lines = fake_lines(false);
        fit_lines(&mut lines, vec!["a".into(), "b c".into()], &slots[..2]).unwrap();
        assert!(lines.rewrites.is_empty());
        assert_eq!(lines.speaks, [0, 1]);

        // A failed rewrite keeps the lines, sped up or marked, and asks no
        // more.
        let mut lines = fake_lines(true);
        let got = fit_lines(&mut lines, texts, &slots).unwrap();
        assert_eq!(lines.rewrites.len(), 1);
        assert_eq!(lines.speaks, [0, 1, 2, 3]);
        assert!(got[1].too_long && got[2].too_long);
        assert!(!got[3].too_long);
        assert_eq!(got[3].samples.len(), 4 * rate);
    }

    #[test]
    fn a_longer_rewrite_keeps_the_shorter_original() {
        struct WordierLines {
            speaks: Vec<usize>,
            rewrites: usize,
        }

        impl Lines for WordierLines {
            fn speak(&mut self, seg: usize, text: &str) -> Result<Vec<f32>, Stop> {
                self.speaks.push(seg);
                let words = text.split_whitespace().count();
                Ok(vec![0.0; words * elevenlabs::SAMPLE_RATE as usize])
            }

            fn rewrite(&mut self, long: &[(usize, f64)]) -> Result<Vec<(usize, String)>, Stop> {
                self.rewrites += 1;
                Ok(long
                    .iter()
                    .map(|&(seg, _)| {
                        let text = match seg {
                            // Longer than the 5-word original: 6 s > 5 s.
                            0 => "one two three four five six",
                            // Same length as the 5-word original: not shorter.
                            _ => "v w x y z",
                        };
                        (seg, text.to_owned())
                    })
                    .collect())
            }
        }

        let slots = [
            Slot {
                start: 0.0,
                end: 4.0,
                room_after: 0.0,
            },
            Slot {
                start: 5.0,
                end: 9.0,
                room_after: 0.0,
            },
        ];
        let mut lines = WordierLines {
            speaks: Vec::new(),
            rewrites: 0,
        };
        let got = fit_lines(
            &mut lines,
            vec!["a b c d e".into(), "p q r s t".into()],
            &slots,
        )
        .unwrap();
        assert_eq!(lines.rewrites, 1);
        assert_eq!(lines.speaks, [0, 1, 0, 1]);
        // Both rewrites were no shorter than the 5 s originals, so the
        // originals are kept and sped up within 1.25x with no review note.
        assert_eq!(got[0].text, "a b c d e");
        assert!(!got[0].too_long);
        assert_eq!(got[1].text, "p q r s t");
        assert!(!got[1].too_long);
        let rate = elevenlabs::SAMPLE_RATE as usize;
        assert_eq!(got[0].samples.len(), 4 * rate);
        assert_eq!(got[1].samples.len(), 4 * rate);
    }

    #[test]
    fn rewrite_keeps_usable_lines_and_ignores_bad_ones() {
        // Requested original segments: 1, 3, 5, 7 (indexed 0..4 in the reply).
        let long = [(1, 3.0), (3, 2.5), (5, 4.0), (7, 3.5)];
        let reply = serde_json::json!({
            "voice": [
                {"seg": 2, "text": "  short five  "},
                {"seg": 1, "text": "   "},
                {"seg": 99, "text": "out of range"},
                {"seg": "bad", "text": "wrong seg type"},
                {"seg": 0},
                {"seg": 0, "text": "short one"},
                {"seg": 0, "text": "duplicate one"}
            ]
        });
        let got = parse_rewrites(&reply, &long).unwrap();
        assert_eq!(
            got,
            vec![(1, "short one".to_owned()), (5, "short five".to_owned())]
        );
        assert!(parse_rewrites(&serde_json::json!({"texts": []}), &long).is_err());
    }

    #[test]
    fn voice_progress_stays_under_one_until_done() {
        let mut seen = Vec::new();
        for read in 0..4 {
            seen.push(voice_progress(read, 4, None));
        }
        seen.push(0.7);
        for done in 0..3 {
            seen.push(voice_progress(4, 4, Some((done, 3))));
        }
        assert!(seen.iter().all(|&f| (0.0..1.0).contains(&f)), "{seen:?}");
        for pair in seen.windows(2) {
            assert!(pair[0] <= pair[1], "progress went backwards: {seen:?}");
        }
    }

    #[test]
    fn a_line_that_does_not_fit_never_runs_past_the_video() {
        let slot = |start, end| Slot {
            start,
            end,
            room_after: 0.0,
        };
        // The last line, 4 s from 8 s in a 10 s video: back into the
        // silence after the line before (ends at 5 s).
        assert_eq!(review_start(&slot(8.0, 9.0), 4.0, 5.0, 10.0, 10.0), 6.0);
        // Too long even for that silence: over the line before, ending
        // with the video.
        assert_eq!(review_start(&slot(8.0, 9.0), 7.0, 5.0, 10.0, 10.0), 3.0);
        // A middle line keeps clear of the next as far as the one before
        // allows, and may then run on into it.
        assert_eq!(review_start(&slot(4.0, 5.0), 3.0, 2.0, 6.0, 20.0), 3.0);
        assert_eq!(review_start(&slot(4.0, 5.0), 5.0, 2.0, 6.0, 20.0), 2.0);
        // Longer than the video: from its start.
        assert_eq!(review_start(&slot(1.0, 2.0), 12.0, 0.0, 10.0, 10.0), 0.0);
        for (start, spoken, prev) in [(8.0, 4.0, 5.0), (9.5, 2.0, 9.0), (0.0, 9.9, 0.0)] {
            let at = review_start(&slot(start, start + 0.5), spoken, prev, 10.0, 10.0);
            assert!(at + spoken <= 10.0 + 1e-9, "{start} {spoken}: {at}");
        }
    }

    #[test]
    fn a_stretched_line_is_never_longer_than_asked() {
        assert_eq!(shorten(&vec![0.0; 1001], 0.5).len(), 500);
    }

    #[test]
    fn a_kept_foreign_price_is_still_flagged() {
        let mut a = analysis();
        let mut price = text("t1", 61.0, 63.0, [100, 700, 800, 80]);
        price.text_original = "29 900₮".into();
        price.keep = true;
        a.texts.push(price);
        let s = Script {
            voice: vec![VoiceLine {
                seg: 0,
                text: "Order na".into(),
                vi: None,
            }],
            texts: Vec::new(),
        };
        assert_eq!(currency_review(&a, &s), ["01:01 giá tiền ngoại tệ"]);
    }

    #[test]
    fn almost_9_16_keeps_its_own_shape() {
        assert_eq!(output_size(1080, 1918), (1080, 1918));
        assert_eq!(output_size(1080, 1920), (1080, 1920));
        assert_eq!(output_size(608, 1080), (1080, 1920));
        assert_eq!(output_size(720, 1300), (1080, 1950));
    }

    #[test]
    fn the_cover_scan_stops_on_cancel() {
        let mut a = analysis();
        a.texts.push(text("t1", 1.0, 2.0, [100, 700, 800, 80]));
        let s = Script {
            voice: Vec::new(),
            texts: vec![crate::script::TextLine {
                id: "t1".into(),
                text: "Hi".into(),
            }],
        };
        let info = SourceInfo {
            width: 720,
            height: 1280,
            rate_num: 30,
            rate_den: 1,
            duration: 10.0,
        };
        let cancel = AtomicBool::new(true);
        let mut review = Vec::new();
        let got = covers_for(&a, &s, &info, &[], &mut |_| None, &cancel, &mut review);
        assert!(matches!(got, Err(Stop::Cancelled)), "{got:?}");
        cancel.store(false, Ordering::Relaxed);
        let got = covers_for(&a, &s, &info, &[], &mut |_| None, &cancel, &mut review).unwrap();
        assert_eq!(got.len(), 1);
    }

    const PINK: [u8; 3] = [0x9d, 0x73, 0x72];
    const PLATE_GREEN: [u8; 3] = [0x16, 0x6c, 0x0e];

    /// A 240 by 426 scan frame of the f032 footage's shape: a pink
    /// background and, when there is one, a green caption plate over
    /// `plate` with two lines of white words on it.
    fn caption_frame(plate: Option<[u16; 4]>) -> edges::Frame {
        let (w, h) = (240u32, 426u32);
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for row in 0..h {
            for col in 0..w {
                let (px, py) = (col * 1000 / w, row * 1000 / h);
                let colour = match plate.map(|p| p.map(u32::from)) {
                    Some([x, y, bw, bh])
                        if (x..x + bw).contains(&px) && (y..y + bh).contains(&py) =>
                    {
                        let (fx, fy) = ((px - x) * 100 / bw, (py - y) * 100 / bh);
                        let words = (10..90).contains(&fx)
                            && ((20..40).contains(&fy) || (60..80).contains(&fy));
                        if words { [255, 255, 255] } else { PLATE_GREEN }
                    }
                    _ => PINK,
                };
                rgb.extend_from_slice(&colour);
            }
        }
        edges::Frame {
            width: w,
            height: h,
            rgb,
        }
    }

    // f032's plates as the source shows them (scan of the real frames).
    const EARLY: [u16; 4] = [30, 700, 940, 115];
    const ONE_LINE: [u16; 4] = [61, 692, 875, 125];
    const TWO_LINES: [u16; 4] = [83, 683, 828, 145];

    /// The f032 acceptance run's covers: four captions one after another in
    /// the one green plate near the bottom, Gemini's boxes for them smaller
    /// than the plate or beside it, and the last one's colour wrong.
    /// Gemini's t29 ends at `t29_end` (14.8 in the run).
    fn f032_covers(t29_end: f64) -> Vec<CoverEntry> {
        let (early, one_line, two_lines) = (EARLY, ONE_LINE, TWO_LINES);
        let shown = |t: f64| match t {
            t if t < 6.9 => None,
            t if t < 10.8 => Some(early),
            t if t < 14.8 => Some(one_line),
            t if t < 18.8 => Some(two_lines),
            _ => Some(one_line),
        };
        let pictures: Vec<(Option<[u16; 4]>, edges::Frame)> =
            [None, Some(early), Some(one_line), Some(two_lines)]
                .into_iter()
                .map(|p| (p, caption_frame(p)))
                .collect();
        let duration = 22.633333;
        let mut frames = |t: f64| {
            if !(0.0..=duration).contains(&t) {
                return None;
            }
            let want = shown(t);
            pictures
                .iter()
                .find(|(p, _)| *p == want)
                .map(|(_, f)| f.clone())
        };
        // Gemini's texts, as analysis.json has them.
        let mut a = analysis();
        let mut t28 = text("t28", 6.9, 10.8, [40, 713, 920, 96]);
        let mut t29 = text("t29", 10.8, t29_end, [110, 714, 780, 95]);
        let mut t30 = text("t30", 14.8, 18.8, [238, 754, 524, 93]);
        let mut t33 = text("t33", 18.8, 22.633333, [132, 845, 736, 97]);
        for t in [&mut t28, &mut t29, &mut t30] {
            t.bg_color = "#166c0e".into();
        }
        t33.bg_color = "#9d7372".into();
        a.texts = vec![t28, t29, t30, t33];
        let s = Script {
            voice: Vec::new(),
            texts: ["t28", "t29", "t30", "t33"]
                .into_iter()
                .map(|id| crate::script::TextLine {
                    id: id.into(),
                    text: format!("words of {id}"),
                })
                .collect(),
        };
        let info = SourceInfo {
            width: 720,
            height: 1280,
            rate_num: 30,
            rate_den: 1,
            duration,
        };
        let cancel = AtomicBool::new(false);
        let mut review = Vec::new();
        covers_for(&a, &s, &info, &[], &mut frames, &cancel, &mut review).unwrap()
    }

    /// The covers' spans, for messages.
    fn spans(covers: &[CoverEntry]) -> Vec<(f64, f64)> {
        covers.iter().map(|c| (c.start, c.end)).collect()
    }

    #[test]
    fn successive_captions_in_one_plate_take_turns_and_its_colour() {
        let got = f032_covers(14.8);
        assert_eq!(got.len(), 4, "{got:#?}");
        let spans: Vec<(f64, f64)> = got.iter().map(|c| (c.start, c.end)).collect();
        // One caption at a time: each ends by the next one's start.
        for pair in got.windows(2) {
            assert!(
                pair[0].end <= pair[1].start + 1e-9,
                "two captions at once: {spans:?}"
            );
        }
        assert!((got[1].end - 14.8).abs() < 0.31, "{spans:?}");
        assert!((got[2].start - 14.8).abs() < 0.31, "{spans:?}");
        assert!((got[3].start - 18.8).abs() < 0.31, "{spans:?}");
        // Every cover is the plate's colour and hides the plate it is on.
        let covers_plate = |b: [u16; 4], p: [u16; 4]| {
            let [x, y, w, h] = b.map(i32::from);
            let [px, py, pw, ph] = p.map(i32::from);
            x <= px + 5 && y <= py + 5 && x + w >= px + pw - 5 && y + h >= py + ph - 5
        };
        for (cover, plate) in got.iter().zip([EARLY, ONE_LINE, TWO_LINES, ONE_LINE]) {
            assert_eq!(cover.bg, "#166c0e", "{cover:?}");
            assert!(
                covers_plate(cover.box_permille, plate),
                "{:?} does not hide {plate:?}",
                cover.box_permille
            );
        }
    }

    /// The first caption of f032 shows from 6.9 s; a scene cut at 6.6 s
    /// pulls the cover's start back onto it, and the cover still ends on
    /// the plate change at 10.8 s (no cut near).
    #[test]
    fn a_cover_starts_on_the_scene_cut_near_it() {
        let duration = 22.633333;
        let early = caption_frame(Some(EARLY));
        let none = caption_frame(None);
        let mut frames = |t: f64| {
            (0.0..=duration).contains(&t).then(|| {
                if (6.9..10.8).contains(&t) {
                    early.clone()
                } else {
                    none.clone()
                }
            })
        };
        let mut a = analysis();
        let mut t = text("t28", 6.9, 10.8, [40, 713, 920, 96]);
        t.bg_color = "#166c0e".into();
        a.texts = vec![t];
        let s = Script {
            voice: Vec::new(),
            texts: vec![crate::script::TextLine {
                id: "t28".into(),
                text: "Peel and stick".into(),
            }],
        };
        let info = SourceInfo {
            width: 720,
            height: 1280,
            rate_num: 30,
            rate_den: 1,
            duration,
        };
        let cancel = AtomicBool::new(false);
        let mut review = Vec::new();
        let plain = covers_for(&a, &s, &info, &[], &mut frames, &cancel, &mut review).unwrap();
        let cut = covers_for(&a, &s, &info, &[6.6], &mut frames, &cancel, &mut review).unwrap();
        assert!(plain[0].start > 6.7, "{:?}", spans(&plain));
        assert!((cut[0].start - 6.6).abs() < 1e-9, "{:?}", spans(&cut));
        assert!((cut[0].end - plain[0].end).abs() < 1e-9);
    }

    #[test]
    fn words_are_dark_on_a_light_plate_and_white_on_a_dark_one() {
        let on = |bg: &str| {
            let mut t = text("t1", 0.0, 1.0, [100, 700, 800, 80]);
            t.bg_color = bg.into();
            t.text_color = "#ffffff".into();
            entry_of(&t, 0.0, 1.0, "Hi".into()).fg
        };
        // A yellow banner and a white sticker: dark words.
        assert_eq!(on("#f5d90a"), "#111111");
        assert_eq!(on("#ffffff"), "#111111");
        // A red banner, f032's green plate, black: white words.
        assert_eq!(on("#c8102e"), "#ffffff");
        assert_eq!(on("#166c0e"), "#ffffff");
        assert_eq!(on("#000000"), "#ffffff");
    }

    #[test]
    fn a_voice_that_ends_early_is_noted_and_not_cut() {
        assert_eq!(voice_gap_note(30.0, 31.4), None);
        assert_eq!(
            voice_gap_note(33.2, 36.07).as_deref(),
            Some("00:33 video dài hơn giọng 2,9 giây")
        );
    }

    #[test]
    fn a_single_take_is_used_when_it_fits_or_ends_inside_the_video() {
        let slot = |start: f64, end: f64, next: f64| Slot {
            start,
            end,
            room_after: next - end,
        };
        let slots = [
            slot(0.5, 3.0, 3.4),
            slot(3.4, 6.0, 6.5),
            slot(6.5, 9.0, 12.0),
        ];
        // Lines said 0.2..2.6, 3.0..5.5, 6.1..8.4 into the take.
        let fits = [(0.2, 2.6), (3.0, 5.5), (6.1, 8.4)];
        assert_eq!(take_start(&fits, &slots, 12.0), Some(0.3));
        // The lines drift off their windows, but the speech ends inside
        // the video: still one take.
        let drifts = [(0.2, 2.0), (2.1, 4.0), (4.1, 7.0)];
        assert_eq!(take_start(&drifts, &slots, 12.0), Some(0.3));
        // Off the windows and past the video's end: line by line.
        let long = [(0.2, 4.0), (4.5, 9.0), (9.5, 13.0)];
        assert_eq!(take_start(&long, &slots, 12.0), None);
        assert_eq!(sentence("Order now"), "Order now.");
        assert_eq!(sentence(" Libre ang delivery! "), "Libre ang delivery!");
    }

    #[test]
    fn text_of_preserves_cover_kind() {
        let cover = CoverEntry {
            start: 0.0,
            end: 2.0,
            box_permille: [10, 10, 100, 50],
            bg: "#000000".into(),
            fg: "#ffffff".into(),
            text: String::new(),
            text_original: "Kwai".into(),
            kind: TextKind::Graphic,
        };
        assert_eq!(text_of((0, &cover)).kind, TextKind::Graphic);
    }

    #[test]
    fn english_preset_uses_english_rewrite_instruction() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = crate::lang::load(tmp.path()).unwrap().remove(0);
        let resolved = profile.resolve_voice(Some("boy-en"), crate::job::Gender::Male);
        let prompt = prompts::fill(
            &prompts::load(tmp.path(), "script"),
            &[
                ("voice_language", &resolved.voice_language),
                ("text_language", &profile.gemini_text_language),
                ("seconds", "seg 0: 2.0 s"),
                ("analysis", "{}"),
            ],
        );
        assert!(
            prompt.contains("Natural English"),
            "expected English rewrite instruction in prompt"
        );
        assert!(
            !prompt.contains("the voice script in Taglish"),
            "rewrite prompt must not ask for Taglish when English preset is chosen"
        );
    }
}
