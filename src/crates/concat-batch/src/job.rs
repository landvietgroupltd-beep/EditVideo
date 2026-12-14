// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! Job files: the spec a worker is given, the steps it walks through and
//! the progress lines it reports.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
/// Which voice reads the script.
pub enum Gender {
    /// A male voice.
    Male,
    /// A female voice.
    Female,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
/// Where a job's video comes from.
pub enum Source {
    /// A page link yt-dlp downloads.
    Url(String),
    /// A video already on disk.
    File(PathBuf),
}

/// The contents of `job.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSpec {
    /// Job id, also its folder name.
    pub id: String,
    /// Where the video comes from.
    pub source: Source,
    /// A language profile id.
    pub language: String,
    /// Which of the profile's voices reads the script.
    pub gender: Gender,
    /// The project folder the job works in.
    pub project_dir: PathBuf,
    /// The Gemini API model that analyses and writes when the API key is
    /// used.
    #[serde(default = "default_gemini_model")]
    pub gemini_model: String,
    /// Which AI answers: Antigravity, the API key, or the first with the
    /// second behind it.
    #[serde(default)]
    pub ai_backend: AiBackend,
    /// The model Antigravity answers with.
    #[serde(default = "default_agy_model")]
    pub agy_model: String,
    /// Whether the Verify step exports a draft and asks the AI what old
    /// text still shows (up to 2 rounds), fixing any leftovers before the
    /// final export. On by default.
    #[serde(default = "default_verify")]
    pub verify: bool,
    /// Whether the Voice step reads every line in one ElevenLabs call, so
    /// the accent never changes between lines, and finds each line's start
    /// from the pauses. It falls back to one read a line when the take
    /// does not fit. Off by default, and for older job files.
    #[serde(default)]
    pub voice_single_take: bool,
    /// Whether Script, Voice rewrites and Caption rewrite body/weight claims,
    /// time promises, fake scarcity and phone-number prompts to fit Facebook
    /// ad policy. Off by default, and for older job files.
    #[serde(default)]
    pub ad_safe: bool,
    /// Optional voice preset key (e.g. `"lyn-en"`, `"boy-en"`, `"lyn-taglish"`,
    /// `"boy-taglish"`). When `None`, the voice comes from `gender` and the
    /// language profile's default voice style (legacy behaviour).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,
}

/// The Gemini API model a job uses when none is named: a Flash model the
/// free tier serves.
pub const DEFAULT_GEMINI_MODEL: &str = "gemini-3.5-flash";
/// The Antigravity model a job uses when none is named, and so the one
/// that reads the video in Analyze. The light model: on the reference
/// jobs it read a video in 25-32 s with the short analyze prompt, where
/// `gemini-4-carbon-medium` took 149-198 s, and found the same captions
/// (its voice times are then set on the separated voice stem, see
/// `wav::align_voice`). A heavier model chosen in Settings still applies.
pub const DEFAULT_AGY_MODEL: &str = "gemini-4-carbon-low";
/// The Antigravity model the text-only translation and copywriting steps use
/// (Script, long-line Rewrite, Caption): the highest Antigravity model
/// (`claude-opus-5-5-high`) for the best translation and voiceover quality,
/// falling back to the job's video model if unavailable.
pub const FAST_AGY_MODEL: &str = "claude-opus-5-5-high";

fn default_gemini_model() -> String {
    DEFAULT_GEMINI_MODEL.to_owned()
}

fn default_agy_model() -> String {
    DEFAULT_AGY_MODEL.to_owned()
}

fn default_verify() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
/// Which AI a job asks.
pub enum AiBackend {
    /// Antigravity when it is installed, with the API key behind it when
    /// there is one; otherwise the API key.
    #[default]
    Auto,
    /// The user's logged-in Antigravity CLI only.
    Antigravity,
    /// The Gemini API under the user's key only.
    ApiKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
/// A stage of a job, in order.
pub enum Step {
    /// Fetch the source video.
    Download,
    /// Gemini reads the video.
    Analyze,
    /// Gemini writes the new script.
    Script,
    /// Split the music from the old voice.
    Isolate,
    /// ElevenLabs reads the script.
    Voice,
    /// Assemble the project.
    Build,
    /// Check the result.
    Verify,
    /// Render the video.
    Export,
    /// Write the sales caption.
    Caption,
}

impl Step {
    /// The marker file under `<project>/batch/` whose presence says the
    /// step is done.
    pub fn file(self) -> &'static str {
        match self {
            Step::Download => "source.mp4",
            Step::Analyze => "analysis.json",
            Step::Script => "script.json",
            Step::Isolate => "music.wav",
            Step::Voice => "vo.json",
            Step::Build => "build.done",
            Step::Verify => "verify.json",
            Step::Export => "export.done",
            Step::Caption => "caption.txt",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
/// One progress report from a worker.
pub struct Progress {
    /// The step running.
    pub step: Step,
    /// How far through that step, 0 to 1.
    pub fraction: f32,
    /// What it is doing, for a person.
    pub message: String,
}

impl Progress {
    /// One JSON line, no trailing newline.
    pub fn line(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Reads a line `line` wrote; `None` for anything else a worker prints.
    pub fn parse(line: &str) -> Option<Progress> {
        serde_json::from_str(line.trim()).ok()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
/// Where a job stands.
pub enum JobState {
    /// Waiting for a worker.
    Queued,
    /// A worker is on this step.
    Running(Step),
    /// The link failed; the user must supply the page source or file.
    NeedsSource,
    /// Finished, but these problems need a person's look.
    NeedsReview(Vec<String>),
    /// Exported.
    Done,
    /// Stopped with this reason.
    Failed(String),
    /// The user stopped it.
    Cancelled,
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_line_round_trips() {
        let p = Progress {
            step: Step::Voice,
            fraction: 0.5,
            message: "line 3 of 6".into(),
        };
        assert_eq!(Progress::parse(&p.line()), Some(p));
        assert_eq!(Progress::parse("not json"), None);
    }

    #[test]
    fn job_spec_round_trips_json() {
        for source in [
            Source::Url("https://fb.watch/x".into()),
            Source::File("C:/v/a.mp4".into()),
        ] {
            let spec = JobSpec {
                id: "j1".into(),
                source,
                language: "ph".into(),
                gender: Gender::Female,
                project_dir: "C:/p".into(),
                gemini_model: "gemini-2.5-pro".into(),
                ai_backend: AiBackend::ApiKey,
                agy_model: "gemini-4-carbon-low".into(),
                verify: true,
                voice_single_take: true,
                ad_safe: true,
                voice: Some("boy-en".into()),
            };
            let text = serde_json::to_string(&spec).unwrap();
            assert_eq!(serde_json::from_str::<JobSpec>(&text).unwrap(), spec);
        }
    }

    #[test]
    fn an_old_job_file_gets_the_defaults() {
        let old = r#"{"id":"j","source":{"File":"a.mp4"},"language":"ph","gender":"Male","project_dir":"p"}"#;
        let spec: JobSpec = serde_json::from_str(old).unwrap();
        assert_eq!(spec.ai_backend, AiBackend::Auto);
        assert_eq!(spec.agy_model, DEFAULT_AGY_MODEL);
        assert_eq!(spec.agy_model, "gemini-4-carbon-low");
        assert_eq!(spec.gemini_model, "gemini-3.5-flash");
        assert!(spec.verify);
        assert!(!spec.voice_single_take);
        assert!(!spec.ad_safe);
        assert_eq!(spec.voice, None);
    }

    /// A job file without `verify` defaults to verifying covers before export.
    #[test]
    fn a_job_file_without_verify_verifies_by_default() {
        let old = r#"{"id":"j","source":{"Url":"https://fb.watch/x"},"language":"ph","gender":"Female","project_dir":"p","ai_backend":"Antigravity","agy_model":"gemini-4-carbon-medium"}"#;
        let spec: JobSpec = serde_json::from_str(old).unwrap();
        assert!(spec.verify);
        let off = r#"{"id":"j","source":{"File":"a.mp4"},"language":"ph","gender":"Male","project_dir":"p","verify":false}"#;
        assert!(!serde_json::from_str::<JobSpec>(off).unwrap().verify);
    }

    #[test]
    fn steps_have_marker_files() {
        assert_eq!(Step::Download.file(), "source.mp4");
        assert_eq!(Step::Caption.file(), "caption.txt");
    }
}
