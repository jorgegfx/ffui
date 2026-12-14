//! Improvement steps: their ids, modes and typed parameters.
//!
//! A profile lists steps as `{ "id": "denoise", "mode": "auto" | "on" | "off", "params": {} }`.
//! Parameters are kept as JSON in the profile (so unknown future steps round-trip) and
//! read through the typed structs here; `validate` rejects unknown ids, unknown
//! parameters and out-of-range values when a profile loads.
//!
//! Modes: `off` never runs the step; `on` always runs it; `auto` runs it when its rule
//! fires on the file's analysis (deinterlace, black trim, aspect, crop, tonemap, look,
//! loudnorm). Steps without a rule (denoise, stabilize, upscale) treat `auto` as `on`.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Step ids, in the order the filter graph applies them (black trim is an input/output
/// option and loudnorm an audio filter, so their position here is only for display).
pub const IDS: &[&str] = &[
    "deinterlace", "blacktrim", "aspect", "crop", "denoise", "stabilize", "tonemap", "enhance", "upscale", "loudnorm",
];

/// Display name of a step id.
pub fn label(id: &str) -> &'static str {
    match id {
        "deinterlace" => "Deinterlace",
        "blacktrim" => "Black frame trim",
        "aspect" => "Aspect fix",
        "crop" => "Crop black bars",
        "denoise" => "Denoise",
        "stabilize" => "Stabilize",
        "tonemap" => "HDR → SDR",
        "enhance" => "Look enhancement",
        "upscale" => "Upscale",
        "loudnorm" => "Loudness normalization",
        _ => "Unknown step",
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Auto,
    On,
    Off,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Auto => "auto",
            Mode::On => "on",
            Mode::Off => "off",
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            "auto" => Some(Mode::Auto),
            "on" => Some(Mode::On),
            "off" => Some(Mode::Off),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Step {
    pub id: String,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub params: Map<String, Value>,
}

impl Step {
    pub fn new(id: &str, mode: Mode) -> Step {
        Step { id: id.into(), mode, params: Map::new() }
    }

    /// The step's parameters as their typed struct (defaults for missing fields).
    pub fn params<T: DeserializeOwned + Default>(&self) -> Result<T, String> {
        if self.params.is_empty() {
            return Ok(T::default());
        }
        serde_json::from_value(Value::Object(self.params.clone())).map_err(|e| format!("steps.{}.params: {e}", self.id))
    }
}

// ---------------------------------------------------------------------------
// Typed parameters
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct DenoiseParams {
    /// `light` | `medium` | `strong` (strong uses `nlmeans`: slow).
    pub strength: String,
}

impl Default for DenoiseParams {
    fn default() -> Self {
        DenoiseParams { strength: "medium".into() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct AspectParams {
    /// `auto` (detect from metadata) | `4:3` | `16:9` | any `W:H`.
    pub target_dar: String,
    /// `auto` (re-encode when the plan re-encodes anyway, else metadata only) |
    /// `reencode` | `metadata`.
    pub method: String,
    /// `none` | `crop-to:W:H` | `pad-to:W:H` (centered, after scaling).
    pub frame: String,
}

impl Default for AspectParams {
    fn default() -> Self {
        AspectParams { target_dar: "auto".into(), method: "auto".into(), frame: "none".into() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct StabilizeParams {
    /// Frames used to smooth the camera path (vidstabtransform `smoothing`).
    pub smoothing: u32,
    /// How shaky the video is, 1–10 (vidstabdetect `shakiness`).
    pub shakiness: u32,
}

impl Default for StabilizeParams {
    fn default() -> Self {
        StabilizeParams { smoothing: 10, shakiness: 5 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct TonemapParams {
    /// `hable` | `mobius` | `reinhard`.
    pub algorithm: String,
}

impl Default for TonemapParams {
    fn default() -> Self {
        TonemapParams { algorithm: "hable".into() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct EnhanceParams {
    /// `auto`: stretch levels when the picture is flat or dark; `off`.
    pub levels: String,
    /// Manual `eq` adjustments, applied as given (1.0 / 0.0 = unchanged).
    pub contrast: f64,
    pub brightness: f64,
    pub gamma: f64,
    /// `None` = automatic (1.1–1.25 when the picture is dull).
    pub saturation: Option<f64>,
    /// `cas` strength after scaling; `None` = automatic (0.3), 0 = off.
    pub sharpen: Option<f64>,
}

impl Default for EnhanceParams {
    fn default() -> Self {
        EnhanceParams { levels: "auto".into(), contrast: 1.0, brightness: 0.0, gamma: 1.0, saturation: None, sharpen: None }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct LoudnormParams {
    /// Target integrated loudness (LUFS).
    pub i: f64,
    /// Target true peak (dBTP).
    pub tp: f64,
    /// Target loudness range (LU).
    pub lra: f64,
}

impl Default for LoudnormParams {
    fn default() -> Self {
        LoudnormParams { i: -16.0, tp: -1.5, lra: 11.0 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct UpscaleParams {
    /// Scale factor, 1–4.
    pub factor: f64,
    /// Never make the short side larger than this.
    pub max_short_side: Option<u32>,
}

impl Default for UpscaleParams {
    fn default() -> Self {
        UpscaleParams { factor: 2.0, max_short_side: Some(2160) }
    }
}

/// Steps with no parameters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoParams {}

// ---------------------------------------------------------------------------
// Validation and helpers
// ---------------------------------------------------------------------------

/// `"16:9"` → 16/9. `None` for `auto`, empty or malformed values.
pub fn parse_ratio(s: &str) -> Option<f64> {
    let (w, h) = s.split_once(':').or_else(|| s.split_once('/'))?;
    let (w, h): (f64, f64) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    (w > 0.0 && h > 0.0 && (w / h).is_finite()).then_some(w / h)
}

/// `crop-to:9:16` → ("crop", 9/16).
pub fn parse_frame(s: &str) -> Option<(&'static str, f64)> {
    if let Some(r) = s.strip_prefix("crop-to:") {
        return parse_ratio(r).map(|r| ("crop", r));
    }
    if let Some(r) = s.strip_prefix("pad-to:") {
        return parse_ratio(r).map(|r| ("pad", r));
    }
    None
}

/// Check one profile's steps: known ids, no duplicates, valid parameters.
pub fn validate(steps: &[Step]) -> Result<(), String> {
    let mut seen = Vec::new();
    for s in steps {
        if !IDS.contains(&s.id.as_str()) {
            return Err(format!("unknown step '{}' (known: {})", s.id, IDS.join(", ")));
        }
        if seen.contains(&s.id.as_str()) {
            return Err(format!("step '{}' is listed twice", s.id));
        }
        seen.push(s.id.as_str());
        let bad = |m: String| Err(format!("steps.{}: {m}", s.id));
        match s.id.as_str() {
            "denoise" => {
                let p: DenoiseParams = s.params()?;
                if !["light", "medium", "strong"].contains(&p.strength.as_str()) {
                    return bad("strength must be light, medium or strong".into());
                }
            }
            "aspect" => {
                let p: AspectParams = s.params()?;
                if p.target_dar != "auto" && parse_ratio(&p.target_dar).is_none_or(|r| !(0.2..=5.0).contains(&r)) {
                    return bad(format!("targetDar '{}' must be auto or W:H", p.target_dar));
                }
                if !["auto", "reencode", "metadata"].contains(&p.method.as_str()) {
                    return bad("method must be auto, reencode or metadata".into());
                }
                if p.frame != "none" && parse_frame(&p.frame).is_none() {
                    return bad(format!("frame '{}' must be none, crop-to:W:H or pad-to:W:H", p.frame));
                }
            }
            "stabilize" => {
                let p: StabilizeParams = s.params()?;
                if !(1..=10).contains(&p.shakiness) || !(1..=300).contains(&p.smoothing) {
                    return bad("shakiness must be 1–10 and smoothing 1–300".into());
                }
            }
            "tonemap" => {
                let p: TonemapParams = s.params()?;
                if !["hable", "mobius", "reinhard"].contains(&p.algorithm.as_str()) {
                    return bad("algorithm must be hable, mobius or reinhard".into());
                }
            }
            "enhance" => {
                let p: EnhanceParams = s.params()?;
                if !["auto", "off"].contains(&p.levels.as_str()) {
                    return bad("levels must be auto or off".into());
                }
                let ok = (0.5..=2.0).contains(&p.contrast)
                    && (-0.5..=0.5).contains(&p.brightness)
                    && (0.5..=2.0).contains(&p.gamma)
                    && p.saturation.is_none_or(|x| (0.0..=3.0).contains(&x))
                    && p.sharpen.is_none_or(|x| (0.0..=1.0).contains(&x));
                if !ok {
                    return bad("contrast/gamma 0.5–2, brightness -0.5–0.5, saturation 0–3, sharpen 0–1".into());
                }
            }
            "loudnorm" => {
                let p: LoudnormParams = s.params()?;
                if !(-70.0..=-5.0).contains(&p.i) || !(-9.0..=0.0).contains(&p.tp) || !(1.0..=50.0).contains(&p.lra) {
                    return bad("i must be -70 to -5, tp -9 to 0, lra 1 to 50".into());
                }
            }
            "upscale" => {
                let p: UpscaleParams = s.params()?;
                if !(1.0..=4.0).contains(&p.factor) {
                    return bad("factor must be 1–4".into());
                }
            }
            _ => {
                s.params::<NoParams>()?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(json: &str) -> Step {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn modes_and_params_parse_with_defaults() {
        let s = step(r#"{ "id": "denoise" }"#);
        assert_eq!(s.mode, Mode::Auto);
        assert_eq!(s.params::<DenoiseParams>().unwrap().strength, "medium");
        let s = step(r#"{ "id": "aspect", "mode": "on", "params": { "targetDar": "4:3" } }"#);
        let p: AspectParams = s.params().unwrap();
        assert_eq!((p.target_dar.as_str(), p.method.as_str()), ("4:3", "auto"));
        assert!(validate(&[s]).is_ok());
    }

    #[test]
    fn validation_rejects_mistakes() {
        assert!(validate(&[step(r#"{ "id": "sharpen" }"#)]).unwrap_err().contains("unknown step"));
        assert!(validate(&[step(r#"{ "id": "crop" }"#), step(r#"{ "id": "crop" }"#)]).unwrap_err().contains("twice"));
        assert!(validate(&[step(r#"{ "id": "denoise", "params": { "strenght": "light" } }"#)]).is_err(), "typo");
        assert!(validate(&[step(r#"{ "id": "denoise", "params": { "strength": "max" } }"#)]).is_err());
        assert!(validate(&[step(r#"{ "id": "aspect", "params": { "targetDar": "wide" } }"#)]).is_err());
        assert!(validate(&[step(r#"{ "id": "aspect", "params": { "frame": "pad-to:9:16" } }"#)]).is_ok());
        assert!(validate(&[step(r#"{ "id": "loudnorm", "params": { "i": 3 } }"#)]).is_err());
        assert!(serde_json::from_str::<Step>(r#"{ "id": "crop", "mode": "sometimes" }"#).is_err());
    }

    #[test]
    fn ratios() {
        assert_eq!(parse_ratio("16:9"), Some(16.0 / 9.0));
        assert_eq!(parse_ratio("4/3"), Some(4.0 / 3.0));
        assert_eq!(parse_ratio("auto"), None);
        assert_eq!(parse_ratio("0:1"), None);
        assert_eq!(parse_frame("crop-to:9:16"), Some(("crop", 9.0 / 16.0)));
        assert_eq!(parse_frame("none"), None);
    }
}
