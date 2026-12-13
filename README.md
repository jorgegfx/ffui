# FFmpeg UI (ffui)

A local, profile-driven front end for FFmpeg, written entirely in Rust.

ffui finds out what your FFmpeg build and GPU can actually do and inspects each input with ffprobe. It then turns a profile such as "Share — 720p H.264" into a checked FFmpeg command and runs it with progress, pause and cancel. It always shows the exact command, so you can learn FFmpeg from it instead of having it hidden.

> **Status: M2 (desktop app) built and tested on Windows.** The core library, command-line tool and desktop app work on Windows (tested with FFmpeg 9.0 and NVENC), and the Windows installer builds. The macOS and Linux code paths and installers are set up in CI but have not been run yet. See [SPEC.md](SPEC.md) for the full design and roadmap.

## Features

- **Finds FFmpeg** on `PATH` or in common install folders (WinGet, Scoop, Chocolatey, Homebrew, …), or uses a path you give it.
- **Capability detection**
  - Lists encoders, decoders, filters, hardware accelerators and pixel formats.
  - Runs a 1-second test encode on each hardware encoder (NVENC, QSV, AMF, VAAPI, VideoToolbox), including 10-bit, so "listed but broken" encoders are never chosen.
  - Caches the results for 7 days.
- **Media analysis** with ffprobe: codec, resolution, rotation, frame rate, HDR, bit depth, audio tracks, subtitles and per-stream lengths.
- **Resolver** that picks the right action for each input:
  - **Skip** when the file is already within every limit of the profile.
  - **Remux** when only the audio, subtitles or container need to change.
  - **Encode** otherwise.
  - Picks the best encoder that works and says why it fell back (e.g. NVENC → libx264).
- **Runner**
  - Progress, speed and ETA, plus pause and resume (also on Windows) and graceful cancel.
  - Writes to a `.partial` file and renames it only on success.
  - Never overwrites inputs.
  - Can keep the original when the output isn't smaller.
- **Post-encode verification:** checks that the video and audio tracks have the same length, and that the output isn't shorter than the input.
- **Editable profiles:** the built-in defaults are compiled in, and JSON files in a profiles folder override them or add new ones at runtime.
- **Plain-language errors** for common failures (driver missing, disk full, corrupt input), with a full log for each job.

## Requirements

- **Rust 1.85 or newer** (edition 2024)
- **FFmpeg 6.0 or newer**, with `ffmpeg` and `ffprobe` available. ffui never bundles FFmpeg.
  - Windows: `winget install Gyan.FFmpeg`
  - macOS: `brew install ffmpeg`
  - Debian/Ubuntu: `sudo apt install ffmpeg`

## Build

```sh
cargo build --release -p ffui-cli
# binary: target/release/ffui-cli(.exe)

cargo build --release -p ffui-app
# binary: target/release/ffui-app(.exe)
```

## Usage

```sh
# What can this machine's FFmpeg do? (cached; --refresh re-runs detection)
ffui-cli caps
ffui-cli caps --refresh --json

# Show the resolved plan and the exact ffmpeg command, without running it
ffui-cli plan share-720p-h264 "holiday.mov"

# Resolve and encode (Ctrl+C cancels and deletes the partial file)
ffui-cli run share-720p-h264 clip1.mp4 clip2.mkv
```

Example run:

```
profile: Share — 720p H.264 (share-720p-h264)
input: 1920x1080 h264 30.00 fps yuv420p at 6577 kb/s, 1 audio, 0 subtitle, 0 other, 5.0 s
plan: encode with h264_nvenc
  - resolution 1920x1080 -> 1280x720
  - video bitrate 6577 -> max 4603 kb/s
ffmpeg -hide_banner -y ... -vf scale=1280:720:flags=lanczos -c:v h264_nvenc -preset p5 -rc vbr -cq 26 -b:v 0 ... clip.share-720p-h264.partial.mp4
100.0%  speed 11.60x  ETA 0:00
done: clip.share-720p-h264.mp4  (4.2 MB -> 2.1 MB, 49% saved)
verified: video 5.00 s, audio 5.00 s
```

Outputs are written next to the input as `{name}.{profile-id}.{ext}`. If that name is taken, `-1`, `-2`, … is added.

Global options:

| Option | Meaning |
| --- | --- |
| `--ffmpeg <path>` | Use this `ffmpeg` binary, or the folder that contains it |
| `--profiles-dir <path>` | Profiles folder (default: `$FFUI_PROFILES_DIR`, else the app-data folder) |

## Desktop app

`ffui-app` is a Slint UI over `ffui-core`, in one native binary. A sidebar switches between four screens.

**Queue** (home)
- **Add files** by dropping files or folders on the window, or with *Add files…* / *Add folder…*. A folder adds the video files directly inside it.
- **Each file is probed, planned and started automatically** with the profile chosen under *Profile for new files* (default: *Share — 720p H.264*); *Apply to all* switches every file that hasn't started.
- **Each row shows** a thumbnail, duration, resolution, codec, frame rate, audio and size; the encoder and an estimated output size; labels for HDR, interlaced, remux-only, skipped, kept original, verification problems and every fallback or warning; then progress, speed and ETA.
- **Up to 1 software and 2 hardware encodes run at once** (configurable), each with pause/resume and cancel. *Retry* runs a failed or cancelled file again; ▲/▼ change which waiting file runs next; *Log* opens ffmpeg's output; *Show* opens a finished output in the file manager; *Remove* and *Clear finished* tidy the list.
- **Keyboard:** Space pause/resume, Delete remove, ↑/↓ select, Esc close details.
- **The queue survives restarts.** It is saved to `queue.json`. Files that were waiting or encoding when the app closed start again on the next launch, and their half-written outputs are deleted. A file whose encode was cut off twice by the app closing unexpectedly is marked failed instead, so a file that crashes the app can't loop.

**File detail** (click a row): the result, the plan with its reasons and warnings, the exact FFmpeg command with a *Copy* button (it runs as-is in a terminal), the file's info and every stream. The file's profile, quality and resolution can be changed here until it starts encoding.

**Profiles:** every profile, grouped by Compress / Improve, with a badge saying whether it works on this machine (✅ ready, ⚠️ will fall back, ❌ no usable encoder). *Use for new files*, *Open profiles folder* and *Reload* (after editing the JSON files). The profile editor is M4.

**Capabilities:** the FFmpeg path, version and build flags; a codec × backend table (H.264, HEVC, AV1, VP9 × Software, NVENC, QSV, VAAPI, VideoToolbox, AMF) with each hardware encoder's test result and time; which filters the improvement steps need; a diagnostics report with *Copy*. *Re-detect* runs detection again (e.g. after a driver update); *Choose FFmpeg…* uses another build.

**Settings:** output folder (default: next to each input), file name template, encodes at once, theme (system / light / dark), and About with the Slint attribution. Saved to `settings.json`.

```sh
cargo run --release -p ffui-app
```

Notes:

- **Widget style is chosen at build time:** `cupertino` on macOS, `fluent` on Windows and Linux. To try another style, set `FFUI_SLINT_STYLE` (`fluent`, `cupertino`, `material`) before building.
- **File drops** come from winit's own events, which needs Slint's `unstable-winit-030` feature. Slint's `DropArea` doesn't get files dragged in from the OS. Dropping works on Windows (checked by hand). winit 0.30 has no drag and drop on Wayland, so there you use *Add files…*.
- **If FFmpeg isn't found,** the app still opens, shows how to install it, and *Choose FFmpeg…* on the Capabilities screen points it at a binary.
- **Test hook:** `FFUI_TEST_ADD="a.mp4;some\folder"` (separate paths with `;` on Windows, `:` elsewhere) adds files at startup with default settings, prints each row and the first file's command to stderr when all are finished, and quits. It uses an unsaved queue, so your `queue.json` and `settings.json` are left alone. Add `FFUI_TEST_SNAPSHOT=<dir>` to also save a picture of every screen (raw RGBA; the file name gives the size for `ffmpeg -f rawvideo -pix_fmt rgba -s <w>x<h> -i f.rgba f.png`).

## Installers

Installers are built with [`cargo-packager`](https://github.com/crabnebula-dev/cargo-packager) (`cargo install cargo-packager --locked`), configured in `ffui-app/Cargo.toml`:

```sh
cargo build --release -p ffui-app
cargo packager --release -p ffui-app --formats wix        # Windows: .msi
cargo packager --release -p ffui-app --formats appimage,deb  # Linux
cargo packager --release -p ffui-app --formats dmg        # macOS
```

Build the app first (`cargo build --release -p ffui-app`); installers are written to `target/release/` (`target/<triple>/release/` with `--target`). The GitHub Actions workflow (`.github/workflows/ci.yml`) tests on Windows, macOS and Linux on every push, and builds all installers for `v*` tags (or when run by hand). On macOS it builds a universal binary (x86_64 + arm64); the `.dmg` is signed and notarized when the `APPLE_CERTIFICATE`, `APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY`, `APPLE_ID`, `APPLE_PASSWORD` and `APPLE_TEAM_ID` secrets are set, and unsigned otherwise. On Windows the C runtime is linked statically (`.cargo/config.toml`), so the app needs no Visual C++ redistributable.

## Profiles

A profile is a JSON file (`*.ffprofile.json`). Its main fields:

| Field | What it sets |
| --- | --- |
| `video.codecs` | Target codecs, in order of preference |
| `video.backends` | Encoder backends to try, in order |
| `video.quality` | Quality on a 0–100 scale |
| `limits` | Resolution, fps and bitrate limits |
| `audio` | Audio settings |
| `subtitles` | Subtitle policy |
| `container` | Output container |
| `skipIf`, `discardIfNotSmaller` | When to leave a file alone, or keep the original instead of the output |

See [`profiles/share-720p-h264.ffprofile.json`](profiles/share-720p-h264.ffprofile.json) for a complete example.

Built-in defaults: `share-720p-h264`, `small-720p-hevc`, `smallest-720p-av1` and `screen-recording`. `video.keyframeSec` sets a keyframe interval in seconds (the screen-recording profile uses 10).

Profiles are loaded at runtime:

- **Factory defaults** are compiled into the binary from [`profiles/`](profiles).
- **The profiles folder** is read on every run:
  - Windows: `%APPDATA%\ffui\profiles`
  - macOS: `~/Library/Application Support/ffui/profiles`
  - Linux: `~/.local/share/ffui/profiles`
- **Changing a default:** a file in that folder with the same `id` as a default replaces it, and it shows as *default (modified)*. `reset` deletes the file and restores the factory version.
- **New profiles:** any other `id` adds a new profile. Use a `user.` prefix for these, so a built-in added later doesn't replace them.
- **Invalid files** are skipped with a warning.

```sh
ffui-cli profiles                       # list (add --json for machine output)
ffui-cli profiles show share-720p-h264
ffui-cli profiles new user.tiny --from small-720p-hevc --name "Tiny"
ffui-cli profiles edit share-720p-h264  # copies the default into the folder, prints its path
ffui-cli profiles reset share-720p-h264 # restore a default / delete a user profile
ffui-cli profiles dir
```

`plan` and `run` accept a profile id or a path to a `.ffprofile.json` file.

## Where ffui stores its files

All of these are in the app-data folder (`%APPDATA%\ffui` on Windows):

| Path | Contents |
| --- | --- |
| `capabilities.json` | Detection cache. It's refreshed when the FFmpeg path, version or modification time changes, or after 7 days. |
| `settings.json` | Desktop app settings (output folder, naming, concurrency, theme, chosen FFmpeg) |
| `queue.json` | The desktop app's queue. An unreadable file is renamed to `queue.bad.json` and the app starts with an empty queue. |
| `profiles/` | Modified and user profiles |
| `logs/` | Full FFmpeg output for each job (`<id>.log` for queue jobs). Logs older than 30 days are deleted. |

## Project layout

```
ffui-core/   library: locator, capabilities, diagnostics, probe, resolver, encoders, runner, verify,
             profiles, queue, thumbnail, settings
ffui-cli/    command-line front end (M1 test harness)
ffui-app/    Slint desktop app
  build.rs    compiles ui/*.slint with the per-OS widget style
  ui/         Slint markup, one file per screen
  assets/     app icon
profiles/    factory default profiles (embedded at build time)
SPEC.md      product and technical specification
```

## Testing

```sh
cargo test --workspace                       # unit tests, no FFmpeg needed
cargo test -p ffui-core -- --ignored --test-threads=1   # integration tests against the system FFmpeg
```

The integration tests:

- detect capabilities, including the hardware test encodes
- run a full probe → plan → encode → verify cycle
- check that pause, resume and cancel work
- check that verification reports an output with audio cut short
- run a batch through the queue (unique output names, skip, failure), and check that pause, reorder, cancel, retry and restart after closing work

## Roadmap

| Milestone | Scope |
| --- | --- |
| **M1** (done) | Core and CLI |
| **M2** (done on Windows; macOS/Linux pending a CI run) | Slint desktop app: queue that survives restarts, file details, Profiles, Capabilities and Settings screens, installers |
| **M3** | Improvement profiles: deinterlace, denoise, loudnorm, stabilize, HDR→SDR, black-frame trim, aspect fix, preview |
| **M4** | Profile editor, import and export. v1 ships here |
| **M5** | Auto-update, notifications, tray icon |

See [SPEC.md](SPEC.md#milestones) for details.

## License

Not chosen yet.
