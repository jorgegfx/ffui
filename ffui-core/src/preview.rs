//! Preview + compare: encode a 10-second window with the file's real plan, then decode
//! the source window and the result to small RGBA frames for a before/after wipe.
//!
//! Frames come from ffmpeg as raw RGBA on a pipe (like thumbnails): every frame is
//! scaled to show at its true display ratio, fitted into `WIDTH × HEIGHT` and padded,
//! so source and result line up pixel for pixel in the compare view.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::analysis::Analysis;
use crate::capabilities::Capabilities;
use crate::probe::MediaInfo;
use crate::process::ff_command;
use crate::profiles::Profile;
use crate::resolver::{self, Plan, Window};

pub const WIDTH: u32 = 426;
pub const HEIGHT: u32 = 240;
pub const FPS: u32 = 10;
pub const LEN_SEC: f64 = 10.0;
/// Size of the "Looks stretched?" still (stored pixels, not corrected).
pub const STILL_WIDTH: u32 = 480;
pub const STILL_HEIGHT: u32 = 360;
/// A preview pass may take this long per second of preview (slow filters, software).
const PASS_TIMEOUT: Duration = Duration::from_secs(180);
const DECODE_TIMEOUT: Duration = Duration::from_secs(60);

/// Decoded frames, `width × height` RGBA each.
#[derive(Clone, PartialEq, Eq)]
pub struct Frames {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub frames: Vec<Vec<u8>>,
}

impl std::fmt::Debug for Frames {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Frames({}x{}, {} frames)", self.width, self.height, self.frames.len())
    }
}

#[derive(Debug, Clone)]
pub struct Preview {
    pub plan: Plan,
    pub window: Window,
    pub source: Frames,
    pub result: Frames,
    /// Encoded preview file (in a temp folder; delete with [`Preview::discard`]).
    pub output: PathBuf,
    pub out_size: u64,
}

impl Preview {
    /// Size of the full output extrapolated from the preview (rough: one window).
    pub fn projected_size(&self, out_duration_sec: f64) -> u64 {
        if self.window.len_sec <= 0.0 {
            return 0;
        }
        (self.out_size as f64 * out_duration_sec / self.window.len_sec) as u64
    }

    pub fn discard(&self) {
        if let Some(dir) = self.output.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// The window to preview: 10 s starting 30% in (past intros), or the whole file
/// when it is shorter.
pub fn window_for(duration_sec: f64) -> Window {
    if duration_sec <= LEN_SEC + 1.0 {
        return Window { start_sec: 0.0, len_sec: duration_sec.max(0.1) };
    }
    let start = (duration_sec * 0.3).min(duration_sec - LEN_SEC);
    Window { start_sec: (start * 10.0).round() / 10.0, len_sec: LEN_SEC }
}

/// Filter that shows a frame at its display ratio inside the preview box.
fn fit_filter(w: u32, h: u32, fps: u32) -> String {
    format!(
        "scale=iw*sar:ih,setsar=1,fps={fps},\
         scale={w}:{h}:force_original_aspect_ratio=decrease:flags=bilinear,\
         pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1"
    )
}

/// ffmpeg args that decode `len` seconds from `start` to RGBA frames on stdout.
pub fn frames_args(input: &Path, start: f64, len: f64) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-v", "error", "-nostdin"].map(String::from).to_vec();
    if start > 0.0 {
        a.extend(["-ss".into(), format!("{start:.3}")]);
    }
    a.extend([
        "-i".into(), input.to_string_lossy().into_owned(),
        "-t".into(), format!("{len:.3}"),
        "-map".into(), "0:v:0".into(), "-an".into(), "-sn".into(),
        "-vf".into(), fit_filter(WIDTH, HEIGHT, FPS),
        "-f".into(), "rawvideo".into(), "-pix_fmt".into(), "rgba".into(), "pipe:1".into(),
    ]);
    a
}

/// Split raw RGBA bytes into whole frames (a short last frame is dropped).
pub fn split_frames(bytes: &[u8], width: u32, height: u32) -> Vec<Vec<u8>> {
    let size = (width * height * 4) as usize;
    bytes.chunks_exact(size).map(<[u8]>::to_vec).collect()
}

/// Decode `len` seconds of `input` from `start` into preview frames.
pub async fn decode(ffmpeg: &Path, input: &Path, start: f64, len: f64) -> Result<Frames, String> {
    let child = ff_command(ffmpeg).args(frames_args(input, start, len)).spawn().map_err(|e| e.to_string())?;
    let out = tokio::time::timeout(DECODE_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| "decoding the preview timed out".to_string())?
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(last_line(&out.stderr));
    }
    let frames = split_frames(&out.stdout, WIDTH, HEIGHT);
    if frames.is_empty() {
        return Err("no frames decoded".into());
    }
    Ok(Frames { width: WIDTH, height: HEIGHT, fps: FPS, frames })
}

/// One frame of the stored pixels, squeezed into `STILL_WIDTH × STILL_HEIGHT` without
/// any aspect correction: the picker stretches it to each candidate ratio.
pub async fn still(ffmpeg: &Path, input: &Path, at_sec: f64) -> Option<Frames> {
    let args: Vec<String> = [
        "-hide_banner", "-v", "error", "-nostdin",
        "-ss", &format!("{at_sec:.3}"),
        "-i", &input.to_string_lossy(),
        "-map", "0:v:0", "-frames:v", "1", "-an", "-sn",
        "-vf", &format!("scale={STILL_WIDTH}:{STILL_HEIGHT}:flags=bilinear,setsar=1"),
        "-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1",
    ]
    .map(String::from)
    .to_vec();
    let child = ff_command(ffmpeg).args(args).spawn().ok()?;
    let out = tokio::time::timeout(DECODE_TIMEOUT, child.wait_with_output()).await.ok()?.ok()?;
    let frames = split_frames(&out.stdout, STILL_WIDTH, STILL_HEIGHT);
    (out.status.success() && !frames.is_empty()).then_some(Frames { width: STILL_WIDTH, height: STILL_HEIGHT, fps: 1, frames })
}

fn last_line(stderr: &[u8]) -> String {
    let s = String::from_utf8_lossy(stderr);
    s.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("ffmpeg failed").trim().to_string()
}

/// Encode the preview window with `p` (and analysis `a`), then decode both sides.
pub async fn render(
    ffmpeg: &Path,
    p: &Profile,
    caps: &Capabilities,
    m: &MediaInfo,
    a: &Analysis,
    input: &Path,
) -> Result<Preview, String> {
    let window = window_for(m.duration_sec);
    let dir = std::env::temp_dir().join("ffui-preview").join(format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).map_err(|e| format!("can't create a preview folder: {e}"))?;
    let output = dir.join(format!("preview.{}", p.container.format));
    let input_abs = std::path::absolute(input).unwrap_or_else(|_| input.to_path_buf());
    let result = async {
        let plan = resolver::resolve_with(p, caps, m, a, Some(window), &input_abs, &output).map_err(|e| e.to_string())?;
        for args in plan.all_passes() {
            // No progress pipe needed here; ffmpeg still writes it, so drop it.
            let child = ff_command(ffmpeg).args(args).current_dir(&dir).spawn().map_err(|e| e.to_string())?;
            let out = tokio::time::timeout(PASS_TIMEOUT, child.wait_with_output())
                .await
                .map_err(|_| "the preview took too long".to_string())?
                .map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(format!("preview encode failed: {}", last_line(&out.stderr)));
            }
        }
        let out_size = std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
        let (source, result) = tokio::join!(
            decode(ffmpeg, &input_abs, window.start_sec, window.len_sec),
            decode(ffmpeg, &output, 0.0, window.len_sec),
        );
        Ok(Preview { plan, window, source: source?, result: result?, output: output.clone(), out_size })
    }
    .await;
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_is_ten_seconds_past_the_intro() {
        assert_eq!(window_for(100.0), Window { start_sec: 30.0, len_sec: 10.0 });
        assert_eq!(window_for(20.0), Window { start_sec: 6.0, len_sec: 10.0 });
        assert_eq!(window_for(12.0), Window { start_sec: 2.0, len_sec: 10.0 });
        assert_eq!(window_for(8.0), Window { start_sec: 0.0, len_sec: 8.0 });
    }

    #[test]
    fn frames_are_split_whole() {
        let size = (WIDTH * HEIGHT * 4) as usize;
        assert_eq!(split_frames(&vec![0; size * 3 + 10], WIDTH, HEIGHT).len(), 3);
    }

    #[test]
    fn decode_args_fix_aspect_before_fitting() {
        let a = frames_args(Path::new("x.mp4"), 5.0, 10.0);
        let vf = &a[a.iter().position(|x| x == "-vf").unwrap() + 1];
        assert!(vf.starts_with("scale=iw*sar:ih,setsar=1,fps=10,scale=426:240"), "{vf}");
        assert!(a.iter().position(|x| x == "-ss").unwrap() < a.iter().position(|x| x == "-i").unwrap());
    }
}
