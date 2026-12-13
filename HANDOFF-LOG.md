# HANDOFF-LOG — Antigravity run of HANDOFF-AGY.md

(The final summary goes at the top when Task 5 is done.)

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
