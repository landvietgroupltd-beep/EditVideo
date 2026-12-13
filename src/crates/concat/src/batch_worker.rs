// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! `PAO --batch-job <job.json>`: one batch-localize job in a process of its
//! own, so a decoder or encoder that crashes takes down one tab's job and
//! not the window. The window's supervisor reads its standard output, one
//! [`Progress`] line per report, and its exit code.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use concat_batch::ai;
use concat_batch::gemini::DEFAULT_ENDPOINT;
use concat_batch::job::{JobSpec, JobState};
use concat_batch::pipeline::{self, Env};
use concat_batch::{download, lang};

use crate::prefs::Preferences;

/// Exit code of a job that finished, with or without things to review.
pub const EXIT_DONE: i32 = 0;
/// Exit code of a job that stopped for any other reason.
pub const EXIT_FAILED: i32 = 1;
/// Exit code of a job whose link needs the user's page source.
pub const EXIT_NEEDS_SOURCE: i32 = 2;

/// The environment variable a Gemini key is read from when the settings
/// have none.
pub(crate) const GEMINI_KEY_VARIABLE: &str = "GEMINI_API_KEY";

/// Set by the window's supervisor when it spawns a worker with a piped
/// standard input it keeps open. The worker then treats the end of that
/// input as the window being gone (it crashed or was killed, where no
/// `Drop` runs) and cancels itself, so a restarted window does not run the
/// job a second time beside it. Run by hand, the worker leaves its
/// standard input alone and never reads it.
pub const PARENT_PIPE_VARIABLE: &str = "CONCAT_BATCH_PARENT_PIPE";

/// How long a worker told its parent is gone has to stop before it exits.
const PARENT_GONE_GRACE: std::time::Duration = std::time::Duration::from_secs(15);

/// The file beside `job.json` that the job's final state is written to,
/// for the supervisor: an exit code cannot carry a reason.
pub const RESULT_FILE: &str = "result.json";

/// Runs the job `job` names to its end, and returns the exit code.
pub fn run(job: &Path) -> Result<i32, String> {
    let text = std::fs::read_to_string(job).map_err(|e| format!("{}: {e}", job.display()))?;
    let spec: JobSpec =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", job.display()))?;
    std::fs::create_dir_all(spec.project_dir.join("batch"))
        .map_err(|e| format!("{}: {e}", spec.project_dir.display()))?;
    open_log(&spec);
    log::info!("batch: job {} starts", spec.id);

    let dirs = concat_host::AppDirs::locate()?;
    crate::load_speech_keys(&dirs);
    let result_path = spec.project_dir.join("batch").join(RESULT_FILE);
    let state = match environment(&spec, &dirs) {
        Ok(mut env) => {
            if std::env::var_os(PARENT_PIPE_VARIABLE).is_some() {
                watch_parent(Arc::clone(&env.cancel), result_path.clone());
            }
            let stdout = std::io::stdout();
            pipeline::run(&spec, &mut env, &mut |progress| {
                let mut out = stdout.lock();
                let _ = writeln!(out, "{}", progress.line());
                let _ = out.flush();
            })
        }
        Err(message) => JobState::Failed(message),
    };
    log::info!("batch: job {} ends: {}", spec.id, outcome(&state));
    if let Ok(text) = serde_json::to_string(&state) {
        let _ = std::fs::write(&result_path, text);
    }
    Ok(exit_code(&state))
}

/// Cancels the job when standard input reaches its end: the supervisor
/// holds the other end of the pipe open for as long as it lives. The
/// pipeline then stops between its steps (and kills yt-dlp and the like);
/// should it not stop in time, the process exits anyway.
fn watch_parent(cancel: Arc<AtomicBool>, result_path: PathBuf) {
    let spawned = std::thread::Builder::new()
        .name("batch-parent".into())
        .spawn(move || {
            let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
            log::warn!("batch: the window is gone; cancelling the job");
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            std::thread::sleep(PARENT_GONE_GRACE);
            if let Ok(text) = serde_json::to_string(&JobState::Cancelled) {
                let _ = std::fs::write(&result_path, text);
            }
            std::process::exit(EXIT_FAILED);
        });
    if let Err(e) = spawned {
        log::warn!("batch: could not watch the window: {e}");
    }
}

/// What the process exits with for `state`.
pub fn exit_code(state: &JobState) -> i32 {
    match state {
        JobState::Done | JobState::NeedsReview(_) => EXIT_DONE,
        JobState::NeedsSource => EXIT_NEEDS_SOURCE,
        _ => EXIT_FAILED,
    }
}

/// A state for the log: the words, not the review lists.
fn outcome(state: &JobState) -> String {
    match state {
        JobState::NeedsReview(items) => format!("done, {} to review", items.len()),
        other => format!("{other:?}"),
    }
}

/// What the pipeline runs with: the API over the project's folder alone,
/// the AI the spec chooses (the user's logged-in Antigravity, with the
/// Gemini API under their key behind it), the language profile, yt-dlp
/// and cookies.
fn environment(spec: &JobSpec, dirs: &concat_host::AppDirs) -> Result<Env, String> {
    let prefs = Preferences::load(dirs);
    let key = gemini_key(&prefs, std::env::var(GEMINI_KEY_VARIABLE).ok());
    let agy = ai::agy_program();
    let backend = ai::backend_for(
        spec,
        agy,
        key,
        DEFAULT_ENDPOINT,
        spec.project_dir.join("batch").join("agy"),
    )?;
    log::info!("batch: job {} asks {}", spec.id, backend.name());
    let profile = lang::load(&dirs.config)?
        .into_iter()
        .find(|profile| profile.id == spec.language)
        .ok_or_else(|| format!("no language profile named {}", spec.language))?;
    let mut api = concat_api::Api::new(Arc::new(|_| {}))?;
    api.restrict_writes_to(vec![spec.project_dir.clone()]);
    Ok(Env {
        api,
        ai: backend,
        profile,
        config_dir: dirs.config.clone(),
        ytdlp: download::ytdlp_program(),
        cookies: prefs.facebook_cookies.clone(),
        cancel: Arc::new(AtomicBool::new(false)),
    })
}

/// The Gemini key: the settings' (sealed), else `from_env`, else none.
fn gemini_key(prefs: &Preferences, from_env: Option<String>) -> Option<String> {
    prefs
        .gemini_key
        .as_deref()
        .and_then(concat_host::secrets::unprotect)
        .or(from_env)
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty())
}

/// Makes the log this process writes: the console as always, and the job's
/// own file `pao-batch-<id>.log` in its batch folder, which the window's log
/// folder keeps clear of one file per tab.
fn open_log(spec: &JobSpec) {
    let path: PathBuf = spec
        .project_dir
        .join("batch")
        .join(format!("pao-batch-{}.log", file_safe(&spec.id)));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()
        .map(|file| Box::new(FileLog(std::sync::Mutex::new(file))) as Box<dyn log::Log>);
    let _ = concat_host::logs::open_console(file);
    concat_host::crash::catch();
    concat_host::logs::catch_panics();
}

/// `id` as one file-name part.
fn file_safe(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// A log that appends each line to a file.
struct FileLog(std::sync::Mutex<std::fs::File>);

impl log::Log for FileLog {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        let mut file = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writeln!(
            file,
            "{} {}: {}",
            record.level(),
            record.target(),
            record.args()
        );
    }

    fn flush(&self) {
        let _ = self.0.lock().unwrap_or_else(|e| e.into_inner()).flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_follow_the_state() {
        assert_eq!(exit_code(&JobState::Done), 0);
        assert_eq!(exit_code(&JobState::NeedsReview(vec!["x".into()])), 0);
        assert_eq!(exit_code(&JobState::NeedsSource), 2);
        assert_eq!(exit_code(&JobState::Failed("x".into())), 1);
        assert_eq!(exit_code(&JobState::Cancelled), 1);
    }

    #[test]
    fn the_settings_key_comes_before_the_environment_and_is_unsealed() {
        let mut prefs = Preferences::default();
        assert_eq!(gemini_key(&prefs, None), None);
        assert_eq!(gemini_key(&prefs, Some("  ".into())), None);
        assert_eq!(
            gemini_key(&prefs, Some("env".into())).as_deref(),
            Some("env")
        );
        prefs.gemini_key = Some(concat_host::secrets::protect("saved"));
        assert_eq!(
            gemini_key(&prefs, Some("env".into())).as_deref(),
            Some("saved")
        );
    }

    #[test]
    fn a_job_id_is_one_file_name_part() {
        assert_eq!(file_safe("a/b c-1"), "a_b_c-1");
    }
}
