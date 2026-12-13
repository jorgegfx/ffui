//! Views over detected capabilities for the Capabilities screen: the codec × backend
//! matrix, filter availability per improvement step, and a plain-text report to
//! paste into a bug report. Pure functions over `Capabilities`.

use serde::Serialize;

use crate::capabilities::{CODECS, Capabilities, HwStatus};
use crate::encoders;
use crate::locator::Binaries;

/// Matrix columns, in display order.
pub const BACKENDS: [&str; 6] = ["software", "nvenc", "qsv", "vaapi", "videotoolbox", "amf"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CellStatus {
    /// Software encoder present, or hardware encoder passed its trial encode.
    Works,
    /// Listed by the build but the trial encode failed.
    Failed,
    /// Listed but not tested (detection still running, or not testable on this OS).
    Untested,
    /// Not in this FFmpeg build.
    Absent,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Cell {
    pub status: CellStatus,
    pub encoder: Option<String>,
    pub test_ms: Option<u64>,
    pub supports_10bit: Option<bool>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MatrixRow {
    pub codec: String,
    /// One cell per entry of `BACKENDS`.
    pub cells: Vec<Cell>,
}

/// Display name of a codec or backend.
pub fn label(id: &str) -> &str {
    match id {
        "h264" => "H.264",
        "hevc" => "HEVC",
        "av1" => "AV1",
        "vp9" => "VP9",
        "software" => "Software",
        "nvenc" => "NVENC",
        "qsv" => "QSV",
        "vaapi" => "VAAPI",
        "videotoolbox" => "VideoToolbox",
        "amf" => "AMF",
        other => other,
    }
}

pub fn matrix(caps: &Capabilities) -> Vec<MatrixRow> {
    CODECS
        .iter()
        .map(|&codec| MatrixRow {
            codec: codec.to_string(),
            cells: BACKENDS.iter().map(|&b| cell(caps, codec, b)).collect(),
        })
        .collect()
}

fn cell(caps: &Capabilities, codec: &str, backend: &str) -> Cell {
    let absent = Cell { status: CellStatus::Absent, encoder: None, test_ms: None, supports_10bit: None, error: None };
    if backend == "software" {
        return match encoders::software_encoder(codec).filter(|e| caps.has_video_encoder(e)) {
            Some(e) => Cell { status: CellStatus::Works, encoder: Some(e.into()), ..absent },
            None => absent,
        };
    }
    if let Some(h) = caps.hw_encoders.iter().find(|h| h.codec == codec && h.family == backend) {
        let status = match h.status {
            HwStatus::Ok => CellStatus::Works,
            HwStatus::Failed => CellStatus::Failed,
            HwStatus::Untested => CellStatus::Untested,
        };
        return Cell {
            status,
            encoder: Some(h.name.clone()),
            test_ms: h.test_ms,
            supports_10bit: h.supports_10bit,
            error: h.error.clone(),
        };
    }
    // Listed by the build but not a test candidate on this OS (e.g. VAAPI on Windows).
    let name = format!("{codec}_{backend}");
    if caps.has_video_encoder(&name) {
        return Cell {
            status: CellStatus::Untested,
            encoder: Some(name),
            error: Some("not tested on this OS".into()),
            ..absent
        };
    }
    absent
}

/// Filters an improvement step needs (`required`), and the ones it can fall back to.
#[derive(Debug, Clone, Copy)]
pub struct StepFilters {
    pub step: &'static str,
    pub label: &'static str,
    pub required: &'static [&'static str],
    pub fallback: &'static [&'static str],
}

/// Spec steps (M3) and the filters they use.
pub const STEP_FILTERS: &[StepFilters] = &[
    StepFilters { step: "deinterlace", label: "Deinterlace", required: &["bwdif"], fallback: &["yadif"] },
    StepFilters { step: "blacktrim", label: "Black frame trim", required: &["blackdetect", "silencedetect"], fallback: &[] },
    StepFilters { step: "aspect", label: "Aspect fix", required: &["setsar", "scale"], fallback: &[] },
    StepFilters { step: "crop", label: "Crop black bars", required: &["cropdetect", "crop"], fallback: &[] },
    StepFilters { step: "denoise", label: "Denoise", required: &["hqdn3d"], fallback: &[] },
    StepFilters { step: "denoise-strong", label: "Strong denoise", required: &["nlmeans"], fallback: &[] },
    StepFilters {
        step: "stabilize",
        label: "Stabilize",
        required: &["vidstabdetect", "vidstabtransform"],
        fallback: &["deshake"],
    },
    StepFilters { step: "tonemap", label: "HDR → SDR", required: &["zscale", "tonemap"], fallback: &[] },
    StepFilters { step: "enhance", label: "Look enhancement", required: &["normalize", "eq", "cas"], fallback: &[] },
    StepFilters { step: "loudnorm", label: "Loudness normalization", required: &["loudnorm"], fallback: &[] },
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "status")]
pub enum StepStatus {
    Available,
    /// The required filters are missing, but the fallback works.
    Fallback { using: Vec<String>, missing: Vec<String> },
    Missing { missing: Vec<String> },
}

pub fn step_status(caps: &Capabilities, s: &StepFilters) -> StepStatus {
    let missing: Vec<String> = s.required.iter().filter(|f| !caps.has_filter(f)).map(|f| f.to_string()).collect();
    if missing.is_empty() {
        return StepStatus::Available;
    }
    if !s.fallback.is_empty() && s.fallback.iter().all(|f| caps.has_filter(f)) {
        return StepStatus::Fallback { using: s.fallback.iter().map(|f| f.to_string()).collect(), missing };
    }
    StepStatus::Missing { missing }
}

/// Plain-text report: binaries, build flags, the matrix and step filters.
pub fn report(bins: &Binaries, caps: &Capabilities) -> String {
    let mut r = String::new();
    let mut line = |s: String| {
        r.push_str(&s);
        r.push('\n');
    };
    line(format!("ffui {} on {} {}", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH));
    line(format!("ffmpeg  {} ({})", bins.ffmpeg.display(), bins.version));
    line(format!("ffprobe {}", bins.ffprobe.display()));
    if let Some(w) = bins.version_warning() {
        line(format!("warning: {w}"));
    }
    line(format!("detected at {}", caps.detected_at));
    line(format!("hwaccels: {}", caps.hwaccels.join(", ")));
    line(format!("configure: {}", caps.configure_flags.join(" ")));
    line(String::new());
    line("encoders:".into());
    for row in matrix(caps) {
        for (b, c) in BACKENDS.iter().zip(&row.cells) {
            if c.status == CellStatus::Absent {
                continue;
            }
            let mut s = format!("  {:<6} {:<13} {:<20} {:?}", label(&row.codec), label(b), c.encoder.as_deref().unwrap_or(""), c.status);
            if let Some(ms) = c.test_ms {
                s.push_str(&format!(" {ms} ms"));
            }
            if c.supports_10bit == Some(true) {
                s.push_str(" 10-bit");
            }
            if let Some(e) = &c.error {
                s.push_str(&format!(" — {e}"));
            }
            line(s);
        }
    }
    line(String::new());
    line("improvement filters:".into());
    for s in STEP_FILTERS {
        let st = match step_status(caps, s) {
            StepStatus::Available => "available".to_string(),
            StepStatus::Fallback { using, missing } => format!("fallback {} (missing {})", using.join(", "), missing.join(", ")),
            StepStatus::Missing { missing } => format!("missing {}", missing.join(", ")),
        };
        line(format!("  {:<24} {st}", s.label));
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::HwEncoder;

    fn caps() -> Capabilities {
        Capabilities {
            encoders: crate::capabilities::EncoderLists {
                video: ["libx264", "libx265", "h264_nvenc", "hevc_vaapi"].map(String::from).to_vec(),
                ..Default::default()
            },
            filters: ["scale", "setsar", "yadif", "deshake", "loudnorm"].map(String::from).to_vec(),
            hw_encoders: vec![HwEncoder {
                name: "h264_nvenc".into(),
                family: "nvenc".into(),
                codec: "h264".into(),
                status: HwStatus::Ok,
                test_ms: Some(400),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn matrix_cells() {
        let m = matrix(&caps());
        let h264 = &m[0];
        assert_eq!(h264.codec, "h264");
        assert_eq!(h264.cells[0].status, CellStatus::Works, "libx264");
        assert_eq!(h264.cells[1].status, CellStatus::Works, "nvenc tested ok");
        assert_eq!(h264.cells[1].test_ms, Some(400));
        assert_eq!(h264.cells[2].status, CellStatus::Absent, "qsv");
        let hevc = &m[1];
        assert_eq!(hevc.cells[3].status, CellStatus::Untested, "vaapi listed but not a candidate");
        let av1 = &m[2];
        assert!(av1.cells.iter().all(|c| c.status == CellStatus::Absent));
    }

    #[test]
    fn steps_report_fallbacks_and_missing_filters() {
        let c = caps();
        let find = |id: &str| STEP_FILTERS.iter().find(|s| s.step == id).unwrap();
        assert_eq!(step_status(&c, find("loudnorm")), StepStatus::Available);
        assert_eq!(
            step_status(&c, find("deinterlace")),
            StepStatus::Fallback { using: vec!["yadif".into()], missing: vec!["bwdif".into()] }
        );
        assert_eq!(step_status(&c, find("tonemap")), StepStatus::Missing { missing: vec!["zscale".into(), "tonemap".into()] });
    }
}
