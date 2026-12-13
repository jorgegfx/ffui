//! Thumbnails: one frame decoded by ffmpeg to raw RGBA on a pipe (no image crates,
//! no temp files). The frame is scaled to fit a fixed box and padded, so its size is
//! always known up front; ffmpeg applies the rotation tag itself.

use std::path::Path;
use std::time::Duration;

use crate::process::ff_command;

pub const WIDTH: u32 = 160;
pub const HEIGHT: u32 = 90;
pub const TIMEOUT: Duration = Duration::from_secs(15);

/// `WIDTH × HEIGHT` RGBA pixels, row by row.
#[derive(Clone, PartialEq, Eq)]
pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl std::fmt::Debug for Thumbnail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Thumbnail({}x{})", self.width, self.height)
    }
}

/// Where to take the frame: 10% in (skips black intros), at most 30 s in.
pub fn pick_time(duration_sec: f64) -> f64 {
    (duration_sec * 0.1).clamp(0.0, 30.0)
}

pub fn args(input: &Path, at_sec: f64) -> Vec<String> {
    let fit = format!(
        "scale={WIDTH}:{HEIGHT}:force_original_aspect_ratio=decrease:flags=bilinear,\
         pad={WIDTH}:{HEIGHT}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1"
    );
    [
        "-hide_banner", "-v", "error", "-nostdin",
        "-ss", &format!("{at_sec:.3}"),
        "-i", &input.to_string_lossy(),
        "-map", "0:v:0", "-frames:v", "1", "-an", "-sn",
        "-vf", &fit,
        "-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1",
    ]
    .map(String::from)
    .to_vec()
}

/// Grab one frame at `at_sec`. `None` if ffmpeg fails, times out or returns a short frame
/// (e.g. seeking past the end).
pub async fn grab(ffmpeg: &Path, input: &Path, at_sec: f64) -> Option<Thumbnail> {
    let child = ff_command(ffmpeg).args(args(input, at_sec)).spawn().ok()?;
    let out = tokio::time::timeout(TIMEOUT, child.wait_with_output()).await.ok()?.ok()?;
    let len = (WIDTH * HEIGHT * 4) as usize;
    if !out.status.success() || out.stdout.len() < len {
        return None;
    }
    let mut rgba = out.stdout;
    rgba.truncate(len);
    Some(Thumbnail { width: WIDTH, height: HEIGHT, rgba })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_is_early_but_not_the_first_frame() {
        assert_eq!(pick_time(10.0), 1.0);
        assert_eq!(pick_time(3600.0), 30.0);
        assert_eq!(pick_time(0.0), 0.0);
    }

    #[test]
    fn args_seek_before_input_and_write_raw_rgba() {
        let a = args(Path::new("in put.mp4"), 1.5);
        let pos = |s: &str| a.iter().position(|x| x == s).unwrap();
        assert!(pos("-ss") < pos("-i"), "fast seek");
        assert_eq!(a[pos("-ss") + 1], "1.500");
        assert_eq!(a[pos("-i") + 1], "in put.mp4");
        assert!(a[pos("-vf") + 1].contains("pad=160:90"));
        assert_eq!(a.last().unwrap(), "pipe:1");
    }
}
