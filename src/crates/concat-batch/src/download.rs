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
        let needle = format!("\"{key}\":\"");
        let mut from = 0;
        while let Some(at) = html[from..].find(&needle) {
            let start = from + at + needle.len();
            from = start;
            let Some(len) = string_end(&html[start..]) else {
                continue;
            };
            let Ok(url) =
                serde_json::from_str::<String>(&format!("\"{}\"", &html[start..start + len]))
            else {
                continue;
            };
            if url.starts_with("http") && !urls.contains(&url) {
                urls.push(url);
            }
        }
    }
    urls
}

/// The length of a JSON string's body, up to its closing quote.
fn string_end(rest: &str) -> Option<usize> {
    let mut escaped = false;
    for (i, c) in rest.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => return Some(i),
            _ => {}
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
    ["login", "private", "cannot parse data", "no video formats"]
        .iter()
        .any(|k| t.contains(k))
}

/// Run yt-dlp on `link`, writing `out` by way of `out.part`. `progress`
/// gets the percentage as yt-dlp reports it. Cancelling kills yt-dlp and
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
    let mut readers = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        let tx = tx.clone();
        readers.push(std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        }));
    }
    if let Some(stderr) = child.stderr.take() {
        let tx = tx.clone();
        readers.push(std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        }));
    }
    drop(tx);

    // The last few lines that were not progress: what yt-dlp complained of.
    let mut tail: Vec<String> = Vec::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            cleanup(&part);
            return Err(DownloadError::Cancelled);
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => match percent_in(&line) {
                Some(p) => progress(p),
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
    for reader in readers {
        let _ = reader.join();
    }
    let status = child
        .wait()
        .map_err(|e| DownloadError::Other(format!("yt-dlp: {e}")))?;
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
    // yt-dlp merges into an `.mp4` of its own naming when the template's
    // extension is not one it knows, so look for that too.
    let mut merged = part.as_os_str().to_owned();
    merged.push(".mp4");
    let found = [part.clone(), PathBuf::from(merged)]
        .into_iter()
        .find(|p| p.is_file());
    let Some(found) = found else {
        return Err(DownloadError::Other(
            "yt-dlp finished but wrote no file".into(),
        ));
    };
    std::fs::rename(&found, out)
        .map_err(|e| DownloadError::Other(format!("could not save {}: {e}", out.display())))
}

/// Remove what a failed or cancelled yt-dlp left.
fn cleanup(part: &Path) {
    let mut merged = part.as_os_str().to_owned();
    merged.push(".mp4");
    for p in [part.to_path_buf(), PathBuf::from(merged)] {
        let _ = std::fs::remove_file(p);
    }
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
        assert_eq!(urls.len(), 2, "hd and sd, each once: {urls:?}");
        assert!(urls[0].starts_with("https://video.xx.fbcdn.net/"));
        assert!(urls[0].contains("100000004_"), "hd first: {}", urls[0]);
        assert!(urls[1].contains("100000001_"), "sd second: {}", urls[1]);
        for u in &urls {
            assert!(!u.contains("\\/") && !u.contains("\\u"), "unescaped: {u}");
            assert!(u.contains("&ccb=1-7"), "\\u0026 became &: {u}");
        }
    }

    #[test]
    fn no_url_in_login_wall_source() {
        assert_eq!(video_urls_in_source(WALL), Vec::<String>::new());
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
}
