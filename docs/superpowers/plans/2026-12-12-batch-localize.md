# Batch Localize (Facebook → Philippines) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** PAO takes Facebook video links as tabs. Each tab is localized in a background worker: Gemini reads the video, a Taglish voice is fitted to the original timing, English text in rounded boxes covers every old caption, and the tab exports the video plus a sales caption. Finished tabs open in the existing editor with the Claude assistant.

**Architecture:** The new crate `concat-batch` holds the pure logic and the network clients:
- the Facebook source parser and the yt-dlp runner;
- the Gemini client;
- the voice-fitting and frame-edge algorithms;
- the mapping from screen text to edit `Command`s;
- the step pipeline.

The `concat` binary gains a `--batch-job <job.json>` launch mode that runs one pipeline headless and prints progress lines. The window gains a tab bar and a supervisor that spawns at most N workers. Workers edit projects only through `concat_api::Api::dispatch`, so a finished project is an ordinary PAO project.

**Tech Stack:** Rust 1.93.1 (workspace `src/`), Slint UI, ureq 2 (the HTTP client the workspace already uses), serde/serde_json, concat-api, concat-speech (isolate, ElevenLabs), concat-media (decode), yt-dlp.exe (shipped beside PAO.exe), Gemini API (Files API + `generateContent` with `responseSchema`), ElevenLabs TTS.

**Spec:** `docs/superpowers/specs/2026-12-12-batch-localize-design.md`

## Global Constraints

- Every `cargo` command runs from `src/`. Python scripts run from the repo root.
- Every new source file starts with:
  `// SPDX-License-Identifier: AGPL-3.0-or-later`
  `// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors`
- Every UI string goes through `I18n.t("key")`. Add the English to `src/crates/concat/locales/en.json` and the Vietnamese to `vi.json`, then run `python3 scripts/locales.py --check`.
- Log through `log::` only. API keys are never logged and never shown outside their Settings field.
- No requests to Concat's servers. The only network hosts are:
  - `generativelanguage.googleapis.com`
  - `api.elevenlabs.io`
  - Facebook, through yt-dlp or the user's pasted page source.
- Output video: H.264 MP4 at the source frame rate. Duration equals the source within 1 frame. A 9:16 source is exported at 1080×1920. Any other aspect keeps its ratio, scaled to width 1080. Never crop, never letterbox.
- Output language "Philippines": on-screen text is **English**, voice is **Taglish**. Product names, numbers and stock sales phrases ("order now", "free delivery") stay English.
- The voice script and the on-screen text keep the original meaning and claims, reworded only. No new lines are added. The caption must follow Facebook ad policy: no before/after, no specific health promises, no targeting the viewer's body.
- Default concurrency is 3 workers. The default work folder is `<Videos>\PAO Batch`.
- Text whose `kind` is `packaging` is never counted as leftover text.
- Stored identifiers stay Concat's (`concat.json`, `concat.lock`, `CONCAT_*` env vars). New user-facing names say PAO.
- Commits are signed off: `git commit -s`. The work goes on a branch `batch-localize` off `vi-capcut`.

## Review Focus

1. **Facebook source with no playable URL** (login wall, a deleted video, the source of a page that is not a reel). The tab must stop at "Cần mã nguồn trang" with a clear message and must not crash the worker. Pinned in Task 2 (`no_url_in_login_wall_source`).
2. **Gemini answers that don't match the schema, or `texts` boxes outside 0..1000 or with zero area.** These must be clamped or dropped with a log line, never panic. Pinned in Task 4 (`analysis_clamps_and_drops_bad_boxes`).
3. **A voice segment that cannot fit and has no silence after it** must end as `NeedsReview`, never as cut-off audio. Pinned in Task 5 (`no_room_left_is_needs_review`).
4. **Worker killed mid-step, then resumed.** A half-written step file must not be taken as done. Pinned in Task 8 (`partial_step_file_is_redone`).
5. **Two tabs given the same link or the same video name** must get distinct project folders. Pinned in Task 10 (`same_name_gets_distinct_folder`).

---

### Task 1: `concat-batch` crate, language profiles, job files

**Files:**
- Create: `src/crates/concat-batch/Cargo.toml`, `src/crates/concat-batch/src/lib.rs`, `src/crates/concat-batch/src/lang.rs`, `src/crates/concat-batch/src/job.rs`, `src/crates/concat-batch/assets/batch-languages.json`
- Modify: `src/Cargo.toml` (add `concat-batch = { path = "crates/concat-batch" }` to `[workspace.dependencies]`)

**Interfaces:**
- Produces:
  - `lang::LanguageProfile { id: String, label: String, gemini_text_language: String, gemini_voice_language: String, elevenlabs_language_code: String, elevenlabs_model: String, voice_male: String, voice_female: String }`
  - `lang::load(config_dir: &Path) -> Result<Vec<LanguageProfile>, String>`: copies the bundled default to `<config>/batch-languages.json` when that file is absent, then reads it.
  - `job::Gender { Male, Female }`
  - `job::Source { Url(String), File(PathBuf) }`
  - `job::JobSpec { id: String, source: Source, language: String, gender: Gender, project_dir: PathBuf, gemini_model: String }`: the contents of `job.json`, serde.
  - `job::Step { Download, Analyze, Script, Isolate, Voice, Build, Verify, Export, Caption }`, with `fn file(self) -> &'static str` giving the marker file under `<project>/batch/`, e.g. `"source.mp4"`, `"analysis.json"`, `"script.json"`, `"music.wav"`, `"vo.json"`, `"build.done"`, `"verify.json"`, `"export.done"`, `"caption.txt"`.
  - `job::Progress { step: Step, fraction: f32, message: String }`, with `fn line(&self) -> String` (one JSON line) and `fn parse(line: &str) -> Option<Progress>`.
  - `job::JobState { Queued, Running(Step), NeedsSource, NeedsReview(Vec<String>), Done, Failed(String), Cancelled }`.

The default `batch-languages.json` holds one profile, `id: "ph"`:
- label "Philippines (English text, Taglish voice)";
- `elevenlabs_language_code: "fil"`;
- `elevenlabs_model: "eleven_v3"`;
- placeholders for the two voice ids, filled in Task 6.

- [ ] **Step 1: Write the failing tests** in `lang.rs` and `job.rs`:
  - `default_profile_is_philippines`: `load(tmp)` returns 1 profile with `id == "ph"` and `elevenlabs_language_code == "fil"`, and `tmp/batch-languages.json` now exists.
  - `user_edits_survive_reload`: edit the copied file's label, `load` again, and the edited label is returned.
  - `progress_line_round_trips`: `Progress::parse(&p.line()) == Some(p)`.
  - `job_spec_round_trips_json`.
- [ ] **Step 2:** Run `cargo test -p concat-batch`. Expected: FAIL (crate missing).
- [ ] **Step 3:** Implement the types above. The default file goes in with `include_str!("../assets/batch-languages.json")`.
- [ ] **Step 4:** Run `cargo test -p concat-batch`. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(batch): concat-batch crate with language profiles and job files`.

### Task 2: Facebook source → MP4 URL, and yt-dlp download

**Files:**
- Create: `src/crates/concat-batch/src/download.rs`, `src/crates/concat-batch/tests/fixtures/fb_reel_source.html` (trimmed real page source, any personal data replaced), `src/crates/concat-batch/tests/fixtures/fb_login_wall.html`

**Interfaces:**
- Produces:
  - `download::video_urls_in_source(html: &str) -> Vec<String>`: returns the playable MP4 URLs, best first. It reads `"browser_native_hd_url"`, `"playable_url_quality_hd"`, `"browser_native_sd_url"` and `"playable_url"` values, unescapes JSON (`\/`, `\u0025`) and removes duplicates.
  - `download::fetch_url(url: &str, out: &Path, cancel: &AtomicBool) -> Result<(), String>`: plain HTTP GET through ureq into `out.part`, renamed to `out` when complete.
  - `download::ytdlp(program: &Path, link: &str, cookies: Option<&Path>, out: &Path, cancel: &AtomicBool, progress: &mut dyn FnMut(f32)) -> Result<(), DownloadError>`: runs `yt-dlp -f "bv*[ext=mp4]+ba[ext=m4a]/b[ext=mp4]/b" --merge-output-format mp4 --no-playlist --newline [--cookies <file>] -o <out.part> <link>` with no console window, parses `[download]  42.0%` lines and renames the file when done.
  - `download::DownloadError { NeedsSource(String), Cancelled, Other(String) }`. yt-dlp's exit text containing "login", "private", "Cannot parse data" or "No video formats" maps to `NeedsSource`.
  - `download::ytdlp_program() -> Option<PathBuf>`: `CONCAT_YTDLP`, then `yt-dlp.exe` (or `yt-dlp`) beside the current exe, then PATH.

- [ ] **Step 1: Write the failing tests:**
  - `hd_url_found_first`: the fixture yields ≥1 URL, the first contains `"hd"` quality markers or equals the `browser_native_hd_url` value, and none contain `\/`.
  - `no_url_in_login_wall_source`: the login-wall fixture yields `vec![]`.
  - `ytdlp_private_maps_to_needs_source`: run against a fake `yt-dlp` script that prints `ERROR: ... This video is private` and exits 1. Expect `Err(NeedsSource(_))`. (Windows: a `.cmd` file; on unix a `#!/bin/sh` file, following the `fake()` helper pattern in `concat-assistant/src/lib.rs` tests.)
  - `fetch_url_writes_whole_file`: a `TcpListener` mock serves 3 bytes, and `out` holds them with no `.part` left.
- [ ] **Step 2:** Run `cargo test -p concat-batch download`. Expected: FAIL.
- [ ] **Step 3:** Implement the functions above.
- [ ] **Step 4:** Run `cargo test -p concat-batch download`. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(batch): Facebook page-source parser and yt-dlp download`.

### Task 3: Gemini client

**Files:**
- Create: `src/crates/concat-batch/src/gemini.rs`

**Interfaces:**
- Produces:
  - `gemini::Client::new(endpoint: &str, key: String, model: String) -> Client`
  - `gemini::DEFAULT_ENDPOINT = "https://generativelanguage.googleapis.com"`
  - `Client::upload(&self, file: &Path, mime: &str, cancel: &AtomicBool) -> Result<FileRef, GeminiError>`: a resumable upload to `/upload/v1beta/files`, then `GET /v1beta/files/{name}` every 2 s until `state == "ACTIVE"` (timeout 10 min).
  - `FileRef { name: String, uri: String, mime: String }`
  - `Client::generate_json(&self, prompt: &str, files: &[FileRef], schema: &serde_json::Value) -> Result<serde_json::Value, GeminiError>`: `POST /v1beta/models/{model}:generateContent` with `generationConfig.responseMimeType = "application/json"` and `responseSchema = schema`, then parses the first candidate's text as JSON.
  - `Client::generate_text(&self, prompt: &str, files: &[FileRef]) -> Result<String, GeminiError>`
  - `Client::list_models(&self) -> Result<Vec<String>, GeminiError>`: model names that support `generateContent`.
  - `GeminiError { Key(String), Quota(String), Retryable(String), Other(String) }`. 401/403 map to `Key`, 429 to `Quota`, 5xx to `Retryable`.
  - `Client::with_retries<T>(&self, f: impl Fn() -> Result<T, GeminiError>) -> Result<T, GeminiError>`: 4 tries, 2/4/8 s backoff, on `Quota` and `Retryable` only.
- The key travels in the `x-goog-api-key` header, never in the URL.

- [ ] **Step 1: Write the failing tests** against a `TcpListener` mock, as in `concat-speech/src/elevenlabs.rs` tests:
  - `key_goes_in_header_not_url`: the recorded request line has no `key=`, and the header `x-goog-api-key` equals the key.
  - `upload_waits_for_active`: the mock answers PROCESSING then ACTIVE, and `upload` returns the uri.
  - `json_reply_parsed`: the candidate text `{"a":1}` gives `json!({"a":1})`.
  - `status_429_is_quota_and_retried`: the mock answers 429 then 200, and `with_retries` succeeds.
  - `status_401_is_key_and_not_retried`.
- [ ] **Step 2:** Run `cargo test -p concat-batch gemini`. Expected: FAIL.
- [ ] **Step 3:** Implement with ureq 2: connect timeout 15 s, read timeout 300 s.
- [ ] **Step 4:** Run `cargo test -p concat-batch gemini`. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(batch): Gemini API client (files, JSON output, retries)`.

### Task 4: Analysis and script schemas, prompts

**Files:**
- Create: `src/crates/concat-batch/src/analysis.rs`, `src/crates/concat-batch/src/script.rs`, `src/crates/concat-batch/src/prompts.rs`, `src/crates/concat-batch/assets/prompts/analyze.md`, `src/crates/concat-batch/assets/prompts/script.md`, `src/crates/concat-batch/assets/prompts/caption.md`, `src/crates/concat-batch/assets/prompts/verify.md`

**Interfaces:**
- Produces:
  - `analysis::Analysis { language_source: String, product: String, offers: Vec<String>, voice: Vec<VoiceSeg>, texts: Vec<ScreenText> }`
  - `VoiceSeg { start: f64, end: f64, text_original: String, meaning: String }`
  - `ScreenText { id: String, start: f64, end: f64, box_permille: [u16; 4], bg_color: String, text_color: String, text_original: String, kind: TextKind, keep: bool }`
  - `TextKind { Caption, Graphic, Packaging, Number }`
  - `analysis::schema() -> serde_json::Value`
  - `analysis::parse(v: serde_json::Value, duration: f64) -> Result<Analysis, String>`:
    - clamps times into `0..=duration`;
    - clamps each box into 0..=1000;
    - drops boxes under 0.1% of the frame area, and segments with `end <= start`, logging each one dropped;
    - assigns ids `t1..`;
    - forces `keep = true` for `Packaging`.
  - `script::Script { voice: Vec<VoiceLine>, texts: Vec<TextLine> }`
  - `VoiceLine { seg: usize, text: String }`
  - `TextLine { id: String, text: String }`
  - `script::schema() -> serde_json::Value`
  - `script::parse(v, analysis: &Analysis) -> Result<Script, String>`: every non-`keep` text id and every voice segment must be present exactly once, otherwise `Err`.
  - `prompts::load(config_dir: &Path, name: &str) -> String`: copies the bundled default to `<config>/batch-prompts/<name>.md` when it is absent, then reads it.
  - `prompts::fill(template: &str, vars: &[(&str, &str)]) -> String`: replaces `{{name}}`.
- Prompt content, as fixed copy:
  - `analyze.md` asks for every voice segment with second-accurate times and every on-screen text in a non-target language, with its box in per-mille of the frame, background colour, text colour and kind. Text already in `{{text_language}}`, packaging, numbers and blurred text are marked keep.
  - `script.md` asks: "rewrite each segment into {{voice_language}} keeping meaning and every claim, rewording only; each line must be speakable in its segment's seconds ({{seconds}} given per segment) at a natural pace; translate every on-screen text into {{text_language}}, same meaning, as short as the original; add nothing."
  - `caption.md` is the Facebook sales caption brief from spec §5.3 step 9, including the ad-policy line.
  - `verify.md` asks for leftover non-`{{text_language}}` text, using the same `texts` schema.

- [ ] **Step 1: Write the failing tests:**
  - `analysis_clamps_and_drops_bad_boxes`: a box `[1200,-5,10,10]` is clamped to `[1000,0,…]` and then dropped as too small, and a box `[100,700,800,80]` is kept as `t1`.
  - `packaging_is_always_kept`.
  - `script_missing_text_id_is_error`.
  - `fill_replaces_all_vars`.
- [ ] **Step 2:** Run `cargo test -p concat-batch analysis script prompts`. Expected: FAIL.
- [ ] **Step 3:** Implement the types, parsers and prompt files above.
- [ ] **Step 4:** Run the same command. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(batch): Gemini analysis/script schemas and editable prompts`.

### Task 5: Voice fitting

**Files:**
- Create: `src/crates/concat-batch/src/fit.rs`

**Interfaces:**
- Produces:
  - `fit::Slot { start: f64, end: f64, room_after: f64 }`. `room_after` is the silence until the next segment, or until the video end for the last one.
  - `fit::Decision { Place { start: f64 }, Speak { speed: f32 }, Stretch { ratio: f64 }, Rewrite, NeedsReview(String) }`
  - `fit::decide(slot: &Slot, spoken: f64, speed_used: f32, stretched: bool, rewrites: u32) -> Decision`. The order follows spec §5.7: use the silence after the slot first, then faster speech, then stretch, then rewrite, then review.

```
budget = (slot.end - slot.start) + slot.room_after
if spoken <= budget                      -> Place{start: slot.start}
if speed_used < 1.2                      -> Speak{speed: min(1.2, speed_used * spoken / budget)}
if !stretched && spoken / budget <= 1.15 -> Stretch{ratio: budget / spoken}
if rewrites < 2                          -> Rewrite
else                                     -> NeedsReview("<mm:ss> line does not fit")
```

- [ ] **Step 1: Write the failing tests:**
  - `fits_in_slot`: slot 0–3, spoken 2.5 gives `Place{0}`.
  - `uses_silence_after_before_speeding`: slot 0–3, `room_after` 1, spoken 3.8 gives `Place{0}`.
  - `speeds_up_when_over`: slot 0–3, room 0, spoken 3.3, speed 1.0 gives `Speak{1.1}` (within 0.01).
  - `stretches_within_15_percent`.
  - `rewrites_twice_then_review`.
  - `no_room_left_is_needs_review`: rewrites 2, stretched, speed 1.2, spoken 4 for slot 0–3, room 0 gives `NeedsReview`.
- [ ] **Step 2:** Run `cargo test -p concat-batch fit`. Expected: FAIL.
- [ ] **Step 3:** Implement `decide` as above.
- [ ] **Step 4:** Run `cargo test -p concat-batch fit`. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(batch): voice fitting decisions`.

### Task 6: ElevenLabs with any language and voice

**Files:**
- Modify: `src/crates/concat-speech/src/elevenlabs.rs` (`request` near line 170; `speak_at` at line 235)
- Modify: `src/crates/concat-batch/assets/batch-languages.json` (real voice ids)

**Interfaces:**
- Produces:
  - `elevenlabs::Voice<'a> { voice_id: &'a str, language_code: &'a str, model_id: &'a str }`
  - `elevenlabs::speak_voice(endpoint: &str, text: &str, voice: &Voice, speed: f32, cancel: &AtomicBool, progress: &mut dyn FnMut(f32)) -> Result<Vec<f32>, ReadError>`
  - `elevenlabs::SAMPLE_RATE`, already public, stays the rate of the returned samples.
- `request` takes `language_code` and `model_id` as parameters. `speak_at` keeps its signature and passes `"mn"` and `API_MODEL`, so the Mongolian voices are unchanged.

- [ ] **Step 1: Write the failing test** `speak_voice_sends_language_and_model`: the mock records the body, which holds `"language_code":"fil"`, `"model_id":"eleven_v3"`, and the path ends with `/<voice_id>?output_format=pcm_24000`. Also keep the existing tests green.
- [ ] **Step 2:** Run `cargo test -p concat-speech elevenlabs`. Expected: the new test FAILs.
- [ ] **Step 3:** Implement the change above.
- [ ] **Step 4:** Run `cargo test -p concat-speech elevenlabs`. Expected: all PASS.
- [ ] **Step 5:** Pick the voices.
  - In the ElevenLabs voice library, filter by language Filipino and pick one female and one male voice, preferring the "conversational / advertisement" use case.
  - Put their ids in `batch-languages.json` as `voice_female` and `voice_male`.
  - Record the voice names in a JSON comment field `"_voices"`.
- [ ] **Step 6:** Commit: `feat(speech): ElevenLabs voices for any language and model; Filipino profile voices`.

### Task 7: Frame-accurate text edges and the cover mapping

**Files:**
- Create: `src/crates/concat-batch/src/edges.rs`, `src/crates/concat-batch/src/cover.rs`

**Interfaces:**
- Produces:
  - `edges::Frame { width: u32, height: u32, rgb: Vec<u8> }`
  - `edges::box_present(frame: &Frame, box_permille: [u16; 4], bg: [u8; 3]) -> bool`: true when at least 60% of the pixels in the box's border band (the outer 12% of the box) are within ΔE ≈ 12 (Euclidean RGB < 30) of `bg`.
  - `edges::refine(frames: &mut dyn FnMut(f64) -> Option<Frame>, fps: f64, seed_start: f64, seed_end: f64, box_permille: [u16; 4], bg: [u8; 3]) -> (f64, f64)`: scans frame by frame from `seed_start - 1.5 s` and from `seed_end + 1.5 s` toward each seed to find the first and last frames where `box_present` holds. It returns `(first - 2/fps, last + 3/fps)`, clamped at 0, which covers the 2 frames of margin on each side plus the last frame. It falls back to `(seed_start - 0.5, seed_end + 0.5)` when the box is never seen.
  - `edges::sample_bg(frame: &Frame, box_permille: [u16; 4]) -> [u8; 3]`: the median colour of the border band, used when Gemini's `bg_color` is not on solid ground.
  - `cover::Cover { start: f64, end: f64, box_permille: [u16; 4], bg: String, fg: String, text: String }`
  - `cover::commands(cover: &Cover, frame_w: u32, frame_h: u32) -> (concat_project::commands::Command, Box<dyn Fn(String) -> Command>)` returns:
    - the `AddTextClip` (with `above: true`);
    - a closure that turns the new clip id into its `SetClipTransform`.
  - The box is grown by 4% on each side. In `TextStyle`:
    - `background` is `bg`;
    - `background_radius` is 0.2 × box height in frame-height units;
    - `max_width` and `max_height` are the grown box;
    - `font_size` starts at 0.6 × box height and shrinks by 10% steps until `concat_text` reports the words fit (use the text crate's measure function, the same one the stage's box grips use);
    - `color` is `fg`, `shadow` is false and `align` is Center.
  - Offsets are measured from the frame centre: `offset_x = (cx - 0.5)` and `offset_y = (cy - 0.5)` in frame fractions.

- Moving text: Gemini reports moving text as several `ScreenText` entries with the same `text_original` and touching times. `cover::merge_moving(covers: Vec<Cover>) -> Vec<MovingCover>` joins them into one clip with a position key at each entry's start (`SetClipKey` on offset_x and offset_y), so the box follows the words.

- [ ] **Step 1: Write the failing tests:**
  - `box_present_on_solid_green`: a synthetic 100×100 frame with a green rectangle at the box gives true, and a black frame gives false.
  - `refine_finds_exact_frames`: a synthetic sequence at 30 fps where the box shows on frames 31–89, with seed 1.4–2.6, returns ≈(31−2)/30 and (89+3)/30.
  - `moving_text_becomes_one_keyed_cover`: two entries "Order" at 1.0–2.0 and 2.0–3.0 with different boxes give one `MovingCover` with 2 keys.
  - `cover_grows_box_and_centres_offset`: box `[100,700,800,80]` on 1080×1920 gives `offset_y` ≈ (0.74 − 0.5) and a grown `max_width` ≥ 0.83.
- [ ] **Step 2:** Run `cargo test -p concat-batch edges cover`. Expected: FAIL.
- [ ] **Step 3:** Implement the functions above.
- [ ] **Step 4:** Run `cargo test -p concat-batch edges cover`. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(batch): frame-accurate caption edges and rounded cover boxes`.

### Task 8: The pipeline

**Files:**
- Create: `src/crates/concat-batch/src/pipeline.rs`

**Interfaces:**
- Consumes everything above.
- Produces:
  - `pipeline::Env { api: concat_api::Api, gemini: gemini::Client, profile: lang::LanguageProfile, config_dir: PathBuf, ytdlp: Option<PathBuf>, cookies: Option<PathBuf>, cancel: Arc<AtomicBool> }`
  - `pipeline::run(spec: &JobSpec, env: &mut Env, report: &mut dyn FnMut(Progress)) -> JobState`

What each step writes and how resumption works:
- Each step writes its marker (Task 1 `Step::file`) through a `.part` file and a rename. A step whose marker exists is skipped.
- `Build` creates the project with `project.create` in `spec.project_dir`.
- `Build` places, through `Api::dispatch`:
  - the video;
  - `music.wav` replacing the source audio (detach the audio, then remove the original audio clip);
  - each `vo/<n>.wav` at its decided start;
  - `clips.autoDuck` on the music;
  - the covers from Task 7.
- `Verify` exports a 720p draft to `batch/draft.mp4` and sends it to Gemini with `verify.md`.
  - For each leftover text that does not overlap an existing cover by IoU > 0.5 in time and box, it adds a cover.
  - Overlapping ones grow their cover by 4%.
  - It repeats at most 2 rounds. Anything still left becomes `NeedsReview(vec![mm:ss …])`.
- `Export` runs `export.run` to `<project>/exports/<name>-ph.mp4` with the source fps and the size rule from the Global Constraints. It then probes the output, and a duration off by more than 1 frame is `Failed`.
- `Caption` writes `exports/<name>-caption.txt`.
- After `Script`, any text or voice line holding a currency amount that is not ₱/PHP (a regex over currency symbols and codes, including ₮ and MNT) adds `"mm:ss giá tiền ngoại tệ"` to the review list. The job still finishes, as `NeedsReview` (spec §5.7).
- `Isolate` calls `concat_speech::isolate::isolate` with `Stems { voice: batch/voice.wav, rest: batch/music.wav }`.
- `Voice` loops over segments with `fit::decide`:
  - `Rewrite` asks Gemini (`script.md`) for that segment alone, with half a second less;
  - `Stretch` uses `concat-stretch`;
  - it writes `vo.json` (start per segment) and `vo/<n>.wav`.

- [ ] **Step 1: Write the failing tests:**
  - `partial_step_file_is_redone`: `batch/analysis.json.part` exists and `analysis.json` does not, so `Step::Analyze` is not skipped.
  - `done_steps_are_skipped`: all markers up to `Script` exist, and a run with a Gemini mock that panics on any call reaches `Isolate` (the env's Gemini points at a mock that records calls, and none are recorded before `Voice`).
  - `foreign_currency_needs_review`: a script line "50000₮" makes the run end `NeedsReview` with one entry.
  - `cancel_stops_between_steps`: `cancel` is set during `Analyze`, and the run returns `Cancelled`.
- [ ] **Step 2:** Run `cargo test -p concat-batch pipeline`. Expected: FAIL.
- [ ] **Step 3:** Implement `run` as above.
- [ ] **Step 4:** Run `cargo test -p concat-batch pipeline`. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(batch): step pipeline with resume and cancel`.

### Task 9: `--batch-job` worker mode, secrets

**Files:**
- Modify: `src/crates/concat/src/launch.rs` (`USAGE`, `parse`, new `Launch::BatchJob(PathBuf)`)
- Modify: `src/crates/concat/src/main.rs` (handle it beside `Launch::Mcp`)
- Create: `src/crates/concat/src/batch_worker.rs`, `src/crates/concat-host/src/secrets.rs`
- Modify: `src/crates/concat/src/prefs.rs` (new fields)

**Interfaces:**
- Produces:
  - `concat_host::secrets::protect(plain: &str) -> String` and `unprotect(stored: &str) -> Option<String>`:
    - Windows: DPAPI `CryptProtectData`/`CryptUnprotectData`, base64, prefixed `dpapi:`.
    - Other platforms: returned unchanged with prefix `plain:`.
    - A value with no prefix is read as plain (old settings files).
  - `prefs::Preferences` gains:
    - `gemini_key: Option<String>` (stored protected);
    - `gemini_model: Option<String>`;
    - `facebook_cookies: Option<PathBuf>`;
    - `batch_dir: Option<PathBuf>`;
    - `batch_concurrency: Option<u8>`.
  - `elevenlabs_key` is stored protected from now on and read through `unprotect`.
  - `concat::batch_worker::run(job: &Path) -> Result<(), String>`:
    - opens the console log `pao-batch-<id>.log`;
    - calls `load_speech_keys`;
    - builds `pipeline::Env`, using `Api::new` with writes restricted to the project folder;
    - prints each `Progress::line()` to stdout and flushes;
    - exits 0 on `Done`/`NeedsReview`, 2 on `NeedsSource`, 1 on `Failed`.

- [ ] **Step 1: Write the failing tests:**
  - `launch.rs`: `parse(["--batch-job", "x.json"]) == Ok(Launch::BatchJob("x.json".into()))`, and `--batch-job` with no file is an error.
  - `secrets.rs`: `unprotect(&protect("sk_abc")) == Some("sk_abc")`, and `unprotect("sk_old") == Some("sk_old")`.
  - `prefs.rs`: an old settings file with a plain `elevenlabs_key` still loads it.
- [ ] **Step 2:** Run `cargo test -p concat launch prefs` and `cargo test -p concat-host secrets`. Expected: FAIL.
- [ ] **Step 3:** Implement the above. DPAPI comes through the `windows-sys` crate already in the lock file (features `Win32_Security_Cryptography`).
- [ ] **Step 4:** Run the same commands. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(batch): --batch-job worker mode and DPAPI-protected keys`.

### Task 10: Supervisor: queue, workers, `batch.json`

**Files:**
- Create: `src/crates/concat/src/batch.rs`

**Interfaces:**
- Produces:
  - `batch::Tab { id: String, title: String, source: Source, language: String, gender: Gender, project_dir: PathBuf, state: JobState, step_fraction: f32, caption: Option<String> }`
  - `batch::Supervisor::load(dirs: &AppDirs) -> Supervisor`: reads `<config>/batch.json`. Tabs found `Running` become `Queued`, so they resume.
  - `Supervisor::add(&mut self, sources: Vec<Source>, language: &str, gender: Gender, start: bool) -> Vec<String>`
  - `Supervisor::start(&mut self, id: &str)`
  - `Supervisor::cancel(&mut self, id: &str)`
  - `Supervisor::close(&mut self, id: &str)`: drops the tab and kills its worker. Files are never deleted.
  - `Supervisor::retry_with_source(&mut self, id: &str, html: &str) -> Result<(), String>`: uses `download::video_urls_in_source` and requeues the job with `Source::Url(first)` downloaded by `fetch_url`.
  - `Supervisor::tick(&mut self) -> Vec<TabChange>`: starts queued tabs while fewer than `concurrency` are running, reads the workers' stdout (one reader thread per worker, sending to a channel), updates states and saves `batch.json` on every state change.
  - `batch::project_dir_for(root: &Path, title: &str, taken: &dyn Fn(&Path) -> bool) -> PathBuf`: a filename-safe title, with ` (2)`, ` (3)` appended until the folder is free.
  - The worker is spawned as `current_exe() --batch-job <project>/batch/job.json`, with `CREATE_NO_WINDOW` on Windows.

- [ ] **Step 1: Write the failing tests:**
  - `same_name_gets_distinct_folder`.
  - `concurrency_limit_respected`: with concurrency 3, after adding 5 tabs a `tick` reports exactly 3 Running, using a fake worker program from `CONCAT_BATCH_WORKER` that sleeps.
  - `running_tabs_resume_as_queued_after_reload`.
  - `close_never_deletes_files`.
- [ ] **Step 2:** Run `cargo test -p concat batch::`. Expected: FAIL.
- [ ] **Step 3:** Implement the above.
- [ ] **Step 4:** Run `cargo test -p concat batch::`. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(batch): supervisor with queue, concurrency and persistence`.

### Task 11: Tab bar, Add-videos dialog, tab panel

**Files:**
- Create: `src/crates/concat/ui/batch/tab-bar.slint`, `src/crates/concat/ui/batch/add-dialog.slint`, `src/crates/concat/ui/batch/tab-panel.slint`, `src/crates/concat/src/panes/batch.rs`
- Modify: `src/crates/concat/ui/app.slint` (the tab bar sits under `TitleBar` near line 746; the tab panel shows in place of the editor while the selected tab is not Done or NeedsReview)
- Modify: `src/crates/concat/locales/en.json`, `src/crates/concat/locales/vi.json`

**What the UI shows:**
- **Tab bar:** a chip for each tab (title, state dot, close ×) and "+ Thêm video".
- **Add dialog:**
  - a multi-line field ("one link per line");
  - a "Choose files…" button, and MP4 files dropped on the dialog are added the same way;
  - a language dropdown (profiles from `lang::load`);
  - a Nam/Nữ toggle;
  - **Start edit** and Add buttons.
- **Tab panel** (running/queued/failed/needs-source):
  - the step list with a progress bar and a Cancel button;
  - on `NeedsSource`, the fdown-style instructions, a "view-source:" link to copy, a text area for the page source and a "Tải bằng mã nguồn" button (`retry_with_source`);
  - per-tab language and gender, editable while Queued.
- **Clicking a Done or NeedsReview tab** opens its project through the existing `open_project_timed`. The assistant follows that project. The tab panel then shows:
  - the export path and an "Open folder" button;
  - the caption with a Copy button;
  - for NeedsReview, the list of times to check.
- `panes/batch.rs` calls `Supervisor::tick` from a 500 ms Slint `Timer` and maps `TabChange` to the model.

- [ ] **Step 1:** Add the locale keys (English and Vietnamese) for every string above under `batch.*`. Run `python3 scripts/locales.py --check`. Expected: PASS.
- [ ] **Step 2:** Run `cargo check -p concat`. Expected: PASS. This is the only check that catches Slint binding mismatches.
- [ ] **Step 3:** Run it with the `run-concat` project skill:
  - Add the three sample files from `C:\Users\NC\Downloads\FDown.vn_*.mp4`.
  - Check that 3 tabs appear and 3 run at once.
  - Switching tabs does not pause the others.
  - Close and reopen PAO: the tabs come back and resume.
- [ ] **Step 4:** Commit: `feat(batch): tab bar, add dialog and tab panel`.

### Task 12: Settings fields, yt-dlp bundling, docs

**Files:**
- Modify: `src/crates/concat/ui/dialogs/settings.slint` (beside the ElevenLabs field, line ~1397), `src/crates/concat/src/panes/settings.rs` (near line 537)
- Modify: `scripts/ci/deps.lock` (row `ytdlp-win64` with the yt-dlp release URL and digest), `docs/HUONG-DAN-PAO.md` (new section "Dựng hàng loạt")

**What changes:**
- **Settings › Batch:**
  - Gemini key (password field) with a Vietnamese help line: "Vào aistudio.google.com bằng tài khoản Google AI Ultra → nhận tín dụng Ultra → gắn thanh toán → tạo API key";
  - Gemini model (a dropdown filled by `Client::list_models` after the key is entered);
  - Facebook cookies file picker;
  - work folder;
  - concurrency (1–6);
  - an "Update downloader" button that runs `yt-dlp -U` and shows its last line.
- **Windows build:** the bundle step copies `yt-dlp.exe` (fetched through `scripts/ci/fetch.sh ytdlp-win64`) beside `PAO.exe`.

- [ ] **Step 1:** Add the fields and locale keys. Run `python3 scripts/locales.py --check` and `cargo check -p concat`. Expected: PASS.
- [ ] **Step 2:** Run the whole suite:
  - `cargo fmt --check`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace`

  Expected: all PASS.
- [ ] **Step 3:** Run the end-to-end acceptance check from spec §7 with real keys entered by the user in Settings, on the 3 sample videos and 1 private reel link:
  - the durations match;
  - no Mongolian text remains;
  - the voice gender is right;
  - resume works;
  - a finished tab opens and edits with Claude.
- [ ] **Step 4:** Commit: `feat(batch): settings, bundled yt-dlp and user guide`.
