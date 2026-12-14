//! Per-encoder knowledge: the 0–100 quality scale, `speed` presets, rate-control flags
//! and hardware upload/device arguments. The resolver decides *which* encoder; this
//! module decides how to drive it.

/// Software encoder for a profile codec name.
pub fn software_encoder(codec: &str) -> Option<&'static str> {
    match codec {
        "h264" => Some("libx264"),
        "hevc" => Some("libx265"),
        "av1" => Some("libsvtav1"),
        "vp9" => Some("libvpx-vp9"),
        _ => None,
    }
}

/// Backend family of an encoder name: "nvenc", "qsv", "vaapi", "videotoolbox", "amf" or "software".
pub fn family(encoder: &str) -> &str {
    match encoder.rsplit_once('_') {
        Some((_, f @ ("nvenc" | "qsv" | "vaapi" | "videotoolbox" | "amf"))) => f,
        _ => "software",
    }
}

/// Map profile quality (0–100) to the encoder's own scale using the spec's q60/q80
/// anchors, extended linearly. Starting values; calibrate with VMAF in M3.
pub fn quality_value(encoder: &str, quality: u32) -> u32 {
    // (value at q60, value at q80, min, max)
    let (q60, q80, lo, hi) = match (encoder, family(encoder)) {
        ("libx264", _) => (23.0, 19.0, 0.0, 51.0),
        ("libx265", _) => (26.0, 22.0, 0.0, 51.0),
        ("libsvtav1", _) => (35.0, 28.0, 0.0, 63.0),
        ("libvpx-vp9", _) => (33.0, 28.0, 0.0, 63.0), // not in the spec table yet
        (_, "nvenc") => (26.0, 21.0, 0.0, 51.0),
        (_, "qsv") => (25.0, 21.0, 1.0, 51.0),
        (_, "videotoolbox") => (55.0, 70.0, 1.0, 100.0),
        _ => (26.0, 21.0, 0.0, 51.0), // amf, vaapi
    };
    let v: f64 = q60 + (quality as f64 - 60.0) * (q80 - q60) / 20.0;
    v.round().clamp(lo, hi) as u32
}

/// `-preset`-style speed options for `speed` = fast | balanced | small.
pub fn speed_args(encoder: &str, speed: &str) -> Vec<String> {
    let pick = |fast: &'static str, balanced: &'static str, small: &'static str| match speed {
        "fast" => fast,
        "small" => small,
        _ => balanced,
    };
    let (flag, value) = match (encoder, family(encoder)) {
        ("libx264" | "libx265", _) => ("-preset", pick("veryfast", "medium", "slow")),
        ("libsvtav1", _) => ("-preset", pick("10", "8", "6")),
        ("libvpx-vp9", _) => ("-cpu-used", pick("4", "2", "1")),
        (_, "nvenc") => ("-preset", pick("p3", "p5", "p7")),
        (_, "qsv") => ("-preset", pick("veryfast", "medium", "veryslow")),
        (_, "amf") => ("-quality", pick("speed", "balanced", "quality")),
        _ => return Vec::new(), // videotoolbox, vaapi: no speed knob
    };
    vec![flag.into(), value.into()]
}

/// How the video encoder's rate is controlled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rate {
    /// Constant quality on the profile's 0–100 scale.
    Quality(u32),
    /// Average bitrate in kb/s (a file size target). `pass` is 1 or 2 for two-pass
    /// encoding (see [`two_pass`]); `None` for one pass.
    Bitrate { kbps: u64, pass: Option<u8> },
}

/// Software encoders that support two-pass encoding through ffmpeg.
pub fn two_pass(encoder: &str) -> bool {
    matches!(encoder, "libx264" | "libx265" | "libvpx-vp9")
}

/// Stats file prefix for two-pass encoding, relative to the job's work folder.
pub const PASSLOG: &str = "ffui2pass";

/// Codec, speed, rate control and pixel format for the output video stream.
/// `mp4_like` adds the `hvc1` tag Apple players need for HEVC.
pub fn video_args(encoder: &str, quality: u32, speed: &str, ten_bit: bool, mp4_like: bool) -> Vec<String> {
    video_args_rate(encoder, Rate::Quality(quality), speed, ten_bit, mp4_like)
}

pub fn video_args_rate(encoder: &str, rate: Rate, speed: &str, ten_bit: bool, mp4_like: bool) -> Vec<String> {
    let fam = family(encoder);
    let mut a: Vec<String> = vec!["-c:v".into(), encoder.into()];
    if mp4_like && (encoder.starts_with("hevc_") || encoder == "libx265") {
        a.extend(["-tag:v", "hvc1"].map(String::from));
    }
    a.extend(speed_args(encoder, speed));
    match rate {
        Rate::Quality(quality) => quality_rate_args(&mut a, encoder, quality),
        Rate::Bitrate { kbps, pass } => bitrate_args(&mut a, encoder, kbps, pass),
    }
    // QSV and VAAPI take their format from the hwupload filter instead.
    if !matches!(fam, "qsv" | "vaapi") {
        let pix = match (ten_bit, fam) {
            (false, _) => "yuv420p",
            (true, "software") => "yuv420p10le",
            (true, _) => "p010le",
        };
        a.extend(["-pix_fmt".into(), pix.into()]);
    }
    a
}

/// Average-bitrate arguments: `-b:v` with a peak allowance, and the two-pass flags.
fn bitrate_args(a: &mut Vec<String>, encoder: &str, kbps: u64, pass: Option<u8>) {
    let k = |x: u64| format!("{x}k");
    let fam = family(encoder);
    a.extend(["-b:v".into(), k(kbps)]);
    match (encoder, fam) {
        ("libx265", _) => {
            let mut params = "log-level=error".to_string();
            if let Some(n) = pass {
                params.push_str(&format!(":pass={n}:stats={PASSLOG}.log"));
            }
            a.extend(["-x265-params".into(), params]);
        }
        ("libx264" | "libvpx-vp9", _) => {
            if let Some(n) = pass {
                a.extend(["-pass".into(), n.to_string(), "-passlogfile".into(), PASSLOG.into()]);
            }
            if encoder == "libvpx-vp9" {
                a.extend(["-row-mt", "1"].map(String::from));
            }
        }
        (_, "nvenc") => a.extend(["-rc".into(), "vbr".into(), "-maxrate".into(), k(kbps * 3 / 2), "-bufsize".into(), k(kbps * 2)]),
        (_, "vaapi") => a.extend(["-rc_mode".into(), "VBR".into(), "-maxrate".into(), k(kbps * 3 / 2)]),
        (_, "amf") => a.extend(["-rc".into(), "vbr_peak".into(), "-maxrate".into(), k(kbps * 3 / 2)]),
        _ => a.extend(["-maxrate".into(), k(kbps * 3 / 2), "-bufsize".into(), k(kbps * 2)]),
    }
}

fn quality_rate_args(a: &mut Vec<String>, encoder: &str, quality: u32) {
    let q = quality_value(encoder, quality).to_string();
    match (encoder, family(encoder)) {
        ("libx265", _) => a.extend(["-crf".into(), q, "-x265-params".into(), "log-level=error".into()]),
        ("libx264" | "libsvtav1", _) => a.extend(["-crf".into(), q]),
        ("libvpx-vp9", _) => a.extend(["-crf".into(), q, "-b:v".into(), "0".into(), "-row-mt".into(), "1".into()]),
        // -b:v 0: pure constant quality; otherwise NVENC's default 2 Mb/s target caps it.
        (_, "nvenc") => a.extend(["-rc".into(), "vbr".into(), "-cq".into(), q, "-b:v".into(), "0".into()]),
        (_, "qsv") => a.extend(["-global_quality".into(), q]),
        (_, "vaapi") => a.extend(["-rc_mode".into(), "CQP".into(), "-qp".into(), q]),
        (_, "videotoolbox") => a.extend(["-q:v".into(), q]),
        (_, "amf") => {
            a.extend(["-rc".into(), "cqp".into(), "-qp_i".into(), q.clone(), "-qp_p".into(), q.clone()]);
            if encoder == "h264_amf" {
                a.extend(["-qp_b".into(), q]);
            }
        }
        _ => {}
    }
}

/// Arguments that must come before `-i` (hardware device setup).
pub fn input_args(encoder: &str, device: Option<&str>) -> Vec<String> {
    match family(encoder) {
        "qsv" => ["-init_hw_device", "qsv=hw", "-filter_hw_device", "hw"].map(String::from).to_vec(),
        "vaapi" => vec!["-vaapi_device".into(), device.unwrap_or("/dev/dri/renderD128").into()],
        _ => Vec::new(),
    }
}

/// Filter appended at the end of the chain to move frames to the GPU (QSV, VAAPI).
pub fn upload_filter(encoder: &str, ten_bit: bool) -> Option<String> {
    let fmt = if ten_bit { "p010" } else { "nv12" };
    match family(encoder) {
        "qsv" => Some(format!("format={fmt},hwupload=extra_hw_frames=64")),
        "vaapi" => Some(format!("format={fmt},hwupload")),
        _ => None,
    }
}

/// Whether `-maxrate`/`-bufsize` is honored alongside this encoder's quality mode.
/// QSV ICQ, VAAPI CQP and AMF CQP are pure constant-QP modes that ignore it.
pub fn honors_maxrate(encoder: &str) -> bool {
    !matches!(family(encoder), "qsv" | "vaapi" | "amf")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quality_matches_spec_table() {
        for (enc, q60, q80) in [
            ("libx264", 23, 19),
            ("libx265", 26, 22),
            ("libsvtav1", 35, 28),
            ("h264_nvenc", 26, 21),
            ("hevc_qsv", 25, 21),
            ("h264_videotoolbox", 55, 70),
            ("h264_amf", 26, 21),
            ("hevc_vaapi", 26, 21),
        ] {
            assert_eq!(quality_value(enc, 60), q60, "{enc} q60");
            assert_eq!(quality_value(enc, 80), q80, "{enc} q80");
        }
        assert_eq!(quality_value("libx264", 0), 35);
        assert_eq!(quality_value("libx264", 100), 15);
    }

    #[test]
    fn speed_presets_match_spec() {
        assert_eq!(speed_args("libx264", "fast"), ["-preset", "veryfast"]);
        assert_eq!(speed_args("libx265", "small"), ["-preset", "slow"]);
        assert_eq!(speed_args("libsvtav1", "balanced"), ["-preset", "8"]);
        assert_eq!(speed_args("h264_nvenc", "fast"), ["-preset", "p3"]);
        assert_eq!(speed_args("hevc_nvenc", "small"), ["-preset", "p7"]);
        assert!(speed_args("h264_videotoolbox", "fast").is_empty());
    }

    #[test]
    fn family_of_names() {
        assert_eq!(family("h264_nvenc"), "nvenc");
        assert_eq!(family("hevc_videotoolbox"), "videotoolbox");
        assert_eq!(family("libx264"), "software");
        assert_eq!(family("libvpx-vp9"), "software");
        assert_eq!(family("h264_mf"), "software");
    }

    #[test]
    fn nvenc_args_match_spec_example() {
        let a = video_args("h264_nvenc", 60, "balanced", false, true).join(" ");
        assert_eq!(a, "-c:v h264_nvenc -preset p5 -rc vbr -cq 26 -b:v 0 -pix_fmt yuv420p");
        let a = video_args("hevc_nvenc", 80, "balanced", true, true).join(" ");
        assert_eq!(a, "-c:v hevc_nvenc -tag:v hvc1 -preset p5 -rc vbr -cq 21 -b:v 0 -pix_fmt p010le");
    }

    #[test]
    fn hw_specific_args() {
        let a = video_args("h264_qsv", 60, "balanced", false, true).join(" ");
        assert_eq!(a, "-c:v h264_qsv -preset medium -global_quality 25");
        assert_eq!(input_args("h264_qsv", None), ["-init_hw_device", "qsv=hw", "-filter_hw_device", "hw"]);
        assert_eq!(upload_filter("hevc_vaapi", true).as_deref(), Some("format=p010,hwupload"));
        let a = video_args("h264_amf", 60, "small", false, true).join(" ");
        assert_eq!(a, "-c:v h264_amf -quality quality -rc cqp -qp_i 26 -qp_p 26 -qp_b 26 -pix_fmt yuv420p");
        let a = video_args("hevc_videotoolbox", 60, "fast", false, false).join(" ");
        assert_eq!(a, "-c:v hevc_videotoolbox -q:v 55 -pix_fmt yuv420p", "no hvc1 outside mp4/mov");
        assert!(upload_filter("h264_nvenc", false).is_none());
        assert!(!honors_maxrate("h264_qsv"));
        assert!(honors_maxrate("h264_nvenc"));
    }

    #[test]
    fn bitrate_mode_and_two_pass() {
        let a = video_args_rate("libx264", Rate::Bitrate { kbps: 1200, pass: Some(1) }, "balanced", false, true).join(" ");
        assert_eq!(a, "-c:v libx264 -preset medium -b:v 1200k -pass 1 -passlogfile ffui2pass -pix_fmt yuv420p");
        let a = video_args_rate("libx265", Rate::Bitrate { kbps: 800, pass: Some(2) }, "balanced", false, false).join(" ");
        assert!(a.contains("-x265-params log-level=error:pass=2:stats=ffui2pass.log"), "{a}");
        let a = video_args_rate("h264_nvenc", Rate::Bitrate { kbps: 1000, pass: None }, "balanced", false, true).join(" ");
        assert_eq!(a, "-c:v h264_nvenc -preset p5 -b:v 1000k -rc vbr -maxrate 1500k -bufsize 2000k -pix_fmt yuv420p");
        assert!(two_pass("libx264") && !two_pass("libsvtav1") && !two_pass("h264_nvenc"));
    }

    #[test]
    fn software_args() {
        let a = video_args("libx265", 60, "balanced", false, true).join(" ");
        assert_eq!(a, "-c:v libx265 -tag:v hvc1 -preset medium -crf 26 -x265-params log-level=error -pix_fmt yuv420p");
        let a = video_args("libsvtav1", 60, "small", true, false).join(" ");
        assert_eq!(a, "-c:v libsvtav1 -preset 6 -crf 35 -pix_fmt yuv420p10le");
    }
}
