//! DLSS in place of the FidelityFX SDK behind the title's four imports.
//!
//! The title keeps its FidelityFX technique; its descriptions say all DLSS
//! needs. The questions it asks (how many jitter places, which one, how much
//! memory) are answered here as the SDK documents them, for no context of the
//! SDK exists.

use std::ffi::c_void;
use std::sync::{Mutex, PoisonError};

use enginehook_contract::refusal::Refusal;
use enginehook_d3d12::dlss::{self, upscale::Picture};
use enginehook_d3d12::upscale::ffx::{
    CreatePlan, DISPATCH_RESOURCES_AT, DISPATCH_UPSCALE_SIZE, Header, QUERY_GPU_MEMORY, QUERY_JITTER_OFFSET, QUERY_PHASE_COUNT,
    RESOURCE_SIZE,
};
use windows::Win32::Graphics::Direct3D12::{ID3D12Device, ID3D12GraphicsCommandList, ID3D12Resource};
use windows::core::Interface;

use super::decode::{DESC_UNKNOWN, DispatchFacts};

/// The title's context, as long as DLSS answers it: no address the SDK gives.
pub const CONTEXT: usize = 0xD155;

/// What the title asked of the live context.
static LIVE: Mutex<Option<CreatePlan>> = Mutex::new(None);

/// Whether DLSS upscales on `device`; the refusal carries the reason's name,
/// the log its words.
pub fn available(device: &ID3D12Device, frame_generation: bool) -> Result<(), Refusal> {
    dlss::upscales(device, frame_generation).map_err(|why| {
        tracing::warn!(reason = why.name, detail = %why.detail, "dlss: it does not upscale here");
        Refusal::new(why.name)
    })?;
    if let Err(why) = dlss::denoises_available(device, frame_generation) {
        tracing::warn!(reason = why.name, detail = %why.detail, "dlss: Ray Reconstruction denoiser unavailable");
        enginehook_settings::model::set_no_dlss_rr("NVIDIA's DLSS denoiser files are unavailable");
    }
    Ok(())
}

/// A context for `plan`; its feature is made by the first dispatch.
pub fn create(plan: &CreatePlan) {
    *LIVE.lock().unwrap_or_else(PoisonError::into_inner) = Some(*plan);
}

/// The title destroyed its context, at this number of frame ends. A context
/// made before the retirement keeps the features ([`left`]).
static LEFT_AT: Mutex<Option<u64>> = Mutex::new(None);

pub fn destroy(closes: u64) {
    *LIVE.lock().unwrap_or_else(PoisonError::into_inner) = None;
    *LEFT_AT.lock().unwrap_or_else(PoisonError::into_inner) = Some(closes);
}

/// What retirement has to do for DLSS after `closes` frame ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Left {
    Nothing,
    /// A list of the title's may still be open.
    Later,
    /// Its memory can go, once the queue ran what it has.
    Now,
}

pub(super) fn left(closes: u64, quiet: bool) -> Left {
    let live = LIVE.lock().unwrap_or_else(PoisonError::into_inner).is_some();
    let mut left = LEFT_AT.lock().unwrap_or_else(PoisonError::into_inner);
    let answer = judge(live, *left, closes, quiet);
    if answer != Left::Later {
        *left = None;
    }
    answer
}

fn judge(live: bool, left: Option<u64>, closes: u64, quiet: bool) -> Left {
    match left {
        Some(at) if !live => if quiet || closes >= at + 2 { Left::Now } else { Left::Later },
        _ => Left::Nothing,
    }
}

/// The live context's create flags.
pub fn flags() -> u32 {
    LIVE.lock().unwrap_or_else(PoisonError::into_inner).map_or(0, |plan| plan.flags)
}

/// How many jitter places there are before they begin again: the smaller the
/// render size, the more (`ffxQueryDescUpscaleGetJitterPhaseCount`); with Ray
/// Reconstruction at least 32 so the denoiser sees a full Halton cycle.
pub(super) fn phases_for(render: u32, output: u32, rays: bool) -> i32 {
    let count = (8.0 * (output as f32 / render as f32).powi(2)) as i32;
    if rays { count.max(32) } else { count }
}

/// The live phase count for the title's current upscaler.
pub(super) fn phases(render: u32, output: u32) -> i32 {
    phases_for(render, output, enginehook_d3d12::dlss::rr::wanted())
}

/// Halton's sequence: the digits of `n` in `base` behind the point, the last
/// first.
fn halton(mut n: u32, base: u32) -> f32 {
    let (mut digit, mut all) = (1.0f32, 0.0f32);
    while n > 0 {
        digit /= base as f32;
        all += digit * (n % base) as f32;
        n /= base;
    }
    all
}

/// The place for a frame, off the pixel's middle
/// (`ffxQueryDescUpscaleGetJitterOffset`).
pub(super) fn jitter(index: i32, phases: i32) -> [f32; 2] {
    let n = index.rem_euclid(phases) as u32 + 1;
    [halton(n, 2) - 0.5, halton(n, 3) - 0.5]
}

/// Answers one of the title's three questions.
///
/// # Safety
/// `desc` is a complete query of the SDK's layout whose answer pointers are
/// null or writable.
pub unsafe fn query(desc: *const Header) -> Result<(), Refusal> {
    let at = desc.cast::<u8>();
    // SAFETY: by contract: the fields and answers of each query's layout.
    unsafe {
        match (*desc).kind {
            QUERY_PHASE_COUNT => {
                let [render, output] = at.add(0x10).cast::<[u32; 2]>().read_unaligned();
                let to = at.add(0x18).cast::<*mut i32>().read_unaligned();
                if render == 0 || to.is_null() {
                    return Err(DESC_UNKNOWN);
                }
                to.write_unaligned(phases(render, output));
            }
            QUERY_JITTER_OFFSET => {
                let [index, count] = at.add(0x10).cast::<[i32; 2]>().read_unaligned();
                let to = at.add(0x18).cast::<[*mut f32; 2]>().read_unaligned();
                if count <= 0 || to.iter().any(|to| to.is_null()) {
                    return Err(DESC_UNKNOWN);
                }
                to.iter().zip(jitter(index, count)).for_each(|(to, v)| to.write_unaligned(v));
            }
            // Only shown by the title; 0 = not told.
            QUERY_GPU_MEMORY => {
                let to = at.add(0x10).cast::<*mut [u64; 2]>().read_unaligned();
                if to.is_null() {
                    return Err(DESC_UNKNOWN);
                }
                to.write_unaligned([0; 2]);
            }
            _ => return Err(DESC_UNKNOWN),
        }
    }
    Ok(())
}

/// Records the title's dispatch `desc` on its open `native` list. The error is
/// NGX's code.
///
/// # Safety
/// As `enginehook_d3d12::dlss::upscale::run`, for the resources in `desc`.
pub unsafe fn dispatch(native: &ID3D12GraphicsCommandList, desc: &[u8; DISPATCH_UPSCALE_SIZE], facts: &DispatchFacts) -> Result<(), u32> {
    /// `NVSDK_NGX_Result_FAIL_InvalidParameter`.
    const INVALID: u32 = 0xBAD0_0005;
    let plan = LIVE.lock().unwrap_or_else(PoisonError::into_inner).ok_or(INVALID)?;
    let raw: [*mut c_void; 7] = std::array::from_fn(|index| {
        let at = DISPATCH_RESOURCES_AT + index * RESOURCE_SIZE;
        desc[at..at + 8].try_into().map_or(0, usize::from_le_bytes) as *mut c_void
    });
    // SAFETY: by contract, live resources or null, borrowed for the call.
    let [color, depth, motion, exposure, _, _, output] = raw.each_ref().map(|raw| unsafe { ID3D12Resource::from_raw_borrowed(raw) });
    let (Some(color), Some(depth), Some(motion), Some(output)) = (color, depth, motion, output) else { return Err(INVALID) };
    let picture = Picture {
        color,
        depth,
        motion,
        exposure,
        output,
        max_render: plan.max_render,
        max_upscale: plan.max_upscale,
        render: facts.render.into(),
        jitter: facts.jitter,
        motion_scale: facts.vector_scale,
        pre_exposure: facts.pre_exposure,
        frame_ms: facts.frame_time,
        reset: facts.reset,
        flags: plan.flags,
        camera: crate::framegen::current_camera(facts),
    };
    // SAFETY: by contract.
    unsafe { dlss::upscale::run(native, &picture, enginehook_d3d12::console::device::frame_token()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_memory_goes_when_the_title_left_and_stays_for_another_size() {
        // Another upscaler: at once in a reset with a quiet queue, else two
        // frame ends after the title's destroy.
        assert_eq!(judge(false, Some(7), 7, true), Left::Now);
        assert_eq!([7, 8, 9].map(|closes| judge(false, Some(7), closes, false)), [Left::Later, Left::Later, Left::Now]);
        // Another render scale: the title made its next context meanwhile.
        assert_eq!(judge(true, Some(7), 9, true), Left::Nothing);
        assert_eq!(judge(false, None, 9, true), Left::Nothing, "never left");
    }

    #[test]
    fn phase_count_has_a_32_phase_floor_with_ray_reconstruction() {
        assert_eq!(phases_for(1706, 2560, false), 18);
        assert_eq!(phases_for(1706, 2560, true), 32);
        assert_eq!(phases_for(1280, 2560, false), 32);
        assert_eq!(phases_for(1280, 2560, true), 32);
    }
}
