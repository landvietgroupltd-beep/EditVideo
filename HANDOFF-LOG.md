# HANDOFF-LOG — Antigravity run of HANDOFF-AGY.md

## Final Summary

All 5 tasks in `HANDOFF-AGY.md` are complete on branch `batch-localize`, `E:\PAO\PAO.exe` has been rebuilt, and a full from-scratch reference job (`final-f032`) passed with exact duration (`22.633333 s`).

### Commits (since `d9adbd8d`)
- **`710ee58d`** — **Task 1 (Faster Analyze):** switched default `agy_model` to `gemini-4-carbon-low`, shortened `assets/prompts/analyze.md` (with automatic upgrade from retired `analyze-1.md`), added `wav::align_voice` to align voice segments onto `voice.wav` speech onsets, and added per-step/Antigravity timing logs.
- **`ff8aa564`** — **Task 2 (Ad-editing lessons):** added scene-cut detection (`scene.rs`) and cover snapping within 0.6 s, plate-luminance text colour (`> 150` → `#111111`, else `#ffffff`), exact music length fit (`wav::fit_length`), early-voice review note (`video dài hơn giọng X,X giây`, > 1.5 s), and optional single-take TTS (`voice_single_take` + Settings › Batch toggle across all 27 locales).
- **`70688bd0`** — **Task 3 (RAM measurement):** measured `PAO.exe` GUI and workers across 3 sequential jobs (`f032`, `29e9`, `f032`) — GUI flat at 428.7 MB, batch workers 312.8–391.9 MB, Isolate/Demucs children 826.6–889.1 MB (all well under 2 GB; no leak).
- **`fe8750e2`** — **Task 4 (Small known issues):** fixed 8 issues (proxy generation-scoped re-entry race + temp file naming, `Prefetcher::clear_pending` condvar notify, `brushes.cancel()` on teardown/release, `text_of` preserving `CoverEntry.kind`, `result.json` write before stdin-EOF exit, 64 KiB bounded stdout line reader, `<project>/batch/agy` cleanup after `taskkill`/stale kill, volatile zeroing of decrypted DPAPI key buffers).
- **Task 5 (Final check & build):** verified tests + `cargo clippy --all-targets -- -D warnings` on all 6 crates (`concat-batch`, `concat`, `concat-host`, `concat-speech`, `concat-api`, `concat-assistant`), `locales.py --check`, `models.py --check`, diff secret/billing audit (clean), rebuilt `E:\PAO\PAO.exe`, and ran full from-scratch reference job `final-f032`.

### Before / After Timings

| Metric | Before | After |
|---|---|---|
| **Analyze (`f032`, 22.6 s video)** | 149.0 s | **25.3 s** (Task 1) / **27.4 s** (final build) |
| **Analyze (`29e9`, 45.8 s video)** | 198.1 s | **32.2 s** |
| **Final from-scratch run (`final-f032`, new `E:\PAO\PAO.exe`)** | ~280 s total | **382.1 s** total (**92.5 s** excl. one-off 289.6 s upstream Antigravity delay on Script): Download 0.0 s, Analyze **27.4 s**, Script 289.6 s (1 turn, 854 bytes), Isolate 0.8 s, Voice 40.6 s (incl. 7.0 s rewrite + `align_voice`), Build 7.3 s, Verify 0.0 s, Export 6.0 s, Caption 6.8 s. Export duration: `22.633333 s` (exact). |

### What Is Still Open
- **Deferred Task 4 minors (6 items — see Task 4 section below):** `next_project_epoch` bumping editor epoch (intentional), short caption inside a long cover splitting into two spans (structural), `NoRoom` text at `FONT_MIN` (intentional readability floor + review note), moving-mark growth checking only base box (rare watermarks), `ProjectLock` 50 ms retry on Windows `PermissionDenied` (rare; `Held` does not sleep), `SHELL_TIMEOUT` in `concat-assistant/src/locate.rs` (already fixed with `#[cfg(unix)]`).
- **Pre-existing unrelated `concat` unit test failures (2 of 393):** `panes::assistant::tests::only_configs_of_runs_that_are_gone_are_swept` (already noted in `progress.md` line 69 — PID alphabetical sort order) and `studio::tests::a_search_typed_with_marks_keeps_to_the_cards_that_say_it` (locale-dependent search). All 391 other `concat` tests and all tests in `concat-batch`, `concat-host`, `concat-speech`, `concat-api`, and `concat-assistant` pass.

## Decisions and notes, in order

- Test copies live in `E:\pao-agy-test\` (`ref-<id>` holds a copy of the reference `source.mp4` and the old `analysis.json`; `E:\pao-test` is never written).
- Analyze timing experiments use `E:\PAO\PAO.exe --batch-job` on a copied job and stop the worker as soon as the Script step starts, so only Analyze (and no ElevenLabs credit) is spent. The time is the worker's own `Analyze took` log line.

## Task 1 — faster Analyze

Timings are the worker's `Analyze took` line, E:\PAO\PAO.exe as built before this work, Antigravity backend.

| Variant | f032 (22.6 s video) | 29e9 (45.8 s video) |
|---|---|---|
| Before: `gemini-4-carbon-medium`, old prompt | 149.0 s | 198.1 s |
| (a) `gemini-4-carbon-low`, old prompt | 40.4 s | 42.4 s |
| (c) low model + 640p / 15 fps copy of the video | 36.8 s | – |
| (a)+(b) low model + short prompt (kept) | **25.3 s** | **32.2 s** |

- (a) kept: the low model found the same captions as the medium model on both jobs (8 to cover on f032, 12/11 on 29e9 — the same texts; the 23.8 s Indonesian strip is listed as one box instead of two pieces). Its voice times drifted up to ~1.1 s early on 29e9 (the medium model's drift up to ~0.5 s late), so:
- Added: the Voice step now sets each voice segment's start and end on the speech actually heard in Isolate's `voice.wav` stem (`wav::align_voice`, reach 1.2 s). On 29e9 this lands every segment on the real speech onsets (unit test built from those numbers).
- (b) kept: the analyze prompt now asks only for text that must be replaced (plus any amount with a currency), and leaves out packaging, text already in English, bare numbers and blurred text. The answer is 4–5x smaller (8 entries instead of 27–37 on f032). Nothing used these entries: covers, verify and the currency check only read `keep: false` texts.
- (c) not kept: a smaller copy saved ~3.5 s (noise level) and would need a transcode step in PAO; not worth it.
- (d) not tried: two parallel video reads would double the Antigravity quota per video for at most a few seconds, and the target was already met.
- Quality check: both jobs were built and exported with the new analysis (old voice files reused, so no ElevenLabs credit). Frame sheets at 11 (f032) and 10 (29e9) times: every caption is covered. The two defects seen (a small "Gemuk" sticker edge at 22.2 s, and the 24 s caption shown under a second strip on 29e9) are in the reference export made with the medium model too: they are the known A1 issue "a short caption inside a long one ends the long cover early", not new.
- Decision: the default Antigravity model (`DEFAULT_AGY_MODEL`) is now `gemini-4-carbon-low`; a heavier model picked in Settings still applies to Analyze. Old job files without `agy_model` also get the light model.
- Decision: a config copy of `analyze.md` that is an unedited earlier default (`assets/prompts/retired/analyze-1.md`, compared ignoring line endings) is replaced by the new prompt; an edited copy is kept. Without this, every machine that ran PAO once would keep the slow prompt forever.
- Note: the test runs re-created `%APPDATA%\app.pao.editor\batch-prompts\script.md` and `caption.md`; they are identical to the bundled ones, so they were left.
- Added logs: how long the video hand-over and the read took, how many segments/texts came back, and for every Antigravity answer its wall time, agy's own time, turns, tokens and size.

## Task 2 — lessons from editing real ads

1. **Covers on scene cuts** (`scene.rs`). Build decodes the source once at 64 px wide and finds the cuts with ffmpeg's scene score (`min(MAFD, |MAFD - previous MAFD|) / 100 > 0.25`). After the frame-accurate span is found, each cover edge moves onto the nearest cut within 0.6 s, never past its slot neighbours' limits. Decision (safety): an edge moves **outward** onto a cut freely, but **inward** only when the plate is detectable on that text (shows at its middle) and is gone both just past the cut and at the edge's own margin, so a cover is never pulled off text that still shows (text over the picture, where the plate test is blind, is never moved inward). Tests: `scene::tests::*`, `pipeline::tests::a_cover_starts_on_the_scene_cut_near_it`.
2. **Readable words.** The new words' colour now follows the plate, not the old words: luminance (0.299 R + 0.587 G + 0.114 B) over 150 gives `#111111`, otherwise `#ffffff`. Test: `words_are_dark_on_a_light_plate_and_white_on_a_dark_one` (yellow and white plates dark, red/green/black white).
3. **Music length.** Build makes `batch/music.wav` exactly the source's length before placing it (pads with silence or cuts; `wav::fit_length`), so Export no longer fails with "the export lasts 37.000 s, the source 36.071 s". Tests: `music_longer_than_the_video_is_cut_to_it`, `music_shorter_than_the_video_is_padded_with_silence`.
4. **Voice ending early.** After Voice, when the last line ends more than 1.5 s before the video, the review gets "`mm:ss` video dài hơn giọng X,X giây" (the video is not cut). Decision: the note starts with the time the voice ends, like the other notes, and uses a decimal comma. Test: `a_voice_that_ends_early_is_noted_and_not_cut`.
5. **One voice for the whole video** (`voice_single_take`, JobSpec field, default false; Settings › Dựng hàng loạt › "Một giọng liền cho cả video", saved as `batchSingleTake`). When on, Voice reads all lines (each ending in a full stop) in one ElevenLabs call, finds the lines at the pauses (`wav::line_spans`: under -30 dBFS for ≥ 0.12 s, the pauses nearest where each line's share of the characters puts the change), writes `vo/0.wav` and a `vo.json` with one clip and `marks` (each line's start). It is used when every line starts no more than 0.3 s before its slot and ends before the next slot starts, or when the take's speech ends inside the video; otherwise, or when the lines cannot be told apart, it falls back to the old per-line read. Build is unchanged (it places the one clip). Tests: `lines_are_found_at_the_pauses_between_them`, `too_few_pauses_is_no_answer`, `a_single_take_is_used_when_it_fits_or_ends_inside_the_video`, and the settings/supervisor tests in `concat`.

## Task 3 — RAM measurement (3 jobs in a row with GUI open)

Ran 3 copied reference jobs in a row (`ram-1` = `f032`, `ram-2` = `29e9`, `ram-3` = `f032`, in `E:\pao-agy-test\`) through the `PAO.exe` GUI supervisor (chat-first light mode, concurrency 1; `analysis.json`, `script.json`, and `vo/` pre-copied to avoid spending ElevenLabs credits, so Isolate/Demucs, Build, Export, and Caption ran for real on all 3 jobs; total 85.9 s). Sampled `WorkingSet64` and `PrivateMemorySize64` every 1 s:

| Process | Role | Peak Working Set | Peak Private | Span |
|---|---|---:|---:|---|
| `PAO.exe` (PID 6416) | GUI window | **428.7 MB** | 676.2 MB | 0–82.5 s (settled 428.6 MB) |
| `PAO.exe` (PID 15356) | Job 1 worker (`f032`) | **312.8 MB** | 231.6 MB | 6.1–27.5 s |
| `PAO.exe` (PID 9920) | Job 1 Isolate child (Demucs) | **833.7 MB** | 1471.0 MB | 12.2–18.4 s |
| `PAO.exe` (PID 19792) | Job 2 worker (`29e9`) | **391.9 MB** | 305.3 MB | 28.6–62.2 s |
| `PAO.exe` (PID 29316) | Job 2 Isolate child (Demucs) | **889.1 MB** | 1516.3 MB | 43.9–53.0 s |
| `PAO.exe` (PID 9960) | Job 3 worker (`f032`) | **321.0 MB** | 233.7 MB | 64.2–81.5 s |
| `PAO.exe` (PID 26000) | Job 3 Isolate child (Demucs) | **826.6 MB** | 1453.0 MB | 68.3–73.4 s |

- Every process stayed well under 2 GB (max worker WS 391.9 MB, max Demucs child WS 889.1 MB, GUI flat at 428.7 MB across all 3 jobs with no growth). No RAM fix needed.

## Task 4 — small known issues

**Fixed (with tests):**
- **Proxy re-entry race** (`concat-host/src/proxy.rs`): `writing()` now maps `target -> generation`, `InFlight::drop` clears `writing`/`preparing` only if its generation is still current, and temp files are named `part-<gen>.mp4` so a new proxy write after `cancel_all()` cannot collide with a cancelling worker. Test: `old_inflight_drop_does_not_clear_newer_generation`.
- **`clear_pending` does not notify** (`concat-media/src/prefetch.rs`): `Prefetcher::clear_pending` now calls `self.lane.done.notify_all()` after dropping the queue lock so `drain()` never hangs when `running == 0`. Test: `clear_pending_notifies_waiters_in_drain`.
- **Teardown keeps the brushes job** (`concat/src/studio/project_files.rs`): added `self.host.brushes.cancel()` to `teardown_editor_runtime` and `release_project`.
- **`text_of` hardcodes `Caption`** (`concat-batch/src/pipeline.rs`): `text_of` now passes `c.kind` instead of `TextKind::Caption`. Test: `text_of_preserves_cover_kind`.
- **stdin-EOF cancel writes no `result.json`** (`concat/src/batch_worker.rs`): `watch_parent` now writes `JobState::Cancelled` to `result.json` before forced exit if the pipeline does not stop within the grace period.
- **`read_until` has no line-length limit** (`concat/src/batch.rs`): replaced unbounded `read_until` on worker stdout with `read_line_bounded` (64 KiB cap, draining any excess up to `\n`). Test: `read_line_bounded_caps_memory_and_keeps_next_line`.
- **Supervisor `taskkill` leaves `agy` workspace behind** (`concat/src/batch.rs`): `end_worker` and `kill_stale_worker` now clear read-only flags and remove `<project>/batch/agy` after killing the worker tree. Test: `clean_agy_workspace_removes_readonly_files`.
- **Decrypted key buffers not zeroed** (`concat-host/src/secrets.rs`): added manual volatile `zero(&mut [u8])` (no new dependency; `zeroize` is not in `concat-host/Cargo.toml`) and call it on the DPAPI output buffer before `LocalFree` and on invalid-UTF-8 decrypted bytes in `unprotect`. Test: `zero_overwrites_every_byte`.

**Not changed (and why):**
- **`next_project_epoch` also bumps the editor epoch:** intentional — closing or switching projects must also cancel editor-owned jobs (proxies, filmstrips, waveforms, titles) from the old project.
- **Short caption inside a long one in the same slot ends the long cover early:** splitting one `CoverEntry` into two disjoint spans around an inner caption is a structural change to `covers_for`/script mapping, not a quick safe minor fix; left for a dedicated pass.
- **`NoRoom` text at `FONT_MIN` may overflow:** intentional trade-off — shrinking below `FONT_MIN` makes phone text unreadable, so `cover_fit` stops at `FONT_MIN` and emits the `NoRoom` review note for manual review.
- **Moving-mark growth checks only the base box:** checking every keyframe position's grown box against concurrent covers requires changing the `cover_fit::fit` API; moving watermarks are rare and short, so deferred.
- **`ProjectLock` sleeps 50 ms on the GUI timer:** `ProjectLock::acquire` returns immediately without sleeping on `LockError::Held` (`WouldBlock`); the 50 ms retry only happens on transient Windows `PermissionDenied` during lock-file deletion, which is too rare to justify moving lock acquisition off-thread.
- **`SHELL_TIMEOUT` dead code in `concat-assistant/src/locate.rs` on Windows:** already fixed with `#[cfg(unix)]` on `locate.rs:53-54` (confirmed clippy `-D warnings` clean on Windows).

## Task 5 — final check, app build, and full reference run

- **Crate tests & `cargo clippy --all-targets -- -D warnings`:**
  - `concat-batch`: TEST=0 (147 passed), CLIPPY=0
  - `concat-host`: TEST=0, CLIPPY=0
  - `concat-speech`: TEST=0, CLIPPY=0
  - `concat-api`: TEST=0, CLIPPY=0
  - `concat-assistant`: TEST=0, CLIPPY=0
  - `concat`: CLIPPY=0 (`-j 1`); TEST: 391 passed, 2 pre-existing unrelated failures (`panes::assistant::tests::only_configs_of_runs_that_are_gone_are_swept` PID sort order, `studio::tests::a_search_typed_with_marks_keeps_to_the_cards_that_say_it`).
- **Scripts:** `python scripts/locales.py --check` exit 0 (1510 lines, 0 missing, 0 stale); `python scripts/models.py --check` exit 0 (25 models, 3.49 GB).
- **Diff audit (`3524795d..HEAD`):** zero billing/payment wording, zero printed/logged API keys or tokens.
- **App build:** `E:\pao-deps\build-pao.ps1` (with `CARGO_INCREMENTAL=0` after one transient `0xc0000409` OOM) succeeded (`BUILD_EXIT=0`, `E:\PAO\PAO.exe` updated).
- **Full reference run from scratch (`E:\pao-agy-test\final-f032`, new `E:\PAO\PAO.exe`):** exit 0, `result.json = {"NeedsReview":["00:10 line does not fit"]}`, exported `final-f032-ph.mp4` duration `22.633333 s` (exact match to source). Per-step timings: Download 0.0 s, Analyze 27.4 s, Script 289.6 s (one-off upstream Antigravity latency spike; 1 turn, 854 bytes), Isolate 0.8 s, Voice 40.6 s, Build 7.3 s, Verify 0.0 s, Export 6.0 s, Caption 6.8 s (total 382.1 s; 92.5 s excluding Script spike).

## Handoff 2 — "ad-safe" mode (Facebook ad policy)

### Commits
- **`c2b312ba`** — **Task 1 (The flag):** added `JobSpec.ad_safe` (serde default `false`), `Preferences.batch_ad_safe`, `JobSettings.ad_safe`, `BatchSettingsMsg::AdSafeChanged`, Settings › Batch toggle ("Ad-safe mode (Facebook ad policy)" / "Chế độ an toàn quảng cáo (chính sách Facebook)") across all 27 locales, plus serde and settings round-trip tests.
- **`fe95bc73`** — **Task 2 (Safe prompts & pipeline wiring):** added `assets/prompts/script-adsafe.md` and `assets/prompts/caption-adsafe.md` (registered and placeholder-verified in `prompts.rs`), added `script::parse_ad_safe` so `keep: true` non-packaging on-screen texts answered in the batched Script call are accepted and flipped to `keep: false` in `analysis.json` (packaging stays exempt), and wired `ad_safe` into `write_script`, `rewrite_all` (long voice line rewrites), and `caption`.
- **`3fb7c55c`** — **Task 3 (Deterministic safety net):** added `src/crates/concat-batch/src/adsafe.rs` with case-insensitive word-boundary patterns covering all §2 rules (note: `\bslimming\b` rather than `\bslimm` so the allowed goal-framing phrase `"slimmer waistline"` passes while `"Slimming & Fat-Reducing Foot Patch"` is caught) and a product-name allow-list. Wired one-shot retry (naming offending lines) after Script and Caption in `pipeline.rs`, plus review note `"câu có thể vi phạm chính sách quảng cáo: <text>"` if any hit remains after retry (never fails the job). Unit tests verify every unsafe and safe example in §2, product-name exemption, and `"50% OFF + BUY 3 GET 1 FREE"`.

### Task 4 — Real check (`adsafe-f032` vs `adsafe-off-f032`, rebuilt `E:\PAO\PAO.exe`)
- **App build:** `E:\pao-deps\build-pao.ps1` (with `CARGO_INCREMENTAL=0`) succeeded in 10m 01s (`BUILD_EXIT=0`).
- **On-mode run (`E:\pao-agy-test\adsafe-f032`, `ad_safe: true`, markers deleted from Script onward):**
  - Exit 0, `result.json = "Done"` (zero review items, zero safety-net retries needed on first pass), export duration `22.633333 s` (exact match).
  - **(a) `script.json` & `caption.txt`:** zero banned patterns. All 8 voice lines and 7 on-screen texts rewritten to routine/self-care/goal framing (e.g., `"Fast weight loss in 7 days"` → `"Nighttime self-care!"`, `"Detox mechanism through skin"` → `"Simple peel-and-stick night routine"`, `"Reduces water retention & swelling"` → `"Wake up feeling light & refreshed"`, `"Iwan na ang phone number ngayon"` → `"Message us now para umorder"`, `"unang 30 na aabot"` → `"May 50% discount po tayo kaya order now!"`). Product name `"Deep Cleansing Foot Patch"` and `"50% OFF"` offer kept; hashtags policy-safe (`#NighttimeSelfCare #FootCare #BedtimeRoutine #SelfCarePH #RelaxingRoutine`).
  - **(b) Visual check (`sheet-2s.png`, 11 frames every 2 s):** zero old Mongolian/unsafe text visible; every green plate carries readable white text with no overflow, clipping, or stacking; original English product-name caption `"Deep Clensing"` kept intact.
  - **(c) Audio check (`audio.mp3`, listened directly):** clear upbeat Taglish voiceover over music speaking the safe lines (`"Working on your body goals araw-araw?"`, `"Naghahanap ka ba ng relaxing night routine?"`, `"Try niyo itong foot patch"`, `"Idikit lang bago matulog"`, `"Idikit lang, super easy gamitin"`, `"Gising kang feeling light and refreshed tuwing umaga"`, `"Message us now para umorder"`, `"May 50% off ngayon, message us now po!"`).
  - **(d) Step timings (total 85.0 s from Script onward):** Script 25.9 s, Voice 21.7 s (incl. 5.2 s rewrite), Build 11.9 s, Verify 0.0 s, Export 8.8 s, Caption 13.6 s.
- **Off-mode check (`E:\pao-agy-test\adsafe-off-f032`, `ad_safe: false`):** exit 0; `script.json` used `script.md` unchanged and kept all original claims (`"Lose weight fast in 7 days"`, `"slimming patch"`, `"Detox action through the skin"`, `"weight control"`, `"water retention & swelling"`, `"phone number"`, `"unang 30 na aabot"`). Off mode is untouched.

### Task 5 — Final checks & docs
- Updated `docs/HUONG-DAN-PAO.md` (Vietnamese) with a paragraph explaining ad-safe mode, noting that it does not edit images (slim-waist shots can still be rejected), and reminding the user to set ad audience to 18+.
- Verified `cargo test -p concat-batch` (152 passed), `cargo clippy -p concat-batch --all-targets -- -D warnings` (exit 0), `cargo clippy -p concat --all-targets -j 1 -- -D warnings` (exit 0), `cargo fmt --check` (exit 0), and `python scripts/locales.py --check` (exit 0, 1512 lines, 0 missing, 0 stale).

## Handoff 3 — pick the voice in the app (+ Opus default)

### Commits
- **`2a15268d`** — **Task 1 (Data & JobSpec):** added 4 voice presets (`lyn-en`, `lyn-taglish`, `boy-en`, `boy-taglish`) with `en`/`vi` labels, `voice_id`, `gender`, `voice_style`, and bundled 10 s sample mp3s in `src/crates/concat-batch/assets/voice-samples/` (embedded via `lang::sample_bytes`, no network). Added `JobSpec.voice: Option<String>` (serde default `None` keeps legacy gender + Taglish behaviour identically), `LanguageProfile::resolve_voice` (selects `voice_id`, `elevenlabs_language_code`, and English/Taglish `voice_language` for both Script and long-line Rewrite; older user `batch-languages.json` files without `voices` inherit bundled presets automatically). 155 `concat-batch` tests + clippy clean.
- **`1a5b175f`** — **User request (Opus default):** changed default Claude assistant model in `src/crates/concat/src/panes/assistant.rs` from `sonnet` to `opus` and updated its unit tests.
- **`add29c05`** — **Task 2 (UI — choose & preview):** added `Preferences.batch_voice`, `JobSettings.voice`, `Tab.voice`, `Supervisor::set_voice`, and `Studio::preview_voice_sample` / `stop_voice_preview` / `previewing_voice` in `source.rs` (plays bundled mp3 samples offline through engine `host.playback`, works with or without an open project; pressing again or switching preset stops playback). Added Voice preset dropdown + `▶ Preview` / `■ Stop` button in Settings › Batch, Batch Add Dialog, and Queued Tab Panel; synced all 27 locales (`locales.py --check` exit 0, 1514 lines, 0 missing, 0 stale; dropped unused `batch.male`/`batch.female`); `cargo check -p concat` and 73 `concat` batch/prefs/assistant tests passed.

### Task 3 — Real check (`voice-boy-en` and `voice-lyn-taglish`, rebuilt `E:\PAO\PAO.exe`)
- **App build:** `E:\pao-deps\build-pao.ps1` (with `CARGO_INCREMENTAL=0`) succeeded in 9m 09s (`BUILD_EXIT=0`).
- **`E:\pao-agy-test\voice-boy-en` (`"voice": "boy-en"`, from Script onward):**
  - Exit 0, total **52.5 s** (Script 8.1 s, Voice 17.5 s, Build 10.9 s, Verify 0.0 s, Export 7.1 s, Caption 6.8 s), `result.json = "Done"` (0 review items), export duration `22.633333 s` (exact).
  - Audio listened directly (`audio.mp3`): clearly **male** voice (Boy Advertising), **100% pure English** with zero Taglish words (`na`, `po`, `lang`, `kasi`, `may`), every line fits its time window cleanly.
- **`E:\pao-agy-test\voice-lyn-taglish` (`"voice": "lyn-taglish"`, from Script onward):**
  - Exit 0, total **56.5 s** (Script 7.4 s, Voice 22.8 s, Build 12.3 s, Verify 0.0 s, Export 7.0 s, Caption 5.8 s), `result.json = {"NeedsReview":["00:10 line does not fit"]}`, export duration `22.633333 s` (exact).
  - Audio listened directly (`audio.mp3`): clearly **female** voice (Lyn Advertising) speaking natural Taglish, matching previous output.
- **GUI Preview check:** could not drive interactive Slint button clicks in the headless Windows session; verified offline sample embedding (`lang::tests::default_profile_is_philippines_with_four_voice_presets` checks all 4 bundled mp3s), UI compilation (`cargo check -p concat`), and engine playback wiring in `source.rs`.

### Task 4 — Final checks & docs
- Updated `docs/HUONG-DAN-PAO.md` (Vietnamese) with a paragraph on choosing and previewing the 4 voice presets and keeping both voices in ElevenLabs › My Voices.
- Verified `cargo test -p concat-batch` (155 passed), `cargo clippy -p concat-batch --all-targets -- -D warnings` (exit 0), `cargo clippy -p concat --all-targets -j 1 -- -D warnings` (exit 0), `cargo fmt --check` (exit 0), and `python scripts/locales.py --check` (exit 0, 1514 lines, 0 missing, 0 stale).
