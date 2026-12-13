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
