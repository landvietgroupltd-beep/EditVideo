// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! The assistant run (`--smoke-assistant <CLI>`): a project open in the
//! window, the Claude assistant opened on it, and a message sent - the
//! whole way the pane goes, which no test without a window reaches: the
//! assistant's own server, live-only, on the project on screen; the CLI
//! found and asked about its sign-in; its process started with an MCP
//! config in a private file; its events read, batched onto the event loop
//! and folded into the conversation.
//!
//! `<CLI>` is a stand-in by default - concat-assistant's
//! `tests/fake-claude.sh`, which answers with a recorded transcript and
//! spends nothing - and the run checks the conversation against that
//! transcript word for word. With `CONCAT_SMOKE_ASSISTANT_REAL=1` it is the
//! real Claude Code, on a model of `CONCAT_SMOKE_MODEL` (haiku unless
//! said), asked `CONCAT_SMOKE_MESSAGE`: the CLI's tools then go through
//! `concat --mcp window` to the assistant's server and into the window,
//! and the run checks that the turn read the timeline and answered.
//!
//! Along the way: the server's roots are the project's `exports` folder
//! alone; a caller of it reaches the window's project and nothing else
//! (another project, a speech model, a template are refused); the
//! Automation page switching its own server off leaves this one running;
//! closing the pane stops the server and the process and removes the MCP
//! config. Run it with a home of its own (`HOME=$(mktemp -d)`): it opens
//! the assistant in the dock and sets and saves its preferences there, and
//! refuses to start where the app's folders are not under a temporary one
//! ([`in_scratch_home`]). Status 0 with "smoke: assistant ok" in the log,
//! 1 with the reason.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use concat_api::{ApiError, ErrorCode, Request};
use concat_host::projects;
use concat_project::Command;

use crate::host::Shell;
use crate::panes::Msg;
use crate::panes::assistant::{AssistantMsg, chat};
use crate::studio::Studio;

/// How long one step may take before the run fails on it: the real CLI's
/// turn reads its tools and calls a few of them.
const STEP_LIMIT: Duration = Duration::from_secs(180);

/// What the stand-in's transcript says Concat's version is, after its
/// one tool call.
const FAKE_REPLY: &str = "Concat đang chạy phiên bản 0.2.8 (API phiên bản 0.2). Máy chủ MCP đang ở chế độ headless, và các khả năng hiện có là events và mcp.";

/// What the real CLI is asked unless told otherwise.
const REAL_MESSAGE: &str = "Đọc dòng thời gian rồi cho biết có bao nhiêu clip";

/// Where the run is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    /// The project made and opened, the assistant asked for.
    Make,
    /// Waiting for the CLI to be found and its process started.
    Start,
    /// Waiting for a caller of the assistant's server to report.
    Server,
    /// The message sent: waiting for the turn to end.
    Turn,
    /// The pane closed: waiting for the process to let its config go.
    Close,
}

/// What a caller of the assistant's server heard.
struct Heard {
    attached: Result<serde_json::Value, ApiError>,
    other_project: Result<serde_json::Value, ApiError>,
    model_removed: Result<serde_json::Value, ApiError>,
    template_saved: Result<serde_json::Value, ApiError>,
}

/// What the run holds between steps.
struct Run {
    folder: PathBuf,
    path: String,
    real: bool,
    message: String,
    clips: usize,
    heard: Option<Receiver<Heard>>,
    config: Option<PathBuf>,
}

/// Whether the app's folders are under a temporary folder, as the run needs
/// them to be: it saves preferences, and a person's own are not its to
/// change. An error saying where they are when they are not.
pub(crate) fn in_scratch_home() -> Result<(), String> {
    let dirs = concat_host::AppDirs::locate()?;
    let roots: Vec<PathBuf> = [
        std::env::temp_dir(),
        PathBuf::from("/tmp"),
        PathBuf::from("/var/tmp"),
        PathBuf::from("/var/folders"),
    ]
    .iter()
    .filter_map(|root| root.canonicalize().ok())
    .collect();
    let scratch = |path: &Path| {
        // The folder may not be made yet: the nearest one that is.
        let made = path.ancestors().find(|at| at.exists()).unwrap_or(path);
        let made = made.canonicalize().unwrap_or_else(|_| made.to_path_buf());
        roots.iter().any(|root| made.starts_with(root))
    };
    if scratch(&dirs.config) && scratch(&dirs.data) {
        return Ok(());
    }
    Err(format!(
        "the assistant run saves preferences, and {} is not under a temporary folder; \
         run it with a home of its own: HOME=$(mktemp -d)",
        dirs.config.display()
    ))
}

/// Starts the run's steps on a timer of the window's event loop; the timer
/// is held for as long as the loop runs.
pub(crate) fn drive(claude: PathBuf) -> slint::Timer {
    let folder =
        std::env::temp_dir().join(format!("concat-smoke-assistant-{}", std::process::id()));
    let real = std::env::var_os("CONCAT_SMOKE_ASSISTANT_REAL").is_some_and(|on| on == "1");
    log::info!(
        "smoke: assistant, {} CLI {}, in {}",
        if real { "the real" } else { "a stand-in" },
        claude.display(),
        folder.display()
    );
    let step = Cell::new(Step::Make);
    let since = Cell::new(Instant::now());
    let run: RefCell<Option<Run>> = RefCell::new(None);
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(100),
        move || {
            Shell::with(|shell, app| {
                let Ok(mut studio) = shell.studio.try_borrow_mut() else {
                    return;
                };
                let now = step.get();
                let next = if now == Step::Make {
                    Some(make(&mut studio, &folder, &claude, real, &run))
                } else {
                    let mut held = run.borrow_mut();
                    let Some(run) = held.as_mut() else {
                        fail("the run lost its state")
                    };
                    check(&mut studio, run, now)
                };
                match next {
                    Some(next) if next != now => {
                        log::info!("smoke: assistant, {now:?} done");
                        step.set(next);
                        since.set(Instant::now());
                    }
                    Some(_) | None if since.get().elapsed() > STEP_LIMIT => fail(&format!(
                        "waited {} s at {now:?}; the conversation: {:?}",
                        STEP_LIMIT.as_secs(),
                        studio.assistant.chat.items
                    )),
                    _ => {}
                }
                drop(studio);
                shell.studio.borrow().publish(&app, &shell.models);
            });
        },
    );
    timer
}

/// The project, and the assistant asked for on it.
fn make(
    studio: &mut Studio,
    folder: &Path,
    claude: &Path,
    real: bool,
    run: &RefCell<Option<Run>>,
) -> Step {
    let _ = std::fs::remove_dir_all(folder);
    if let Err(error) = std::fs::create_dir_all(folder) {
        fail(&format!("could not make {}: {error}", folder.display()));
    }
    let info = projects::create(
        &folder.to_string_lossy(),
        "Assistant",
        1280,
        720,
        30,
        1,
        [0, 0, 0, 255],
    )
    .unwrap_or_else(|error| fail(&format!("making the project failed: {error}")));
    let path = info.path.clone();
    studio.set_editor_mode(true);
    if let Err(error) = studio.open_project(info) {
        fail(&format!("opening the project failed: {error}"));
    }
    // Two titles, for the real CLI to count.
    for start in [0.0, 4.0] {
        studio.apply(Command::AddTextClip {
            track_id: None,
            above: false,
            start,
            style: None,
            duration: Some(3.0),
            offset_y: None,
        });
    }
    let clips = clips(studio);
    if clips != 2 {
        fail(&format!(
            "the project has {clips} clips, not the two titles"
        ));
    }

    studio.prefs.assistant.claude_path = claude.to_string_lossy().into_owned();
    // An alias of the pane's, or a full model ID.
    let model = if real {
        std::env::var("CONCAT_SMOKE_MODEL").unwrap_or_else(|_| "haiku".to_owned())
    } else {
        String::new()
    };
    let alias = crate::panes::assistant::MODELS
        .iter()
        .any(|choice| choice.alias == model);
    if alias || model.is_empty() {
        studio.prefs.assistant.model = model;
        studio.prefs.assistant.model_id.clear();
    } else {
        studio.prefs.assistant.model_id = model;
    }
    studio.handle(Msg::Assistant(AssistantMsg::Open));
    if !studio.dock.contains(crate::ui::PaneKind::Assistant) && !studio.compact {
        fail("the assistant's pane is not in the dock");
    }
    let message = if real {
        std::env::var("CONCAT_SMOKE_MESSAGE").unwrap_or_else(|_| REAL_MESSAGE.to_owned())
    } else {
        "Phiên bản Concat là gì?".to_owned()
    };
    *run.borrow_mut() = Some(Run {
        folder: folder.to_path_buf(),
        path,
        real,
        message,
        clips,
        heard: None,
        config: None,
    });
    Step::Start
}

/// Looks at the window for the step the run is at; the next step, or
/// `None` while it is still waiting.
fn check(studio: &mut Studio, run: &mut Run, now: Step) -> Option<Step> {
    match now {
        Step::Make => None,
        Step::Start => {
            if let Some(problem) = studio.assistant.problem() {
                fail(&format!("the assistant could not start: {problem:?}"));
            }
            if !studio.assistant.ready() {
                return None;
            }
            Some(started(studio, run))
        }
        Step::Server => {
            let heard = run.heard.as_ref()?.try_recv();
            let heard = match heard {
                Ok(heard) => heard,
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => fail("the caller stopped"),
            };
            served(studio, run, heard);
            if !studio.assistant.can_send() {
                fail("the assistant does not take a message");
            }
            let message = run.message.clone();
            studio.handle(Msg::Assistant(AssistantMsg::Send(message)));
            if !studio.assistant.chat.running {
                fail("the message did not start a turn");
            }
            Some(Step::Turn)
        }
        Step::Turn => {
            if let Some(problem) = studio.assistant.problem() {
                fail(&format!("the turn met a problem: {problem:?}"));
            }
            if studio.assistant.chat.running {
                return None;
            }
            answered(studio, run);
            // Closing the pane ends the conversation: the server first.
            studio.handle(Msg::Assistant(AssistantMsg::Hidden));
            studio.assistant_to_dock();
            if studio.host.assistant_server.is_some() {
                fail("closing the assistant left its server running");
            }
            if studio.dock.contains(crate::ui::PaneKind::Assistant) {
                fail("closing the assistant left its pane in the dock");
            }
            Some(Step::Close)
        }
        Step::Close => {
            if run.config.as_ref().is_some_and(|config| config.exists()) {
                return None;
            }
            log::info!("smoke: the MCP config went with the process");
            finish(studio, run)
        }
    }
}

/// The process is up: its server and its config looked at, and a caller
/// of the server started.
fn started(studio: &mut Studio, run: &mut Run) -> Step {
    let Some(server) = studio.host.assistant_server.as_ref() else {
        fail("the assistant runs with no server of its own");
    };
    let exports = Path::new(&run.path).join(crate::panes::assistant::EXPORTS);
    let exports = exports.canonicalize().unwrap_or(exports);
    let roots: Vec<PathBuf> = server
        .roots()
        .iter()
        .map(|root| root.canonicalize().unwrap_or_else(|_| root.clone()))
        .collect();
    if roots != [exports.clone()] {
        fail(&format!(
            "the server writes under {roots:?}, not only {}",
            exports.display()
        ));
    }
    let Some(address) = server.json_addr() else {
        fail("the assistant's server is not listening");
    };
    if !address.ip().is_loopback() {
        fail(&format!("the assistant's server listens on {address}"));
    }
    let token = server.token();

    // The MCP config: in the assistant's folder, readable by this user
    // alone, the token in it and not on the command line.
    let folder = crate::panes::assistant::folder(&studio.host.dirs);
    let mine = format!("mcp-{}-", std::process::id());
    let config = std::fs::read_dir(&folder)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&mine) && name.ends_with(".json"))
        })
        .unwrap_or_else(|| fail(&format!("no MCP config in {}", folder.display())));
    let written = std::fs::read_to_string(&config).unwrap_or_default();
    if !written.contains(&token) || !written.contains("\"window\"") {
        fail("the MCP config does not point the CLI at the assistant's server");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&config)
            .map(|meta| meta.permissions().mode() & 0o777)
            .unwrap_or(0);
        if mode != 0o600 {
            fail(&format!("the MCP config is mode {mode:o}, not 600"));
        }
    }
    run.config = Some(config);

    let (tell, heard) = mpsc::channel();
    let path = run.path.clone();
    let other = run.folder.join("Other").to_string_lossy().into_owned();
    let spawned = std::thread::Builder::new()
        .name("concat smoke caller".to_owned())
        .spawn(move || {
            let mut client = match concat_server::client::Client::connect(
                address,
                &token,
                Duration::from_secs(5),
            ) {
                Ok(client) => client,
                Err(error) => fail(&format!("could not reach the assistant's server: {error}")),
            };
            let attached = client.call(&Request::ProjectGet { path: path.clone() });
            let other_project = client.call(&Request::ProjectOpen { path: other });
            let model_removed = client.call(&Request::ModelsDelete {
                kind: "transcriber".to_owned(),
                id: "base".to_owned(),
            });
            let template_saved = client.call(&Request::TemplateSave {
                path,
                name: "Smoke".to_owned(),
            });
            let _ = tell.send(Heard {
                attached,
                other_project,
                model_removed,
                template_saved,
            });
        });
    if let Err(error) = spawned {
        fail(&format!("the caller did not start: {error}"));
    }
    run.heard = Some(heard);

    // The Automation page switching its own server off restarts that one,
    // and must leave the assistant's alone.
    let before = studio
        .host
        .assistant_server
        .as_ref()
        .and_then(|server| server.json_addr());
    studio.handle(Msg::Settings(
        crate::panes::settings::SettingsMsg::ServerEnabledChanged(false),
    ));
    let after = studio
        .host
        .assistant_server
        .as_ref()
        .and_then(|server| server.json_addr());
    if before != after || after.is_none() {
        fail("the Automation page's switch stopped the assistant's server");
    }
    log::info!("smoke: the assistant's server is its own, live-only, writing into exports");
    Step::Server
}

/// What the caller of the assistant's server heard.
fn served(studio: &Studio, run: &Run, heard: Heard) {
    let attached = heard
        .attached
        .unwrap_or_else(|error| fail(&format!("the window's project was refused: {error}")));
    let clips = attached["project"]["timelines"]
        .as_array()
        .and_then(|timelines| timelines.first())
        .and_then(|timeline| timeline["clips"].as_array())
        .map_or(0, Vec::len);
    if clips != run.clips || clips != self::clips(studio) {
        fail(&format!(
            "the server read {clips} clips, the window has {}",
            self::clips(studio)
        ));
    }
    for (what, heard) in [
        ("another project", heard.other_project),
        ("a model's removal", heard.model_removed),
        ("a template's save", heard.template_saved),
    ] {
        match heard {
            Err(error) if error.code == ErrorCode::Refused => {}
            other => fail(&format!("{what} was not refused: {other:?}")),
        }
    }
    log::info!(
        "smoke: a caller of the assistant's server reached the window's project, and only it"
    );
}

/// The turn is over: the conversation looked at.
fn answered(studio: &Studio, run: &Run) {
    let chat = &studio.assistant.chat;
    let activities: Vec<(String, chat::Step)> = chat
        .items
        .iter()
        .filter_map(|item| match item {
            chat::Item::Activity(activity) => Some((activity.tool.clone(), activity.step)),
            _ => None,
        })
        .collect();
    let failures: Vec<&chat::Notice> = chat
        .items
        .iter()
        .filter_map(|item| match item {
            chat::Item::Notice(notice) => Some(notice),
            _ => None,
        })
        .collect();
    let reply = chat.replies();
    log::info!("smoke: tools {activities:?}");
    log::info!("smoke: the reply: {reply}");
    if !failures.is_empty() {
        fail(&format!("the turn ended in {failures:?}"));
    }
    if chat.connected != Some(true) {
        fail("PAO's tools were not connected");
    }
    if !matches!(chat.items.first(), Some(chat::Item::User(text)) if *text == run.message) {
        fail("the message is not the conversation's first row");
    }
    if run.real {
        let read = activities
            .iter()
            .any(|(tool, step)| tool == "timeline_read" && *step == chat::Step::Done);
        if !read {
            fail("the turn did not read the timeline");
        }
        if reply.trim().is_empty() {
            fail("the turn said nothing");
        }
        if clips(studio) != run.clips {
            fail("a question changed the project");
        }
    } else {
        if activities != [("concat_version".to_owned(), chat::Step::Done)] {
            fail(&format!("the tool rows are {activities:?}"));
        }
        if reply != FAKE_REPLY {
            fail(&format!("the reply is {reply:?}"));
        }
        if chat.usage_warning(0).is_none() {
            fail("the plan's usage was not warned of");
        }
        let rows = studio.assistant.rows();
        let kinds: Vec<i32> = rows.iter().map(|row| row.kind).collect();
        if kinds != [0, 2, 1] {
            fail(&format!("the pane's rows are {kinds:?}"));
        }
    }
    log::info!("smoke: the turn came back whole: words, tools and its end");
}

/// Closes and forgets the run's project, and exits 0.
fn finish(studio: &mut Studio, run: &Run) -> ! {
    if let Err(error) = studio.close_project() {
        fail(&format!("closing the project failed: {error}"));
    }
    let _ = projects::forget(&studio.host.dirs.config, &run.path);
    let _ = std::fs::remove_dir_all(&run.folder);
    log::info!("smoke: assistant ok");
    crate::leave(0)
}

fn clips(studio: &Studio) -> usize {
    studio
        .session
        .as_ref()
        .map_or(0, |session| session.project().active().clips.len())
}

/// Ends the run as failed, with the reason in the log.
fn fail(why: &str) -> ! {
    log::error!("smoke: the assistant run failed: {why}");
    crate::leave(1)
}
