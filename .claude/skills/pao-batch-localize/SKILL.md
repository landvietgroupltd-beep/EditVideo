---
name: pao-batch-localize
description: Run PAO's headless batch-localize pipeline (`PAO --batch-job`) on one or more Facebook video links or local MP4 files to produce localized Philippines ad videos (English on-screen text in rounded boxes + Taglish ElevenLabs voiceover) and Facebook-compliant sales captions. Use whenever the user gives Facebook links or MP4 paths to localize in batch, asks to re-run a batch job from a specific step, or wants a report of exports, captions, and review items.
---

# PAO Batch Localize (Headless Workflow)

Run PAO's battle-tested Rust pipeline headless via `PAO --batch-job <job.json>` — no GUI window required, full resume support, and every finished job is a standard PAO project (`concat.json`) that can be opened later in PAO's chat or manual editor.

## Prerequisites & Binary Location

- **Windows:** `E:\PAO\PAO.exe` (with `yt-dlp.exe` and FFmpeg/ONNX DLLs beside it). If rebuilt from source, run `powershell -File E:\pao-deps\build-pao.ps1`.
- **macOS:** `/Applications/PAO.app/Contents/MacOS/PAO` (or `src/target/quick/concat`).
- **Accounts / Keys:** Already loaded by `PAO --batch-job` from PAO's Settings (`app.pao.editor/settings.json`, DPAPI-sealed on Windows) and environment (`GEMINI_API_KEY`). **Never print, echo, or log API keys.**
- **Default AI backend:** `Auto` (Antigravity CLI `agy` with Ultra login first, automatic fallback to free Gemini API key).

## Step 1: Prepare each job folder and `job.json`

Choose a work root (default: `%USERPROFILE%\Videos\PAO Batch` or user-specified folder). Give every video its own distinct project folder `<work_root>/<slug>/` (append ` (2)`, ` (3)` on collisions).

Create `<project_dir>/batch/job.json`:

```json
{
  "id": "my-video-slug",
  "source": { "Url": "https://www.facebook.com/reel/1234567890" },
  "language": "ph",
  "gender": "Female",
  "project_dir": "E:\\PAO Batch\\my-video-slug",
  "gemini_model": "gemini-3.5-flash",
  "ai_backend": "Auto",
  "agy_model": "gemini-4-carbon-medium"
}
```

Field reference (`concat_batch::job::JobSpec`):
- `source`: `{ "Url": "<facebook-url>" }` or `{ "File": "<absolute-path-to-mp4>" }`
- `language`: profile id from `<config>/batch-languages.json` (`"ph"` = Philippines: English screen text + Taglish voice)
- `gender`: `"Female"` or `"Male"`
- `ai_backend`: `"Auto"` (default), `"Antigravity"`, or `"ApiKey"`

## Step 2: Run workers (parallel up to concurrency limit)

Run each job in its own process (on Windows PowerShell, use `Start-Process -Wait` or pipe output, because `PAO.exe` is a Windows GUI subsystem binary and bare `& PAO.exe` returns immediately without waiting):

```powershell
$p = Start-Process -FilePath "E:\PAO\PAO.exe" `
    -ArgumentList "--batch-job", "E:\PAO Batch\my-video-slug\batch\job.json" `
    -NoNewWindow -Wait -PassThru `
    -RedirectStandardOutput "E:\PAO Batch\my-video-slug\batch\stdout.jsonl"
$p.ExitCode
```

- **Concurrency:** Up to **3** jobs in parallel with `Auto` / `Antigravity`; **1** at a time when using `ApiKey` (free tier).
- **Progress stream:** Each stdout line is JSON `{"step":"...","fraction":0.0..1.0,"message":"..."}` across 9 steps:
  `Download → Analyze → Script → Isolate → Voice → Build → Verify → Export → Caption`.
- **Exit codes:**
  - `0`: `Done` or `NeedsReview`
  - `2`: `NeedsSource` — Facebook link is private/login-walled and `cookies.txt` did not unlock it. Ask the user for `view-source:<url>` HTML or a downloaded MP4 file (never bypass logins or CAPTCHAs).
  - `1`: `Failed` or `Cancelled` — read `<project_dir>/batch/result.json` and `<project_dir>/batch/pao-batch-<id>.log` to report the exact cause.

## Step 3: Resume or re-run from a specific step

Every step writes an atomic marker file under `<project_dir>/batch/`:

| Step | Marker file |
|---|---|
| Download | `source.mp4` |
| Analyze | `analysis.json` |
| Script | `script.json` |
| Isolate | `music.wav` |
| Voice | `vo.json` |
| Build | `build.done` |
| Verify | `verify.json` |
| Export | `export.done` |
| Caption | `caption.txt` |

- **Resume after interruption:** Simply re-run the same `PAO.exe --batch-job <job.json>` command; finished steps are skipped automatically.
- **Re-run from `Build` (e.g., after cover/render fixes, without re-calling AI analysis or ElevenLabs TTS):** Delete `build.done`, `verify.json`, `export.done`, `caption.txt`, `result.json` (and `draft.mp4` if present) under `<project_dir>/batch/`, then re-run `PAO.exe --batch-job <job.json>`.

## Step 4: Verify outputs and report to the user

For every finished job, inspect:
1. `<project_dir>/batch/result.json` — `"Done"`, `{"NeedsReview": [...]}`, `"NeedsSource"`, or `{"Failed": "..."}`.
2. `<project_dir>/exports/*-ph.mp4` — confirm file exists and matches source duration within 1 frame.
3. `<project_dir>/exports/*-caption.txt` — read the generated Facebook ad caption.

Present a concise summary table:
- **Job / Video**
- **Status** (`Done`, `NeedsReview`, `NeedsSource`, `Failed`)
- **Exported MP4** (clickable path)
- **Review items** (timestamps + notes, if any)
- **Facebook Caption** (ready to copy, plus path to `*-caption.txt`)
