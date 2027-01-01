//! Seam `present/frame-generation`: DLSS frame generation behind the optional
//! `frame_generation` settings key (off by default, next launch).
//!
//! What the backend ([`enginehook_d3d12::framegen`]) needs of the title:
//!
//! - a frame's depth, motion and lens: the title hands them to its FidelityFX
//!   upscaler, so they are taken there ([`upscaled`], from `upscale/fsr4`);
//! - the camera's place and axes, which FidelityFX is not told: read from the
//!   title's own record of the camera the calling thread draws with
//!   ([`install`]'s rows). Read only; no code of the title is changed.
//!
//! - the black bars of a cutscene, which are in the picture and in none of the
//!   above: read where the title keeps them for the thread that draws them.
//!
//! The record is taken only when its near and far distance and its field of
//! view are those the title told the upscaler; else the frame is shown alone.
//!
//! A card, driver or folder without it is no fault: the game runs without, and
//! the log and the menu say why.

mod install;
#[cfg(test)]
mod tests;

use std::ffi::c_void;
use std::sync::OnceLock;

use enginehook_d3d12::framegen::bars::Bars;
use enginehook_d3d12::framegen::camera::Camera;
use enginehook_d3d12::framegen::{self, About};
use enginehook_d3d12::upscale::ffx::{DISPATCH_RESOURCES_AT, DISPATCH_UPSCALE_SIZE, RESOURCE_SIZE};
use enginehook_seam::title_tls;
use windows::Win32::Graphics::Direct3D12::{ID3D12GraphicsCommandList, ID3D12Resource};
use windows::core::Interface;

pub use install::{audit, install};

/// Seam of frame generation.
pub const SEAM: &str = "present/frame-generation";

/// NVIDIA's PCI vendor id.
const NVIDIA: u32 = 0x10DE;
/// The menu's reasons, on the row that is then closed.
const OTHER_CARD: &str = "Only with an NVIDIA RTX graphics card";
const NOT_HERE: &str = "Not available here: the log says why";

/// `FFX_UPSCALE_ENABLE_DISPLAY_RESOLUTION_MOTION_VECTORS`,
/// `..._MOTION_VECTORS_JITTER_CANCELLATION` and `..._DEPTH_INVERTED`.
const MOTION_OF_THE_OUTPUT: u32 = 1 << 1;
const MOTION_WITH_JITTER: u32 = 1 << 2;
const DEPTH_INVERTED: u32 = 1 << 3;
/// `FfxApiResource::state`, and `FFX_API_RESOURCE_STATE_COMPUTE_READ` in it.
const RESOURCE_STATE_AT: usize = 0x28;
const COMPUTE_READ: u32 = 1 << 2;
/// The depth and the motion among the dispatch's resources.
const DEPTH: usize = 1;
const MOTION: usize = 2;

/// Where the title keeps its cameras (absolute), from the verified rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Places {
    /// The record in use, for a thread with none of `mask` in its flags and
    /// for the others: the threads that draw.
    index: [usize; 2],
    table: usize,
    record: usize,
    camera_at: usize,
    perspective_at: usize,
    /// In the thread's TLS block.
    flags_at: usize,
    mask: u32,
    bars: BarsAt,
}

/// Where the title keeps the bars it draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BarsAt {
    /// Whether any are drawn: a byte.
    shown: usize,
    /// Whether those at the top and the bottom are, a byte, and the share of
    /// the height each covers.
    upright: [usize; 2],
    /// The same for the sides.
    across: [usize; 2],
}

impl BarsAt {
    fn behind(self, base: usize) -> BarsAt {
        BarsAt { shown: self.shown + base, upright: self.upright.map(|at| at + base), across: self.across.map(|at| at + base) }
    }

    /// The bars of the frame being drawn.
    ///
    /// # Safety
    /// The places are the title's, in the loaded image.
    unsafe fn read(&self) -> Bars {
        // SAFETY: by contract; the title sets them between two frames.
        let is = |at: usize| unsafe { (at as *const u8).read_volatile() } == 1;
        let share = |[flag, share]: [usize; 2]| {
            // SAFETY: as above.
            if is(self.shown) && is(flag) { unsafe { (share as *const f32).read_volatile() } } else { 0.0 }
        };
        Bars { upright: share(self.upright), across: share(self.across) }
    }
}

static PLACES: OnceLock<Places> = OnceLock::new();

/// Records the title has.
const RECORDS: i32 = 16;

/// Begins it for the device just made, if the setting asks and the card, the
/// driver and the folder have it.
pub fn start(open: &enginehook_d3d12::device::DeviceOpen) {
    if open.adapter().vendor != NVIDIA {
        enginehook_settings::model::set_no_frame_generation(OTHER_CARD);
        return;
    }
    if !enginehook_settings::hub::running().wants_frame_generation() {
        return;
    }
    match framegen::start(open.device()) {
        Ok(()) => {
            enginehook_core::budget::set_fg_margin(true);
            tracing::info!("frame generation: on");
        }
        Err(why) => {
            enginehook_settings::model::set_no_frame_generation(NOT_HERE);
            tracing::warn!(reason = why.name, detail = %why.detail, "frame generation: asked for, not available; the game runs without it");
        }
    }
}

/// The camera the thread with the TLS block `tls` draws with.
///
/// # Safety
/// `places` are the title's, and `tls` is a live TLS block of the title's.
unsafe fn camera(places: &Places, tls: usize) -> Option<Camera> {
    // SAFETY: by contract; the record is one of those the title has.
    unsafe {
        let flags = ((tls + places.flags_at) as *const u32).read_volatile();
        let index = (places.index[usize::from(flags & places.mask != 0)] as *const i32).read_volatile();
        if !(0..RECORDS).contains(&index) {
            return None;
        }
        let record = places.table + index as usize * places.record;
        let axes = ((record + places.camera_at) as *const [[f32; 4]; 4]).read_volatile();
        let [near, far, angle, aspect] = ((record + places.perspective_at) as *const [f32; 4]).read_volatile();
        Some(Camera { axes, near, far, angle, aspect })
    }
}

/// The title's live camera for the calling thread when verified against the
/// upscaler's near/far/fov (read-only; `None` if `install` did not run or the
/// record does not match this dispatch).
pub fn current_camera(facts: &crate::fsr4::decode::DispatchFacts) -> Option<Camera> {
    let tls = title_tls::block();
    let places = PLACES.get().filter(|_| tls != 0)?;
    // SAFETY: the verified read-only places in the loaded image on a title thread.
    let cam = unsafe { camera(places, tls) }?;
    cam.is_of([facts.near, facts.far], facts.fov).then_some(cam)
}

/// One of the dispatch's resources: its pointer and its state.
fn resource(desc: &[u8; DISPATCH_UPSCALE_SIZE], index: usize) -> (usize, u32) {
    let at = DISPATCH_RESOURCES_AT + index * RESOURCE_SIZE;
    let pointer = desc[at..at + 8].try_into().map_or(0, usize::from_le_bytes);
    let state = desc[at + RESOURCE_STATE_AT..at + RESOURCE_STATE_AT + 4].try_into().map_or(0, u32::from_le_bytes);
    (pointer, state)
}

/// The title's upscaler was dispatched on `native` as `desc` says, in a context
/// made with `flags`: the frame's depth and motion are copied for the present.
///
/// # Safety
/// `native` is the title's open native list on the calling title thread, and
/// `desc` a dispatch the SDK took, whose resources are live. The caller has the
/// title's heaps bound again afterwards.
pub unsafe fn upscaled(native: &ID3D12GraphicsCommandList, desc: &[u8; DISPATCH_UPSCALE_SIZE], flags: u32) {
    let facts = crate::fsr4::decode::dispatch_facts(desc);
    let alone = |why: &'static str| {
        enginehook_telemetry::once! {
            tracing::warn!(why, ?facts, flags = format_args!("{flags:#x}"), "frame generation: a frame cannot have a picture before it and is shown alone");
        }
    };
    if flags & MOTION_OF_THE_OUTPUT != 0 {
        return alone("its motion is of the output's size");
    }
    let [(depth, depth_state), (motion, motion_state)] = [DEPTH, MOTION].map(|index| resource(desc, index));
    if depth_state & motion_state & COMPUTE_READ == 0 {
        return alone("its depth or motion is not readable by a compute shader");
    }
    let tls = title_tls::block();
    let Some(places) = PLACES.get().filter(|_| tls != 0) else { return alone("the title's cameras are not known") };
    // SAFETY: the verified rows' places in the loaded image, on a title thread.
    let camera = match unsafe { camera(places, tls) } {
        Some(camera) if camera.is_of([facts.near, facts.far], facts.fov) => camera,
        other => {
            enginehook_telemetry::once! {
                tracing::warn!(camera = ?other, near = facts.near, far = facts.far, fov = facts.fov, "frame generation: the title's camera is not the picture's; the frame is shown alone");
            }
            return;
        }
    };
    let about = About {
        token: enginehook_d3d12::console::device::frame_token(),
        reset: facts.reset,
        render: facts.render.into(),
        jitter: facts.jitter,
        motion_scale: facts.vector_scale,
        motion_with_jitter: flags & MOTION_WITH_JITTER != 0,
        near_is_one: flags & DEPTH_INVERTED != 0,
        camera,
        // SAFETY: the verified rows' places in the loaded image.
        bars: unsafe { places.bars.read() },
    };
    if about.bars != Bars::default() {
        enginehook_telemetry::once! {
            tracing::info!(bars = ?about.bars, "frame generation: the title draws black bars, a made picture keeps them");
        }
    }
    enginehook_telemetry::once! {
        tracing::info!(?about, depth_state = format_args!("{depth_state:#x}"), motion_state = format_args!("{motion_state:#x}"), "frame generation: the first frame it is told of");
    }
    let (depth, motion) = (depth as *mut c_void, motion as *mut c_void);
    // SAFETY: by contract: live resources, borrowed without a reference.
    unsafe {
        if let (Some(depth), Some(motion)) = (ID3D12Resource::from_raw_borrowed(&depth), ID3D12Resource::from_raw_borrowed(&motion)) {
            framegen::capture(native, depth, motion, about);
        }
    }
}
