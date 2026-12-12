// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! Where the `claude` program is, and the `PATH` it needs to run.
//!
//! In order: the path the user set; the native installer's
//! `~/.local/bin/claude`; the old local install's `~/.claude/local/claude`;
//! Homebrew's `/opt/homebrew/bin/claude` and `/usr/local/bin/claude`; the
//! newest copy for this platform that the Claude Code extension carries in
//! VS Code, VS Code Insiders, Cursor or a VS Code server, under
//! `~/.vscode/extensions/anthropic.claude-code-<version>-<platform>/resources/native-binary/claude`;
//! and last whatever `command -v claude` finds in the user's shell, which
//! is where an npm or nvm install is found.
//!
//! An app started from the Dock or Finder does not have the terminal's
//! `PATH`, only `/usr/bin:/bin:/usr/sbin:/sbin`, and an npm install is a
//! `#!/usr/bin/env node` script that cannot start without `node` on it. So
//! the CLI is always started with [`child_path`]: the folder it is in
//! first, then the shell's `PATH` when the shell was asked, then the app's.
//!
//! [`candidates`] and [`find_in`] take the home folder and the test for a
//! file being there as arguments, so they run against a made-up home.

use std::cmp::Reverse;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
#[cfg(unix)]
use std::time::Duration;

/// The program's file name on this platform.
const PROGRAM: &str = if cfg!(windows) {
    "claude.exe"
} else {
    "claude"
};

/// Where an install puts it under the home folder.
const IN_HOME: [&str; 2] = [".local/bin", ".claude/local"];

/// Where a package manager puts it.
const SYSTEM: [&str; 2] = ["/opt/homebrew/bin", "/usr/local/bin"];

/// The editors whose `extensions` folder, under the home folder, may hold
/// the Claude Code extension, and the start of its folders' names.
const EDITORS: [&str; 4] = [".vscode", ".vscode-insiders", ".cursor", ".vscode-server"];
const EXTENSION_PREFIX: &str = "anthropic.claude-code-";

/// Where the extension keeps the program, under its folder.
const NATIVE_BINARY: &str = "resources/native-binary";

/// How long the shell may take to answer.
#[cfg(unix)]
const SHELL_TIMEOUT: Duration = Duration::from_secs(10);

/// What the shell is asked: where `claude` is, and its `PATH`, each after
/// a marker so whatever its startup files print is told apart.
#[cfg_attr(not(unix), allow(dead_code))]
const SHELL_SCRIPT: &str = "echo __CONCAT_CLAUDE__; command -v claude; \
     echo __CONCAT_PATH__; printenv PATH; echo __CONCAT_END__";

/// The `PATH` the shell gave the last time it was asked.
static LOGIN_PATH: Mutex<Option<OsString>> = Mutex::new(None);

/// The `claude` to run: the first of [`candidates`] that is an executable
/// file, or else the one the user's shell finds. `configured` is the path
/// set in Settings, if any; when it is not there, the search goes on, and
/// says so in the log. Blocks while the shell runs, up to ten seconds, so
/// call it off the UI thread.
pub fn find(configured: Option<&Path>) -> Option<PathBuf> {
    let home = std::env::home_dir();
    find_in(configured, home.as_deref(), &is_executable).or_else(login_shell)
}

/// The first of [`candidates`] for which `exists` holds, without the shell.
pub fn find_in(
    configured: Option<&Path>,
    home: Option<&Path>,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if let Some(configured) = configured
        && !exists(configured)
    {
        log::warn!(
            "assistant: the Claude Code path set in Settings, {}, is not an executable file; looking elsewhere",
            configured.display()
        );
    }
    candidates(configured, home)
        .into_iter()
        .find(|path| exists(path))
}

/// Every place the program is looked for, in order, before the shell:
/// `configured`, the install locations under `home` and on the system,
/// then the editors' copies of the extension for this platform, newest
/// version first. Reads the editors' extensions folders under `home`.
pub fn candidates(configured: Option<&Path>, home: Option<&Path>) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = configured.map(Path::to_path_buf).into_iter().collect();
    if let Some(home) = home {
        found.extend(IN_HOME.iter().map(|dir| home.join(dir).join(PROGRAM)));
    }
    found.extend(SYSTEM.iter().map(|dir| Path::new(dir).join(PROGRAM)));
    if let Some(home) = home {
        found.extend(extension_copies(home, platform().as_deref()));
    }
    found
}

/// The program inside each of the extension's folders in the editors under
/// `home`, built for `platform` (any, when it is `None`), newest version
/// first, by number: 2.1.100 is newer than 2.1.99.
fn extension_copies(home: &Path, platform: Option<&str>) -> Vec<PathBuf> {
    let mut copies: Vec<(Vec<u64>, PathBuf)> = Vec::new();
    for editor in EDITORS {
        let Ok(entries) = std::fs::read_dir(home.join(editor).join("extensions")) else {
            continue;
        };
        copies.extend(entries.filter_map(Result::ok).filter_map(|entry| {
            let name = entry.file_name();
            let (version, built_for) = extension_folder(name.to_str()?)?;
            let runs_here = built_for.is_empty() || platform.is_none_or(|p| p == built_for);
            runs_here.then(|| (version, entry.path().join(NATIVE_BINARY).join(PROGRAM)))
        }));
    }
    copies.sort_by(|a, b| {
        Reverse(&a.0)
            .cmp(&Reverse(&b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    copies.into_iter().map(|(_, path)| path).collect()
}

/// The version in an extension folder's name, as numbers, and the
/// platform it is built for, empty when it does not say:
/// `anthropic.claude-code-2.1.332-darwin-arm64` is `([2, 1, 332],
/// "darwin-arm64")`.
fn extension_folder(name: &str) -> Option<(Vec<u64>, &str)> {
    let rest = name.strip_prefix(EXTENSION_PREFIX)?;
    let (version, platform) = rest.split_once('-').unwrap_or((rest, ""));
    let version = version
        .split('.')
        .map(|part| part.parse().ok())
        .collect::<Option<_>>()?;
    Some((version, platform))
}

/// This build's platform as the extension names it: `darwin-arm64`,
/// `darwin-x64`, `linux-x64`, `linux-arm64`, `win32-x64`, ...
fn platform() -> Option<String> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "linux" => "linux",
        "windows" => "win32",
        _ => return None,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        _ => return None,
    };
    Some(format!("{os}-{arch}"))
}

/// Whether `path` is a file this process can run.
pub fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

/// The `PATH` to start a program from `claude` with: the folder `claude`
/// is in, then `login` (the shell's `PATH`), then `current` (the app's),
/// each folder once, in that order. An npm install's `node` is beside it
/// or on the shell's `PATH`; the app's own may have neither. `None` when
/// a folder cannot be put in a `PATH`.
pub fn child_path(
    claude: &Path,
    current: Option<&OsStr>,
    login: Option<&OsStr>,
) -> Option<OsString> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut add = |dir: PathBuf| {
        if !dir.as_os_str().is_empty() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };
    if let Some(dir) = claude.parent().filter(|dir| dir.is_absolute()) {
        add(dir.to_path_buf());
    }
    for path in [login, current].into_iter().flatten() {
        std::env::split_paths(path).for_each(&mut add);
    }
    match std::env::join_paths(&dirs) {
        Ok(path) => Some(path),
        Err(error) => {
            log::warn!("assistant: could not make a PATH for claude: {error}");
            None
        }
    }
}

/// [`child_path`] for `claude`, with this process's `PATH` and the
/// shell's, if [`find`] has asked it. Never runs the shell.
pub(crate) fn path_for(claude: &Path) -> Option<OsString> {
    let login = LOGIN_PATH
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    child_path(
        claude,
        std::env::var_os("PATH").as_deref(),
        login.as_deref(),
    )
}

/// `command -v claude` in the user's shell, started as a terminal starts
/// it - login and interactive, `$SHELL -ilc` - so it reads `.zshrc` and
/// `.bashrc`, where nvm and npm's global folder are put on `PATH`. Keeps
/// the `PATH` it reports for [`path_for`].
#[cfg(unix)]
fn login_shell() -> Option<PathBuf> {
    let shell = std::env::var_os("SHELL")
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| "/bin/sh".into());
    let mut command = std::process::Command::new(&shell);
    command
        .args(["-ilc", SHELL_SCRIPT])
        .stdin(std::process::Stdio::null());
    let output = match crate::run::output_within(command, SHELL_TIMEOUT, "the login shell") {
        Ok(output) => output,
        Err(error) => {
            log::warn!("assistant: looking for claude in the login shell: {error}");
            return None;
        }
    };
    let answer = shell_answer(&String::from_utf8_lossy(&output.stdout));
    if let Some(path) = answer.path {
        *LOGIN_PATH.lock().unwrap_or_else(PoisonError::into_inner) = Some(path);
    }
    answer.claude.filter(|path| is_executable(path))
}

/// Windows has no login shell to ask. A program started from the Start
/// menu already has the user's `PATH`, so `claude.exe` is looked for on
/// it; an npm install puts only `claude.cmd` there, a wrapper around the
/// package's own `bin\claude.exe`, which is run directly. npm's global
/// folder, `%APPDATA%\npm`, is looked in even when it is not on `PATH`.
#[cfg(windows)]
fn login_shell() -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        dirs.push(PathBuf::from(appdata).join("npm"));
    }
    windows_candidates(&dirs)
        .into_iter()
        .find(|path| is_executable(path))
}

/// Where `claude.exe` may be for each folder of `dirs`: in it, or inside
/// the npm package whose `claude.cmd` is in it.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_candidates(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for dir in dirs {
        found.push(dir.join("claude.exe"));
        found.push(
            dir.join("node_modules")
                .join("@anthropic-ai")
                .join("claude-code")
                .join("bin")
                .join("claude.exe"),
        );
    }
    found
}

#[cfg(not(any(unix, windows)))]
fn login_shell() -> Option<PathBuf> {
    None
}

/// What the shell answered [`SHELL_SCRIPT`].
#[derive(Debug, Default, PartialEq)]
struct ShellAnswer {
    /// The last absolute path after the first marker: an alias or a
    /// function is not a path.
    claude: Option<PathBuf>,
    /// The first line after the second marker.
    path: Option<OsString>,
}

/// Reads the shell's answer out of everything it printed, its startup
/// files' greetings and a prompt's escape codes included.
#[cfg_attr(not(unix), allow(dead_code))]
fn shell_answer(stdout: &str) -> ShellAnswer {
    enum Section {
        Before,
        Claude,
        Path,
        After,
    }
    let mut section = Section::Before;
    let mut answer = ShellAnswer::default();
    for line in stdout.lines().map(str::trim) {
        if line.ends_with("__CONCAT_CLAUDE__") {
            section = Section::Claude;
        } else if line.ends_with("__CONCAT_PATH__") {
            section = Section::Path;
        } else if line.ends_with("__CONCAT_END__") {
            section = Section::After;
        } else {
            match section {
                Section::Claude if line.starts_with('/') => {
                    answer.claude = Some(PathBuf::from(line));
                }
                Section::Path if answer.path.is_none() && !line.is_empty() => {
                    answer.path = Some(OsString::from(line));
                }
                _ => {}
            }
        }
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    /// This build's platform, as the extension's folders name it.
    fn ours() -> String {
        platform().expect("a platform the extension is built for")
    }

    /// An extension folder `folder` with its program, in `editor`.
    fn extension_in(home: &Path, editor: &str, folder: &str) -> PathBuf {
        let path = home
            .join(editor)
            .join("extensions")
            .join(folder)
            .join(NATIVE_BINARY)
            .join(PROGRAM);
        touch(&path);
        path
    }

    /// Version `version` for this platform, in VS Code.
    fn extension(home: &Path, version: &str) -> PathBuf {
        extension_in(
            home,
            ".vscode",
            &format!("{EXTENSION_PREFIX}{version}-{}", ours()),
        )
    }

    /// Only these paths exist.
    fn only(paths: &[PathBuf]) -> impl Fn(&Path) -> bool {
        let set: HashSet<PathBuf> = paths.iter().cloned().collect();
        move |path| set.contains(path)
    }

    #[test]
    fn the_order_is_settings_home_system_then_the_extension() {
        let home = tempfile::tempdir().unwrap();
        let newest = extension(home.path(), "2.1.332");
        let set = Path::new("/somewhere/claude");
        let list = candidates(Some(set), Some(home.path()));
        assert_eq!(
            list,
            vec![
                set.to_path_buf(),
                home.path().join(".local/bin").join(PROGRAM),
                home.path().join(".claude/local").join(PROGRAM),
                Path::new("/opt/homebrew/bin").join(PROGRAM),
                Path::new("/usr/local/bin").join(PROGRAM),
                newest,
            ]
        );
    }

    #[test]
    fn the_first_that_exists_wins() {
        let home = tempfile::tempdir().unwrap();
        let local_bin = home.path().join(".local/bin").join(PROGRAM);
        let old_local = home.path().join(".claude/local").join(PROGRAM);
        let brew = Path::new("/opt/homebrew/bin").join(PROGRAM);
        let usr_local = Path::new("/usr/local/bin").join(PROGRAM);
        let set = PathBuf::from("/chosen/claude");
        let all = [
            set.clone(),
            local_bin.clone(),
            old_local.clone(),
            brew.clone(),
            usr_local.clone(),
        ];
        let home = Some(home.path());
        assert_eq!(find_in(Some(&set), home, &only(&all)), Some(set.clone()));
        assert_eq!(find_in(None, home, &only(&all)), Some(local_bin));
        assert_eq!(find_in(None, home, &only(&all[2..])), Some(old_local));
        assert_eq!(find_in(None, home, &only(&all[3..])), Some(brew));
        assert_eq!(find_in(None, home, &only(&all[4..])), Some(usr_local));
        assert_eq!(find_in(None, home, &only(&[])), None);
    }

    #[test]
    fn a_path_set_but_missing_falls_through() {
        let home = tempfile::tempdir().unwrap();
        let brew = Path::new("/opt/homebrew/bin").join(PROGRAM);
        let found = find_in(
            Some(Path::new("/gone/claude")),
            Some(home.path()),
            &only(std::slice::from_ref(&brew)),
        );
        assert_eq!(found, Some(brew));
    }

    #[test]
    fn the_newest_extension_copy_by_number_not_by_text() {
        let home = tempfile::tempdir().unwrap();
        extension(home.path(), "2.1.99");
        let newest = extension(home.path(), "2.1.100");
        extension(home.path(), "2.0.999");
        // A newer folder, but without its program in it.
        std::fs::create_dir_all(
            home.path()
                .join(".vscode/extensions")
                .join(format!("{EXTENSION_PREFIX}10.0.0-{}", ours())),
        )
        .unwrap();
        // Not the extension's, or not a version.
        extension_in(home.path(), ".vscode", "anthropic.claude-code-latest");
        extension_in(home.path(), ".vscode", "someone.claude-code-9.9.9");
        let found = find_in(None, Some(home.path()), &|path| is_executable(path));
        assert_eq!(found, Some(newest));
    }

    #[test]
    fn only_a_copy_built_for_this_platform_is_taken() {
        let home = tempfile::tempdir().unwrap();
        let here = extension(home.path(), "2.1.330");
        let elsewhere = if ours() == "linux-x64" {
            "darwin-arm64"
        } else {
            "linux-x64"
        };
        // Newer, but for another platform: it would not run here.
        extension_in(
            home.path(),
            ".vscode",
            &format!("{EXTENSION_PREFIX}2.1.332-{elsewhere}"),
        );
        assert_eq!(
            extension_copies(home.path(), Some(&ours())),
            std::slice::from_ref(&here)
        );
        // A folder that names no platform is taken on any.
        let any = extension_in(home.path(), ".vscode", "anthropic.claude-code-2.1.331");
        assert_eq!(extension_copies(home.path(), Some(&ours())), [any, here]);
    }

    #[test]
    fn every_editors_copies_are_looked_at_together() {
        let home = tempfile::tempdir().unwrap();
        let mine = |version: &str| format!("{EXTENSION_PREFIX}{version}-{}", ours());
        let vscode = extension_in(home.path(), ".vscode", &mine("2.1.330"));
        let insiders = extension_in(home.path(), ".vscode-insiders", &mine("2.1.333"));
        let cursor = extension_in(home.path(), ".cursor", &mine("2.1.331"));
        let server = extension_in(home.path(), ".vscode-server", &mine("2.1.332"));
        assert_eq!(
            extension_copies(home.path(), Some(&ours())),
            [insiders, server, cursor, vscode]
        );
    }

    #[test]
    fn an_extension_folder_names_its_version_and_platform() {
        assert_eq!(
            extension_folder("anthropic.claude-code-2.1.332-darwin-arm64"),
            Some((vec![2, 1, 332], "darwin-arm64"))
        );
        assert_eq!(
            extension_folder("anthropic.claude-code-2.1.332-win32-x64"),
            Some((vec![2, 1, 332], "win32-x64"))
        );
        assert_eq!(
            extension_folder("anthropic.claude-code-2.1.332"),
            Some((vec![2, 1, 332], ""))
        );
        assert_eq!(extension_folder("anthropic.claude-code-latest"), None);
        assert_eq!(extension_folder("anthropic.claude-code-2..1"), None);
        assert_eq!(extension_folder("ms-python.python-2024.1.0"), None);
    }

    #[test]
    fn this_platform_is_named_as_the_extension_names_it() {
        let ours = ours();
        let names = [
            "darwin-arm64",
            "darwin-x64",
            "linux-x64",
            "linux-arm64",
            "win32-x64",
            "win32-arm64",
        ];
        assert!(names.contains(&ours.as_str()), "{ours}");
    }

    #[test]
    fn no_home_still_looks_on_the_system() {
        let list = candidates(None, None);
        assert_eq!(
            list,
            vec![
                Path::new("/opt/homebrew/bin").join(PROGRAM),
                Path::new("/usr/local/bin").join(PROGRAM),
            ]
        );
    }

    #[test]
    fn the_shells_answer_is_read_past_what_its_startup_files_print() {
        let answer = shell_answer(
            "Welcome to the machine\n\
             \x1b[1m__CONCAT_CLAUDE__\n\
             /Users/someone/.nvm/versions/node/v22.11.0/bin/claude\n\
             __CONCAT_PATH__\n\
             /Users/someone/.nvm/versions/node/v22.11.0/bin:/opt/homebrew/bin:/usr/bin:/bin\n\
             __CONCAT_END__\n\
             logout\n",
        );
        assert_eq!(
            answer,
            ShellAnswer {
                claude: Some(PathBuf::from(
                    "/Users/someone/.nvm/versions/node/v22.11.0/bin/claude"
                )),
                path: Some(OsString::from(
                    "/Users/someone/.nvm/versions/node/v22.11.0/bin:/opt/homebrew/bin:/usr/bin:/bin"
                )),
            }
        );
    }

    #[test]
    fn a_shell_without_claude_still_gives_its_path() {
        let answer =
            shell_answer("__CONCAT_CLAUDE__\n__CONCAT_PATH__\n/usr/bin:/bin\n__CONCAT_END__\n");
        assert_eq!(answer.claude, None);
        assert_eq!(answer.path, Some(OsString::from("/usr/bin:/bin")));
        // An alias is not a path.
        let alias = shell_answer(
            "__CONCAT_CLAUDE__\nalias claude='~/.claude/local/claude'\n__CONCAT_PATH__\n/bin\n__CONCAT_END__\n",
        );
        assert_eq!(alias.claude, None);
        // Nothing at all, from a shell that never got to the script.
        assert_eq!(
            shell_answer("zsh: command not found\n"),
            ShellAnswer::default()
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_path_puts_claudes_folder_first_then_the_shells_then_the_apps() {
        let path = |p: Option<OsString>| p.map(|p| p.to_string_lossy().into_owned());
        // An npm install found through the shell, from an app started from
        // the Dock.
        assert_eq!(
            path(child_path(
                Path::new("/Users/someone/.npm-global/bin/claude"),
                Some(OsStr::new("/usr/bin:/bin:/usr/sbin:/sbin")),
                Some(OsStr::new(
                    "/Users/someone/.nvm/versions/node/v22/bin:/opt/homebrew/bin:/usr/bin:/bin"
                )),
            ))
            .as_deref(),
            Some(
                "/Users/someone/.npm-global/bin:/Users/someone/.nvm/versions/node/v22/bin:\
                 /opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin"
            )
        );
        // No shell asked: the folder `claude` is in, ahead of the app's.
        assert_eq!(
            path(child_path(
                Path::new("/opt/homebrew/bin/claude"),
                Some(OsStr::new("/usr/bin:/bin:/opt/homebrew/bin")),
                None,
            ))
            .as_deref(),
            Some("/opt/homebrew/bin:/usr/bin:/bin")
        );
        // A bare name has no folder to add.
        assert_eq!(
            path(child_path(
                Path::new("claude"),
                Some(OsStr::new("/usr/bin")),
                None
            ))
            .as_deref(),
            Some("/usr/bin")
        );
        assert_eq!(
            path(child_path(Path::new("/opt/claude/claude"), None, None)).as_deref(),
            Some("/opt/claude")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_run_is_not_executable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("claude");
        std::fs::write(&file, b"").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_executable(&file));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(is_executable(&file));
        assert!(!is_executable(dir.path()));
        assert!(!is_executable(&dir.path().join("missing")));
    }
}
