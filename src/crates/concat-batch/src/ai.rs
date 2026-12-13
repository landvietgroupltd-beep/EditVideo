// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! Who answers the pipeline's questions: the user's logged-in Antigravity
//! CLI (`agy`, on their Google AI Ultra plan), the Gemini API under their
//! key, or the first with the second behind it for when its quota runs out.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::gemini::{Client, FileRef, GeminiError};
use crate::job::{AiBackend, FAST_AGY_MODEL, JobSpec};

/// What a person is told when Antigravity is not signed in.
pub const AGY_LOGIN: &str =
    "Antigravity chưa đăng nhập — mở Antigravity và đăng nhập tài khoản Google";

/// A file made ready for one backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiFile {
    /// The file on disk it was made from.
    pub source: PathBuf,
    /// Its MIME type.
    pub mime: String,
    /// The [`Ai::name`] of the backend that made it ready.
    pub backend: String,
    /// The backend's own name for it: a Files API name, or a file name in
    /// Antigravity's workspace.
    pub id: String,
    /// The URI a Gemini API prompt refers to it by; empty for Antigravity.
    pub uri: String,
}

/// A model that reads files and answers prompts.
pub trait Ai {
    /// Makes `path` ready to be asked about.
    fn prepare(
        &mut self,
        path: &Path,
        mime: &str,
        cancel: &AtomicBool,
    ) -> Result<AiFile, GeminiError>;
    /// Asks, and parses the reply as JSON shaped by `schema` (a Gemini API
    /// `responseSchema`).
    fn generate_json(
        &mut self,
        prompt: &str,
        files: &[AiFile],
        schema: &Value,
        cancel: &AtomicBool,
    ) -> Result<Value, GeminiError>;
    /// Asks for plain text.
    fn generate_text(
        &mut self,
        prompt: &str,
        files: &[AiFile],
        cancel: &AtomicBool,
    ) -> Result<String, GeminiError>;
    /// Asks a question that reads no file for JSON, on the backend's fast
    /// model when it has one (Antigravity's [`FAST_AGY_MODEL`]); the same
    /// as [`Ai::generate_json`] otherwise.
    fn generate_json_fast(
        &mut self,
        prompt: &str,
        schema: &Value,
        cancel: &AtomicBool,
    ) -> Result<Value, GeminiError> {
        self.generate_json(prompt, &[], schema, cancel)
    }
    /// Asks a question that reads no file for plain text, on the fast
    /// model the same way.
    fn generate_text_fast(
        &mut self,
        prompt: &str,
        cancel: &AtomicBool,
    ) -> Result<String, GeminiError> {
        self.generate_text(prompt, &[], cancel)
    }
    /// The backend's name, for the log.
    fn name(&self) -> &str;
    /// Cleans up what the job left with the backend (uploads, copies).
    fn finish(&mut self) {}
    /// When the backend's quota comes back, if it can say.
    fn resets(&self) -> Option<String> {
        None
    }
}

/// The Gemini API under the user's key.
pub struct ApiAi {
    client: Client,
    /// Files API names uploaded by this job, deleted by [`Ai::finish`].
    uploaded: Vec<String>,
}

impl ApiAi {
    /// The backend for `client`.
    pub fn new(client: Client) -> Self {
        Self {
            client,
            uploaded: Vec::new(),
        }
    }

    fn refs(files: &[AiFile]) -> Vec<FileRef> {
        files
            .iter()
            .map(|f| FileRef {
                name: f.id.clone(),
                uri: f.uri.clone(),
                mime: f.mime.clone(),
            })
            .collect()
    }
}

impl Ai for ApiAi {
    fn prepare(
        &mut self,
        path: &Path,
        mime: &str,
        cancel: &AtomicBool,
    ) -> Result<AiFile, GeminiError> {
        let client = &self.client;
        let file = client.with_retries(|| client.upload(path, mime, cancel))?;
        self.uploaded.push(file.name.clone());
        Ok(AiFile {
            source: path.to_owned(),
            mime: file.mime,
            backend: self.name().to_owned(),
            id: file.name,
            uri: file.uri,
        })
    }

    fn generate_json(
        &mut self,
        prompt: &str,
        files: &[AiFile],
        schema: &Value,
        _cancel: &AtomicBool,
    ) -> Result<Value, GeminiError> {
        let refs = Self::refs(files);
        let client = &self.client;
        client.with_retries(|| client.generate_json(prompt, &refs, schema))
    }

    fn generate_text(
        &mut self,
        prompt: &str,
        files: &[AiFile],
        _cancel: &AtomicBool,
    ) -> Result<String, GeminiError> {
        let refs = Self::refs(files);
        let client = &self.client;
        client.with_retries(|| client.generate_text(prompt, &refs))
    }

    fn name(&self) -> &str {
        "Gemini API"
    }

    fn finish(&mut self) {
        for name in std::mem::take(&mut self.uploaded) {
            if let Err(e) = self.client.delete_file(&name) {
                log::warn!("could not delete the uploaded {name}: {e}");
            }
        }
    }
}

/// The Antigravity CLI, run headless in a scratch folder the job's files
/// are linked into.
pub struct AgyAi {
    program: PathBuf,
    model: String,
    workspace: PathBuf,
    /// Files and prompts made so far, for unique names.
    serial: u32,
    /// The names this backend put in the workspace; anything else found
    /// there after a run was written by the agent and is removed.
    known: HashSet<String>,
    /// How long one answer may take before it is given up on.
    timeout: Duration,
    /// The workspace was emptied of what an earlier, killed run of the
    /// job left there.
    wiped: bool,
}

/// Prompts longer than this go to the agent in a file, not on its command
/// line (Windows caps a command line at 32767 characters).
const INLINE_PROMPT: usize = 8000;
/// What agy is told its own time limit is.
const AGY_PRINT_TIMEOUT: &str = "600s";
/// The longest `agy usage` may take.
const USAGE_TIMEOUT: Duration = Duration::from_secs(5);
/// How often a running agy is checked for a cancel.
const POLL: Duration = Duration::from_millis(200);

impl AgyAi {
    /// `program` answering with `model`, working in `workspace` (made when
    /// needed, removed by [`Ai::finish`]).
    pub fn new(program: PathBuf, model: String, workspace: PathBuf) -> Self {
        Self {
            program,
            model,
            workspace,
            serial: 0,
            known: HashSet::new(),
            timeout: Duration::from_secs(660),
            wiped: false,
        }
    }

    /// Makes the workspace, emptied first on this backend's first use: a
    /// job killed mid-run (a cancel from the window ends it with no
    /// `finish`) leaves read-only copies there that a resumed run would
    /// fail to write over.
    fn ready(&mut self) -> std::io::Result<()> {
        if !self.wiped {
            self.wiped = true;
            if self.workspace.exists() {
                log::info!("clearing the Antigravity workspace an earlier run left");
                remove_all(&self.workspace);
                if self.workspace.exists() {
                    log::warn!(
                        "the Antigravity workspace {} is still there after clearing it",
                        self.workspace.display()
                    );
                }
            }
        }
        std::fs::create_dir_all(&self.workspace)
    }

    fn next(&mut self) -> u32 {
        self.serial += 1;
        self.serial
    }

    /// Runs `ask` with [`FAST_AGY_MODEL`] in place of the job's model; if
    /// that fails for a reason other than cancellation, sign-in or quota
    /// (such as the fast model not being offered), tries once more with the
    /// job's configured model.
    fn with_fast<T>(
        &mut self,
        cancel: &AtomicBool,
        mut ask: impl FnMut(&mut Self) -> Result<T, GeminiError>,
    ) -> Result<T, GeminiError> {
        if self.model == FAST_AGY_MODEL {
            return ask(self);
        }
        let configured = std::mem::replace(&mut self.model, FAST_AGY_MODEL.to_owned());
        let first = ask(self);
        self.model = configured;
        match first {
            Ok(got) => Ok(got),
            Err(err)
                if cancel.load(Ordering::Relaxed)
                    || matches!(err, GeminiError::Quota(_) | GeminiError::Key(_))
                    || matches!(&err, GeminiError::Other(m) if m == "cancelled") =>
            {
                Err(err)
            }
            Err(err) => {
                log::warn!(
                    "Antigravity fast model {FAST_AGY_MODEL} failed ({err}); retrying once with {}",
                    self.model
                );
                ask(self)
            }
        }
    }

    /// Writes `bytes` as the workspace file `name`, read-only.
    fn put(&mut self, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        let path = self.workspace.join(name);
        std::fs::write(&path, bytes)?;
        self.known.insert(name.to_owned());
        set_readonly(&path, true)
    }

    /// Removes whatever the agent wrote into the workspace: it was told
    /// to write nothing.
    fn sweep(&self) {
        let Ok(entries) = std::fs::read_dir(&self.workspace) else {
            return;
        };
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if self.known.contains(&name) {
                continue;
            }
            log::warn!("Antigravity wrote {name} in its workspace; removing it");
            remove_all(&entry.path());
        }
    }

    /// Runs agy once on `prompt`, with a schema file when asked for JSON,
    /// and returns its standard output.
    fn ask(
        &mut self,
        prompt: &str,
        files: &[AiFile],
        schema: Option<&Value>,
        cancel: &AtomicBool,
    ) -> Result<String, GeminiError> {
        let io = |e: std::io::Error| GeminiError::Other(format!("Antigravity workspace: {e}"));
        self.ready().map_err(io)?;
        let n = self.next();
        let names: Vec<&str> = files.iter().map(|f| f.id.as_str()).collect();
        let full = with_preamble(prompt, &names, schema.is_some());
        let mut command = Command::new(&self.program);
        command.current_dir(&self.workspace).args([
            "--model",
            &self.model,
            "--output-format",
            "json",
        ]);
        if let Some(schema) = schema {
            let file = format!("schema-{n}.json");
            self.put(&file, json_schema(schema).to_string().as_bytes())
                .map_err(io)?;
            command.arg("--json-schema").arg(&file);
        }
        command.args([
            "--print-timeout",
            AGY_PRINT_TIMEOUT,
            "--sandbox",
            "--disable-slash-commands",
        ]);
        let print = if full.len() > INLINE_PROMPT || is_batch(&self.program) {
            let file = format!("prompt-{n}.md");
            self.put(&file, full.as_bytes()).map_err(io)?;
            format!(
                "Your full instructions are in the file {file} in the current folder. Read it and follow it exactly. Do not run shell commands and do not create, change or delete any file."
            )
        } else {
            full
        };
        command.arg(format!("--print={print}"));
        let began = std::time::Instant::now();
        let ran = run_captured(&mut command, cancel, self.timeout);
        self.sweep();
        let (status, stdout, stderr) = ran.map_err(|e| match e {
            RunError::Cancelled => GeminiError::Other("cancelled".into()),
            RunError::TimedOut => {
                GeminiError::Retryable("Antigravity took too long to answer".into())
            }
            RunError::Start(e) => GeminiError::Other(format!("could not start Antigravity: {e}")),
        })?;
        let ok = status;
        match envelope(&stdout) {
            Some(env) => {
                log_answer(&self.model, began.elapsed(), &env);
                let success = env["status"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("success"));
                if ok && success {
                    Ok(stdout)
                } else {
                    let said = env["error"].as_str().unwrap_or_default();
                    Err(classify(&format!("{said}\n{stderr}")))
                }
            }
            None if ok => Ok(stdout),
            None => Err(classify(&format!("{stdout}\n{stderr}"))),
        }
    }
}

impl Ai for AgyAi {
    fn prepare(
        &mut self,
        path: &Path,
        mime: &str,
        cancel: &AtomicBool,
    ) -> Result<AiFile, GeminiError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(GeminiError::Other("cancelled".into()));
        }
        let io = |e: std::io::Error| GeminiError::Other(format!("{}: {e}", path.display()));
        self.ready().map_err(io)?;
        let n = self.next();
        let name = match path.extension().and_then(|e| e.to_str()) {
            Some(ext) => format!("file{n}.{ext}"),
            None => format!("file{n}"),
        };
        let target = self.workspace.join(&name);
        // A copy, not a link: nothing done to it reaches the job's own
        // file. Read-only, as the agent is only to read it.
        std::fs::copy(path, &target).map_err(io)?;
        self.known.insert(name.clone());
        set_readonly(&target, true).map_err(io)?;
        Ok(AiFile {
            source: path.to_owned(),
            mime: mime.to_owned(),
            backend: self.name().to_owned(),
            id: name,
            uri: String::new(),
        })
    }

    fn generate_json(
        &mut self,
        prompt: &str,
        files: &[AiFile],
        schema: &Value,
        cancel: &AtomicBool,
    ) -> Result<Value, GeminiError> {
        let stdout = self.ask(prompt, files, Some(schema), cancel)?;
        json_reply(&stdout)
            .ok_or_else(|| GeminiError::Other("Antigravity's reply had no JSON object".into()))
    }

    fn generate_text(
        &mut self,
        prompt: &str,
        files: &[AiFile],
        cancel: &AtomicBool,
    ) -> Result<String, GeminiError> {
        let stdout = self.ask(prompt, files, None, cancel)?;
        Ok(match envelope(&stdout) {
            Some(env) => env["response"].as_str().unwrap_or_default().to_owned(),
            None => stdout.trim().to_owned(),
        })
    }

    fn generate_json_fast(
        &mut self,
        prompt: &str,
        schema: &Value,
        cancel: &AtomicBool,
    ) -> Result<Value, GeminiError> {
        self.with_fast(cancel, |ai| ai.generate_json(prompt, &[], schema, cancel))
    }

    fn generate_text_fast(
        &mut self,
        prompt: &str,
        cancel: &AtomicBool,
    ) -> Result<String, GeminiError> {
        self.with_fast(cancel, |ai| ai.generate_text(prompt, &[], cancel))
    }

    fn name(&self) -> &str {
        "Antigravity"
    }

    fn finish(&mut self) {
        if self.workspace.exists() {
            remove_all(&self.workspace);
        }
        self.known.clear();
    }

    fn resets(&self) -> Option<String> {
        quota_of(&self.program)?.resets
    }
}

/// One backend, and a second for when the first runs out of quota or is
/// not signed in. The switch lasts for the rest of the job.
pub struct FallbackAi {
    primary: Box<dyn Ai>,
    secondary: Option<Box<dyn Ai>>,
    switched: bool,
    /// Whether the switch was for the primary's quota (not its sign-in).
    primary_out: bool,
    /// The secondary's copy of each file the primary made ready, by the
    /// primary's id.
    moved: HashMap<String, AiFile>,
}

impl FallbackAi {
    /// `primary`, with `secondary` behind it.
    pub fn new(primary: Box<dyn Ai>, secondary: Option<Box<dyn Ai>>) -> Self {
        Self {
            primary,
            secondary,
            switched: false,
            primary_out: false,
            moved: HashMap::new(),
        }
    }

    /// Whether the primary's `error` hands the job to the secondary: it
    /// is out of quota, or not signed in.
    fn switches(error: &GeminiError) -> bool {
        matches!(error, GeminiError::Quota(_) | GeminiError::Key(_))
    }

    /// Moves to the secondary after the primary failed with `error`, or
    /// says why the job cannot go on when there is none.
    fn switch(&mut self, error: GeminiError) -> Result<(), GeminiError> {
        match (&self.secondary, error) {
            (Some(second), error) => {
                log::warn!(
                    "{} cannot answer ({error}); using {} for the rest of the job",
                    self.primary.name(),
                    second.name()
                );
                self.switched = true;
                self.primary_out = matches!(error, GeminiError::Quota(_));
                Ok(())
            }
            (None, GeminiError::Quota(_)) => Err(GeminiError::Quota(out_of_quota(
                "Antigravity",
                self.primary.resets(),
            ))),
            (None, other) => Err(other),
        }
    }

    /// The files as the secondary knows them, made ready for it the first
    /// time each is needed.
    fn moved(&mut self, files: &[AiFile], cancel: &AtomicBool) -> Result<Vec<AiFile>, GeminiError> {
        let Some(second) = self.secondary.as_mut() else {
            return Ok(files.to_vec());
        };
        let mut out = Vec::with_capacity(files.len());
        for f in files {
            if f.backend == second.name() {
                out.push(f.clone());
            } else if let Some(m) = self.moved.get(&f.id) {
                out.push(m.clone());
            } else {
                let m = second.prepare(&f.source, &f.mime, cancel)?;
                self.moved.insert(f.id.clone(), m.clone());
                out.push(m);
            }
        }
        Ok(out)
    }

    /// The secondary's error, with its quota running out named as both.
    fn both(&self, error: GeminiError) -> GeminiError {
        match error {
            GeminiError::Quota(_) if self.primary_out => GeminiError::Quota(out_of_quota(
                "Antigravity và API key",
                self.primary.resets(),
            )),
            GeminiError::Quota(_) => GeminiError::Quota(out_of_quota("API key", None)),
            other => other,
        }
    }
}

/// The message for every backend `which` being out of quota.
fn out_of_quota(which: &str, resets: Option<String>) -> String {
    match resets {
        Some(at) => format!("Hết hạn mức Gemini ({which}) — thử lại sau {at}"),
        None => format!("Hết hạn mức Gemini ({which}) — thử lại sau"),
    }
}

impl Ai for FallbackAi {
    fn prepare(
        &mut self,
        path: &Path,
        mime: &str,
        cancel: &AtomicBool,
    ) -> Result<AiFile, GeminiError> {
        if !self.switched {
            match self.primary.prepare(path, mime, cancel) {
                Err(e) if Self::switches(&e) => self.switch(e)?,
                other => return other,
            }
        }
        let got = self.secondary_mut().prepare(path, mime, cancel);
        got.map_err(|e| self.both(e))
    }

    fn generate_json(
        &mut self,
        prompt: &str,
        files: &[AiFile],
        schema: &Value,
        cancel: &AtomicBool,
    ) -> Result<Value, GeminiError> {
        if !self.switched {
            match self.primary.generate_json(prompt, files, schema, cancel) {
                Err(e) if Self::switches(&e) => self.switch(e)?,
                other => return other,
            }
        }
        let files = self.moved(files, cancel).map_err(|e| self.both(e))?;
        let got = self
            .secondary_mut()
            .generate_json(prompt, &files, schema, cancel);
        got.map_err(|e| self.both(e))
    }

    fn generate_text(
        &mut self,
        prompt: &str,
        files: &[AiFile],
        cancel: &AtomicBool,
    ) -> Result<String, GeminiError> {
        if !self.switched {
            match self.primary.generate_text(prompt, files, cancel) {
                Err(e) if Self::switches(&e) => self.switch(e)?,
                other => return other,
            }
        }
        let files = self.moved(files, cancel).map_err(|e| self.both(e))?;
        let got = self.secondary_mut().generate_text(prompt, &files, cancel);
        got.map_err(|e| self.both(e))
    }

    fn generate_json_fast(
        &mut self,
        prompt: &str,
        schema: &Value,
        cancel: &AtomicBool,
    ) -> Result<Value, GeminiError> {
        if !self.switched {
            match self.primary.generate_json_fast(prompt, schema, cancel) {
                Err(e) if Self::switches(&e) => self.switch(e)?,
                other => return other,
            }
        }
        let got = self
            .secondary_mut()
            .generate_json_fast(prompt, schema, cancel);
        got.map_err(|e| self.both(e))
    }

    fn generate_text_fast(
        &mut self,
        prompt: &str,
        cancel: &AtomicBool,
    ) -> Result<String, GeminiError> {
        if !self.switched {
            match self.primary.generate_text_fast(prompt, cancel) {
                Err(e) if Self::switches(&e) => self.switch(e)?,
                other => return other,
            }
        }
        let got = self.secondary_mut().generate_text_fast(prompt, cancel);
        got.map_err(|e| self.both(e))
    }

    fn name(&self) -> &str {
        match (&self.secondary, self.switched) {
            (Some(second), true) => second.name(),
            _ => self.primary.name(),
        }
    }

    fn finish(&mut self) {
        self.primary.finish();
        if let Some(second) = self.secondary.as_mut() {
            second.finish();
        }
    }

    fn resets(&self) -> Option<String> {
        self.primary.resets()
    }
}

impl FallbackAi {
    /// The secondary; only called once switched, which needs one.
    fn secondary_mut(&mut self) -> &mut Box<dyn Ai> {
        self.secondary
            .as_mut()
            .expect("switched only when there is a secondary")
    }
}

/// The backend a job asks: Antigravity (`agy`) or the Gemini API under
/// `key`, as `spec` chooses. `Auto` takes Antigravity with the key behind
/// it, or the key alone. `workspace` is Antigravity's scratch folder.
pub fn backend_for(
    spec: &JobSpec,
    agy: Option<PathBuf>,
    key: Option<String>,
    endpoint: &str,
    workspace: PathBuf,
) -> Result<Box<dyn Ai>, String> {
    let api = |key: String| -> Box<dyn Ai> {
        Box::new(ApiAi::new(Client::new(
            endpoint,
            key,
            spec.gemini_model.clone(),
        )))
    };
    let agy_ai = |program: PathBuf| -> Box<dyn Ai> {
        Box::new(AgyAi::new(program, spec.agy_model.clone(), workspace))
    };
    match spec.ai_backend {
        AiBackend::ApiKey => key.map(api).ok_or_else(|| {
            "Chưa có Gemini API key: thêm trong Cài đặt PAO hoặc đặt biến GEMINI_API_KEY".to_owned()
        }),
        AiBackend::Antigravity => agy.map(agy_ai).ok_or_else(|| {
            "Không tìm thấy Antigravity (agy): cài Antigravity và đăng nhập tài khoản Google"
                .to_owned()
        }),
        AiBackend::Auto => match (agy, key) {
            (Some(program), key) => Ok(Box::new(FallbackAi::new(
                agy_ai(program),
                key.map(api),
            ))),
            (None, Some(key)) => Ok(api(key)),
            (None, None) => Err(
                "Không có AI để chạy: cài và đăng nhập Antigravity, hoặc thêm Gemini API key trong Cài đặt PAO"
                    .to_owned(),
            ),
        },
    }
}

/// Where the Antigravity CLI is: `CONCAT_AGY`, then
/// `~/.gemini/bin/agy(.exe)`, then `agy` on `PATH`.
pub fn agy_program() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CONCAT_AGY").map(PathBuf::from)
        && p.is_file()
    {
        return Some(p);
    }
    let name = if cfg!(windows) { "agy.exe" } else { "agy" };
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    if let Some(home) = home {
        let p = PathBuf::from(home).join(".gemini").join("bin").join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// How long `agy models` may take.
const MODELS_TIMEOUT: Duration = Duration::from_secs(20);

/// The Gemini models `agy models` offers, by id; empty when there is no
/// agy or it said nothing readable.
pub fn agy_models() -> Vec<String> {
    let Some(program) = agy_program() else {
        return Vec::new();
    };
    let mut command = Command::new(program);
    command.arg("models");
    let never = AtomicBool::new(false);
    match run_captured(&mut command, &never, MODELS_TIMEOUT) {
        Ok((_, stdout, _)) => parse_models(&stdout),
        Err(_) => Vec::new(),
    }
}

/// Reads `agy models` lines like `gemini-4-carbon-medium\tGemini 4 Carbon
/// (Medium)`: the Gemini models' ids, in its order. Its orchestrators and
/// other makers' models are left out.
pub fn parse_models(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.split('\t').next())
        .map(str::trim)
        .filter(|id| id.starts_with("gemini-") && !id.contains("orchestrator"))
        .map(str::to_owned)
        .collect()
}

/// What `agy usage` says is left of the Gemini models' quota.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AgyQuota {
    /// Percent of the weekly limit remaining.
    pub weekly_pct: Option<f32>,
    /// Percent of the five-hour limit remaining.
    pub five_hour_pct: Option<f32>,
    /// When the limit with the least left comes back, as agy wrote it.
    pub resets: Option<String>,
}

/// What `agy usage` says.
#[derive(Debug, Clone, PartialEq)]
pub enum AgyUsage {
    /// The quota left.
    Quota(AgyQuota),
    /// Antigravity is installed but not signed in.
    SignedOut,
    /// Nothing readable, or it did not answer.
    Unknown,
}

/// Runs `agy usage` and reads it; [`AgyUsage::Unknown`] when there is no
/// agy.
pub fn agy_usage() -> AgyUsage {
    agy_program().map_or(AgyUsage::Unknown, |program| usage_of(&program))
}

fn usage_of(program: &Path) -> AgyUsage {
    let mut command = Command::new(program);
    command.arg("usage");
    let never = AtomicBool::new(false);
    // Never held up long: a job's last message, or the settings page.
    match run_captured(&mut command, &never, USAGE_TIMEOUT) {
        Ok((_, stdout, stderr)) => read_usage(&stdout, &stderr),
        Err(_) => AgyUsage::Unknown,
    }
}

/// `agy usage`'s output read: its quota lines, else whether its words say
/// it is not signed in.
pub fn read_usage(stdout: &str, stderr: &str) -> AgyUsage {
    if let Some(quota) = parse_usage(stdout) {
        AgyUsage::Quota(quota)
    } else if matches!(
        classify(&format!("{stdout}\n{stderr}")),
        GeminiError::Key(_)
    ) {
        AgyUsage::SignedOut
    } else {
        AgyUsage::Unknown
    }
}

fn quota_of(program: &Path) -> Option<AgyQuota> {
    match usage_of(program) {
        AgyUsage::Quota(quota) => Some(quota),
        AgyUsage::SignedOut | AgyUsage::Unknown => None,
    }
}

/// Reads `agy usage` lines like
/// `Gemini Models\tWeekly Limit Remaining\t37%\t2026-12-15T00:00:00Z`.
pub fn parse_usage(text: &str) -> Option<AgyQuota> {
    let mut quota = AgyQuota::default();
    // The least left so far, and when it comes back.
    let mut least: Option<f32> = None;
    let lines: Vec<&str> = text.lines().collect();
    let gemini = lines.iter().any(|l| l.to_lowercase().contains("gemini"));
    for line in lines {
        let lower = line.to_lowercase();
        if gemini && !lower.contains("gemini") {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').map(str::trim).collect();
        let Some(at) = fields.iter().position(|f| f.ends_with('%')) else {
            continue;
        };
        let Ok(pct) = fields[at].trim_end_matches('%').trim().parse::<f32>() else {
            continue;
        };
        if lower.contains("weekly") {
            quota.weekly_pct = Some(pct);
        } else if lower.contains("five hour") || lower.contains("5 hour") {
            quota.five_hour_pct = Some(pct);
        } else {
            continue;
        }
        let reset = fields.get(at + 1).filter(|r| !r.is_empty());
        if let Some(reset) = reset
            && least.is_none_or(|l| pct < l)
        {
            least = Some(pct);
            quota.resets = Some((*reset).to_owned());
        }
    }
    (quota.weekly_pct.is_some() || quota.five_hour_pct.is_some()).then_some(quota)
}

/// Marks `path` read-only or writable.
fn set_readonly(path: &Path, readonly: bool) -> std::io::Result<()> {
    let mut permissions = std::fs::metadata(path)?.permissions();
    // Only ever undone on files this module made read-only itself, just
    // before it deletes them.
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(readonly);
    std::fs::set_permissions(path, permissions)
}

/// Deletes `path`, a file or a folder, read-only files included; a
/// failure is logged.
fn remove_all(path: &Path) {
    fn writable(path: &Path) {
        if path.is_dir() {
            for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
                writable(&entry.path());
            }
        } else {
            let _ = set_readonly(path, false);
        }
    }
    writable(path);
    let removed = if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    if let Err(e) = removed {
        log::warn!("could not remove {}: {e}", path.display());
    }
}

/// Whether `program` is a Windows batch file (a `.cmd` shim), whose
/// arguments cannot carry line breaks.
fn is_batch(program: &Path) -> bool {
    cfg!(windows)
        && program
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
}

/// Why [`run_captured`] gave up.
#[derive(Debug)]
pub(crate) enum RunError {
    Cancelled,
    TimedOut,
    Start(std::io::Error),
}

/// Runs `command` with no window and its output captured, killing it on a
/// cancel or after `timeout`. Returns whether it succeeded, its standard
/// output and its standard error.
pub(crate) fn run_captured(
    command: &mut Command,
    cancel: &AtomicBool,
    timeout: Duration,
) -> Result<(bool, String, String), RunError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    no_window(command);
    #[cfg(unix)]
    {
        // Its own process group, so a cancel ends what it started too.
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(RunError::Start)?;
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            kill_tree(&mut child);
            return Err(RunError::Cancelled);
        }
        if Instant::now() > deadline {
            kill_tree(&mut child);
            return Err(RunError::TimedOut);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(POLL),
            Err(e) => return Err(RunError::Start(e)),
        }
    };
    // The pipes close when the program ends; a child it left holding them
    // is not waited for long.
    let take = |rx: mpsc::Receiver<Vec<u8>>| {
        let bytes = rx.recv_timeout(Duration::from_secs(5)).unwrap_or_default();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    Ok((status.success(), take(out), take(err)))
}

/// Ends `child` and every process it started (agy runs a language server;
/// a `.cmd` shim runs agy), then reaps it.
fn kill_tree(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        let system = std::env::var_os("SystemRoot")
            .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        let mut taskkill = Command::new(system.join("System32").join("taskkill.exe"));
        taskkill
            .args(["/T", "/F", "/PID", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        no_window(&mut taskkill);
        let _ = taskkill.status();
    }
    #[cfg(unix)]
    {
        // The child leads its own group (see `run_captured`).
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", child.id())])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Reads `pipe` to its end on a thread of its own, so a full pipe never
/// blocks the program; the bytes arrive on the receiver.
fn drain(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    match pipe {
        Some(mut pipe) => {
            std::thread::spawn(move || {
                let mut bytes = Vec::new();
                let _ = pipe.read_to_end(&mut bytes);
                let _ = tx.send(bytes);
            });
        }
        None => {
            let _ = tx.send(Vec::new());
        }
    }
    rx
}

/// No console window behind the app's for a program it runs on Windows.
fn no_window(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = command;
}

/// Logs how long one agy answer took: on the clock, by agy's own count,
/// in turns and in tokens, so the log shows where a step's time goes.
fn log_answer(model: &str, took: Duration, env: &Value) {
    log::info!(
        "Antigravity ({model}) answered in {:.1} s (agy: {} s, {} turn(s), {} token(s), {} bytes)",
        took.as_secs_f64(),
        env["duration_seconds"]
            .as_f64()
            .map_or_else(|| "?".to_owned(), |s| format!("{s:.1}")),
        env["num_turns"]
            .as_u64()
            .map_or_else(|| "?".to_owned(), |n| n.to_string()),
        env["usage"]["total_tokens"]
            .as_u64()
            .map_or_else(|| "?".to_owned(), |n| n.to_string()),
        env["response"].as_str().map_or(0, str::len),
    );
}

/// The prompt with what the agent needs to know first: the files it is
/// to read, and that it must only answer.
fn with_preamble(prompt: &str, files: &[&str], json: bool) -> String {
    let mut first = String::new();
    if !files.is_empty() {
        first.push_str(&format!(
            "The file(s) this task is about are in the current folder: {}. Read each one with your file-reading tool; a video's pictures and sound both matter.\n",
            files.join(", ")
        ));
    }
    first.push_str(
        "Do not run shell commands and do not create, change or delete any file. Do not ask questions.\n",
    );
    first.push_str(if json {
        "Answer only with the JSON object the task asks for, nothing before or after it.\n\n"
    } else {
        "Answer only with the text the task asks for, nothing before or after it.\n\n"
    });
    first.push_str(prompt);
    first
}

/// A Gemini API `responseSchema` as standard JSON Schema: lower-case
/// types, no `propertyOrdering`, `nullable` as a `null` type.
fn json_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let nullable = map.get("nullable").and_then(Value::as_bool) == Some(true);
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                match k.as_str() {
                    "propertyOrdering" | "nullable" => {}
                    "type" => {
                        let t = v
                            .as_str()
                            .map_or_else(|| v.clone(), |t| Value::from(t.to_lowercase()));
                        out.insert(
                            k.clone(),
                            if nullable {
                                Value::from(vec![t, Value::from("null")])
                            } else {
                                t
                            },
                        );
                    }
                    // Property names are the reply's own, not schema words.
                    "properties" => {
                        let props = v
                            .as_object()
                            .map(|p| {
                                p.iter()
                                    .map(|(name, s)| (name.clone(), json_schema(s)))
                                    .collect::<serde_json::Map<_, _>>()
                            })
                            .map_or_else(|| v.clone(), Value::Object);
                        out.insert(k.clone(), props);
                    }
                    _ => {
                        out.insert(k.clone(), json_schema(v));
                    }
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(json_schema).collect()),
        other => other.clone(),
    }
}

/// agy's `--output-format json` envelope in `stdout`: the last line (or
/// the whole) that is an object with a `status`.
fn envelope(stdout: &str) -> Option<Value> {
    let is_envelope = |v: &Value| v.get("status").is_some_and(Value::is_string);
    if let Ok(v) = serde_json::from_str::<Value>(stdout.trim())
        && is_envelope(&v)
    {
        return Some(v);
    }
    stdout
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .find(is_envelope)
}

/// The JSON object a successful run answered with: the envelope's
/// `structured_output`, else its `response` read as JSON. Only when there
/// is no envelope at all is the last top-level object in `stdout` taken.
/// An envelope is never the answer.
fn json_reply(stdout: &str) -> Option<Value> {
    match envelope(stdout) {
        Some(env) => {
            let structured = &env["structured_output"];
            if structured.is_object() && !is_envelope_like(structured) {
                return Some(structured.clone());
            }
            json_in(env["response"].as_str()?)
        }
        None => json_in(stdout),
    }
}

/// Whether `v` looks like agy's own envelope rather than an answer.
fn is_envelope_like(v: &Value) -> bool {
    v.get("status").is_some() && v.get("conversation_id").is_some()
}

/// `text` as a JSON object, fenced or not, else the last top-level object
/// in it.
fn json_in(text: &str) -> Option<Value> {
    let bare = text
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();
    if let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(bare)
        && !is_envelope_like(&v)
    {
        return Some(v);
    }
    let mut last = None;
    let mut at = 0;
    while let Some(found) = text[at..].find('{') {
        let start = at + found;
        let mut stream = serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>();
        match stream.next() {
            Some(Ok(v @ Value::Object(_))) => {
                if !is_envelope_like(&v) {
                    last = Some(v);
                }
                at = start + stream.byte_offset();
            }
            _ => at = start + 1,
        }
    }
    last
}

/// What an agy failure means, by its words: whole phrases, and status
/// codes only as whole numbers.
fn classify(text: &str) -> GeminiError {
    let lower = text.to_lowercase();
    let any = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    let said: String = text.trim().chars().take(400).collect();
    if has_number(&lower, "401")
        || any(&[
            "not logged in",
            "not signed in",
            "please log in",
            "please login",
            "please sign in",
            "sign in to",
            "unauthenticated",
            "login required",
            "agy login",
        ])
    {
        GeminiError::Key(AGY_LOGIN.to_owned())
    } else if has_number(&lower, "429")
        || any(&[
            "quota",
            "rate limit",
            "rate-limit",
            "rate_limit",
            "ratelimit",
            "limit reached",
            "weekly limit",
            "five hour limit",
            "5 hour limit",
            "usage limit",
            "resource_exhausted",
            "resource exhausted",
            "too many requests",
        ])
    {
        GeminiError::Quota(format!("Antigravity: {said}"))
    } else {
        GeminiError::Other(format!("Antigravity: {said}"))
    }
}

/// Whether `number` stands in `text` as a whole number, not inside a
/// longer one.
fn has_number(text: &str, number: &str) -> bool {
    text.match_indices(number).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + number.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_digit()) && !after.is_some_and(|c| c.is_ascii_digit())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A fake agy: `windows` / `unix` are its script.
    fn fake(dir: &Path, windows: &str, unix: &str) -> PathBuf {
        let (name, script) = if cfg!(windows) {
            ("agy.cmd", windows)
        } else {
            ("agy", unix)
        };
        let prog = dir.join(name);
        std::fs::write(&prog, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        prog
    }

    /// A fake agy that prints `reply.txt` beside it, keeps all its
    /// arguments in `args.txt` and its working folder in `cwd.txt`, writes
    /// a stray file where it runs, and exits with `code`.
    fn printing(dir: &Path, reply: &str, code: i32) -> PathBuf {
        std::fs::write(dir.join("reply.txt"), reply).unwrap();
        fake(
            dir,
            &format!(
                "@echo off\r\ncd > \"%~dp0cwd.txt\"\r\necho %* > \"%~dp0args.txt\"\r\necho stray> stray.txt\r\ntype \"%~dp0reply.txt\"\r\nexit /b {code}\r\n"
            ),
            &format!(
                "#!/bin/sh\npwd > \"$(dirname \"$0\")/cwd.txt\"\necho \"$@\" > \"$(dirname \"$0\")/args.txt\"\necho stray > stray.txt\ncat \"$(dirname \"$0\")/reply.txt\"\nexit {code}\n"
            ),
        )
    }

    const SUCCESS: &str = r#"{"conversation_id":"c1","status":"SUCCESS","response":"{\"texts\":[]}\n","duration_seconds":3.2,"num_turns":1,"structured_output":{"texts":[{"text":"hi"}]},"usage":{"total_tokens":10}}"#;
    const QUOTA: &str = r#"{"conversation_id":"","status":"ERROR","response":"","error":"RESOURCE_EXHAUSTED: You have reached your quota for Gemini models. Resets 2026-12-15T00:00:00Z","finished_reason":"error"}"#;

    fn agy(prog: PathBuf, workspace: &Path) -> AgyAi {
        AgyAi::new(prog, "gemini-4-carbon-medium".into(), workspace.to_owned())
    }

    #[test]
    fn a_canned_envelope_gives_its_structured_output() {
        let tmp = tempfile::tempdir().unwrap();
        let prog = printing(tmp.path(), SUCCESS, 0);
        let video = tmp.path().join("source.mp4");
        std::fs::write(&video, b"video").unwrap();
        let workspace = tmp.path().join("project/batch/agy");
        let mut ai = agy(prog, &workspace);
        let never = AtomicBool::new(false);
        let file = ai.prepare(&video, "video/mp4", &never).unwrap();
        assert_eq!(file.backend, "Antigravity");
        assert!(file.id.ends_with(".mp4"), "{}", file.id);
        let copy = workspace.join(&file.id);
        assert_eq!(std::fs::read(&copy).unwrap(), b"video");
        // The agent gets a read-only copy; the job's own file is untouched.
        assert!(std::fs::metadata(&copy).unwrap().permissions().readonly());
        assert!(!std::fs::metadata(&video).unwrap().permissions().readonly());
        let schema = json!({"type": "OBJECT", "properties": {"texts": {"type": "ARRAY"}}});
        let got = ai
            .generate_json("find the text", &[file], &schema, &never)
            .unwrap();
        assert_eq!(got, json!({"texts": [{"text": "hi"}]}));
        let args = std::fs::read_to_string(tmp.path().join("args.txt")).unwrap();
        assert!(args.contains("--model"), "{args}");
        assert!(args.contains("gemini-4-carbon-medium"), "{args}");
        for flag in [
            "--output-format json",
            "--json-schema schema-",
            "--print-timeout 600s",
            "--sandbox",
            "--disable-slash-commands",
            "--print=",
        ] {
            assert!(args.contains(flag), "{flag} missing: {args}");
        }
        // What the agent wrote where it was told to write nothing is gone.
        assert!(!workspace.join("stray.txt").exists());
        let cwd = std::fs::read_to_string(tmp.path().join("cwd.txt")).unwrap();
        assert!(cwd.trim().ends_with("agy"), "{cwd}");
        let schema_file = std::fs::read_dir(&workspace)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.to_string_lossy().contains("schema"))
            .unwrap();
        assert!(
            std::fs::metadata(&schema_file)
                .unwrap()
                .permissions()
                .readonly()
        );
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(schema_file).unwrap()).unwrap();
        assert_eq!(written["type"], "object");
        ai.finish();
        assert!(!workspace.exists());
    }

    #[test]
    fn text_comes_from_the_response() {
        let tmp = tempfile::tempdir().unwrap();
        let reply = r#"{"status":"SUCCESS","response":"Buy now!\n"}"#;
        let prog = printing(tmp.path(), reply, 0);
        let mut ai = agy(prog, &tmp.path().join("ws"));
        let got = ai
            .generate_text("caption", &[], &AtomicBool::new(false))
            .unwrap();
        assert_eq!(got.trim(), "Buy now!");
    }

    /// The questions that read no video go to the fast model; the rest
    /// keep the job's.
    #[test]
    fn text_only_questions_use_the_fast_model() {
        let tmp = tempfile::tempdir().unwrap();
        let reply = r#"{"status":"SUCCESS","response":"Buy now!\n"}"#;
        let prog = printing(tmp.path(), reply, 0);
        let mut ai = agy(prog, &tmp.path().join("ws"));
        let never = AtomicBool::new(false);
        assert_eq!(
            ai.generate_text_fast("caption", &never).unwrap().trim(),
            "Buy now!"
        );
        let args = std::fs::read_to_string(tmp.path().join("args.txt")).unwrap();
        assert!(args.contains(FAST_AGY_MODEL), "{args}");
        ai.generate_text("caption", &[], &never).unwrap();
        let args = std::fs::read_to_string(tmp.path().join("args.txt")).unwrap();
        assert!(args.contains("gemini-4-carbon-medium"), "{args}");
        assert!(!args.contains(FAST_AGY_MODEL), "{args}");
    }

    /// If the fast model fails for a non-quota, non-cancel reason, agy
    /// retries once with the job's configured model; quota and cancel do
    /// not retry.
    #[test]
    fn fast_model_failure_retries_once_on_configured_model() {
        let tmp = tempfile::tempdir().unwrap();
        let bad_model = r#"{"conversation_id":"","status":"ERROR","response":"","error":"invalid model selection (--model \"gemini-4-carbon-low\")","finished_reason":"error"}"#;
        let ok_text = r#"{"status":"SUCCESS","response":"Buy now!\n"}"#;
        std::fs::write(tmp.path().join("fail.txt"), bad_model).unwrap();
        std::fs::write(tmp.path().join("ok.txt"), ok_text).unwrap();
        let prog = fake(
            tmp.path(),
            &format!(
                "@echo off\r\n>> \"%~dp0models.txt\" echo %~2\r\nif \"%~2\"==\"{FAST_AGY_MODEL}\" (\r\n  type \"%~dp0fail.txt\"\r\n  exit /b 1\r\n)\r\ntype \"%~dp0ok.txt\"\r\nexit /b 0\r\n"
            ),
            &format!(
                "#!/bin/sh\necho \"$2\" >> \"$(dirname \"$0\")/models.txt\"\nif [ \"$2\" = \"{FAST_AGY_MODEL}\" ]; then\n  cat \"$(dirname \"$0\")/fail.txt\"\n  exit 1\nfi\ncat \"$(dirname \"$0\")/ok.txt\"\nexit 0\n"
            ),
        );
        let models_file = tmp.path().join("models.txt");
        let read_models = || -> Vec<String> {
            std::fs::read_to_string(&models_file)
                .unwrap_or_default()
                .lines()
                .map(|l| l.trim().to_owned())
                .filter(|l| !l.is_empty())
                .collect()
        };
        let mut ai = agy(prog, &tmp.path().join("ws"));
        let never = AtomicBool::new(false);

        // Text call: fast model fails -> retries once with configured model.
        let got = ai.generate_text_fast("caption", &never).unwrap();
        assert_eq!(got.trim(), "Buy now!");
        assert_eq!(read_models(), [FAST_AGY_MODEL, "gemini-4-carbon-medium"]);

        // JSON call: fast model fails -> retries once with configured model.
        let _ = std::fs::remove_file(&models_file);
        std::fs::write(tmp.path().join("ok.txt"), SUCCESS).unwrap();
        let got = ai
            .generate_json_fast("script", &json!({"type": "OBJECT"}), &never)
            .unwrap();
        assert_eq!(got, json!({"texts": [{"text": "hi"}]}));
        assert_eq!(read_models(), [FAST_AGY_MODEL, "gemini-4-carbon-medium"]);

        // Quota error on fast model does not retry.
        let _ = std::fs::remove_file(&models_file);
        std::fs::write(tmp.path().join("fail.txt"), QUOTA).unwrap();
        let err = ai.generate_text_fast("caption", &never).unwrap_err();
        assert!(matches!(err, GeminiError::Quota(_)), "{err:?}");
        assert_eq!(read_models(), [FAST_AGY_MODEL]);

        // Cancel does not retry on configured model.
        let _ = std::fs::remove_file(&models_file);
        std::fs::write(tmp.path().join("fail.txt"), bad_model).unwrap();
        let cancelled = AtomicBool::new(true);
        let err = ai.generate_text_fast("caption", &cancelled).unwrap_err();
        assert_eq!(err, GeminiError::Other("cancelled".into()));
        assert!(!read_models().iter().any(|m| m == "gemini-4-carbon-medium"));
    }

    #[test]
    fn an_unknown_reply_gives_its_last_object() {
        let tmp = tempfile::tempdir().unwrap();
        let reply = "thinking...\nfirst {\"a\":1} then\n{\"b\":{\"c\":[1,2]}}\ndone\n";
        let prog = printing(tmp.path(), reply, 0);
        let mut ai = agy(prog, &tmp.path().join("ws"));
        let got = ai
            .generate_json(
                "p",
                &[],
                &json!({"type": "OBJECT"}),
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(got, json!({"b": {"c": [1, 2]}}));
    }

    #[test]
    fn an_envelope_without_an_answer_is_no_answer() {
        let tmp = tempfile::tempdir().unwrap();
        let reply = r#"{"conversation_id":"c","status":"SUCCESS","response":"Sorry, I cannot.","structured_output":null,"usage":{"total_tokens":1}}"#;
        let prog = printing(tmp.path(), reply, 0);
        let mut ai = agy(prog, &tmp.path().join("ws"));
        let err = ai
            .generate_json(
                "p",
                &[],
                &json!({"type": "OBJECT"}),
                &AtomicBool::new(false),
            )
            .unwrap_err();
        assert!(matches!(err, GeminiError::Other(_)), "{err:?}");
        assert_eq!(json_in(reply), None);
    }

    #[test]
    fn a_quota_error_is_quota() {
        let tmp = tempfile::tempdir().unwrap();
        let prog = printing(tmp.path(), QUOTA, 1);
        let mut ai = agy(prog, &tmp.path().join("ws"));
        let err = ai
            .generate_text("p", &[], &AtomicBool::new(false))
            .unwrap_err();
        assert!(matches!(err, GeminiError::Quota(_)), "{err:?}");
    }

    #[test]
    fn errors_are_sorted_by_their_words() {
        assert!(matches!(
            classify("error: 429 Too Many Requests"),
            GeminiError::Quota(_)
        ));
        assert!(matches!(
            classify("Weekly limit reached"),
            GeminiError::Quota(_)
        ));
        assert_eq!(
            classify("error: not logged in, run agy login"),
            GeminiError::Key(AGY_LOGIN.into())
        );
        // agy's own answer to an unknown model, verbatim in part.
        let model = "invalid model selection (--model \"x\" --effort \"\"): model x is not recognized as a known model or custom model in settings\nAvailable models:\n  Gemini 4 Neon (High)\n  Orchestrator (Carbon)";
        assert!(matches!(classify(model), GeminiError::Other(_)), "{model}");
        assert!(matches!(
            classify("print timeout exceeded: time limit 600s"),
            GeminiError::Other(_)
        ));
        // Words and numbers that only look like quota or sign-in trouble.
        for other in [
            "context length limit exceeded",
            "file size limit is 2 GB",
            "the turn took 14290 ms",
            "model catalog in settings",
            "error 4291",
            "a login page was found in the video",
        ] {
            assert!(
                matches!(classify(other), GeminiError::Other(_)),
                "{other}: {:?}",
                classify(other)
            );
        }
        for quota in ["RESOURCE_EXHAUSTED", "HTTP 429", "usage limit reached"] {
            assert!(matches!(classify(quota), GeminiError::Quota(_)), "{quota}");
        }
        for key in ["401 Unauthorized", "please log in first", "Login required"] {
            assert_eq!(classify(key), GeminiError::Key(AGY_LOGIN.into()), "{key}");
        }
    }

    #[test]
    fn the_real_error_envelope_is_not_quota() {
        let tmp = tempfile::tempdir().unwrap();
        let reply = r#"{"conversation_id":"","status":"ERROR","response":"","error":"invalid model selection (--model \"no-such\" --effort \"\"): model no-such is not recognized as a known model or custom model in settings\nAvailable models:\n  Gemini 4 Carbon (Low)","finished_reason":"error"}"#;
        let prog = printing(tmp.path(), reply, 1);
        let mut ai = agy(prog, &tmp.path().join("ws"));
        let err = ai
            .generate_text("p", &[], &AtomicBool::new(false))
            .unwrap_err();
        assert!(
            matches!(&err, GeminiError::Other(m) if m.contains("not recognized")),
            "{err:?}"
        );
    }

    /// Whether a process named `name` (Windows) or with pid `name`
    /// (unix) still runs.
    fn running(name: &str) -> bool {
        if cfg!(windows) {
            let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            let out = Command::new(format!(r"{system}\System32\tasklist.exe"))
                .args(["/FI", &format!("IMAGENAME eq {name}"), "/NH"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout)
                .to_lowercase()
                .contains(&name.to_lowercase())
        } else {
            Command::new("kill")
                .args(["-0", name])
                .status()
                .is_ok_and(|s| s.success())
        }
    }

    #[test]
    fn cancel_kills_agy_and_what_it_started_within_a_second() {
        let tmp = tempfile::tempdir().unwrap();
        // A sleeper with a name of its own, started by the fake agy.
        let sleeper = format!("agysleep{}.exe", std::process::id());
        if cfg!(windows) {
            let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            std::fs::copy(
                format!(r"{system}\System32\PING.EXE"),
                tmp.path().join(&sleeper),
            )
            .unwrap();
        }
        let prog = fake(
            tmp.path(),
            &format!("@echo off\r\n\"%~dp0{sleeper}\" -n 30 127.0.0.1 > nul\r\nexit /b 0\r\n"),
            "#!/bin/sh\nsleep 30 &\necho $! > \"$(dirname \"$0\")/child.pid\"\nwait\n",
        );
        let mut ai = agy(prog, &tmp.path().join("ws"));
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            flag.store(true, Ordering::Relaxed);
        });
        let began = Instant::now();
        let err = ai.generate_text("p", &[], &cancel).unwrap_err();
        let took = began.elapsed();
        assert_eq!(err, GeminiError::Other("cancelled".into()));
        assert!(took < Duration::from_millis(1500), "{took:?}");
        let child = if cfg!(windows) {
            sleeper
        } else {
            std::fs::read_to_string(tmp.path().join("child.pid"))
                .unwrap()
                .trim()
                .to_owned()
        };
        // Give the system a moment to reap it.
        let gone = (0..10).any(|_| {
            std::thread::sleep(Duration::from_millis(100));
            !running(&child)
        });
        assert!(gone, "{child} still runs after the cancel");
    }

    #[test]
    fn usage_is_read() {
        let text = "Account\tme\nGemini Models\tWeekly Limit Remaining\t37%\t2026-12-15T00:00:00Z\nGemini Models\tFive Hour Limit Remaining\t98%\t2026-12-13T05:00:00Z\n";
        let q = parse_usage(text).unwrap();
        assert_eq!(q.weekly_pct, Some(37.0));
        assert_eq!(q.five_hour_pct, Some(98.0));
        // The weekly limit has less left, so its reset is the one that matters.
        assert_eq!(q.resets.as_deref(), Some("2026-12-15T00:00:00Z"));
        assert_eq!(parse_usage("nothing here"), None);
    }

    #[test]
    fn the_schema_becomes_standard_json_schema() {
        let got = json_schema(&json!({
            "type": "OBJECT",
            "properties": {
                "a": {"type": "ARRAY", "items": {"type": "INTEGER"}, "minItems": 4},
                "b": {"type": "STRING", "nullable": true, "enum": ["x"]}
            },
            "required": ["a"],
            "propertyOrdering": ["a", "b"]
        }));
        assert_eq!(
            got,
            json!({
                "type": "object",
                "properties": {
                    "a": {"type": "array", "items": {"type": "integer"}, "minItems": 4},
                    "b": {"type": ["string", "null"], "enum": ["x"]}
                },
                "required": ["a"]
            })
        );
    }

    #[test]
    fn the_preamble_names_the_files_and_forbids_edits() {
        let p = with_preamble("PROMPT", &["file1.mp4"], true);
        assert!(p.contains("file1.mp4"));
        assert!(p.contains("shell"));
        assert!(p.ends_with("PROMPT"));
    }

    /// A backend that answers from a script and records what it was asked.
    struct Mock {
        name: &'static str,
        quota: bool,
        log: Rc<RefCell<Vec<String>>>,
    }

    impl Ai for Mock {
        fn prepare(
            &mut self,
            path: &Path,
            mime: &str,
            _: &AtomicBool,
        ) -> Result<AiFile, GeminiError> {
            self.log.borrow_mut().push(format!("{} prepare", self.name));
            Ok(AiFile {
                source: path.to_owned(),
                mime: mime.to_owned(),
                backend: self.name.to_owned(),
                id: format!("{}-{}", self.name, path.display()),
                uri: String::new(),
            })
        }

        fn generate_json(
            &mut self,
            _: &str,
            files: &[AiFile],
            _: &Value,
            _: &AtomicBool,
        ) -> Result<Value, GeminiError> {
            let ids: Vec<&str> = files.iter().map(|f| f.id.as_str()).collect();
            self.log
                .borrow_mut()
                .push(format!("{} json {}", self.name, ids.join(",")));
            if self.quota {
                Err(GeminiError::Quota("out".into()))
            } else {
                Ok(json!({"by": self.name}))
            }
        }

        fn generate_text(
            &mut self,
            _: &str,
            _: &[AiFile],
            _: &AtomicBool,
        ) -> Result<String, GeminiError> {
            self.log.borrow_mut().push(format!("{} text", self.name));
            if self.quota {
                Err(GeminiError::Quota("out".into()))
            } else {
                Ok(self.name.to_owned())
            }
        }

        fn name(&self) -> &str {
            self.name
        }

        fn finish(&mut self) {
            self.log.borrow_mut().push(format!("{} finish", self.name));
        }
    }

    #[test]
    fn a_quota_error_from_agy_moves_the_job_to_the_secondary() {
        let tmp = tempfile::tempdir().unwrap();
        let prog = printing(tmp.path(), QUOTA, 1);
        let video = tmp.path().join("v.mp4");
        std::fs::write(&video, b"v").unwrap();
        let log = Rc::new(RefCell::new(Vec::new()));
        let second = Mock {
            name: "second",
            quota: false,
            log: Rc::clone(&log),
        };
        let mut ai = FallbackAi::new(
            Box::new(agy(prog, &tmp.path().join("ws"))),
            Some(Box::new(second)),
        );
        let never = AtomicBool::new(false);
        let file = ai.prepare(&video, "video/mp4", &never).unwrap();
        assert_eq!(file.backend, "Antigravity");
        let schema = json!({"type": "OBJECT"});
        let got = ai
            .generate_json("p", std::slice::from_ref(&file), &schema, &never)
            .unwrap();
        assert_eq!(got, json!({"by": "second"}));
        assert_eq!(ai.name(), "second");
        // Asked again: the file is not made ready twice, agy is not asked.
        ai.generate_json("p", std::slice::from_ref(&file), &schema, &never)
            .unwrap();
        assert_eq!(ai.generate_text("p", &[], &never).unwrap(), "second");
        ai.finish();
        let id = format!("second-{}", video.display());
        assert_eq!(
            *log.borrow(),
            vec![
                "second prepare".to_owned(),
                format!("second json {id}"),
                format!("second json {id}"),
                "second text".to_owned(),
                "second finish".to_owned(),
            ]
        );
    }

    #[test]
    fn both_out_of_quota_says_so() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let mock = |name, quota| -> Box<dyn Ai> {
            Box::new(Mock {
                name,
                quota,
                log: Rc::clone(&log),
            })
        };
        let mut ai = FallbackAi::new(mock("first", true), Some(mock("second", true)));
        let err = ai
            .generate_text("p", &[], &AtomicBool::new(false))
            .unwrap_err();
        assert_eq!(
            err,
            GeminiError::Quota("Hết hạn mức Gemini (Antigravity và API key) — thử lại sau".into())
        );
        let mut alone = FallbackAi::new(mock("first", true), None);
        let err = alone
            .generate_text("p", &[], &AtomicBool::new(false))
            .unwrap_err();
        assert!(matches!(err, GeminiError::Quota(_)), "{err:?}");
    }

    #[test]
    fn other_errors_do_not_switch() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let second = Mock {
            name: "second",
            quota: false,
            log: Rc::clone(&log),
        };
        let mut ai = FallbackAi::new(
            Box::new(Broken(GeminiError::Other("x".into()))),
            Some(Box::new(second)),
        );
        let err = ai
            .generate_text("p", &[], &AtomicBool::new(false))
            .unwrap_err();
        assert_eq!(err, GeminiError::Other("x".into()));
        assert!(log.borrow().is_empty());
    }

    #[test]
    fn a_signed_out_agy_moves_the_job_to_the_secondary() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let second = Mock {
            name: "second",
            quota: false,
            log: Rc::clone(&log),
        };
        let signed_out = || Box::new(Broken(GeminiError::Key(AGY_LOGIN.into())));
        let mut ai = FallbackAi::new(signed_out(), Some(Box::new(second)));
        let never = AtomicBool::new(false);
        assert_eq!(ai.generate_text("p", &[], &never).unwrap(), "second");
        assert_eq!(ai.name(), "second");
        // Alone, the sign-in error is the job's error.
        let mut alone = FallbackAi::new(signed_out(), None);
        assert_eq!(
            alone.generate_text("p", &[], &never).unwrap_err(),
            GeminiError::Key(AGY_LOGIN.into())
        );
    }

    /// A backend that fails every call with its error.
    struct Broken(GeminiError);

    impl Ai for Broken {
        fn prepare(&mut self, _: &Path, _: &str, _: &AtomicBool) -> Result<AiFile, GeminiError> {
            Err(self.0.clone())
        }
        fn generate_json(
            &mut self,
            _: &str,
            _: &[AiFile],
            _: &Value,
            _: &AtomicBool,
        ) -> Result<Value, GeminiError> {
            Err(self.0.clone())
        }
        fn generate_text(
            &mut self,
            _: &str,
            _: &[AiFile],
            _: &AtomicBool,
        ) -> Result<String, GeminiError> {
            Err(self.0.clone())
        }
        fn name(&self) -> &str {
            "broken"
        }
    }

    fn spec(backend: AiBackend) -> JobSpec {
        let mut spec: JobSpec = serde_json::from_value(json!({
            "id": "j", "source": {"File": "a.mp4"}, "language": "ph",
            "gender": "Female", "project_dir": "p"
        }))
        .unwrap();
        spec.ai_backend = backend;
        spec
    }

    #[test]
    fn the_backend_follows_the_spec() {
        let ws = PathBuf::from("ws");
        let agy = || Some(PathBuf::from("agy.exe"));
        let key = || Some("k".to_owned());
        let name = |b: Result<Box<dyn Ai>, String>| b.map(|b| b.name().to_owned());
        let at = "http://127.0.0.1:9";
        assert_eq!(
            name(backend_for(
                &spec(AiBackend::Auto),
                agy(),
                key(),
                at,
                ws.clone()
            ))
            .unwrap(),
            "Antigravity"
        );
        assert_eq!(
            name(backend_for(
                &spec(AiBackend::Auto),
                None,
                key(),
                at,
                ws.clone()
            ))
            .unwrap(),
            "Gemini API"
        );
        assert!(
            name(backend_for(
                &spec(AiBackend::Auto),
                None,
                None,
                at,
                ws.clone()
            ))
            .is_err()
        );
        assert_eq!(
            name(backend_for(
                &spec(AiBackend::ApiKey),
                agy(),
                key(),
                at,
                ws.clone()
            ))
            .unwrap(),
            "Gemini API"
        );
        assert!(
            name(backend_for(
                &spec(AiBackend::ApiKey),
                agy(),
                None,
                at,
                ws.clone()
            ))
            .is_err()
        );
        assert!(
            name(backend_for(
                &spec(AiBackend::Antigravity),
                None,
                key(),
                at,
                ws
            ))
            .is_err()
        );
    }

    /// A job killed mid-run leaves its read-only copies in the workspace;
    /// the next run of the job starts from an empty one instead of failing
    /// on them.
    #[test]
    fn a_workspace_left_by_a_killed_job_is_wiped_first() {
        let tmp = tempfile::tempdir().unwrap();
        let prog = printing(tmp.path(), SUCCESS, 0);
        let video = tmp.path().join("source.mp4");
        std::fs::write(&video, b"video").unwrap();
        let workspace = tmp.path().join("project/batch/agy");
        std::fs::create_dir_all(&workspace).unwrap();
        let left = workspace.join("file1.mp4");
        std::fs::write(&left, b"old").unwrap();
        set_readonly(&left, true).unwrap();
        let stale = workspace.join("schema-9.json");
        std::fs::write(&stale, b"{}").unwrap();
        set_readonly(&stale, true).unwrap();
        let mut ai = agy(prog, &workspace);
        let never = AtomicBool::new(false);
        let file = ai.prepare(&video, "video/mp4", &never).unwrap();
        assert_eq!(std::fs::read(workspace.join(&file.id)).unwrap(), b"video");
        assert!(!stale.exists());
        // Only the first use wipes: the job's own files stay.
        let second = ai.prepare(&video, "video/mp4", &never).unwrap();
        assert!(workspace.join(&file.id).exists());
        assert!(workspace.join(&second.id).exists());
        ai.finish();
        assert!(!workspace.exists());
    }

    #[test]
    fn agy_models_lists_the_gemini_ids() {
        let text = "gemini-4-neon-high\tGemini 4 Neon (High)\r\n\
                    gemini-4-carbon-medium\tGemini 4 Carbon (Medium)\n\
                    gemini-pro-orchestrator\tOrchestrator (Carbon)\n\
                    claude-opus-5-5-low\tClaude Opus 5.5 (Low)\n\
                    \n";
        assert_eq!(
            parse_models(text),
            ["gemini-4-neon-high", "gemini-4-carbon-medium"]
        );
        assert!(parse_models("Fetching available models...\n").is_empty());
    }

    #[test]
    fn a_signed_out_agy_usage_says_so() {
        assert_eq!(
            read_usage("", "error: not signed in. Run agy login\n"),
            AgyUsage::SignedOut
        );
        assert_eq!(read_usage("something else", ""), AgyUsage::Unknown);
        match read_usage(
            "Gemini Models\tWeekly Limit Remaining\t37%\t2026-12-15T00:00:00Z\n",
            "",
        ) {
            AgyUsage::Quota(q) => assert_eq!(q.weekly_pct, Some(37.0)),
            other => panic!("{other:?}"),
        }
    }
}
