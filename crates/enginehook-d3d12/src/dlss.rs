//! NVIDIA's DLSS: its core ([`ngx`]), begun once for the process, and what runs
//! on it: the upscaler in place of FSR 4 ([`upscale`]) and frame generation
//! ([`crate::framegen`]).
//!
//! No file of NVIDIA's is part of EngineHook and nothing is downloaded: the core
//! comes with the driver, the models are the user's, in the folder [`FOLDER`]
//! beside the program.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use windows::Win32::Graphics::Direct3D12::ID3D12Device;

pub(crate) mod ngx;
pub mod rr;
pub mod upscale;

pub use ngx::Why;

/// The folder of the models beside the program.
pub const FOLDER: &str = "dlss";
/// The upscaler's model, and frame generation's.
pub const UPSCALES: &str = "nvngx_dlss.dll";
pub const GENERATES: &str = "nvngx_dlssg.dll";
/// Ray reconstruction's model.
pub const DENOISES: &str = "nvngx_dlssd.dll";

/// NGX rejects a second live feature with the same creation parameters. A
/// switch back can therefore reuse a handle still awaiting retirement. All
/// evaluations run in direct queue order, just as on consecutive frames.
pub(crate) struct Features<K, F> {
    current: Option<(K, F)>,
    old: Vec<(u64, K, F)>,
}

impl<K: Eq, F> Default for Features<K, F> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Eq, F> Features<K, F> {
    pub(crate) const fn new() -> Self {
        Self { current: None, old: Vec::new() }
    }

    /// The caller decides when a retired feature's last use is complete.
    pub(crate) fn retired(&mut self, ready: impl Fn(u64) -> bool) -> impl Iterator<Item = F> {
        self.old.extract_if(.., move |(last, _, _)| ready(*last)).map(|(_, _, feature)| feature)
    }

    /// Returns the feature and whether its history must start anew.
    pub(crate) fn select(&mut self, key: K, last: u64, create: impl FnOnce() -> Result<F, u32>) -> Result<(&mut F, bool), u32> {
        let (current, anew) = match self.current.take_if(|(active, _)| *active == key) {
            Some(same) => (same, false),
            None => {
                let next = match self.old.iter().position(|(_, old, _)| *old == key) {
                    Some(at) => self.old.swap_remove(at).2,
                    None => create()?,
                };
                self.leave(last);
                ((key, next), true)
            }
        };
        Ok((&mut self.current.insert(current).1, anew))
    }

    /// Nobody uses the feature any more: it retires with `last`, and comes back
    /// if it is selected before.
    pub(crate) fn leave(&mut self, last: u64) {
        self.old.extend(self.current.take().map(|(key, feature)| (last, key, feature)));
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.current.is_none() && self.old.is_empty()
    }
}

/// The core as the process has it. It must not be called from two threads at
/// once.
pub(crate) struct Core {
    ngx: Mutex<ngx::Ngx>,
    upscales: Result<(), Why>,
    generates: Result<(), Why>,
    denoises: Result<(), Why>,
    /// For the log.
    pub(crate) line: String,
}

static CORE: OnceLock<Result<Core, Why>> = OnceLock::new();

fn beside() -> PathBuf {
    std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)).unwrap_or_default()
}

/// The first caller at boot decides whether to preload the optional frame
/// generation package. Live upscaler changes use the same core.
pub(crate) fn core(device: &ID3D12Device, frame_generation: bool) -> Result<&'static Core, Why> {
    CORE.get_or_init(|| {
        let beside = beside();
        let (ngx, answers, line) = ngx::Ngx::begin(device, &beside, frame_generation)?;
        let there = |file: &str, answer: Result<(), Why>| {
            let model = beside.join(FOLDER).join(file);
            if model.is_file() { answer } else { Err(ngx::why("dlss-no-model", format!("{FOLDER}/{file} is not beside the program"))) }
        };
        let [upscales, generates, denoises] = answers;
        let core = Core {
            ngx: Mutex::new(ngx),
            upscales: there(UPSCALES, upscales),
            generates: there(GENERATES, generates),
            denoises: there(DENOISES, denoises),
            line,
        };
        let said = |answer: &Result<(), Why>| answer.as_ref().map_or_else(|why| format!("no ({}: {})", why.name, why.detail), |()| "yes".to_owned());
        tracing::info!(core = %core.line, upscales = %said(&core.upscales), generates = %said(&core.generates), denoises = %said(&core.denoises), "dlss: NVIDIA's core is begun");
        Ok(core)
    })
    .as_ref()
    .map_err(Clone::clone)
}

/// The core, if somebody began it.
pub(crate) fn begun() -> Option<&'static Core> {
    CORE.get()?.as_ref().ok()
}

impl Core {
    pub(crate) fn lock(&self) -> MutexGuard<'_, ngx::Ngx> {
        self.ngx.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn generates(&self) -> Result<(), Why> {
        self.generates.clone()
    }

    pub(crate) fn denoises(&self) -> Result<(), Why> {
        self.denoises.clone()
    }
}

/// Whether DLSS upscales on `device`, or why not.
pub fn upscales(device: &ID3D12Device, frame_generation: bool) -> Result<(), Why> {
    core(device, frame_generation)?.upscales.clone()
}

/// Whether Ray Reconstruction's denoiser is available on `device`, or why not.
pub fn denoises_available(device: &ID3D12Device, frame_generation: bool) -> Result<(), Why> {
    core(device, frame_generation)?.denoises()
}

#[cfg(test)]
mod tests {
    use super::Features;

    #[test]
    fn switching_back_reuses_the_handle_and_restarts_history() {
        let mut features = Features::new();
        let never = || -> Result<u32, u32> { panic!("duplicate NGX creation") };
        assert_eq!(features.select("A", 0, || Ok(10)), Ok((&mut 10, true)));
        assert_eq!(features.select("A", 1, never), Ok((&mut 10, false)));
        assert_eq!(features.select("B", 2, || Ok(20)), Ok((&mut 20, true)));
        assert_eq!(features.select("A", 3, never), Ok((&mut 10, true)));
        assert_eq!(features.retired(|last| last <= 2).count(), 0);
        assert_eq!(features.retired(|last| last <= 3).collect::<Vec<_>>(), [20]);
        assert_eq!(features.select("B", 4, || Err(7)), Err(7));
        assert_eq!(features.select("A", 5, never), Ok((&mut 10, false)));
    }

    #[test]
    fn a_feature_left_for_another_upscaler_retires_unless_it_is_wanted_before() {
        let mut features = Features::new();
        let never = || -> Result<u32, u32> { panic!("duplicate NGX creation") };
        features.select("A", 0, || Ok(10)).unwrap();
        features.leave(1);
        assert_eq!(features.retired(|last| last < 1).count(), 0);
        assert_eq!(features.select("A", 2, never), Ok((&mut 10, true)), "it was not gone yet");
        features.leave(3);
        features.leave(4);
        assert_eq!(features.retired(|last| last <= 3).collect::<Vec<_>>(), [10], "left once");
        assert!(features.is_empty());
        assert_eq!(features.select("A", 5, || Ok(11)), Ok((&mut 11, true)));
    }
}
