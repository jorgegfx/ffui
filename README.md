# FFmpeg UI (ffui)

A local, profile-driven front end for FFmpeg, written entirely in Rust.

ffui finds out what your FFmpeg build and GPU can actually do and inspects each input with ffprobe. It then turns a profile such as "Share — 720p H.264" into a checked FFmpeg command and runs it with progress, pause and cancel. It always shows the exact command, so you can learn FFmpeg from it instead of having it hidden.

> **Status: M1 done, M2 (desktop app) in progress.** The core library and a command-line tool work on Windows (tested with FFmpeg 9.0 and NVENC). The macOS and Linux code paths exist but have not been built or tested yet. The Slint desktop app (`ffui-app`) is currently a technical spike, not a usable app yet (see [Desktop app](#desktop-app-m2-in-progress)). See [SPEC.md](SPEC.md) for the full design and roadmap.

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

## Desktop app (M2, in progress)

`ffui-app` is a Slint UI over `ffui-core`, in one native binary. For now it's an early version (a spike) that already encodes your files:

- **Add files** by dropping files or folders on the window, or with *Add files…*. A dropped folder adds the video files directly inside it.
- **Each file is probed and planned** with the default profile (*Share — 720p H.264*). Its row shows the plan, or why the file is skipped or failed.
- **Output is written next to the input** as `{name}.share-720p-h264.mp4` (`-1`, `-2`, … if the name is taken). The row shows the output path, and *Show in folder* opens it in the file manager when the encode is done.
- **Files are encoded one at a time**, each with progress, speed, ETA, pause/resume and cancel. Finished files show the size saved and any verification problems.

```sh
cargo run --release -p ffui-app
```

Notes:

- **Widget style is chosen at build time:** `cupertino` on macOS, `fluent` on Windows and Linux. To try another style, set `FFUI_SLINT_STYLE` (`fluent`, `cupertino`, `material`) before building.
- **File drops** come from winit's own events, which needs Slint's `unstable-winit-030` feature. Slint's `DropArea` doesn't get files dragged in from the OS. Dropping works on Windows (checked by hand). winit 0.30 has no drag and drop on Wayland, so there you use *Add files…*.
- **Test hook:** `FFUI_SPIKE_ADD="a.mp4;some\folder"` (separate paths with `;` on Windows, `:` elsewhere) adds files at startup, prints each row to stderr when all are finished, and quits.

The rest of M2 (queue that survives restarts, file details with the command preview, Capabilities and Settings screens, installers) is planned in [SPEC.md](SPEC.md#milestones).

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

Built-in defaults: `share-720p-h264` and `small-720p-hevc`.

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
| `profiles/` | Modified and user profiles |
| `logs/` | Full FFmpeg output for each job. Logs older than 30 days are deleted. |

## Project layout

```
ffui-core/   library: locator, capabilities, probe, resolver, encoders, runner, verify, profiles
ffui-cli/    command-line front end (M1 test harness)
ffui-app/    Slint desktop app (M2, in progress; currently a spike)
  build.rs    compiles ui/*.slint with the per-OS widget style
  ui/         Slint markup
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

## Roadmap

| Milestone | Scope |
| --- | --- |
| **M1** (done) | Core and CLI |
| **M2** (current) | Slint desktop app: queue that survives restarts, file details, Capabilities screen, installers |
| **M3** | Improvement profiles: deinterlace, denoise, loudnorm, stabilize, HDR→SDR, black-frame trim, aspect fix, preview |
| **M4** | Profile editor, import and export. v1 ships here |
| **M5** | Auto-update, notifications, tray icon |

See [SPEC.md](SPEC.md#milestones) for details.

## License

Not chosen yet.
