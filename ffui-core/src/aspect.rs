//! Aspect ratio checks from metadata (pure): is the picture shown at the right shape?
//!
//! A video stores pixels at a storage size plus a sample aspect ratio (SAR):
//! displayed ratio = width × SAR / height. When an earlier conversion dropped the SAR,
//! anamorphic footage (DV, HDV, DVCPRO HD) plays squeezed and people look thin and tall.
//! The rules below only read metadata; content can't be judged without the user, which
//! is what the "Looks stretched?" picker is for.

use serde::Serialize;

use crate::probe::VideoInfo;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Check {
    /// Square pixels, nothing suspicious.
    Ok,
    /// Correctly flagged non-square pixels: converted to square pixels when re-encoding.
    Anamorphic,
    /// Probably squeezed (people look thin). `strong` cases are fixed to 16:9 on `auto`.
    SuspectSqueezed,
    /// Probably stretched (people look wide).
    SuspectStretched,
    /// Could be 4:3 or 16:9 (SD sizes without a SAR): the user has to say.
    Ambiguous,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AspectInfo {
    pub check: Check,
    /// Strong enough to fix without asking (`auto` fixes to 16:9).
    pub strong: bool,
    /// Plain-language reason, empty when `Ok`.
    pub reason: String,
    /// SAR as a number (1.0 when missing).
    pub sar: f64,
    /// Ratio the file is displayed at today: width × SAR / height.
    pub shown: f64,
}

/// SD storage sizes that are anamorphic by nature (DV, DVD).
const SD_SIZES: &[(u32, u32)] = &[(720, 480), (704, 480), (720, 576), (704, 576)];
/// HD storage sizes that are anamorphic 16:9 (HDV, DVCPRO HD).
const HD_ANAMORPHIC: &[(u32, u32)] = &[(1440, 1080), (960, 720), (1280, 1080)];

const WIDE: f64 = 16.0 / 9.0;
const STD: f64 = 4.0 / 3.0;

fn near(a: f64, b: f64) -> bool {
    (a / b - 1.0).abs() < 0.03
}

/// `"8:9"` → 0.888…; `None` for missing or malformed values.
pub fn sar_value(sar: Option<&str>) -> Option<f64> {
    let (n, d) = sar?.split_once(':')?;
    let (n, d): (f64, f64) = (n.parse().ok()?, d.parse().ok()?);
    (n > 0.0 && d > 0.0).then_some(n / d)
}

pub fn check(v: &VideoInfo) -> AspectInfo {
    let sar = sar_value(v.sar.as_deref()).unwrap_or(1.0);
    let (w, h) = (v.width, v.height);
    let shown = if h == 0 { 0.0 } else { w as f64 * sar / h as f64 };
    let info = |check, strong, reason: &str| AspectInfo { check, strong, reason: reason.to_string(), sar, shown };
    let square = (sar - 1.0).abs() < 0.01;
    if h == 0 || v.rotation.rem_euclid(180) == 90 {
        return info(Check::Ok, false, "");
    }
    if SD_SIZES.contains(&(w, h)) {
        return if square {
            info(Check::Ambiguous, false, "SD size without an aspect flag: could be 4:3 or 16:9")
        } else {
            info(Check::Anamorphic, false, "")
        };
    }
    if HD_ANAMORPHIC.contains(&(w, h)) {
        return if square {
            info(Check::SuspectSqueezed, true, &format!("{w}×{h} is anamorphic 16:9 but has no aspect flag"))
        } else {
            info(Check::Anamorphic, false, "")
        };
    }
    let stored = w as f64 / h as f64;
    if !square && near(stored, WIDE) && near(shown, STD) {
        return info(Check::SuspectSqueezed, false, "stored as 16:9 but flagged to show as 4:3");
    }
    if !square && near(stored, STD) && near(shown, WIDE) {
        return info(Check::SuspectStretched, false, "stored as 4:3 but flagged to show as 16:9");
    }
    if square { info(Check::Ok, false, "") } else { info(Check::Anamorphic, false, "") }
}

/// Best fraction n/d ≈ x with d ≤ `max_den` (continued fractions).
pub fn fraction(x: f64, max_den: u64) -> (u64, u64) {
    let (mut h0, mut h1, mut k0, mut k1) = (0u64, 1u64, 1u64, 0u64);
    let mut v = x.max(0.0);
    for _ in 0..32 {
        let a = v.floor() as u64;
        let (h2, k2) = (a.saturating_mul(h1).saturating_add(h0), a.saturating_mul(k1).saturating_add(k0));
        if k2 > max_den {
            break;
        }
        (h0, h1, k0, k1) = (h1, h2, k1, k2);
        let frac = v - a as f64;
        if frac < 1e-9 {
            break;
        }
        v = 1.0 / frac;
    }
    if k1 == 0 { (x.round() as u64, 1) } else { (h1, k1) }
}

/// `16:9`-style label for a ratio.
pub fn ratio_label(r: f64) -> String {
    for (n, d) in [(16, 9), (4, 3), (9, 16), (3, 4), (1, 1), (21, 9), (3, 2), (5, 4)] {
        if (r - n as f64 / d as f64).abs() < 0.01 {
            return format!("{n}:{d}");
        }
    }
    format!("{r:.2}:1")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(w: u32, h: u32, sar: Option<&str>) -> VideoInfo {
        VideoInfo { width: w, height: h, sar: sar.map(str::to_string), ..Default::default() }
    }

    #[test]
    fn rules_from_the_spec() {
        assert_eq!(check(&v(1920, 1080, None)).check, Check::Ok);
        assert_eq!(check(&v(1920, 1080, Some("1:1"))).check, Check::Ok);
        let hdv = check(&v(1440, 1080, Some("1:1")));
        assert_eq!((hdv.check, hdv.strong), (Check::SuspectSqueezed, true));
        assert_eq!(check(&v(1440, 1080, Some("4:3"))).check, Check::Anamorphic, "correct HDV");
        assert_eq!(check(&v(720, 480, None)).check, Check::Ambiguous);
        assert_eq!(check(&v(720, 576, Some("16:15"))).check, Check::Anamorphic);
        let squeezed = check(&v(1920, 1080, Some("3:4")));
        assert_eq!((squeezed.check, squeezed.strong), (Check::SuspectSqueezed, false));
        assert_eq!(check(&v(1440, 1080, Some("4:3"))).shown, 16.0 / 9.0);
        assert_eq!(check(&v(640, 480, Some("4:3"))).check, Check::SuspectStretched);
        let mut rotated = v(1440, 1080, None);
        rotated.rotation = 90;
        assert_eq!(check(&rotated).check, Check::Ok, "phone footage is never judged");
    }

    #[test]
    fn fractions_and_labels() {
        assert_eq!(fraction(4.0 / 3.0, 1000), (4, 3));
        assert_eq!(fraction(16.0 / 9.0 * 1080.0 / 1440.0, 1000), (4, 3));
        assert_eq!(fraction(32.0 / 27.0, 1000), (32, 27));
        assert_eq!(fraction(2.0, 1000), (2, 1));
        assert_eq!(ratio_label(16.0 / 9.0), "16:9");
        assert_eq!(ratio_label(2.35), "2.35:1");
        assert_eq!(sar_value(Some("8:9")), Some(8.0 / 9.0));
        assert_eq!(sar_value(Some("0:1")), None);
    }
}
