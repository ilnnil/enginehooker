//! DLSS frame generation: one made picture between every two of the title's.
//!
//! - [`start`] asks NVIDIA's core for it when the device is made, if the setting
//!   asks.
//!   Refused by name on a card, driver or folder without it; the game then runs
//!   as with the setting off.
//! - [`capture`] copies a frame's depth and motion where the title hands them to
//!   its upscaler: only then does the title say how the picture moves, so a
//!   frame nobody upscales (menus, loading screens) is shown alone.
//! - The present lane has a queue of its own then
//!   ([`crate::present::lane`], `apart`): the title's present records what makes
//!   the picture between, and a thread shows both, half a frame apart.
//!
//! The interface is laid over each picture when it is shown, so it does not go
//! through the model.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};

use windows::Win32::Graphics::Direct3D12::{ID3D12Device, ID3D12GraphicsCommandList, ID3D12Resource};

pub mod bars;
pub mod camera;
pub mod capture;
mod model;
pub(crate) mod shrink;

pub use capture::{About, Moved};
pub use model::{For, Pictures};
pub use crate::dlss::Why;

enginehook_telemetry::counters! {
    pub CAPTURED = "frame-generation/captured";
    pub CAPTURE_REFUSED = "frame-generation/capture-refused";
}

/// The model refused so many frames one after the other: none is made any more
/// in this run.
const REFUSES: u32 = 8;

static ON: AtomicBool = AtomicBool::new(false);
static CAPTURE: Mutex<Option<capture::Capture>> = Mutex::new(None);
/// The title has another upscaler: the present gives the model back.
static LEFT: AtomicBool = AtomicBool::new(false);

/// Begins it on `device`, once, before the present lane is made.
pub fn start(device: &ID3D12Device) -> Result<(), Why> {
    crate::dlss::core(device, true)?.generates()?;
    let copies = capture::Capture::new(device).map_err(|error| Why { name: "frame-generation-copies", detail: error.to_string() })?;
    *CAPTURE.lock().unwrap_or_else(PoisonError::into_inner) = Some(copies);
    ON.store(true, Ordering::Release);
    Ok(())
}

/// Whether this run has it.
#[inline]
pub fn on() -> bool {
    ON.load(Ordering::Acquire)
}

/// Copies a frame's `depth` and `motion` on the title's open `list`.
///
/// # Safety
/// As [`capture::Capture::copy`].
pub unsafe fn capture(list: &ID3D12GraphicsCommandList, depth: &ID3D12Resource, motion: &ID3D12Resource, about: About) {
    let mut slot = CAPTURE.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(copies) = slot.as_mut() else { return };
    // SAFETY: by contract.
    match unsafe { copies.copy(list, depth, motion, about) } {
        Ok(()) => {
            LEFT.store(false, Ordering::Relaxed);
            enginehook_telemetry::count!(CAPTURED);
        }
        Err(error) => {
            enginehook_telemetry::count!(CAPTURE_REFUSED);
            enginehook_telemetry::once! {
                tracing::warn!(%error, "frame generation: this frame's depth or motion cannot be copied; it is shown alone");
            }
        }
    }
}

/// A live change leaves the chain on its original queue. Discard captures
/// from the old technique and start fresh when DLSS supplies another one.
pub fn upscaler_changed() {
    if let Some(copies) = CAPTURE.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
        copies.restart();
    }
}

/// Gives back what frame generation holds of the card's memory while another
/// upscaler runs: the copies now, the model with the title's next presents
/// ([`Maker::idle`]). DLSS makes them again.
///
/// # Safety
/// The card is through with every list [`capture`] recorded, and none is open.
pub unsafe fn let_go() {
    if let Some(copies) = CAPTURE.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
        copies.let_go();
        LEFT.store(true, Ordering::Relaxed);
    }
}

/// The copies of the frame `token`, for its present.
pub(crate) fn taken(token: u64) -> Option<Moved> {
    CAPTURE.lock().unwrap_or_else(PoisonError::into_inner).as_mut()?.take(token)
}

/// What the model made of a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Made {
    /// A picture between this frame and the one before.
    Between,
    /// Nothing to show: the model begins anew with this frame.
    Anew,
    /// None, and why.
    None(&'static str),
}

/// The one feature and what it knows of the frame before. Used by the title's
/// present alone.
#[derive(Default)]
pub(crate) struct Maker {
    features: crate::dlss::Features<For, model::Feature>,
    before: Option<camera::Camera>,
    /// What could not be made; not tried again with every frame.
    refused: Option<For>,
    refuses: AtomicU32,
}

impl Maker {
    /// This frame is shown without the model: the next one begins anew.
    pub(crate) fn skip(&mut self) {
        self.before = None;
    }

    /// [`Maker::skip`], and the model goes once another upscaler runs
    /// ([`let_go`]): in a menu it stays. `last` and `through` as in
    /// [`Maker::make`].
    pub(crate) fn idle(&mut self, (last, through): (u64, u64)) {
        self.skip();
        if !LEFT.load(Ordering::Relaxed) || self.features.is_empty() {
            return;
        }
        let Some(core) = crate::dlss::begun() else { return };
        self.features.leave(last);
        for feature in self.features.retired(|until| until <= through) {
            // SAFETY: the card is through with its last list, and it is gone
            // from here.
            unsafe { feature.go(&core.lock()) };
            tracing::info!("frame generation: another upscaler runs, the model is given back");
        }
    }

    /// Records on `list` what makes the picture between the frame before and
    /// `pictures.newest`. `last` is the value of the last list a feature was
    /// used in, `through` the one the card has reached.
    ///
    /// # Safety
    /// `list` is open and runs behind what made the pictures; they stay until
    /// the card ran it, and so does this.
    pub(crate) unsafe fn make(&mut self, list: &ID3D12GraphicsCommandList, made_for: For, pictures: &Pictures<'_>, (last, through): (u64, u64)) -> Made {
        let before = self.before.take();
        let Some(core) = crate::dlss::begun() else { return Made::None("frame generation did not begin") };
        let ngx = core.lock();
        for feature in self.features.retired(|until| until <= through) {
            // SAFETY: the card is through with its last list, and it is gone
            // from here.
            unsafe { feature.go(&ngx) };
        }
        if self.refuses.load(Ordering::Relaxed) >= REFUSES {
            return Made::None("the model refused too many frames");
        }
        if self.refused == Some(made_for) {
            return Made::None("the model cannot be made for this size");
        }
        let selected = self.features.select(made_for, last, || {
            let began = std::time::Instant::now();
            let feature = model::Feature::new(&ngx, list, made_for)?;
            tracing::info!(picture = ?made_for.picture, render = ?made_for.render, format = made_for.format.0, ms = began.elapsed().as_millis() as u64, "frame generation: the model is made");
            Ok(feature)
        });
        let (feature, switched) = match selected {
            Ok(ready) => ready,
            Err(code) => {
                tracing::warn!(?made_for, code = format_args!("{code:#x}"), "frame generation: the model cannot be made for this size");
                self.refused = Some(made_for);
                return Made::None("the model cannot be made for this size");
            }
        };
        let about = &pictures.moved.about;
        let before = history(before, switched, about.reset);
        // SAFETY: by contract.
        if let Err(code) = unsafe { feature.run(&ngx, list, pictures, before.as_ref()) } {
            let refuses = self.refuses.fetch_add(1, Ordering::Relaxed) + 1;
            tracing::warn!(code = format_args!("{code:#x}"), refuses, "frame generation: the model refused a frame");
            if refuses == REFUSES {
                tracing::error!("frame generation: {REFUSES} frames refused one after the other; none is made any more in this run");
            }
            return Made::None("the model refused the frame");
        }
        self.refuses.store(0, Ordering::Relaxed);
        self.before = Some(about.camera);
        if before.is_some() { Made::Between } else { Made::Anew }
    }
}

/// Only consecutive frames evaluated by the same model can be interpolated.
fn history(before: Option<camera::Camera>, switched: bool, reset: bool) -> Option<camera::Camera> {
    before.filter(|_| !switched && !reset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_render_size_switch_at_fixed_output_starts_without_a_previous_frame() {
        let mut features = crate::dlss::Features::new();
        let camera = Some(camera::tests::camera());
        let mut previous = |render, reset| {
            let key = For { picture: (1920, 1080), format: Default::default(), render };
            let (_, switched) = features.select(key, 1, || Ok(())).unwrap();
            history(camera, switched, reset)
        };
        let (a, b) = ((1280, 720), (960, 540));
        assert_eq!(previous(a, false), None);
        assert_eq!(previous(a, false), camera);
        assert_eq!(previous(b, false), None);
        assert_eq!(previous(a, false), None);
        assert_eq!(previous(a, true), None);
        assert_eq!(previous(a, false), camera);
    }
}
