// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! A small Gemini API client: upload a video through the Files API, ask a
//! model about it, list the models a key can use.

use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Where Google serves the Gemini API.
pub const DEFAULT_ENDPOINT: &str = "https://generativelanguage.googleapis.com";

/// How long an uploaded file may take to become ACTIVE.
const ACTIVE_TIMEOUT: Duration = Duration::from_secs(600);
/// Tries `with_retries` makes.
const TRIES: u32 = 4;

/// Why a Gemini call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GeminiError {
    /// The key was refused (401 or 403).
    Key(String),
    /// Rate or quota limit (429).
    Quota(String),
    /// A server or network failure that may pass (5xx, no connection).
    Retryable(String),
    /// Anything else, including a cancel or a blocked prompt.
    Other(String),
}

impl std::fmt::Display for GeminiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (kind, text) = match self {
            Self::Key(t) => ("key refused", t),
            Self::Quota(t) => ("quota", t),
            Self::Retryable(t) => ("temporary failure", t),
            Self::Other(t) => ("error", t),
        };
        write!(f, "Gemini {kind}: {text}")
    }
}

impl std::error::Error for GeminiError {}

/// A file held by the Files API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRef {
    /// The API name, like `files/abc`.
    pub name: String,
    /// The URI a prompt refers to it by.
    pub uri: String,
    /// Its MIME type.
    pub mime: String,
}

/// A Gemini API client for one key and one model.
pub struct Client {
    endpoint: String,
    key: String,
    model: String,
    agent: ureq::Agent,
    /// Pause between checks of an uploaded file's state.
    poll_interval: Duration,
    /// First pause between retries; each later one doubles it.
    backoff: Duration,
}

impl Client {
    /// A client for `endpoint` (see [`DEFAULT_ENDPOINT`]) using `model`.
    pub fn new(endpoint: &str, key: String, model: String) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(15))
            .timeout_read(Duration::from_secs(300))
            .build();
        Self {
            endpoint: endpoint.trim_end_matches('/').to_owned(),
            key,
            model,
            agent,
            poll_interval: Duration::from_secs(2),
            backoff: Duration::from_secs(2),
        }
    }

    fn get(&self, url: &str) -> ureq::Request {
        self.agent.get(url).set("x-goog-api-key", &self.key)
    }

    fn post(&self, url: &str) -> ureq::Request {
        self.agent.post(url).set("x-goog-api-key", &self.key)
    }

    /// Upload `file` through the resumable Files API and wait until Google
    /// has processed it.
    pub fn upload(
        &self,
        file: &Path,
        mime: &str,
        cancel: &AtomicBool,
    ) -> Result<FileRef, GeminiError> {
        let cancelled = || GeminiError::Other("cancelled".into());
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled());
        }
        let io = |e: std::io::Error| GeminiError::Other(format!("{}: {e}", file.display()));
        let handle = std::fs::File::open(file).map_err(io)?;
        let length = handle.metadata().map_err(io)?.len();
        let display = file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let start = self
            .post(&format!("{}/upload/v1beta/files", self.endpoint))
            .set("X-Goog-Upload-Protocol", "resumable")
            .set("X-Goog-Upload-Command", "start")
            .set("X-Goog-Upload-Header-Content-Length", &length.to_string())
            .set("X-Goog-Upload-Header-Content-Type", mime)
            .set("Content-Type", "application/json")
            .send_string(&json!({"file": {"display_name": display}}).to_string())
            .map_err(failure)?;
        let url = start
            .header("X-Goog-Upload-URL")
            .ok_or_else(|| GeminiError::Other("no upload URL in the reply".into()))?
            .to_owned();
        // The URL is Google's own and carries its own upload id; the key
        // stays out of this request.
        let done: Value = self
            .agent
            .post(&url)
            .set("Content-Length", &length.to_string())
            .set("X-Goog-Upload-Offset", "0")
            .set("X-Goog-Upload-Command", "upload, finalize")
            .send(handle)
            .map_err(failure)?
            .into_string()
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
            .map_err(|e| GeminiError::Retryable(format!("bad upload reply: {e}")))?;
        let info = &done["file"];
        let name = text_of(info, "name")?;
        let uri = text_of(info, "uri")?;
        let mut state = info["state"].as_str().unwrap_or("ACTIVE").to_owned();
        let deadline = Instant::now() + ACTIVE_TIMEOUT;
        while state != "ACTIVE" {
            if state == "FAILED" {
                return Err(GeminiError::Other(
                    "Google could not process the video".into(),
                ));
            }
            if cancel.load(Ordering::Relaxed) {
                return Err(cancelled());
            }
            if Instant::now() > deadline {
                return Err(GeminiError::Other(
                    "Google took too long to process the video".into(),
                ));
            }
            std::thread::sleep(self.poll_interval);
            let now = self.poll_file(&name)?;
            state = now["state"].as_str().unwrap_or("ACTIVE").to_owned();
        }
        Ok(FileRef {
            name,
            uri,
            mime: mime.to_owned(),
        })
    }

    /// One check of an uploaded file, retried up to 3 times on a
    /// temporary failure.
    fn poll_file(&self, name: &str) -> Result<Value, GeminiError> {
        let url = format!("{}/v1beta/{name}", self.endpoint);
        let mut tries = 0;
        loop {
            tries += 1;
            let got = self.get(&url).call().map_err(failure).and_then(|r| {
                r.into_string()
                    .map_err(|e| e.to_string())
                    .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
                    .map_err(|e| GeminiError::Retryable(format!("bad file reply: {e}")))
            });
            match got {
                Err(GeminiError::Retryable(m)) if tries < 3 => {
                    log::warn!("checking the uploaded file failed ({m}); trying again");
                    std::thread::sleep(self.poll_interval);
                }
                other => return other,
            }
        }
    }

    /// Ask the model and parse its reply as JSON shaped by `schema`.
    pub fn generate_json(
        &self,
        prompt: &str,
        files: &[FileRef],
        schema: &Value,
    ) -> Result<Value, GeminiError> {
        let config = json!({"responseMimeType": "application/json", "responseSchema": schema});
        let text = self.generate(prompt, files, Some(config))?;
        serde_json::from_str(&text)
            .map_err(|e| GeminiError::Other(format!("the reply was not JSON: {e}")))
    }

    /// Ask the model for plain text.
    pub fn generate_text(&self, prompt: &str, files: &[FileRef]) -> Result<String, GeminiError> {
        self.generate(prompt, files, None)
    }

    fn generate(
        &self,
        prompt: &str,
        files: &[FileRef],
        config: Option<Value>,
    ) -> Result<String, GeminiError> {
        let mut parts: Vec<Value> = files
            .iter()
            .map(|f| json!({"file_data": {"mime_type": f.mime, "file_uri": f.uri}}))
            .collect();
        parts.push(json!({"text": prompt}));
        let mut body = json!({"contents": [{"role": "user", "parts": parts}]});
        if let Some(config) = config {
            body["generationConfig"] = config;
        }
        let url = format!(
            "{}/v1beta/models/{}:generateContent",
            self.endpoint, self.model
        );
        let reply: Value = self
            .post(&url)
            .set("Content-Type", "application/json")
            .send_string(&body.to_string())
            .map_err(failure)?
            .into_string()
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
            .map_err(|e| GeminiError::Retryable(format!("bad reply: {e}")))?;
        if let Some(reason) = reply["promptFeedback"]["blockReason"].as_str() {
            return Err(GeminiError::Other(format!(
                "the prompt was blocked: {reason}"
            )));
        }
        let Some(parts) = reply["candidates"][0]["content"]["parts"].as_array() else {
            let why = reply["candidates"][0]["finishReason"].as_str();
            return Err(GeminiError::Other(match why {
                Some(why) => format!("the model gave no text ({why})"),
                None => "the model gave no answer".into(),
            }));
        };
        Ok(parts.iter().filter_map(|p| p["text"].as_str()).collect())
    }

    /// Deletes an uploaded file (`files/abc`) Google would otherwise keep
    /// for two days.
    pub fn delete_file(&self, name: &str) -> Result<(), GeminiError> {
        let url = format!("{}/v1beta/{name}", self.endpoint);
        self.agent
            .delete(&url)
            .set("x-goog-api-key", &self.key)
            .call()
            .map_err(failure)?;
        Ok(())
    }

    /// The models this key can ask, by short name (`gemini-2.5-flash`).
    pub fn list_models(&self) -> Result<Vec<String>, GeminiError> {
        let mut names = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut request = self.get(&format!("{}/v1beta/models", self.endpoint));
            request = request.query("pageSize", "100");
            if let Some(t) = &token {
                request = request.query("pageToken", t);
            }
            let page: Value = request
                .call()
                .map_err(failure)?
                .into_string()
                .map_err(|e| e.to_string())
                .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
                .map_err(|e| GeminiError::Retryable(format!("bad models reply: {e}")))?;
            for model in page["models"].as_array().into_iter().flatten() {
                let can = model["supportedGenerationMethods"]
                    .as_array()
                    .is_some_and(|m| m.iter().any(|x| x == "generateContent"));
                if let (true, Some(name)) = (can, model["name"].as_str()) {
                    names.push(name.strip_prefix("models/").unwrap_or(name).to_owned());
                }
            }
            match page["nextPageToken"].as_str() {
                Some(t) if !t.is_empty() => token = Some(t.to_owned()),
                _ => return Ok(names),
            }
        }
    }

    /// Run `f` up to four times, pausing 2, 4 and 8 s between tries, while
    /// it fails with [`GeminiError::Quota`] or [`GeminiError::Retryable`].
    pub fn with_retries<T>(
        &self,
        f: impl Fn() -> Result<T, GeminiError>,
    ) -> Result<T, GeminiError> {
        let mut pause = self.backoff;
        for attempt in 1..=TRIES {
            match f() {
                Err(GeminiError::Quota(m) | GeminiError::Retryable(m)) if attempt < TRIES => {
                    log::warn!("Gemini call failed ({m}); retrying in {pause:?}");
                    std::thread::sleep(pause);
                    pause *= 2;
                }
                other => return other,
            }
        }
        unreachable!("the last attempt always returns")
    }
}

fn text_of(info: &Value, key: &str) -> Result<String, GeminiError> {
    info[key]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| GeminiError::Other(format!("the upload reply has no {key}")))
}

/// Sort a ureq failure into a [`GeminiError`]; Google's own message is kept,
/// the key never appears in it.
fn failure(error: ureq::Error) -> GeminiError {
    match error {
        ureq::Error::Status(code, response) => {
            let error = response
                .into_string()
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .map(|v| v["error"].clone())
                .unwrap_or(Value::Null);
            let said = error["message"].as_str().unwrap_or_default().to_owned();
            // Google answers a bad key with 400 INVALID_ARGUMENT.
            let bad_key = code == 400
                && (said.contains("API key not valid")
                    || error["details"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|d| d["reason"] == "API_KEY_INVALID"));
            let text = if said.is_empty() {
                format!("status {code}")
            } else {
                said
            };
            match code {
                401 | 403 => GeminiError::Key(text),
                400 if bad_key => GeminiError::Key(text),
                429 => GeminiError::Quota(text),
                500..=599 => GeminiError::Retryable(text),
                _ => GeminiError::Other(format!("{text} (status {code})")),
            }
        }
        ureq::Error::Transport(t) => GeminiError::Retryable(t.kind().to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;

    /// One canned reply: status, extra headers, body.
    type Reply = (u16, Vec<(String, String)>, String);

    fn reply(status: u16, body: &str) -> Reply {
        (status, Vec::new(), body.to_owned())
    }

    /// A stand-in for Google: answers each request in turn with the next
    /// canned reply, and hands back each request's head and body.
    fn stand_in(
        listener: TcpListener,
        replies: Vec<Reply>,
    ) -> std::thread::JoinHandle<Vec<(String, String)>> {
        std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, headers, body) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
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
                    head.push_str(&line);
                }
                let mut sent = vec![0u8; length];
                reader.read_exact(&mut sent).unwrap();
                seen.push((head, String::from_utf8_lossy(&sent).into_owned()));
                let mut text = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in headers {
                    text.push_str(&format!("{k}: {v}\r\n"));
                }
                text.push_str("\r\n");
                text.push_str(&body);
                stream.write_all(text.as_bytes()).unwrap();
            }
            seen
        })
    }

    fn bind() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        (listener, base)
    }

    fn client(base: &str) -> Client {
        let mut c = Client::new(base, "SECRET".into(), "gemini-x".into());
        c.poll_interval = Duration::from_millis(5);
        c.backoff = Duration::from_millis(5);
        c
    }

    fn candidate(text: &str) -> String {
        json!({"candidates":[{"content":{"parts":[{"text": text}]}}]}).to_string()
    }

    #[test]
    fn key_goes_in_header_not_url() {
        let (listener, base) = bind();
        let server = stand_in(listener, vec![reply(200, &candidate("hi"))]);
        let text = client(&base).generate_text("say hi", &[]).unwrap();
        assert_eq!(text, "hi");
        let seen = server.join().unwrap();
        let (head, _) = &seen[0];
        let line = head.lines().next().unwrap();
        assert!(!line.contains("key="), "{line}");
        assert!(!line.contains("SECRET"), "{line}");
        assert!(line.contains("/v1beta/models/gemini-x:generateContent"));
        assert!(head.to_ascii_lowercase().contains("x-goog-api-key: secret"));
    }

    #[test]
    fn upload_waits_for_active() {
        let (listener, base) = bind();
        let start = (
            200,
            vec![("X-Goog-Upload-URL".into(), format!("{base}/upload-here"))],
            String::new(),
        );
        let server = stand_in(
            listener,
            vec![
                start,
                reply(
                    200,
                    r#"{"file":{"name":"files/abc","uri":"https://g/files/abc","state":"PROCESSING"}}"#,
                ),
                reply(
                    200,
                    r#"{"name":"files/abc","uri":"https://g/files/abc","state":"PROCESSING"}"#,
                ),
                reply(
                    200,
                    r#"{"name":"files/abc","uri":"https://g/files/abc","state":"ACTIVE"}"#,
                ),
            ],
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.mp4");
        std::fs::write(&path, b"12345").unwrap();
        let file = client(&base)
            .upload(&path, "video/mp4", &AtomicBool::new(false))
            .unwrap();
        assert_eq!(file.uri, "https://g/files/abc");
        assert_eq!(file.name, "files/abc");
        assert_eq!(file.mime, "video/mp4");
        let seen = server.join().unwrap();
        assert!(seen[0].0.contains("/upload/v1beta/files"));
        assert!(
            seen[0]
                .0
                .to_ascii_lowercase()
                .contains("x-goog-upload-command: start")
        );
        assert!(
            seen[0]
                .0
                .to_ascii_lowercase()
                .contains("x-goog-upload-header-content-length: 5")
        );
        assert!(seen[1].0.starts_with("POST /upload-here"));
        assert!(seen[1].0.to_ascii_lowercase().contains("upload, finalize"));
        assert_eq!(seen[1].1, "12345");
        assert!(seen[3].0.starts_with("GET /v1beta/files/abc"));
    }

    #[test]
    fn json_reply_parsed() {
        let (listener, base) = bind();
        let server = stand_in(listener, vec![reply(200, &candidate(r#"{"a":1}"#))]);
        let schema = json!({"type":"OBJECT"});
        let got = client(&base).generate_json("p", &[], &schema).unwrap();
        assert_eq!(got, json!({"a":1}));
        let seen = server.join().unwrap();
        let sent: serde_json::Value = serde_json::from_str(&seen[0].1).unwrap();
        assert_eq!(
            sent["generationConfig"]["responseMimeType"],
            "application/json"
        );
        assert_eq!(sent["generationConfig"]["responseSchema"], schema);
        assert_eq!(sent["contents"][0]["parts"][0]["text"], "p");
    }

    #[test]
    fn blocked_prompt_is_an_error() {
        let (listener, base) = bind();
        let _server = stand_in(
            listener,
            vec![reply(200, r#"{"promptFeedback":{"blockReason":"SAFETY"}}"#)],
        );
        let err = client(&base).generate_text("p", &[]).unwrap_err();
        assert!(
            matches!(&err, GeminiError::Other(m) if m.contains("SAFETY")),
            "{err:?}"
        );
    }

    #[test]
    fn status_429_is_quota_and_retried() {
        let (listener, base) = bind();
        let server = stand_in(
            listener,
            vec![
                reply(429, r#"{"error":{"message":"slow down"}}"#),
                reply(200, &candidate("ok")),
            ],
        );
        let c = client(&base);
        let got = c.with_retries(|| c.generate_text("p", &[])).unwrap();
        assert_eq!(got, "ok");
        assert_eq!(server.join().unwrap().len(), 2);
    }

    #[test]
    fn status_429_alone_is_quota() {
        let (listener, base) = bind();
        let _server = stand_in(
            listener,
            vec![reply(429, r#"{"error":{"message":"slow down"}}"#)],
        );
        let err = client(&base).generate_text("p", &[]).unwrap_err();
        assert_eq!(err, GeminiError::Quota("slow down".into()));
    }

    #[test]
    fn status_401_is_key_and_not_retried() {
        let (listener, base) = bind();
        let server = stand_in(
            listener,
            vec![reply(401, r#"{"error":{"message":"API key not valid"}}"#)],
        );
        let c = client(&base);
        let err = c.with_retries(|| c.generate_text("p", &[])).unwrap_err();
        assert!(
            matches!(&err, GeminiError::Key(m) if m.contains("API key not valid")),
            "{err:?}"
        );
        assert!(!format!("{err:?}").contains("SECRET"));
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn status_400_bad_key_is_key_and_not_retried() {
        let (listener, base) = bind();
        let server = stand_in(
            listener,
            vec![reply(
                400,
                r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT","details":[{"reason":"API_KEY_INVALID"}]}}"#,
            )],
        );
        let c = client(&base);
        let err = c.with_retries(|| c.generate_text("p", &[])).unwrap_err();
        assert!(matches!(&err, GeminiError::Key(_)), "{err:?}");
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn poll_survives_a_5xx_and_a_missing_state() {
        let (listener, base) = bind();
        let start = (
            200,
            vec![("X-Goog-Upload-URL".into(), format!("{base}/up"))],
            String::new(),
        );
        let info = r#"{"file":{"name":"files/z","uri":"u","state":"PROCESSING"}}"#;
        let server = stand_in(
            listener,
            vec![start, reply(200, info), reply(503, "{}"), reply(200, "{}")],
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.mp4");
        std::fs::write(&path, b"1").unwrap();
        let file = client(&base)
            .upload(&path, "video/mp4", &AtomicBool::new(false))
            .unwrap();
        assert_eq!(file.uri, "u");
        assert_eq!(server.join().unwrap().len(), 4);
    }

    #[test]
    fn an_upload_is_deleted_by_name() {
        let (listener, base) = bind();
        let server = stand_in(listener, vec![reply(200, "{}")]);
        client(&base).delete_file("files/abc").unwrap();
        let seen = server.join().unwrap();
        assert!(
            seen[0].0.starts_with("DELETE /v1beta/files/abc "),
            "{}",
            seen[0].0
        );
        assert!(!seen[0].0.lines().next().unwrap().contains("SECRET"));
    }

    #[test]
    fn models_are_listed_across_pages() {
        let (listener, base) = bind();
        let server = stand_in(
            listener,
            vec![
                reply(
                    200,
                    r#"{"models":[{"name":"models/a","supportedGenerationMethods":["generateContent"]},{"name":"models/emb","supportedGenerationMethods":["embedContent"]}],"nextPageToken":"t2"}"#,
                ),
                reply(
                    200,
                    r#"{"models":[{"name":"models/b","supportedGenerationMethods":["countTokens","generateContent"]}]}"#,
                ),
            ],
        );
        assert_eq!(client(&base).list_models().unwrap(), vec!["a", "b"]);
        let seen = server.join().unwrap();
        assert!(seen[1].0.contains("pageToken=t2"));
    }
}
