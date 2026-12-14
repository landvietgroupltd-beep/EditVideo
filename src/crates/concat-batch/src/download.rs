// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! Getting a Facebook video onto disk: read the playable MP4 links out of a
//! page's source the user pasted, fetch one with a plain GET, or let
//! yt-dlp do it from the link.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

/// Why yt-dlp did not produce a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadError {
    /// The video needs a login or is private, or yt-dlp cannot read the
    /// page: the user should paste the page source instead.
    NeedsSource(String),
    /// The caller cancelled.
    Cancelled,
    /// Anything else, in yt-dlp's own words.
    Other(String),
}

/// The keys a page keeps its MP4 links under, best first.
const URL_KEYS: [&str; 4] = [
    "browser_native_hd_url",
    "playable_url_quality_hd",
    "browser_native_sd_url",
    "playable_url",
];

/// The playable MP4 links in a Facebook page's source, best first: the
/// values of `browser_native_hd_url`, `playable_url_quality_hd`,
/// `browser_native_sd_url` and `playable_url`, JSON-unescaped, each once.
pub fn video_urls_in_source(html: &str) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    for key in URL_KEYS {
        // The JSON as a script tag holds it, then the same JSON as a string
        // inside other JSON (view-source pages), where every quote and
        // backslash is escaped once more.
        for (needle, depth) in [
            (format!("\"{key}\":\""), 1),
            (format!("\\\"{key}\\\":\\\""), 2),
        ] {
            let mut from = 0;
            while let Some(at) = html[from..].find(&needle) {
                let start = from + at + needle.len();
                from = start;
                let Some(len) = string_end(&html[start..], depth) else {
                    continue;
                };
                let Some(url) = unescape(&html[start..start + len], depth) else {
                    continue;
                };
                if url.starts_with("http") && !urls.contains(&url) {
                    urls.push(url);
                }
            }
        }
    }
    urls
}

/// JSON-decode a string body `depth` times.
fn unescape(body: &str, depth: u8) -> Option<String> {
    let mut text = body.to_owned();
    for _ in 0..depth {
        text = serde_json::from_str::<String>(&format!("\"{text}\"")).ok()?;
    }
    Some(text)
}

/// The length of a JSON string's body, up to its closing quote: a bare
/// `"` at depth 1, a `\"` at depth 2.
fn string_end(rest: &str, depth: u8) -> Option<usize> {
    let mut run = 0usize;
    for (i, c) in rest.char_indices() {
        match c {
            '\\' => run += 1,
            '"' if run == usize::from(depth - 1) => return Some(i - run),
            _ => run = 0,
        }
    }
    None
}

/// `out` with `.part` appended: where a download is kept until it is whole.
fn part_path(out: &Path) -> PathBuf {
    let mut s = out.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

/// GET `url` into `out.part`, then rename it to `out`. A cancelled or
/// failed fetch leaves no `.part` behind.
pub fn fetch_url(url: &str, out: &Path, cancel: &AtomicBool) -> Result<(), String> {
    let part = part_path(out);
    let result = fetch_into(url, &part, cancel);
    match result {
        Ok(()) => std::fs::rename(&part, out)
            .map_err(|e| format!("could not save {}: {e}", out.display())),
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            Err(e)
        }
    }
}

fn fetch_into(url: &str, part: &Path, cancel: &AtomicBool) -> Result<(), String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(60))
        .build();
    let response = agent.get(url).call().map_err(|e| match e {
        ureq::Error::Status(code, _) => format!("the server answered {code}"),
        other => format!("download failed: {other}"),
    })?;
    let mut body = response.into_reader();
    let mut file = std::fs::File::create(part)
        .map_err(|e| format!("could not create {}: {e}", part.display()))?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let n = body
            .read(&mut buf)
            .map_err(|e| format!("download failed: {e}"))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])
            .map_err(|e| format!("could not write {}: {e}", part.display()))?;
    }
    file.flush().map_err(|e| e.to_string())
}

/// The percentage in a `[download]  42.0% of ...` line.
fn percent_in(line: &str) -> Option<f32> {
    let rest = line.strip_prefix("[download]")?.trim_start();
    let end = rest.find('%')?;
    rest[..end].trim().parse().ok()
}

/// Whether yt-dlp's complaint means the page cannot be had without the
/// user's help.
fn needs_source(text: &str) -> bool {
    let t = text.to_lowercase();
    [
        "login",
        "private",
        "age-restricted",
        "authentication",
        "cannot parse data",
        "no video formats",
    ]
    .iter()
    .any(|k| t.contains(k))
}

/// Run yt-dlp on `link`, writing `out` by way of `out.part`. `progress`
/// gets the fraction done, 0 to 1, as yt-dlp reports it. Cancelling kills yt-dlp and
/// removes what it had written.
pub fn ytdlp(
    program: &Path,
    link: &str,
    cookies: Option<&Path>,
    out: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(f32),
) -> Result<(), DownloadError> {
    let part = part_path(out);
    let mut command = Command::new(program);
    command
        .args(["-f", "bv*[ext=mp4]+ba[ext=m4a]/b[ext=mp4]/b"])
        .args(["--merge-output-format", "mp4", "--no-playlist", "--newline"]);
    if let Some(cookies) = cookies {
        command.arg("--cookies").arg(cookies);
    }
    command
        .arg("-o")
        .arg(&part)
        .arg(link)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    no_window(&mut command);
    let mut child = command
        .spawn()
        .map_err(|e| DownloadError::Other(format!("could not start yt-dlp: {e}")))?;

    let (tx, rx) = mpsc::channel::<String>();
    if let Some(stdout) = child.stdout.take() {
        spawn_reader(stdout, tx.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_reader(stderr, tx.clone());
    }
    drop(tx);

    // The last few lines that were not progress: what yt-dlp complained of.
    let mut tail: Vec<String> = Vec::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(stop(&mut child, &part));
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => match percent_in(&line) {
                Some(p) => progress(p / 100.0),
                None => {
                    tail.push(line);
                    if tail.len() > 20 {
                        tail.remove(0);
                    }
                }
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    // Both pipes are closed, so yt-dlp is ending; still wait with an eye on
    // the cancel flag in case it left a child holding them or lingers.
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(stop(&mut child, &part));
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(DownloadError::Other(format!("yt-dlp: {e}"))),
        }
    };
    if !status.success() {
        cleanup(&part);
        let text = tail.join("\n");
        log::warn!("yt-dlp failed ({status}): {text}");
        return Err(if needs_source(&text) {
            DownloadError::NeedsSource(text)
        } else {
            DownloadError::Other(text)
        });
    }
    // yt-dlp may name the merged file after the `.part` name with an
    // extension of its own, so take what it left under that name.
    let Some(found) = leftovers(&part).into_iter().max_by_key(|(_, size)| *size) else {
        return Err(DownloadError::Other(
            "yt-dlp finished but wrote no file".into(),
        ));
    };
    let result = std::fs::rename(&found.0, out)
        .map_err(|e| DownloadError::Other(format!("could not save {}: {e}", out.display())));
    cleanup(&part);
    result
}

/// Read `pipe` to its end a line at a time, whatever bytes it holds, and
/// send each line over `tx`. Draining to the end keeps yt-dlp from blocking
/// on a full pipe.
fn spawn_reader(pipe: impl Read + Send + 'static, tx: mpsc::Sender<String>) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(pipe);
        let mut raw = Vec::new();
        loop {
            raw.clear();
            match reader.read_until(b'\n', &mut raw) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&raw);
                    let _ = tx.send(line.trim_end_matches(['\r', '\n']).to_owned());
                }
            }
        }
    });
}

/// Kill yt-dlp, remove what it wrote, and say it was cancelled.
fn stop(child: &mut std::process::Child, part: &Path) -> DownloadError {
    let _ = child.kill();
    let _ = child.wait();
    cleanup(part);
    DownloadError::Cancelled
}

/// The files in `part`'s folder whose names start with `part`'s, with their
/// sizes: the file itself, or yt-dlp's own `.mp4` rename of it.
fn leftovers(part: &Path) -> Vec<(PathBuf, u64)> {
    let (Some(dir), Some(stem)) = (part.parent(), part.file_name().and_then(|n| n.to_str())) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with(stem))
        .filter_map(|e| Some((e.path(), e.metadata().ok().filter(|m| m.is_file())?.len())))
        .collect()
}

/// Remove what a failed or cancelled yt-dlp left.
fn cleanup(part: &Path) {
    for (p, _) in leftovers(part) {
        let _ = std::fs::remove_file(p);
    }
}

/// The longest `yt-dlp -U` may take.
const UPDATE_TIMEOUT: Duration = Duration::from_secs(120);

/// Runs `yt-dlp -U`, which replaces the program with its newest release,
/// and returns the last line it said: on success what it now is, on a
/// failure why. Given up, and killed, after two minutes.
pub fn ytdlp_update(program: &Path) -> Result<String, String> {
    update_within(program, UPDATE_TIMEOUT)
}

fn update_within(program: &Path, timeout: Duration) -> Result<String, String> {
    use crate::ai::{RunError, run_captured};
    let mut command = Command::new(program);
    command.arg("-U");
    let never = AtomicBool::new(false);
    let (ok, stdout, stderr) =
        run_captured(&mut command, &never, timeout).map_err(|e| match e {
            RunError::TimedOut => format!("yt-dlp did not finish in {} s", timeout.as_secs()),
            RunError::Cancelled => "cancelled".to_owned(),
            RunError::Start(e) => format!("could not start yt-dlp: {e}"),
        })?;
    let last = |text: &str| {
        text.lines()
            .map(str::trim)
            .rfind(|l| !l.is_empty())
            .map(str::to_owned)
    };
    let (first, second) = if ok {
        (&stdout, &stderr)
    } else {
        (&stderr, &stdout)
    };
    let line = last(first)
        .or_else(|| last(second))
        .unwrap_or_else(|| "yt-dlp said nothing".to_owned());
    if ok { Ok(line) } else { Err(line) }
}

/// Where yt-dlp is: `CONCAT_YTDLP`, then `yt-dlp.exe` (or `yt-dlp`) beside
/// the running app, then on `PATH`.
pub fn ytdlp_program() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CONCAT_YTDLP").map(PathBuf::from)
        && p.is_file()
    {
        return Some(p);
    }
    let name = if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    };
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf))
    {
        let p = dir.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    const REEL: &str = include_str!("../tests/fixtures/fb_reel_source.html");
    const WALL: &str = include_str!("../tests/fixtures/fb_login_wall.html");

    #[test]
    fn hd_url_found_first() {
        let urls = video_urls_in_source(REEL);
        assert_eq!(urls.len(), 3, "hd, escaped-in-string hd and sd: {urls:?}");
        assert!(urls[0].starts_with("https://video.xx.fbcdn.net/"));
        assert!(urls[0].contains("100000004_"), "hd first: {}", urls[0]);
        assert!(
            urls[1].contains("100000007_"),
            "string-escaped hd: {}",
            urls[1]
        );
        assert!(urls[2].contains("100000001_"), "sd last: {}", urls[2]);
        for u in &urls {
            assert!(!u.contains("\\/") && !u.contains("\\u"), "unescaped: {u}");
            assert!(u.contains("&ccb=1-7"), "\\u0026 became &: {u}");
        }
    }

    #[test]
    fn no_url_in_login_wall_source() {
        assert_eq!(video_urls_in_source(WALL), Vec::<String>::new());
    }

    /// A fake yt-dlp: `body` is its script, run with the real arguments
    /// (`-o` path is the 8th, the link the 9th).
    fn fake(dir: &Path, windows: &str, unix: &str) -> PathBuf {
        let (name, script) = if cfg!(windows) {
            ("yt-dlp.cmd", windows)
        } else {
            ("yt-dlp", unix)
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

    fn leftover_names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn ytdlp_success_reports_progress_and_renames() {
        let dir = tempfile::tempdir().unwrap();
        // Output with a line that is not UTF-8, before the last progress line.
        std::fs::write(
            dir.path().join("lines.bin"),
            b"[download]  10.0% of 1MiB\n\xff\xfe not text\n[download]  42.0% of 1MiB\n",
        )
        .unwrap();
        // yt-dlp names its merged file `<template>.mp4`.
        let prog = fake(
            dir.path(),
            "@echo off\r\ntype \"%~dp0lines.bin\"\r\necho data> \"%~8.mp4\"\r\nexit /b 0\r\n",
            "#!/bin/sh\ncat \"$(dirname \"$0\")/lines.bin\"\necho data > \"$8.mp4\"\nexit 0\n",
        );
        let out = dir.path().join("v.mp4");
        let cancel = AtomicBool::new(false);
        let mut seen = Vec::new();
        ytdlp(
            &prog,
            "https://www.facebook.com/reel/1",
            None,
            &out,
            &cancel,
            &mut |p| seen.push(p),
        )
        .unwrap();
        assert!(seen.contains(&0.42), "{seen:?}");
        assert!(std::fs::read_to_string(&out).unwrap().starts_with("data"));
        assert!(
            !leftover_names(dir.path())
                .iter()
                .any(|n| n.contains(".part")),
            "no .part left"
        );
    }

    #[test]
    fn ytdlp_cancel_stops_promptly_and_leaves_no_part() {
        let dir = tempfile::tempdir().unwrap();
        let prog = fake(
            dir.path(),
            "@echo off\r\necho partial> \"%~8\"\r\n\"%SystemRoot%\\System32\\ping.exe\" -n 30 127.0.0.1 >nul\r\n",
            "#!/bin/sh\necho partial > \"$8\"\nsleep 30\n",
        );
        let out = dir.path().join("v.mp4");
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            flag.store(true, Ordering::Relaxed);
        });
        let started = std::time::Instant::now();
        let r = ytdlp(
            &prog,
            "https://www.facebook.com/reel/1",
            None,
            &out,
            &cancel,
            &mut |_| {},
        );
        assert_eq!(r, Err(DownloadError::Cancelled));
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(!out.exists());
        assert!(
            !leftover_names(dir.path())
                .iter()
                .any(|n| n.ends_with(".part"))
        );
    }

    #[test]
    fn ytdlp_private_maps_to_needs_source() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let (name, script) = (
            "yt-dlp.cmd",
            "@echo off\r\necho ERROR: [facebook] 1: This video is private 1>&2\r\nexit /b 1\r\n",
        );
        #[cfg(not(windows))]
        let (name, script) = (
            "yt-dlp",
            "#!/bin/sh\necho 'ERROR: [facebook] 1: This video is private' >&2\nexit 1\n",
        );
        let prog = dir.path().join(name);
        std::fs::write(&prog, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let cancel = AtomicBool::new(false);
        let r = ytdlp(
            &prog,
            "https://www.facebook.com/reel/1",
            None,
            &dir.path().join("v.mp4"),
            &cancel,
            &mut |_| {},
        );
        assert!(matches!(r, Err(DownloadError::NeedsSource(_))), "{r:?}");
    }

    #[test]
    fn fetch_url_writes_whole_file() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 256];
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = s.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                seen.extend_from_slice(&buf[..n]);
            }
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc")
                .unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("v.mp4");
        let cancel = AtomicBool::new(false);
        fetch_url(&format!("http://127.0.0.1:{port}/v.mp4"), &out, &cancel).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"abc");
        assert!(!dir.path().join("v.mp4.part").exists());
    }

    #[test]
    fn an_update_says_its_last_line() {
        let dir = tempfile::tempdir().unwrap();
        let prog = fake(
            dir.path(),
            "@echo off\r\necho %*> \"%~dp0args.txt\"\r\necho Latest version: stable@2026.12.06\r\necho yt-dlp is up to date (stable@2026.12.06)\r\n\r\nexit /b 0\r\n",
            "#!/bin/sh\necho \"$@\" > \"$(dirname \"$0\")/args.txt\"\necho 'Latest version: stable@2026.12.06'\necho 'yt-dlp is up to date (stable@2026.12.06)'\necho\nexit 0\n",
        );
        assert_eq!(
            ytdlp_update(&prog).as_deref(),
            Ok("yt-dlp is up to date (stable@2026.12.06)")
        );
        let args = std::fs::read_to_string(dir.path().join("args.txt")).unwrap();
        assert_eq!(args.trim(), "-U");
    }

    #[test]
    fn a_failed_update_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let prog = fake(
            dir.path(),
            "@echo off\r\necho Current version: stable@2026.12.06\r\necho ERROR: Unable to write to yt-dlp.exe 1>&2\r\nexit /b 1\r\n",
            "#!/bin/sh\necho 'Current version: stable@2026.12.06'\necho 'ERROR: Unable to write to yt-dlp' >&2\nexit 1\n",
        );
        let why = ytdlp_update(&prog).unwrap_err();
        assert!(why.starts_with("ERROR: Unable to write"), "{why}");
    }

    #[test]
    fn an_update_that_hangs_is_given_up() {
        let dir = tempfile::tempdir().unwrap();
        let prog = fake(
            dir.path(),
            "@echo off\r\n\"%SystemRoot%\\System32\\PING.EXE\" -n 30 127.0.0.1 >nul\r\n",
            "#!/bin/sh\nsleep 30\n",
        );
        let began = std::time::Instant::now();
        let why = update_within(&prog, Duration::from_secs(1)).unwrap_err();
        assert!(why.contains("did not finish"), "{why}");
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "{:?}",
            began.elapsed()
        );
    }
}
