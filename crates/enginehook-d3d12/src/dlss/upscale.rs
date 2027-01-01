//! DLSS super resolution on what the title hands its FidelityFX upscaler; at a
//! render scale of 100 % that is DLAA.
//!
//! After Hustler's `upscaler/dlss.rs` (GPL-3.0-or-later), itself after larp.
//!
//! A feature is made for one render size, output size and kind of input. Making
//! one takes about a tenth of a second. The title makes its upscaler anew far
//! more often than those change (every loading screen), so the feature stays
//! until another is wanted.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};

use windows::Win32::Graphics::Direct3D12::{ID3D12GraphicsCommandList, ID3D12Resource};

use super::Features;
use super::ngx::{Ngx, SUPER_RESOLUTION, Words};

/// `ffxCreateContextDescUpscale::flags`, as far as DLSS wants to know them.
const HIGH_DYNAMIC_RANGE: u32 = 1;
const MOTION_OF_THE_OUTPUT: u32 = 1 << 1;
const MOTION_WITH_JITTER: u32 = 1 << 2;
const DEPTH_INVERTED: u32 = 1 << 3;
const AUTO_EXPOSURE: u32 = 1 << 5;

/// The title's own frame history: a list older than this has run.
const FRAMES: u64 = 16;

/// What a feature is made for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct For {
    render: (u32, u32),
    output: (u32, u32),
    flags: u32,
    preset: Option<u32>,
}

/// One picture to upscale, in the title's own words. All read where a compute
/// shader reads, the output where it writes.
pub struct Picture<'a> {
    pub color: &'a ID3D12Resource,
    pub depth: &'a ID3D12Resource,
    pub motion: &'a ID3D12Resource,
    pub exposure: Option<&'a ID3D12Resource>,
    pub output: &'a ID3D12Resource,
    /// The most the title renders in this context, and its output.
    pub max_render: (u32, u32),
    pub max_upscale: (u32, u32),
    pub render: (u32, u32),
    pub jitter: [f32; 2],
    pub motion_scale: [f32; 2],
    pub pre_exposure: f32,
    pub frame_ms: f32,
    pub reset: bool,
    /// The context's create flags.
    pub flags: u32,
    /// The frame's verified title camera, when available (used by Ray Reconstruction).
    pub camera: Option<crate::framegen::camera::Camera>,
}

struct Feature {
    made: usize,
    words: Words,
}

static UPSCALER: Mutex<Features<For, Feature>> = Mutex::new(Features::new());

/// `NVSDK_NGX_DLSS_Feature_Flags` of the title's create flags.
pub(super) fn feature_flags(flags: u32, exposure: bool) -> u32 {
    let is = |what: u32| flags & what != 0;
    [
        (is(HIGH_DYNAMIC_RANGE), 0),
        (!is(MOTION_OF_THE_OUTPUT), 1),
        (is(MOTION_WITH_JITTER), 2),
        (is(DEPTH_INVERTED), 3),
        (is(AUTO_EXPOSURE) || !exposure, 6),
    ]
    .into_iter()
    .map(|(yes, bit)| u32::from(yes) << bit)
    .sum()
}

/// `NVSDK_NGX_PerfQuality_Value` for how much of the output's width is rendered:
/// DLAA, quality, balanced, performance or ultra performance.
pub(super) fn quality(render: u32, output: u32) -> u32 {
    match render as f32 / output.max(1) as f32 {
        part if part >= 0.98 => 5,
        part if part >= 0.65 => 2,
        part if part >= 0.57 => 1,
        part if part >= 0.49 => 0,
        _ => 3,
    }
}

/// A number DLSS may keep in its history: one that is none would spread there.
pub(super) fn sound(value: f32, fine: bool, usual: f32) -> f32 {
    if value.is_finite() && fine { value } else { usual }
}

/// Default DLSS Transformer preset (`NVSDK_NGX_DLSS_Hint_Render_Preset_K` = 11),
/// overridable via `ENGINEHOOK_DLSS_PRESET=A..M` (or `default` to leave DLL default).
const PRESET_K: u32 = 11;

/// Boot-time preset; `None` (`u32::MAX`) leaves the DLL's own default.
static PRESET: AtomicU32 = AtomicU32::new(PRESET_K);

/// Sets the DLSS preset before the upscaler is made; `None` leaves the DLL's
/// own default. An explicitly set `ENGINEHOOK_DLSS_PRESET` still wins.
pub fn set_preset(preset: Option<u32>) {
    PRESET.store(preset.unwrap_or(u32::MAX), Ordering::Release);
}

fn render_preset() -> Option<u32> {
    static ENV: std::sync::LazyLock<Option<Option<u32>>> = std::sync::LazyLock::new(|| {
        std::env::var("ENGINEHOOK_DLSS_PRESET").ok().map(|value| parse_preset(Some(value.as_str())))
    });
    (*ENV).unwrap_or_else(|| match PRESET.load(Ordering::Acquire) {
        u32::MAX => None,
        code => Some(code),
    })
}

#[cfg(test)]
fn preset_with(env: Option<&str>, configured: impl FnOnce() -> Option<u32>) -> Option<u32> {
    match env {
        Some(value) => parse_preset(Some(value)),
        None => configured(),
    }
}

fn parse_preset(value: Option<&str>) -> Option<u32> {
    let Some(raw) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(PRESET_K);
    };
    if raw.eq_ignore_ascii_case("default") || raw.eq_ignore_ascii_case("auto") || raw == "0" {
        return None;
    }
    if let Ok(n) = raw.parse::<u32>()
        && (1..=15).contains(&n)
    {
        return Some(n);
    }
    let b = raw.as_bytes();
    if b.len() == 1 {
        let up = b[0].to_ascii_uppercase();
        if (b'A'..=b'O').contains(&up) {
            return Some(u32::from(up - b'A' + 1));
        }
    }
    Some(PRESET_K)
}

fn preset_label(preset: Option<u32>) -> char {
    match preset {
        Some(n) if (1..=26).contains(&n) => char::from(b'A' + (n as u8) - 1),
        _ => '-',
    }
}

impl Feature {
    fn new(ngx: &Ngx, list: &ID3D12GraphicsCommandList, made_for: For) -> Result<Feature, u32> {
        let words = ngx.words()?;
        for (name, value) in [
            (c"CreationNodeMask", 1),
            (c"VisibilityNodeMask", 1),
            (c"Width", made_for.render.0),
            (c"Height", made_for.render.1),
            (c"OutWidth", made_for.output.0),
            (c"OutHeight", made_for.output.1),
        ] {
            words.number(name, value);
        }
        if let Some(preset) = made_for.preset {
            for name in [
                c"DLSS.Hint.Render.Preset.DLAA",
                c"DLSS.Hint.Render.Preset.Quality",
                c"DLSS.Hint.Render.Preset.Balanced",
                c"DLSS.Hint.Render.Preset.Performance",
                c"DLSS.Hint.Render.Preset.UltraPerformance",
            ] {
                words.number(name, preset);
            }
        }
        for (name, value) in [
            (c"PerfQualityValue", quality(made_for.render.0, made_for.output.0)),
            (c"DLSS.Feature.Create.Flags", made_for.flags),
            (c"DLSS.Enable.Output.Subrects", 0),
            (c"FreeMemOnReleaseFeature", 1),
        ] {
            words.whole(name, value as i32);
        }
        match ngx.make(list, SUPER_RESOLUTION, words) {
            Ok(made) => Ok(Feature { made, words }),
            Err(code) => {
                ngx.end(words);
                Err(code)
            }
        }
    }

    fn tell(&self, picture: &Picture<'_>, anew: bool) {
        let w = self.words;
        w.resource(c"Color", Some(picture.color));
        w.resource(c"Output", Some(picture.output));
        w.resource(c"Depth", Some(picture.depth));
        w.resource(c"MotionVectors", Some(picture.motion));
        w.resource(c"ExposureTexture", picture.exposure);
        let scale = picture.motion_scale.map(|v| sound(v, v != 0.0, 1.0));
        for (name, value) in [
            (c"Jitter.Offset.X", sound(picture.jitter[0], true, 0.0)),
            (c"Jitter.Offset.Y", sound(picture.jitter[1], true, 0.0)),
            (c"MV.Scale.X", scale[0]),
            (c"MV.Scale.Y", scale[1]),
            (c"Sharpness", 0.0),
            (c"DLSS.Pre.Exposure", sound(picture.pre_exposure, picture.pre_exposure > 0.0, 1.0)),
            (c"DLSS.Exposure.Scale", 1.0),
            (c"FrameTimeDeltaInMsec", sound(picture.frame_ms, picture.frame_ms >= 0.0, 16.667)),
        ] {
            w.real(name, value);
        }
        w.whole(c"Reset", anew.into());
        w.number(c"DLSS.Render.Subrect.Dimensions.Width", picture.render.0);
        w.number(c"DLSS.Render.Subrect.Dimensions.Height", picture.render.1);
    }
}

/// Records the upscale of `picture` on the title's open `list`, for the frame
/// `token`. The error is NGX's code.
///
/// # Safety
/// `list` is open on the calling thread, and what `picture` names stays until
/// the card ran it; the caller has the title's own heaps bound again afterwards.
pub unsafe fn run(list: &ID3D12GraphicsCommandList, picture: &Picture<'_>, token: u64) -> Result<(), u32> {
    /// Nobody began the core: `NVSDK_NGX_Result_FAIL_NotInitialized`.
    const NOT_BEGUN: u32 = 0xBAD0_0007;
    let mut upscaler = UPSCALER.lock().unwrap_or_else(PoisonError::into_inner);
    let ngx = super::begun().ok_or(NOT_BEGUN)?.lock();
    for feature in upscaler.retired(|left| token.saturating_sub(left) > FRAMES) {
        // SAFETY: every list it was in is of a frame the title is through with,
        // and it is gone from here.
        unsafe { ngx.release(feature.made) };
        ngx.end(feature.words);
    }
    if super::rr::wanted() && super::rr::try_run(&ngx, list, picture, token) {
        return Ok(());
    }
    let larger = |a: (u32, u32), b: (u32, u32)| (a.0.max(b.0), a.1.max(b.1));
    let made_for = For {
        render: larger(picture.max_render, picture.render),
        output: picture.max_upscale,
        flags: feature_flags(picture.flags, picture.exposure.is_some()),
        preset: render_preset(),
    };
    let (feature, anew) = upscaler.select(made_for, token, || {
        let began = std::time::Instant::now();
        let feature = Feature::new(&ngx, list, made_for)?;
        tracing::info!(?made_for, preset = %preset_label(made_for.preset), ms = began.elapsed().as_millis() as u64, "dlss: the upscaler is made");
        Ok(feature)
    })?;
    feature.tell(picture, anew || picture.reset);
    // SAFETY: by contract; a live feature with its own words.
    unsafe { ngx.run(list, feature.made, feature.words) }
}

/// Gives back what the upscaler holds of the card's memory: the title has another
/// technique now. The next dispatch makes it again.
///
/// # Safety
/// The card is through with every list [`run`] recorded, and none is open.
pub unsafe fn let_go() {
    let mut upscaler = UPSCALER.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(core) = super::begun().filter(|_| !upscaler.is_empty() || super::rr::wanted()) else { return };
    let ngx = core.lock();
    // SAFETY: by this function's contract, the card is through with every list.
    unsafe { super::rr::let_go(&ngx) };
    upscaler.leave(0);
    for feature in upscaler.retired(|_| true) {
        // SAFETY: by contract, and it is gone from here.
        unsafe { ngx.release(feature.made) };
        ngx.end(feature.words);
    }
    tracing::info!("dlss: another upscaler runs, the memory is given back");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_titles_flags_are_told_in_nvidias() {
        // What the title asks in play: HDR, inverted depth, auto exposure.
        assert_eq!(feature_flags(1 | 8 | 0x20, false), 0b100_1011);
        assert_eq!(feature_flags(1 | 8, true), 0b000_1011);
        assert_eq!(feature_flags(MOTION_OF_THE_OUTPUT | MOTION_WITH_JITTER, true), 0b000_0100);
    }

    #[test]
    fn the_mode_follows_the_render_scale() {
        // The settings' five scales of 1920: DLAA, quality twice, balanced, performance.
        assert_eq!([1920, 1478, 1286, 1133, 960].map(|w| quality(w, 1920)), [5, 2, 2, 1, 0]);
        assert_eq!((quality(640, 1920), quality(640, 0)), (3, 5));
    }

    #[test]
    fn a_number_that_is_none_does_not_reach_the_history() {
        assert_eq!((sound(f32::NAN, true, 0.0), sound(f32::INFINITY, true, 1.0), sound(0.25, true, 0.0)), (0.0, 1.0, 0.25));
        assert_eq!(sound(-1.0, false, 16.667), 16.667);
    }

    #[test]
    fn dlss_render_preset_defaults_to_k_and_parses_overrides() {
        assert_eq!(parse_preset(None), Some(PRESET_K));
        assert_eq!(parse_preset(Some("K")), Some(11));
        assert_eq!(parse_preset(Some("j")), Some(10));
        assert_eq!(parse_preset(Some("E")), Some(5));
        assert_eq!(parse_preset(Some("default")), None);
        assert_eq!(preset_label(Some(11)), 'K');
        assert_eq!(preset_with(None, || Some(5)), Some(5));
        assert_eq!(preset_with(Some("k"), || Some(5)), Some(11));
        assert_eq!(preset_with(Some("auto"), || Some(5)), None);
        assert_eq!(preset_with(None, || None), None);
    }
}
