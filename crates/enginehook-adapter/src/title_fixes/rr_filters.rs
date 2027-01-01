//! The RT reflection filter bypass for DLSS Ray Reconstruction.
//!
//! Ray Reconstruction needs the title's screen-space reflection buffers
//! refreshed every frame; these four byte patches turn the spatial filter,
//! bilateral blur, history and opaque SSR paths off. They are applied only
//! when `ENGINEHOOK_DLSS_RR` is on and the image is the one build whose RVAs
//! these are. Every patch is byte-verified before it is written, a mismatch
//! logs a warning and is skipped, and nothing here ever stops boot.
//!
//! The optional full-resolution reflection grid (`0x6b4_d780` and its two
//! neighbours) is off unless `ENGINEHOOK_DLSS_RR_FULL_GRID` is `1`, `on` or
//! `true`.

use enginehook_seam::patch;

/// The one title build these offsets were verified against.
const IMAGE_BLAKE3: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

const HALF_GRID: &[u8] = &[1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0];
const FULL_GRID: &[u8] = &[0; 12];

#[derive(Clone, Copy)]
struct Bypass {
    name: &'static str,
    rva: usize,
    expect: &'static [u8],
    write: &'static [u8],
}

/// The four verified filters, from `darner-game`'s RR patch table.
const FILTERS: [Bypass; 4] = [
    Bypass {
        name: "reflections: spatial filter off",
        rva: 0x15e_b674,
        expect: &[0x0f, 0x97, 0x05, 0xdd, 0x28, 0x56, 0x05],
        write: &[0xc6, 0x05, 0xdd, 0x28, 0x56, 0x05, 0x00],
    },
    Bypass {
        name: "reflections: blur count 0",
        rva: 0x1ee_d726,
        expect: &[0x8b, 0x8d, 0x38, 0x01, 0x00, 0x00],
        write: &[0x31, 0xc9, 0x0f, 0x1f, 0x40, 0x00],
    },
    Bypass {
        name: "reflections: camera cut each frame",
        rva: 0x22_af09,
        expect: &[0x0f, 0x84, 0x03, 0x01, 0x00, 0x00],
        write: &[0x66, 0x0f, 0x1f, 0x44, 0x00, 0x00],
    },
    Bypass {
        name: "opaque reflections without screen-space tracing",
        rva: 0x359_2879,
        expect: &[0x0f, 0x93, 0xc0],
        write: &[0xb0, 0x00, 0x90],
    },
];

/// Off unless asked for: full-resolution reflection trace, three sites.
const FULL_GRID_BYPASSES: [Bypass; 3] = [
    Bypass { name: "full-resolution reflection trace", rva: 0x6b4_d780, expect: HALF_GRID, write: FULL_GRID },
    Bypass { name: "full-resolution reflection trace", rva: 0x6b4_d880, expect: HALF_GRID, write: FULL_GRID },
    Bypass { name: "full-resolution reflection trace", rva: 0x6b4_d980, expect: HALF_GRID, write: FULL_GRID },
];

/// Local lights' RT shadow denoisers: never part of this bypass.
#[cfg(test)]
const KEPT_SHADOW_DENOISERS: [usize; 2] = [0x142_8187, 0x142_81d4];

fn full_grid_in(value: Option<&str>) -> bool {
    value.map(str::trim).is_some_and(|v| v.eq_ignore_ascii_case("1") || v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true"))
}

/// The effective reflections mode: the setting, with truthy
/// `ENGINEHOOK_DLSS_RR_RAW` / `ENGINEHOOK_DLSS_RR_FULL_GRID` overriding it.
fn mode_for(
    configured: enginehook_settings::model::DlssRrReflections,
    raw_env: Option<&str>,
    full_env: Option<&str>,
) -> enginehook_settings::model::DlssRrReflections {
    use enginehook_settings::model::DlssRrReflections::{Raw, RawFull};
    match (full_grid_in(raw_env), full_grid_in(full_env)) {
        (true, true) => RawFull,
        (true, false) => Raw,
        (false, true) => RawFull,
        (false, false) => configured,
    }
}

/// Applies the bypass when RR is wanted and the image hash matches. Fail-soft:
/// every failure is a warning, never a refusal.
pub(super) fn install(image_base: usize, image_hash: &str) {
    if !enginehook_d3d12::dlss::rr::wanted() {
        return;
    }
    if !image_hash.eq_ignore_ascii_case(IMAGE_BLAKE3) {
        return;
    }
    use enginehook_settings::model::DlssRrReflections;
    let mode = mode_for(
        enginehook_settings::hub::settings().dlss_rr_reflections,
        std::env::var("ENGINEHOOK_DLSS_RR_RAW").ok().as_deref(),
        std::env::var("ENGINEHOOK_DLSS_RR_FULL_GRID").ok().as_deref(),
    );
    if mode == DlssRrReflections::Filtered {
        enginehook_d3d12::dlss::rr::set_raw_full(false);
        tracing::info!("title-fixes: RR reflections=filtered (keeping engine reflection filters)");
        return;
    }
    let full_grid = mode == DlssRrReflections::RawFull;
    let extra = FULL_GRID_BYPASSES.iter().filter(|_| full_grid);
    let mut all_ok = true;
    for bypass in FILTERS.iter().chain(extra) {
        let at = image_base + bypass.rva;
        // SAFETY: the verified title image is mapped at boot before code runs;
        // `patch` itself compares the expected bytes and refuses on mismatch.
        match unsafe { patch(at, bypass.expect, bypass.write) } {
            Ok(()) => {
                tracing::info!(name = bypass.name, rva = format_args!("{:#x}", bypass.rva), "title-fixes: RR filter bypass applied")
            }
            Err(error) => {
                all_ok = false;
                tracing::warn!(
                    name = bypass.name,
                    rva = format_args!("{:#x}", bypass.rva),
                    %error,
                    "title-fixes: RR filter bypass skipped"
                );
            }
        }
    }
    enginehook_d3d12::dlss::rr::set_raw_full(full_grid && all_ok);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_four_bypasses_have_matching_expected_and_written_lengths() {
        assert_eq!(FILTERS.len(), 4);
        for bypass in FILTERS.iter().chain(FULL_GRID_BYPASSES.iter()) {
            assert!(!bypass.expect.is_empty(), "{}", bypass.name);
            assert_eq!(bypass.expect.len(), bypass.write.len(), "{}", bypass.name);
            assert_ne!(bypass.expect, bypass.write, "{}", bypass.name);
        }
        let half: &[u8] = &[1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0];
        assert_eq!(HALF_GRID, half);
        assert_eq!(FULL_GRID, &[0u8; 12]);
        assert!(FULL_GRID_BYPASSES.iter().all(|b| b.expect == HALF_GRID && b.write == FULL_GRID));
    }

    #[test]
    fn local_lights_shadow_denoisers_are_untouched() {
        for kept in KEPT_SHADOW_DENOISERS {
            for bypass in FILTERS.iter().chain(FULL_GRID_BYPASSES.iter()) {
                let end = bypass.rva + bypass.expect.len();
                assert!(kept < bypass.rva || kept >= end, "{} touches {kept:#x}", bypass.name);
            }
        }
    }

    #[test]
    fn full_resolution_reflection_trace_is_opt_in() {
        assert!(full_grid_in(Some("1")));
        assert!(full_grid_in(Some("on")));
        assert!(full_grid_in(Some("TRUE")));
        for off in [None, Some(""), Some("0"), Some("off"), Some("false"), Some("2")] {
            assert!(!full_grid_in(off), "{off:?}");
        }
    }

    #[test]
    fn reflections_mode_follows_setting_then_env_overrides() {
        use enginehook_settings::model::DlssRrReflections::{Filtered, Raw, RawFull};
        assert_eq!(mode_for(Filtered, None, None), Filtered);
        assert_eq!(mode_for(Raw, None, None), Raw);
        assert_eq!(mode_for(RawFull, None, None), RawFull);
        assert_eq!(mode_for(Filtered, Some("1"), None), Raw);
        assert_eq!(mode_for(Filtered, None, Some("on")), RawFull);
        assert_eq!(mode_for(Filtered, Some("on"), Some("1")), RawFull);
        assert_eq!(mode_for(RawFull, Some("0"), Some("off")), RawFull);
        assert_eq!(mode_for(Filtered, Some("0"), Some("false")), Filtered);
    }
}
