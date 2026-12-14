# FFmpeg UI — Product & Technical Spec

Dec 13, 2026 (rev. 4: M3 implemented) · @Jorge Gonzalez

## Overview

A local desktop app that wraps FFmpeg in a profile-driven UI. It discovers what the machine's FFmpeg build and hardware can actually do, inspects each input with ffprobe, and turns a chosen profile ("Compress for sharing", "Archive HEVC", "Denoise + upscale") into a validated FFmpeg command that runs in a job queue.

**Platforms:** Windows, macOS and Linux, all in v1.

**Problem.** FFmpeg is powerful but its flags are hostile. Users copy commands from forums that fail on their build (missing encoder, no GPU, wrong pixel format) and get no explanation why.

**Goals**

1. Detect capabilities once at startup (and on demand): FFmpeg version, encoders, decoders, filters, hardware accelerators, and which GPU encoders *actually work*.
2. Analyze every input with ffprobe and show the facts that matter: codec, resolution, bitrate, HDR, audio tracks, subtitles.
3. Apply profiles for two jobs: **compression** (smaller files) and **improvement** (denoise, deinterlace, stabilize, upscale, loudness normalization, black-frame trimming, aspect-ratio correction including stretched "skinny and tall" video, and look enhancement).
4. Resolve each profile against the capabilities and the input, falling back gracefully (e.g. NVENC → QSV → libx264) and telling the user what changed.
5. Always show the exact command, so the UI teaches FFmpeg instead of hiding it.

**Non-goals (v1)**

- A timeline editor or multi-clip editing.
- Bundling FFmpeg. The app always uses the system FFmpeg build.
- Watch folders and unattended automation (planned after v1). Running a prepared queue file once (`ffui queue run`, see *Queue files*) is in v1.
- Streaming / live encoding (RTMP, SRT).
- Cloud or remote encoding.

## Users and core flows

**Primary user:** a technical person who knows what FFmpeg is but doesn't want to hand-write commands for routine jobs. **Secondary:** a power user who wants to save and share their own profiles.

**Flow A: compress a batch of videos**

1. Drag files or a folder into the window.
2. App runs ffprobe on each file and shows a row per file with key stats.
3. User picks a profile (default: *Share — 720p H.264*).
4. App shows the resolved plan per file: encoder chosen, target resolution, estimated output size, and any fallback or skip (e.g. "already ≤ 720p and below target bitrate — will remux only").
5. Jobs start on their own as soon as each file is planned, and run in a queue with progress, ETA and speed. Changing a file's profile before it starts plans it again.
6. Done view shows input vs output size, % saved, and a link to the output.

**Flow B: improve a single clip**

1. Open one file; pick an improvement profile (e.g. *Clean up old footage*).
2. Toggle individual steps (deinterlace, black trim, aspect fix, denoise, stabilize, look, loudnorm). If the app flags the picture as possibly stretched, pick the frame where people look natural (Original / 4:3 / 16:9 / custom).
3. Run a 10-second **preview** from a chosen timestamp, shown side by side with the original.
4. Encode the full file.

**Flow C: inspect the machine**

1. Open the Capabilities screen.
2. See FFmpeg version, build flags, and a matrix of codecs × hardware backends with ✅ works / ⚠️ listed but failed test / — not present.
3. Re-run detection after a driver update.

**Flow D: create a custom profile**

1. On the Profiles screen, click *New profile*, or *Duplicate* on any default or user profile.
2. Fill in the form (or the JSON tab); validation and a command preview update as you type.
3. Save; the profile appears in every profile picker. Export it as a `.ffprofile.json` file to share.

## Architecture

```text
┌──────────────────────────── ffui-app (one Rust binary) ────────────────────────────┐
│  Slint UI (main thread, Slint event loop)                                          │
│    Queue · File detail · Profiles · Capabilities · Settings                        │
│         ▲  slint::invoke_from_event_loop (progress, results)                       │
│         │  plain Rust calls (detect, probe, resolve, run)                          │
│         ▼                                                                          │
│  ffui-core (tokio runtime on worker threads, no UI code)                           │
│    locator · capabilities · probe · profiles · resolver (pure) · runner · queue    │
└───────────────────────────────────┬────────────────────────────────────────────────┘
                                    │ spawn (no shell)
                          system ffmpeg / ffprobe
```

Everything in the app, UI included, is Rust. There is no WebView, no JavaScript/TypeScript frontend, no IPC bridge and no sidecar process.

The resolver is a pure function from profile, capabilities and media facts to a plan, so it can be tested exhaustively without FFmpeg; only the prober, probe and runner spawn processes.

## Capability detection

Detection runs in two passes: **list** what the build claims, then **test** what actually works. A listed encoder is not proof: `h264_nvenc` appears in any NVENC-enabled build even on a machine with no NVIDIA GPU, so every hardware encoder gets a 1-second trial encode before the UI offers it.

Note on tooling: capability listing uses the `ffmpeg` binary. `ffprobe` shares some of the listing flags (`-encoders`, `-filters`) but `-hwaccels` is ffmpeg-only, and ffprobe's real job is inspecting media (next section). The spec uses each tool for what it is best at.

**Pass 1 — list (fast, < 1 s total)**

| What | Command | Parsed into |
| --- | --- | --- |
| Binaries | Resolve `ffmpeg` / `ffprobe` from settings, then `PATH`, then known install dirs | `paths` |
| Version + build | `ffmpeg -hide_banner -version` and `-buildconf` | `version`, `configureFlags[]` (e.g. `--enable-libsvtav1`) |
| Encoders | `ffmpeg -hide_banner -encoders` | `encoders[]` with type (V/A/S) and flags |
| Decoders | `ffmpeg -hide_banner -decoders` | `decoders[]` |
| Filters | `ffmpeg -hide_banner -filters` | `filters[]` (e.g. `nlmeans`, `bwdif`, `vidstabdetect`, `scale_cuda`, `zscale`, `loudnorm`) |
| HW accels | `ffmpeg -hide_banner -hwaccels` | `hwaccels[]` (`cuda`, `qsv`, `vaapi`, `videotoolbox`, `d3d11va`, …) |
| Pixel formats | `ffmpeg -hide_banner -pix_fmts` | used to check 10-bit support |
| Bitstream filters | `ffmpeg -hide_banner -bsfs` | `bsfs[]` (e.g. `h264_metadata`, `hevc_metadata` for lossless aspect fixes) |

**Pass 2 — test (parallel, max 3 at once, 10 s timeout each)**

For each candidate hardware encoder, encode one second of a synthetic source to a null sink:

```bash
ffmpeg -hide_banner -v error -f lavfi -i testsrc2=size=1280x720:rate=30 \
  -t 1 -c:v h264_nvenc -f null -
```

Backend-specific setup is added per family:

- **NVENC** (`*_nvenc`): as above; optionally add `-hwaccel cuda` decode test.
- **QSV** (`*_qsv`): `-init_hw_device qsv=hw -filter_hw_device hw -vf format=nv12,hwupload=extra_hw_frames=64`.
- **VAAPI** (`*_vaapi`, Linux): `-vaapi_device /dev/dri/renderD128 -vf format=nv12,hwupload`; enumerate render nodes rather than hard-coding.
- **VideoToolbox** (`*_videotoolbox`, macOS): no setup.
- **AMF** (`*_amf`, Windows): no setup.
- 10-bit variant: repeat HEVC/AV1 tests with `format=p010` to record `supports10bit`.

If the build lacks `lavfi`, fall back to a 1-second bundled test clip.

**Capability model** (cached as JSON)

```json
{
  "ffmpeg": { "path": "/usr/bin/ffmpeg", "version": "7.1", "mtime": 1733000000 },
  "ffprobe": { "path": "/usr/bin/ffprobe" },
  "configureFlags": ["--enable-libx264", "--enable-libsvtav1", "--enable-nvenc"],
  "encoders": { "video": ["libx264", "libx265", "libsvtav1", "h264_nvenc"], "audio": ["aac", "libopus"] },
  "filters": ["scale", "zscale", "nlmeans", "hqdn3d", "bwdif", "loudnorm"],
  "hwaccels": ["cuda", "vaapi"],
  "hwEncoders": [
    { "name": "h264_nvenc", "family": "nvenc", "codec": "h264", "status": "ok", "supports10bit": false, "testMs": 412 },
    { "name": "hevc_vaapi", "family": "vaapi", "codec": "hevc", "status": "failed", "error": "No VA display found" }
  ],
  "detectedAt": "2026-12-02T21:40:00Z"
}
```

**Caching and refresh**

- Cache key = binary path + version + file mtime. Any change invalidates it.
- Re-run automatically on launch if the cache is older than 7 days; manual "Re-detect" button always available.
- Detection never blocks the UI: software encoders are usable as soon as Pass 1 finishes; hardware options appear as their tests pass.

## Media analysis (ffprobe)

Every input is probed once on import with JSON output, and the result drives both the file list and profile resolution.

```bash
ffprobe -v error -print_format json -show_format -show_streams -show_chapters input.mp4
```

Optional deeper probes, run only when a profile needs them:

- **Interlace detection:** `ffmpeg -i in -vf idet -frames:v 500 -an -f null -` → decides whether the *Deinterlace* step is auto-enabled.
- **Loudness:** `ffmpeg -i in -af loudnorm=print_format=json -f null -` (first pass of two-pass loudnorm).
- **Crop detection:** `cropdetect` over sampled frames to remove black bars.
- **Black frames:** `blackdetect` + `silencedetect` in one pass (see *Black frames, aspect ratio and look*).
- **Picture stats:** `signalstats` over sampled frames, for the *Look* step's auto rule.

**Normalized MediaInfo model**

| Field | Source | Used for |
| --- | --- | --- |
| `durationSec`, `sizeBytes`, `bitrate` | `format` | ETA, size estimate, skip rules |
| `container` | `format.format_name` | remux decisions |
| `video.codec`, `profile`, `width`, `height`, `fps` | first video stream (`r_frame_rate` / `avg_frame_rate`) | scaling, fps caps |
| `video.pixFmt`, `bitDepth` | `pix_fmt` | 10-bit handling |
| `video.hdr` | `color_transfer` = `smpte2084` (PQ) or `arib-std-b67` (HLG), plus `color_primaries` | HDR preserve vs tone-map |
| `video.rotation` | side data / `rotate` tag | phone footage orientation |
| `video.fieldOrder` | `field_order` | deinterlace hint |
| `video.sar`, `video.dar` | `sample_aspect_ratio`, `display_aspect_ratio` (`0:1` or missing = unknown) | aspect fix, square-pixel output |
| `video.displayWidth` | `round(width × SAR)` | true geometry for limits and scaling |
| `video.aspectCheck` | derived (rules below) | `ok` \| `suspect-squeezed` \| `suspect-stretched` \| `ambiguous`, plus a reason |
| `audio[]` | codec, channels, sample rate, language | track mapping, downmix |
| `subtitles[]` | codec, language | copy vs drop (image subs can't go into MP4) |

Probing runs 4 files in parallel, with a 15 s timeout per file; corrupt files are flagged in the list instead of failing the batch.

## Black frames, aspect ratio and look

Three improvement steps that fix common problems in home, phone and old digitized footage. Each is a normal profile step (`auto` | `on` | `off`); every change they make shows up as a chip on the file row and in the command preview.

### Black frames (`blacktrim` step)

**Detection.** One decode pass on a downscaled copy, with audio silence measured in the same run so a voice-over playing over black is never cut:

```bash
ffmpeg -hide_banner -i input.mp4 -filter_complex \
  "[0:v:0]scale=320:-2,blackdetect=d=0.1:pix_th=0.10:pic_th=0.98[v];[0:a:0]silencedetect=n=-50dB:d=0.1[a]" \
  -map "[v]" -map "[a]" -f null -
```

The parser reads stderr lines such as `[blackdetect @ …] black_start:0 black_end:1.52 black_duration:1.52` and `[silencedetect @ …] silence_end: 1.48 | silence_duration: 1.48` into a list of `BlackSegment { startSec, endSec, silent }`. Without an audio stream, only `blackdetect` runs and every segment counts as silent. The pass runs only when a profile's `blacktrim` step is not `off`. Its result is cached per file (key = path + size + mtime).

**Behavior**

| Segment | Default action |
| --- | --- |
| Leading (starts ≤ 0.1 s from the start) | Trim the part that is both black and silent: `-ss <end>` before `-i` |
| Trailing (ends ≤ 0.1 s from the end) | Trim the black-and-silent part: `-t <duration>` on the output |
| In the middle | Never cut. Listed with timestamps in File detail, with a "black segments" chip on the row |

- Trimming needs a re-encode to be frame-accurate. If the plan would otherwise be a remux, the resolver either re-encodes (`on`) or keeps the remux and records a warning (`auto`).
- Guard rail: if black covers more than 90% of the duration (dark footage, audio-only content shown as black), nothing is trimmed and a warning is shown.
- Built-in compression profiles keep `blacktrim` off, so they never change a file's length without the user asking.

### Aspect ratio and stretched video (`aspect` step)

**Why people look skinny and tall.** A video stores pixels at a storage size plus a *sample aspect ratio* (SAR) that says how wide each pixel is: display ratio DAR = width × SAR / height. Anamorphic formats store fewer, wider pixels, for example DV/DVD at 720×480 or 720×576, HDV at 1440×1080, and DVCPRO HD at 960×720 or 1280×1080. When an earlier conversion drops the SAR flag, players show those pixels as square and the picture is squeezed horizontally, so people look thin and tall. The opposite mistake, 4:3 footage stretched to 16:9, makes people look short and wide.

**Detection rules** (metadata only, pure function on `MediaInfo`):

| Input | `aspectCheck` | Auto action |
| --- | --- | --- |
| SAR not 1:1 and DAR matches it (correct anamorphic) | `ok` | Convert to square pixels when re-encoding |
| 1440×1080, 960×720 or 1280×1080 with SAR 1:1 or missing | `suspect-squeezed` (strong) | Fix to 16:9 |
| 720×480, 704×480, 720×576 or 704×576 with SAR 1:1 or missing | `ambiguous`: could be 4:3 or 16:9 | Don't fix; show "Aspect may be wrong — check" chip |
| Stored ratio ≈ 16:9 but `display_aspect_ratio` tag says 4:3, or the reverse | `suspect-stretched` / `suspect-squeezed` | Don't fix; show the check chip |
| Anything else | `ok` | — |

Metadata can't see the content: the app cannot tell from flags alone whether faces look right. Content-based detection, such as measuring face proportions, would need ML models outside the dependency budget, so it is not in v1. Instead, **File detail has a "Looks stretched?" picker**. It shows the same frame at Original / 4:3 / 16:9 / custom W:H, side by side. The user picks the one where people look natural, and the choice is saved per file and passed to the resolver as `params.targetDar`.

**Fix**

- **Re-encode** (default whenever the plan re-encodes anyway): correct the SAR, then resample to square pixels, keeping the full height so no vertical detail is lost:
  `setsar=<corrected>,scale='trunc(ih*<dar>/2)*2':ih,setsar=1`.
  This runs early in the filter graph, so crop, limits (720p short side) and scaling all work on the true geometry.
- **Metadata only** (lossless, used when the plan is remux or skip and only the aspect is wrong): `-c:v copy -aspect 16:9`, plus `-bsf:v h264_metadata=sample_aspect_ratio=4/3` (or `hevc_metadata`) when that bitstream filter is in the capabilities, so players that read the codec SAR also get it right.
- Correctly flagged anamorphic input is always written with square pixels (`setsar=1`) when re-encoding, because some web players ignore SAR.
- Optional `frame` param: `none` (default) | `crop-to:W:H` | `pad-to:W:H`, for example to reframe for 9:16 phones. Crop and pad are centered.

Params: `{ "targetDar": "auto" | "4:3" | "16:9" | "W:H", "method": "reencode" | "metadata" | "auto", "frame": "none" }`.

### Look (`enhance` step)

**Measure.** Sample about one frame every 5 seconds:

```bash
ffmpeg -hide_banner -i input.mp4 -map 0:v:0 \
  -vf "fps=1/5,scale=320:-2,signalstats,metadata=print:file=-" -an -f null -
```

The parser reads `YLOW`, `YHIGH`, `YAVG` and `SATAVG` per frame and takes the median. The auto rule (8-bit SDR) flags the video when it is:

- **low contrast:** `YHIGH − YLOW` < 150
- **dark:** `YAVG` < 60
- **dull:** `SATAVG` < 20

**Fix** (SDR only; runs after tonemap, never on HDR-preserving outputs):

| Sub-step | Filter | Auto strength |
| --- | --- | --- |
| Levels / contrast | `normalize=smoothing=50:strength=<s>` (auto) or `eq=contrast:brightness:gamma` (manual) | `s` = 0.3–0.6, scaled by how far below the threshold the stats are |
| Color | `eq=saturation=<x>` | 1.1–1.25 when dull |
| Sharpen | `cas=strength=<x>` after scaling (sharpening before a downscale is wasted) | 0.3 |

All strengths are conservative and visible in the command preview. The 10-second preview and compare view is the main way to judge the result.

Params: `{ "levels": "auto" | "off", "contrast": 1.0, "brightness": 0.0, "gamma": 1.0, "saturation": 1.0, "sharpen": 0.0 }`.

## Profile system

Profiles describe **intent** (codec preference, quality, size cap, which improvements), not raw flags. A resolver turns intent + capabilities + MediaInfo into a concrete plan, so one profile works on a laptop with no GPU and on a workstation with NVENC.

**Schema (v1)**

```json
{
  "id": "share-720p-h264",
  "name": "Share — 720p H.264",
  "category": "compress",
  "schemaVersion": 1,
  "video": {
    "codecs": ["h264"],
    "backends": ["nvenc", "qsv", "videotoolbox", "amf", "vaapi", "software"],
    "quality": 60,
    "bitDepth": 8,
    "speed": "balanced"
  },
  "limits": {
    "maxShortSide": 720,
    "maxLongSide": null,
    "maxFps": 30,
    "maxVideoBitrateK": null,
    "maxFileSizeMB": null,
    "allowUpscale": false,
    "maxBitrateRatio": 0.7,
    "minVideoBitrateK": 700
  },
  "audio": {
    "codec": "aac",
    "bitrateK": 128,
    "maxChannels": 2,
    "maxTracks": 1,
    "copyIfWithin": true,
    "loudnorm": false
  },
  "subtitles": "drop-image-based",
  "container": { "format": "mp4", "faststart": true },
  "steps": [],
  "skipIf": { "withinAllLimits": true },
  "discardIfNotSmaller": true,
  "extraArgs": []
}
```

- `quality` is a 0–100 scale the resolver maps per encoder (table below), so users never need to know that x264 CRF and NVENC CQ differ.
- `keyframeSec` (optional): keyframe interval in seconds, emitted as `-g` at the output frame rate.
- `speed`: `fast` | `balanced` | `small` maps to encoder presets (x264 `veryfast`/`medium`/`slow`, NVENC `p3`/`p5`/`p7`, SVT-AV1 `10`/`8`/`6`).
- `limits` are all optional; `null` means no limit. Any combination can be set (see Limits below).
- `audio.maxTracks`: keep at most N audio tracks (`null` = all). Built-in compression profiles keep 1, which drops commentary and extra-language tracks.
- `audio.copyIfWithin`: copy the audio untouched (no quality loss) when it already uses the profile's codec and is at or below its bitrate and channel count. Audio is never upmixed: mono stays mono.
- `audio.codec`: `aac` | `opus` | `copy`.
- `subtitles`: `drop-image-based` (default for MP4) | `copy` | `drop-all`.
- `discardIfNotSmaller`: if the finished output is not smaller than the input, delete it, keep the original, and show a "kept original" chip. Default `true` for compression profiles, `false` for improvement profiles (where a larger file can be the point).
- `steps` are improvement filters, each `{ "id": "denoise", "mode": "auto" | "on" | "off", "params": {} }`. Step ids: `deinterlace`, `blacktrim`, `aspect`, `crop`, `denoise`, `stabilize`, `tonemap`, `enhance`, `upscale`, `loudnorm`; an unknown id or parameter is rejected.
- `extraArgs` is the escape hatch for power users; shown in red in the command preview.

**Limits — user-defined, 720p by default.** A profile can set any combination of limits, and the resolver re-encodes a file when it exceeds any one of them:

| Limit | Effect | Built-in default |
| --- | --- | --- |
| `maxShortSide` / `maxLongSide` | Scale down, keep aspect ratio | short side 720 |
| `maxFps` | `fps=N` only when the source is faster | 30 |
| `maxVideoBitrateK` | Capped VBR: `-maxrate` + `-bufsize` (2×) alongside the quality target | none |
| `maxFileSizeMB` | Video bitrate = (size × 8192 / duration) − audio bitrate; two-pass for software encoders | none |
| `allowUpscale` | When false, never scale above the source | false |
| `maxBitrateRatio` | Cap the video bitrate at this fraction of the **source** video bitrate (`-maxrate` + `-bufsize` 2×, alongside the quality target), so files that are already small still shrink instead of growing | 0.7 (H.264), 0.6 (HEVC) |
| `minVideoBitrateK` | Floor for the `maxBitrateRatio` cap, so the cap never drops below a watchable bitrate. If the source is already below the floor, bitrate is not a reason to re-encode | 700 (720p H.264), 450 (720p HEVC) |

**What a compression profile can reduce.** The resolver checks each factor and lists the ones that apply in the plan ("frame rate 60 → 30", "video bitrate 1206 → max 844 kb/s"). The file is skipped only when none apply:

| Factor | Controlled by |
| --- | --- |
| Resolution | `maxShortSide`, `maxLongSide` |
| Frame rate | `maxFps` |
| Codec efficiency (H.264 → HEVC/AV1) | `video.codecs` |
| Bit depth / chroma (10-bit, 4:2:2 → 8-bit 4:2:0) | `video.bitDepth` |
| Video bitrate | `maxBitrateRatio` + `minVideoBitrateK`, `maxVideoBitrateK`, `maxFileSizeMB` |
| Extra audio tracks | `audio.maxTracks` |
| Audio bitrate / channels | `audio.bitrateK`, `audio.maxChannels`, `audio.copyIfWithin` |
| Subtitles, data tracks, cover art | `subtitles` |

The short-side cap means portrait phone video becomes 720×1280, not 405×720:

```text
scale='if(gte(iw,ih),-2,min(720,iw))':'if(gte(iw,ih),min(720,ih),-2)':flags=lanczos
```

(`-2` keeps aspect ratio and an even dimension, which most encoders require.) Users can raise the cap in a custom profile.

**Subtitles in MP4.** Text subtitles (SRT, ASS, WebVTT) are converted to `mov_text`. Image-based subtitles (PGS, VobSub, DVB) can't be stored in MP4, so they are dropped and the file row shows a "subtitles dropped" chip.

**Quality mapping (starting values; calibrate with VMAF in M3)**

| Encoder | Rate-control flags | quality 60 → | quality 80 → |
| --- | --- | --- | --- |
| libx264 | `-crf` | 23 | 19 |
| libx265 | `-crf` + `-tag:v hvc1` | 26 | 22 |
| libsvtav1 | `-crf` | 35 | 28 |
| `*_nvenc` | `-rc vbr -cq` | 26 | 21 |
| `*_qsv` | `-global_quality` | 25 | 21 |
| `*_videotoolbox` | `-q:v` (0–100) | 55 | 70 |
| `*_amf` / `*_vaapi` | `-qp_i/-qp_p` / `-qp` | 26 | 21 |

**Built-in profiles**

| Profile | Category | Video | Audio | Notes |
| --- | --- | --- | --- | --- |
| Share — 720p H.264 (default) | compress | H.264, q60, ≤720p, ≤30 fps, ≤70% of source bitrate (floor 700k) | AAC 128k stereo, 1 track, copied if already within | MP4 + faststart; plays everywhere |
| Small — 720p HEVC | compress | HEVC, q60, ≤720p, ≤30 fps, ≤60% of source bitrate (floor 450k) | AAC 96k, 1 track, copied if already within | \~40% smaller than H.264; `hvc1` tag for Apple |
| Smallest — 720p AV1 | compress | AV1 (SVT/NVENC/QSV/AMF/VAAPI), q60, ≤720p, ≤30 fps, ≤50% of source bitrate (floor 350k) | Opus 96k | MP4; slow in software |
| Screen recording | compress | H.264, q65, ≤720p, ≤30 fps | AAC 96k mono | Tuned for text and mostly static content; keyframe every 10 s (`video.keyframeSec`) |
| Clean up old footage | improve | source codec family, q80 | loudnorm | auto `bwdif` if interlaced, auto black trim, auto aspect fix, `hqdn3d` denoise, `cropdetect`, auto look |
| Fix stretched video | improve | source codec family, q80 | copy | `aspect` on with the "Looks stretched?" picker; metadata-only (lossless) when nothing else changes |
| Enhance look | improve | H.264 q80 | copy | `enhance` on: auto levels + color + light `cas` sharpen |
| Strong denoise | improve | HEVC q80 | copy | `nlmeans` (slow; GPU `nlmeans_opencl` if present) |
| Stabilize | improve | H.264 q80 | copy | two-pass `vidstabdetect` / `vidstabtransform`; falls back to `deshake` if libvidstab missing |
| Fix audio levels | improve | copy | AAC 192k | two-pass `loudnorm` I=-16 LUFS, TP=-1.5 dB |
| HDR → SDR | improve | H.264 q70, ≤720p | copy | `zscale` + `tonemap=hable`; requires libzimg |
| Upscale ×2 | improve | HEVC q80 | copy | `scale` lanczos + light `unsharp`; no resolution limit, allowUpscale true |

**Default and user profiles**

- **Default profiles** (the table above) are embedded in the app as factory defaults and update with app releases.
- **All profiles are read at runtime** from the profiles folder (`profiles/*.ffprofile.json` in the app-data dir; overridable with `FFUI_PROFILES_DIR`), on top of the factory defaults. Editing a file takes effect on the next run, with no rebuild.
- **Defaults can be modified.** A file whose `id` matches a default replaces it (shown as "default (modified)"). *Reset* deletes that file and restores the factory version; a modified default does not receive later release updates until it is reset.
- **User profiles** are created in the UI, either from scratch (*New profile*) or from any existing profile (*Duplicate*). They use the same schema and the same resolver as defaults, so they behave identically at run time. Deleting one removes its file.
- New user profile ids are prefixed `user.` by convention, so a default added in a later release does not silently replace one.
- A profile file that fails to parse or validate is skipped and reported; it never blocks the other profiles.
- Any profile, default or user, can be set as the default for newly added files.

**Profile editor (Profiles screen)**

| Section | Fields | Control |
| --- | --- | --- |
| Basics | Name, category (Compress / Improve), description | Text fields, toggle |
| Video | Codec preference order, backend order, quality, speed, bit depth | Drag-to-reorder lists; quality slider 0–100 that also shows the real value per encoder (e.g. "CRF 23 on libx264") |
| Limits | Max short side, max long side, max fps, max video bitrate, max file size, allow upscale | Each limit has its own on/off switch; off = no limit |
| Audio | Codec, bitrate, max channels, loudness normalization | Dropdowns, toggle |
| Subtitles + container | Subtitle policy, format (MP4 / MKV / MOV / WebM), faststart | Dropdowns |
| Improvement steps | Deinterlace, black trim, aspect fix, crop, denoise, stabilize, tonemap, look, loudnorm | Each step: Auto / On / Off, plus its parameters |
| Advanced | Extra FFmpeg arguments | Text field with a warning banner |

Editor behavior:

1. **Live validation** against the detected capabilities: the same ready / will fall back / no usable encoder badge as the list, with an inline message on the field that causes it (e.g. "AV1 has no working encoder on this machine").
2. **Live command preview** of the FFmpeg command the profile would produce for a file picked from the queue, or a built-in 1080p sample if the queue is empty.
3. **Form and JSON tabs** edit the same object. Switching tabs round-trips; invalid JSON blocks saving and highlights the error.
4. **Save, Save as, Revert**, with a prompt before leaving unsaved changes.
5. **Import / export** as `.ffprofile.json`. Imported files are validated, migrated to the current `schemaVersion`, and renamed on a name clash ("My profile (2)").

**Resolver algorithm (per file)**

1. **Skip check.** If `skipIf.withinAllLimits` and none of the reduction factors apply (resolution, fps, codec, bit depth, bitrate cap, audio tracks, audio bitrate/channels, extra streams) → plan = *skip*, with a reason. If only stream-level factors apply (extra audio tracks, subtitles), the video is copied and the plan is a remux.
2. **Pick encoder.** Walk `codecs × backends` in order; take the first encoder whose capability status is `ok` and that supports the needed bit depth. If none, try the next codec; if still none, the plan errors with "no usable encoder for H.264".
3. **Resolve steps.** For each step: `auto` evaluates a rule against MediaInfo (e.g. deinterlace when `idet` reports > 30% interlaced frames); check required filters exist; substitute fallbacks; record a warning for each substitution.
4. **Build filter graph** in a fixed order: deinterlace → aspect (square pixels) → crop → denoise → stabilize → tonemap → look (levels, color) → scale → sharpen → frame (crop/pad to ratio) → fps → format. Black trim is not a filter; it becomes `-ss` before `-i` and `-t` on the output. Use GPU filters (`scale_cuda`, `scale_vaapi`) only when the whole chain stays on the GPU; otherwise decode to system memory.
5. **Map streams:** first video, all audio (downmix above `maxChannels`), subtitles per policy; preserve metadata and rotation.
6. **Guard:** with `discardIfNotSmaller`, the runner compares sizes after encoding and keeps the original when the output is not smaller.
7. **Estimate** output size from target bitrate class × duration (shown as a range, not a promise): a bits-per-pixel figure per codec at the output size and frame rate, scaled by quality, capped by the bitrate cap and the source; ±40% for encodes, ±5% for remuxes.
8. **Emit plan** = ordered args list + warnings + estimate. The plan is what the UI shows and what the runner executes.

## Command builder and job execution

The builder produces an **argument array**, never a shell string. Processes are spawned directly (no shell), which removes quoting bugs and command injection through file names.

**Example plan output** (Share — 720p H.264 on a 4K landscape file, NVENC available):

```bash
ffmpeg -hide_banner -y -progress pipe:1 -stats_period 0.5 \
  -i "input 4K.mov" \
  -map 0:v:0 -map 0:a? -map_metadata 0 \
  -vf "scale='if(gte(iw,ih),-2,min(720,iw))':'if(gte(iw,ih),min(720,ih),-2)':flags=lanczos,fps='min(60,source_fps)'" \
  -c:v h264_nvenc -preset p5 -rc vbr -cq 26 -pix_fmt yuv420p \
  -c:a aac -b:a 128k -ac 2 \
  -movflags +faststart \
  "input 4K.720p.mp4"
```

(The `fps` expression is illustrative: the resolver computes the actual cap from MediaInfo and emits a plain number, e.g. `fps=60`, only when the source exceeds it.)

**Progress.** `-progress pipe:1` emits key=value blocks (`out_time_us`, `fps`, `speed`, `total_size`, `progress=continue|end`). Percent = `out_time_us / durationSec`. ETA = remaining media time / `speed`. stderr is captured to a per-job log for errors.

**Queue**

- Default concurrency: 1 job for software encoders, 2 for hardware (NVENC consumer cards allow several sessions, but more rarely helps). Configurable. The two limits are separate; a remux counts as software.
- States: `probing → waiting → running ⇄ paused → done | kept | failed | cancelled`, or `skipped` / `failed` straight after planning. `waiting` means planned and waiting for a free slot: files start on their own, in queue order. `kept` = the output wasn't smaller, so the original was kept. Multi-pass steps (M3) add `pass 2` and `finalizing` after `running`.
- The queue is saved to `queue.json` (written to a temp file, then renamed) and survives restarts. Probe results and plans are not saved: on load, unfinished files are probed and planned again. Jobs stopped by closing the app start again on the next launch; a job cut off by an unexpected exit is restarted once, and the second time it is marked failed so a file that crashes the app can't loop. The `.partial` files of interrupted runs are deleted.
- An output name is chosen when the job starts and must not be on disk or held by another running job.
- Multi-pass steps (loudnorm, vidstab) run as chained sub-jobs; pass-1 outputs (JSON stats, `.trf` file) live in a per-job temp dir.
- Write to `name.partial.mp4`, rename on success, so a crash never leaves a half file looking finished.
- **Verify** every finished output before the rename: ffprobe reads per-stream lengths (`duration`, or MKV's `DURATION` tag) and checks that (a) each audio track is within 0.25 s of the video and (b) every stream is within 0.5 s + 0.1% of the expected length (the source length, minus anything a step trims). An audio/video gap the source already had is added to both tolerances, so it isn't blamed on the encode. A failed check keeps the output but marks the job with the issues ("audio track 1 is 42.00 s but video is 60.00 s"); the CLI exits non-zero.
- Never overwrite inputs; output naming template default `{name}.{profileSlug}.{ext}`, collision → `-1`, `-2`. A file can carry its own output path or folder (set by a queue file, M3); the same collision rule applies to it.

**Cancel / pause**

- Cancel: send `q` on stdin (graceful, FFmpeg finalizes), then terminate after 3 s and kill after 10 s. Delete the partial file.
- Pause / resume on all three OSes: `SIGSTOP` / `SIGCONT` via `libc::kill` on macOS and Linux; on Windows, suspend and resume the process's threads (`CreateToolhelp32Snapshot` + `SuspendThread` / `ResumeThread` via `windows-sys`). Progress and ETA freeze while paused.

**Preview.** Encode a 10 s window using `-ss <t> -t 10` before `-i` (fast seek) with the same filter graph, then show original and result side by side with a wipe slider. Slint has no video widget, so the app plays frames itself: FFmpeg decodes both clips to raw RGBA on a pipe (`-f rawvideo -pix_fmt rgba -s <W>x<H> pipe:1`), the runner reads fixed-size frames, and the UI shows them as `slint::Image` from a `SharedPixelBuffer` on a timer. The wipe slider is a clip region over the two images. Audio is not played in the compare view in v1. Queue thumbnails use the same path with `-frames:v 1`.

## Queue files

A queue file (`*.ffqueue.json`) lists videos to encode, each with its profile and output, so a batch can be prepared once, shared, and loaded into the queue or run from the command line. Added in M3.

```json
{
  "schemaVersion": 1,
  "defaults": { "profile": "share-720p-h264", "outputDir": "out" },
  "jobs": [
    { "input": "raw/clip1.mov" },
    { "input": "raw/clip2.mov", "profile": "clean-up-old-footage", "output": "out/clip2-clean.mp4" },
    { "input": "raw/trip/", "profile": "small-720p-hevc", "outputDir": "out/trip",
      "overrides": { "quality": 70, "maxShortSide": 1080, "steps": { "denoise": "on" }, "targetDar": "4:3" } }
  ]
}
```

| Field | Meaning |
| --- | --- |
| `schemaVersion` | Format version; a newer version than the app understands is rejected |
| `defaults` | `profile`, `outputDir` used by jobs that don't set them; without them the app's default profile and output settings apply |
| `jobs[].input` | A file, or a folder that expands to its videos (same rule as *Add folder*) |
| `jobs[].profile` | Profile id (default, modified default or user profile) |
| `jobs[].output` | Exact output file. Its extension must match the profile's container |
| `jobs[].outputDir` | Output folder; the file name comes from the naming template. Not allowed together with `output`, or with a folder `input` plus `output` |
| `jobs[].overrides` | The per-file overrides of File detail: `quality`, `maxShortSide`, `steps` (step id → `auto` / `on` / `off`), `targetDar` |

**Rules**

- Relative paths are resolved against the queue file's folder, so a project folder can be moved with its queue file.
- Import checks the whole file first and shows one report: N jobs ready, and for each rejected entry the reason (missing input, unknown profile, extension doesn't match the container, invalid override). Valid entries are added and planned like any other file; a bad entry never blocks the others.
- Outputs follow the queue's rules: inputs are never overwritten, and a taken output name gets `-1`, `-2`, including an explicit `output`. There is no overwrite option in v1.
- The output path or folder is stored on the queue item in `queue.json`, so it survives restarts.
- *Export queue…* writes the current queue in the same format (unfinished items only), so a queue round-trips.

**Where it appears**

- App: *Import queue…* and *Export queue…* on the Queue screen; a `.ffqueue.json` dropped on the window is imported.
- CLI: `ffui queue check <file>` validates the file and prints every plan; `ffui queue run <file>` encodes it with the queue's concurrency limits and exits non-zero if any job fails or fails verification.

## UI screens

Five screens behind a left sidebar; Queue is home.

| Screen | What it shows | Key actions |
| --- | --- | --- |
| **Queue** (home) | Drop zone; one row per file: thumbnail, name, duration, resolution, codec, size, HDR/interlaced badges, chosen profile, resolved encoder, estimated output size, status + progress bar, ETA | Add files/folder, import/export queue file (M3), set profile per file or for all, reorder, start/pause/cancel, open output, show log |
| **File detail** (drawer) | Full MediaInfo, all streams, resolved plan with warnings ("QSV unavailable — using libx264"), **command preview** with copy button | Change this file's profile, override quality/resolution for this file; toggle steps, run 10 s preview and open side-by-side compare (M3) |
| **Profiles** | Default (factory or modified) and custom profiles grouped by Compress / Improve; per profile a capability badge: ✅ ready, ⚠️ will fall back, ❌ no usable encoder | Set default, open the profiles folder, reload (M2); new, duplicate, edit (form ↔ JSON), reset, delete, validate, import/export `.ffprofile.json` (M4) |
| **Capabilities** | FFmpeg path + version + build flags; matrix of codec (H.264, HEVC, AV1, VP9) × backend (Software, NVENC, QSV, VAAPI, VideoToolbox, AMF) with status and test time; filter availability for each improvement step | Re-detect, choose a different FFmpeg binary, copy diagnostics report |
| **Settings** | Output folder, naming template, concurrency, theme; no telemetry is collected; About with Slint attribution. (Temp dir arrives with the multi-pass steps in M3.) | Save, reset to defaults |

**UX rules**

- Every fallback, skip or auto-enabled step is shown as a visible chip on the file row, never silent.
- The command preview updates live as options change and is always copy-pasteable into a terminal.
- Destructive actions (cancel batch, delete profile) confirm once; nothing ever overwrites an input file.
- Keyboard: `Space` pause/resume, `Del` remove row, `↑`/`↓` select, `Esc` close File detail. (No start shortcut: files start on their own.)

## Tech stack, storage, packaging

**Decision: all Rust, with Slint for the UI.** Slint is a declarative, QML-style toolkit written in Rust (started by former Qt developers). The UI is described in Slint markup that the `slint-build` step compiles into Rust code at build time, so nothing but one native binary ships: no WebView, no JavaScript engine, no language runtime (no Python, Node or JVM), no Qt libraries.

| OS | What the user needs | Notes |
| --- | --- | --- |
| Windows 10/11 | Nothing extra | Statically linked binary |
| macOS 11+ | Nothing extra | Universal binary (x86_64 + arm64) |
| Linux | Standard desktop libraries (fontconfig, libxkbcommon, Wayland or X11, OpenGL) | Present on every desktop distro; declared in the .deb, bundled in the AppImage. Slint's software renderer is the fallback when OpenGL is missing |

**How the UI is built**

- Winit backend with the FemtoVG (OpenGL) renderer by default; software renderer as fallback. Widget style: `fluent` on Windows and Linux, `cupertino` on macOS, chosen at build time (Slint compiles the style in; `FFUI_SLINT_STYLE` overrides it).
- Screens are Slint components; lists and tables bind to Rust `VecModel`s that the core updates. Long-running work stays on tokio worker threads and posts results back with `slint::invoke_from_event_loop`, so the UI never blocks.
- Adding files: native "Add files" / "Add folder" dialogs through `rfd`, plus files dropped from the OS file manager. Slint's `DropArea` doesn't receive OS drops with the winit backend, so drops come from winit's `DroppedFile` event (Slint's `unstable-winit-030` feature). Works on Windows; winit 0.30 has no drag and drop on Wayland, where the buttons are the path.
- Keyboard shortcuts, tooltips and the tray icon (for "queue finished" in M5) use Slint's built-in support.
- Developers can edit UI with Slint's live preview (`SLINT_LIVE_PREVIEW=1`) without restarting the app.

**Licensing.** Slint is used under its Royalty-free license, which is free for proprietary desktop apps as long as the app shows Slint attribution (the `AboutSlint` widget in Settings → About). If the project is released as open source, GPLv3 is the alternative. FFmpeg is still never bundled.

**Dependency budget.** Keep the crate list short and well known: `slint` (+ `slint-build`), `serde` + `serde_json`, `tokio` (process, io-util, time, rt-multi-thread), `thiserror`, `rusqlite` (with `bundled` SQLite), `dirs`, `which`, `rfd`. Platform calls for pause/resume use `libc` (Unix) and `windows-sys` (Windows).

**Alternatives considered**

| Option | What you write | Why not chosen |
| --- | --- | --- |
| Real Qt via Qt Bridge for Rust (Qt Group) or CXX-Qt (KDAB) | Rust backend + QML UI (QML includes JavaScript expressions) | Needs a Qt 6.10+ install to build and Qt's shared libraries (tens of MB) shipped with every installer; a C++ toolchain at build time; LGPL obligations. Qt Bridge is still a 0.x technology preview. Best Qt widgets, but it brings back a second language and a large runtime |
| iced | Pure Rust code, no markup at all | MIT licensed and the most "only Rust" option, but still pre-1.0 (0.14) so APIs change between releases, and it has fewer ready-made desktop widgets (tables need custom work). Good fallback if Slint's license or markup is a problem |
| Tauri 2 (previous plan) | Rust + Svelte/TypeScript in a WebView | Second language and a WebView dependency (WebKitGTK on Linux) |

The core crate is identical for all of these; only `ffui-app` would change.

**Core modules (Rust crate `ffui-core`, no UI code)**

- `locator` — find and validate ffmpeg/ffprobe binaries.
- `capabilities` — Pass 1 parsers + Pass 2 trial encodes; cache.
- `probe` — ffprobe JSON → `MediaInfo` (serde structs).
- `profiles` — schema, validation, built-ins, import/export, migrations by `schemaVersion`.
- `resolver` — profile + capabilities + MediaInfo → `Plan`. Pure function, no I/O.
- `analysis` (M3) — deep scans (`idet`, `cropdetect`, `blackdetect` + `silencedetect`, `signalstats`, loudnorm pass 1) into typed results, cached per file (path + size + mtime); the resolver takes them as input and stays pure.
- `runner` — spawn via `tokio::process`, progress parsing, cancel/pause, temp files; multi-pass plans run as ordered passes in a per-job temp dir (M3).
- `queue` — scheduling, concurrency, persistence.
- `jobfile` (M3) — read, validate and write queue files (`*.ffqueue.json`).

**Workspace layout**

```text
ffui/
  Cargo.toml          # workspace
  ffui-core/          # all logic, no UI
  ffui-cli/           # thin CLI over ffui-core (M1 test harness)
  ffui-app/           # Slint desktop app
    build.rs          # slint_build::compile("ui/main.slint")
    ui/*.slint        # screens and components
    src/main.rs       # wires UI callbacks to ffui-core
```

`ffui-cli` and `ffui-app` both depend on `ffui-core`, so the CLI from M1 keeps working as a test harness. The app calls the core API directly as Rust functions: `detect()`, `probe(path)`, `resolve(profile, caps, media)`, `run(plan)`. Progress arrives on a `tokio::sync::mpsc` channel and is forwarded to the UI with `slint::invoke_from_event_loop`.

**Storage** (OS app-data dir)

- `capabilities.json` — cache from detection.
- `queue.json` — the queue (input, profile, overrides, optional output path or folder, state and result per file); an unreadable file is moved to `queue.bad.json`.
- `analysis/` (M3) — cached deep-scan results per input file.
- `profiles/*.ffprofile.json` — one file per user profile or modified default (easy to share and version); read at runtime.
- `history.sqlite` (M4) — jobs, plans, results, input/output sizes; logs in `logs/<jobId>.log`, pruned after 30 days.
- `settings.json` — output folder, naming template, concurrency, theme, default profile, chosen FFmpeg binary.

**FFmpeg distribution**

- **Decision: always use the system FFmpeg build; never bundle.** This avoids GPL licensing questions and lets users keep their own builds (e.g. with NVENC or libsvtav1).
- If none is found, onboarding shows the one-line install for the OS (`winget install Gyan.FFmpeg`, `brew install ffmpeg`, `sudo apt install ffmpeg`) and a "Locate binary…" button.
- Minimum supported version: FFmpeg 6.0 (warn below that; some filter and option names differ).

## Errors and testing

**Error handling.** Map common stderr patterns to plain-language messages with a fix, and always keep the raw log one click away.

| stderr pattern | Message shown |
| --- | --- |
| `Cannot load libcuda` / `No NVENC capable devices found` | NVIDIA encoder not usable — update the driver or use software encoding. |
| `No VA display found` / `Failed to initialise VAAPI` | VAAPI device unavailable — check `/dev/dri` permissions. |
| `Unknown encoder` / `Encoder not found` | This FFmpeg build lacks the encoder — re-run detection or pick another profile. |
| `height not divisible by 2` | Internal bug: scale must use `-2` — report it. |
| `No space left on device` | Output disk is full. |
| `Invalid data found when processing input` | Input file is corrupt or not media. |

**Testing**

- **Parser tests:** golden files of `-encoders`, `-filters`, `-hwaccels` output from FFmpeg 6.x and 7.x on each OS.
- **Resolver tests:** table-driven; fixtures = (capabilities, MediaInfo, profile) → expected args + warnings. Cover: no GPU, GPU listed but failing, portrait video, HDR input, already-small input, interlaced input, 1440×1080 with SAR 1:1 (squeezed), ambiguous 720×480 DV, black lead-in with and without a voice-over, an almost-all-black clip, and a low-contrast clip.
- **Detector parser tests:** golden stderr/stdout from `blackdetect`, `silencedetect` and `signalstats` in `tests/fixtures/`.
- **Integration:** a small corpus of generated clips (`testsrc2`, `sine`) in 1080p, 4K, portrait, interlaced, HDR-tagged; run every built-in profile in CI on Windows, macOS and Linux (software encoders), and nightly on GPU runners.
- **Queue files:** valid files, each kind of rejected entry, relative paths, folder inputs, output collisions, and export → import round-trip.
- **Quality calibration:** VMAF (`libvmaf`) on a reference set to tune the quality-to-CRF/CQ mapping per encoder.

## Milestones

1. **M1 — Core (Rust, CLI only):** `ffui-core` with locator, capabilities Pass 1 + 2, probe, resolver, runner; `ffui plan` / `ffui run` in `ffui-cli`. Proves the logic on all three OSes without UI.
2. **M2 — Slint desktop MVP:** Queue, File detail with command preview, Capabilities screen, 4 compression profiles, progress/cancel/pause, file dialogs and OS drag-and-drop check on each OS; installers for Windows (MSI), macOS (.dmg, signed and notarized) and Linux (AppImage, .deb).
3. **M3 — Improve profiles (done):** deinterlace, denoise, crop, loudnorm two-pass, stabilize two-pass, HDR→SDR, black-frame detection + trim, aspect fix with the "Looks stretched?" picker, look enhancement, per-file step overrides, preview + compare; `maxFileSizeMB` two-pass; queue files (import/export, `ffui queue check|run`); the eight built-in improve profiles; VMAF calibration.
4. **M4 — Custom profiles:** editor (form + JSON) including all limits, validation, import/export, history view. **v1 ships here.**
5. **M5 — Polish:** auto-update (signed update manifest checked at launch; `cargo-packager`'s updater or the `self_update` crate), notifications and tray icon.
6. **After v1:** watch folders and unattended automation; cutting black segments in the middle of a video; content-based stretch detection (e.g. face proportions).

**M3 as built** (differences from the build order below)

- **Pass and finalizing status** are fields of the job's progress (`pass`, `passes`, `finalizing`), not new queue states; analysis shows as the probing item's activity ("Analyzing black frames…").
- **Work files** of multi-pass jobs go to a per-job folder under the OS temp folder (`ffui-work`), deleted when the job ends; there is no temp-dir setting yet.
- **Strong denoise** uses CPU `nlmeans`; `nlmeans_opencl` is not used yet.
- **Calibration** (`ffui calibrate`) is built and tested, but the quality table hasn't been re-fitted on a real reference set yet.

**M3 build order**

1. **Queue files** first: independent of the rest and small. Ships with `quality` and `maxShortSide` overrides; `steps` and `targetDar` overrides are accepted once step 5 lands.
2. **Foundations:** typed `steps` in the profile schema (unknown step ids rejected); the `analysis` module; the filter graph builder in the fixed order; multi-pass plans in the runner with weighted progress, pause/cancel in any pass, the `pass 2` / `finalizing` states and the temp dir setting. `maxFileSizeMB` two-pass is the first user.
3. **Single-pass steps:** deinterlace (`bwdif`, fallback `yadif`), crop, denoise (`hqdn3d`; `nlmeans` / `nlmeans_opencl` for Strong), HDR→SDR (`zscale` + `tonemap`; an error chip when libzimg is missing).
4. **Two-pass steps:** loudnorm (video copied when nothing else re-encodes), stabilize (`vidstabdetect` / `vidstabtransform`, fallback `deshake`).
5. **Black frames, aspect, look,** and per-file step overrides in File detail.
6. **Preview + compare** and the "Looks stretched?" picker (raw RGBA frames on a pipe shown as `slint::Image`).
7. **Built-in improve profiles, VMAF calibration** (developer-only `ffui calibrate`, needs libvmaf; updates the quality table in code), detector and resolver tests, CI runs every built-in profile.

## Decisions

| Question | Decision |
| --- | --- |
| Target OSes for v1 | Windows, macOS and Linux |
| UI technology | All Rust: Slint UI over the Rust core, one native binary, no WebView or language runtime. Qt (via Qt Bridge / CXX-Qt), iced and Tauri were considered; iced is the fallback |
| Output limits | Profiles accept any user-defined limits (resolution, fps, bitrate, file size); built-ins default to a 720p short side |
| Editing default profiles | Allowed: profiles load at runtime from the profiles folder over embedded factory defaults; a same-id file overrides a default, *Reset* restores it |
| FFmpeg distribution | Always the system build; never bundled |
| Watch folders | Not in v1 |
| Queue start and storage | Files start as soon as they are planned (no Start button); the queue is saved to `queue.json`, and `history.sqlite` arrives with the history view in M4 |
| Image subtitles in MP4 | Dropped, with a visible warning; text subtitles converted to `mov_text` |
| Black frames | Detected with `blackdetect` + `silencedetect`; leading/trailing black that is also silent is trimmed; middle segments are reported only in v1 |
| Stretched ("skinny and tall") video | Detected from SAR/resolution metadata; strong cases auto-fixed to 16:9, ambiguous ones confirmed by the user in a side-by-side picker; no ML in v1 |
| Look enhancement | Conservative auto levels/color/sharpen from `signalstats`, SDR only, always previewable |
| UI ↔ core communication | Direct Rust calls; progress via channel + `slint::invoke_from_event_loop`, in-process (no IPC, no sidecar) |
| UI license | Slint Royalty-free (attribution in About); GPLv3 if the app goes open source |
| Packaging | `cargo-packager`: MSI, .dmg (signed + notarized), AppImage and .deb |
| Queue files | `*.ffqueue.json` lists input, profile and output per job; imported into the queue or run with `ffui queue run`. Explicit outputs never overwrite (collision → `-1`). In M3, built first. `queue run` exits non-zero if an entry was rejected, too |
| Codec in improve profiles | A source codec listed in an improve profile's `video.codecs` is never a reason to re-encode, so audio-only and aspect-only fixes stay lossless |
| Auto deinterlace | Needs `idet` to find >30% interlaced frames *with one consistent field order*; a TFF/BFF mix is fine progressive detail fooling `idet` |
| Black trim in `auto` | Trims only when the file is re-encoded anyway; turning a skip or remux into an encode needs the step set to `on` |
