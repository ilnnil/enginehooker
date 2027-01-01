//! NVIDIA's NGX as far as DLSS needs it: its core, which comes with the driver,
//! found, begun and asked what the card can do. The models the core loads out of
//! the folder it is told.
//!
//! After Hustler's `upscaler/ngx.rs` (GPL-3.0-or-later), itself after larp. No
//! file of NVIDIA's is part of EngineHook, and nothing is downloaded.
//!
//! **RTX 20 and 30.** NVIDIA offers frame generation for RTX 40 and newer. The user can
//! put the package of github.com/sdli1995/dlssg_for_sm86 beside the program
//! (`dlss-int8/dlssg_sm86.dll` with its folder). When frame generation is
//! requested, the package loads before the core.

use std::ffi::{CStr, c_void};
use std::path::{Path, PathBuf};
use std::ptr::null_mut;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D12::{ID3D12Device, ID3D12GraphicsCommandList, ID3D12Resource};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::core::{HSTRING, Interface, PCSTR};

/// The package for RTX 20 and 30 beside the program (genuine `version.dll` from
/// `dlssg-release-0.4.x` preferred; falls back to legacy `dlssg_sm86.dll`).
pub const OLDER_CARDS: &str = "dlss-int8/version.dll";
const OLDER_CARDS_ALT: &str = "dlss-int8/dlssg_sm86.dll";
const OLDER_CARDS_DIR: &str = "dlss-int8/dlssg_sm86";

/// `NVSDK_NGX_Feature_SuperSampling` and `..._FrameGeneration`.
pub(crate) const SUPER_RESOLUTION: i32 = 1;
pub(crate) const FRAME_GENERATION: i32 = 11;
pub(crate) const RAY_RECONSTRUCTION: i32 = 13;
/// `NVSDK_NGX_Version_API`.
const API: u32 = 0x15;

/// Why there is no DLSS: a name for the log, and what was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Why {
    pub name: &'static str,
    pub detail: String,
}

pub(super) fn why(name: &'static str, detail: impl Into<String>) -> Why {
    Why { name, detail: detail.into() }
}

/// `NVSDK_NGX_SUCCEED`.
fn well(result: u32) -> bool {
    result & 0xFFF0_0000 != 0xBAD0_0000
}

type Begin = unsafe extern "C" fn(*const i8, i32, *const i8, *const u16, *mut c_void, u32, *const Info) -> u32;
type NewWords = unsafe extern "C" fn(*mut *mut Object) -> u32;
type EndWords = unsafe extern "C" fn(*mut Object) -> u32;
type Make = unsafe extern "C" fn(*mut c_void, i32, *mut Object, *mut *mut c_void) -> u32;
type Run = unsafe extern "C" fn(*mut c_void, *const c_void, *const Object, *const c_void) -> u32;
type Release = unsafe extern "C" fn(*mut c_void) -> u32;

/// `NVSDK_NGX_FeatureCommonInfo`.
#[repr(C)]
struct Info {
    folders: *const *const u16,
    count: u32,
    internal: *mut c_void,
    says: usize,
    level: u32,
    only_there: bool,
}

/// `NVSDK_NGX_Parameter`: a C++ object, its table of functions first.
#[repr(C)]
struct Object {
    table: *const usize,
}

/// Where the functions of each kind of value are in that table. The header
/// declares eight `Set`, then eight `Get`; Microsoft's compiler lays functions
/// of one name out from the last to the first, others as declared. Which of
/// them made the core is tried at the start ([`Ngx::order`]).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Order {
    set_u32: usize,
    set_i32: usize,
    set_f32: usize,
    set_resource: usize,
    set_place: usize,
    get_u32: usize,
    get_i32: usize,
    get_f32: usize,
}

const ORDERS: [Order; 2] = [
    Order { set_u32: 4, set_i32: 3, set_f32: 6, set_resource: 1, set_place: 0, get_u32: 12, get_i32: 11, get_f32: 14 },
    Order { set_u32: 3, set_i32: 4, set_f32: 1, set_resource: 6, set_place: 7, get_u32: 11, get_i32: 12, get_f32: 9 },
];

/// What the core is told of a picture: names with a value each.
#[derive(Clone, Copy)]
pub(crate) struct Words {
    object: *mut Object,
    order: Order,
}

// SAFETY: the core's object, used only by whoever holds the core's lock.
unsafe impl Send for Words {}

impl Words {
    fn function(self, n: usize) -> usize {
        // SAFETY: a live object of the core's; every index is inside its table.
        unsafe { (*self.object).table.add(n).read() }
    }

    fn set<T>(self, n: usize, name: &CStr, value: T) {
        // SAFETY: the function of this kind of value ([`Order`]) on a live
        // object, with a terminated name.
        unsafe {
            let set: unsafe extern "C" fn(*mut Object, *const i8, T) = std::mem::transmute(self.function(n));
            set(self.object, name.as_ptr().cast(), value);
        }
    }

    pub(crate) fn number(self, name: &CStr, value: u32) {
        self.set(self.order.set_u32, name, value);
    }

    pub(crate) fn whole(self, name: &CStr, value: i32) {
        self.set(self.order.set_i32, name, value);
    }

    pub(crate) fn real(self, name: &CStr, value: f32) {
        self.set(self.order.set_f32, name, value);
    }

    /// Takes no reference: the resource stays until the card ran the list.
    pub(crate) fn resource(self, name: &CStr, value: Option<&ID3D12Resource>) {
        self.set(self.order.set_resource, name, value.map_or(null_mut(), Interface::as_raw));
    }

    /// Read when the feature runs, not before.
    pub(crate) fn pointer(self, name: &CStr, value: *const c_void) {
        self.set(self.order.set_place, name, value);
    }

    pub(crate) fn place<T>(self, name: &CStr, value: *const T) {
        self.set(self.order.set_place, name, value.cast::<c_void>());
    }

    fn get(self, n: usize, name: &CStr) -> Option<u32> {
        let mut to = 0u64;
        // SAFETY: as for `set`; none of them writes more than eight bytes.
        let result = unsafe {
            let get: unsafe extern "C" fn(*const Object, *const i8, *mut u64) -> u32 = std::mem::transmute(self.function(n));
            get(self.object, name.as_ptr().cast(), &mut to)
        };
        well(result).then_some(to as u32)
    }
}

/// The core, begun on the device. Never called from two threads at once: its
/// owner is behind one lock ([`super::Core`]).
pub(crate) struct Ngx {
    new_words: NewWords,
    end_words: EndWords,
    make: Make,
    run: Run,
    release: Release,
    order: Order,
}

/// Where the driver says it has the core, in the order NVIDIA's own loader
/// looks.
fn folders() -> Vec<PathBuf> {
    let text = |(key, value): (&str, &str)| {
        let mut text = [0u16; 1024];
        let mut bytes = std::mem::size_of_val(&text) as u32;
        // SAFETY: terminated names and a buffer of `bytes` bytes.
        let result = unsafe {
            RegGetValueW(HKEY_LOCAL_MACHINE, &HSTRING::from(key), &HSTRING::from(value), RRF_RT_REG_SZ, None, Some(text.as_mut_ptr().cast()), Some(&mut bytes))
        };
        let end = text.iter().position(|c| *c == 0).unwrap_or(text.len());
        (result.is_ok() && end > 0).then(|| PathBuf::from(String::from_utf16_lossy(&text[..end])))
    };
    [
        (r"SYSTEM\CurrentControlSet\Services\nvlddmkm\Parameters\NGXCore", "NGXPath"),
        (r"SYSTEM\CurrentControlSet\Services\nvlddmkm\NGXCore", "NGXPath"),
        (r"SOFTWARE\NVIDIA Corporation\Global\NGXCore", "FullPath"),
    ]
    .into_iter()
    .filter_map(text)
    .collect()
}

/// Loads the core; it stays for the process.
fn load_core() -> Result<(HMODULE, PathBuf), Why> {
    let driver = folders().into_iter().map(|folder| (folder.join("_nvngx.dll"), LOAD_WITH_ALTERED_SEARCH_PATH));
    let system = ["_nvngx.dll", "nvngx.dll"].map(|name| (PathBuf::from(name), LOAD_LIBRARY_SEARCH_SYSTEM32));
    driver
        .chain(system)
        // SAFETY: a library of the installed driver.
        .find_map(|(path, how)| unsafe { LoadLibraryExW(&HSTRING::from(path.as_path()), None, how) }.ok().map(|library| (library, path)))
        .ok_or_else(|| why("dlss-no-ngx", "the graphics driver has no _nvngx.dll"))
}

/// Loads the package for RTX 20 and 30 if the user put it beside the program.
fn load_older_cards(beside: &Path) -> Result<bool, Why> {
    let dll = [OLDER_CARDS, OLDER_CARDS_ALT]
        .into_iter()
        .map(|rel| beside.join(rel))
        .find(|p| p.is_file());
    let Some(dll) = dll else {
        return Ok(false);
    };
    let folder = beside.join(OLDER_CARDS_DIR);
    for file in ["backend/sm86_backend.dll", "kernels/fg_kernels.dll", "runtime/nvngx_dlssg.dll"] {
        if !folder.join(file).is_file() {
            return Err(why("dlss-package", format!("{OLDER_CARDS} is there without its {file}")));
        }
    }
    // SAFETY: a file the user put there for this; it stays for the process.
    unsafe { LoadLibraryExW(&HSTRING::from(dll.as_path()), None, LOAD_WITH_ALTERED_SEARCH_PATH) }
        .map_err(|error| why("dlss-package", format!("{} does not load: {error}", dll.display())))?;
    Ok(true)
}

/// A failed optional preload still leaves the driver's own capabilities
/// available, including native frame generation on newer cards.
fn preload(frame_generation: bool, load: impl FnOnce() -> Result<bool, Why>) -> bool {
    if !frame_generation {
        return false;
    }
    load().unwrap_or_else(|why| {
        tracing::warn!(reason = why.name, detail = %why.detail, "frame generation: continuing without the optional RTX 20/30 package");
        false
    })
}

/// Whether the core can do something, of its three answers.
fn can([able, old, began]: [Option<u32>; 3]) -> Result<(), Why> {
    match (able, old) {
        (_, Some(1..)) => Err(why("dlss-driver-old", "NVIDIA's driver is too old for this model")),
        (Some(1), _) => Ok(()),
        _ => Err(why("dlss-unsupported", format!("the card or driver does not offer it ({:#x})", began.unwrap_or(0)))),
    }
}

impl Ngx {
    /// Finds and begins it; `beside` is the program's folder. Then whether the
    /// card upscales and generates, and a line for the log.
    pub(super) fn begin(device: &ID3D12Device, beside: &Path, frame_generation: bool) -> Result<(Ngx, [Result<(), Why>; 3], String), Why> {
        /// Who asks: a number of EngineHook's own, for an engine NGX does not know.
        const PROJECT: &CStr = c"4f0c5d6e-93a1-4b7e-8d52-6b1c2ea9f730";
        const OWN_ENGINE: i32 = 0;
        let older = preload(frame_generation, || load_older_cards(beside));
        let (library, path) = load_core()?;
        let function = |name: &CStr| {
            // SAFETY: a loaded library and a terminated name.
            unsafe { GetProcAddress(library, PCSTR(name.as_ptr().cast())) }
                .map(|f| f as usize)
                .ok_or_else(|| why("dlss-ngx-exports", format!("the core has no {}", name.to_string_lossy())))
        };
        // SAFETY: the core's exports with the signatures of `nvsdk_ngx.h`.
        let (begin, abilities, mut ngx) = unsafe {
            (
                std::mem::transmute::<usize, Begin>(function(c"NVSDK_NGX_D3D12_Init_ProjectID")?),
                std::mem::transmute::<usize, NewWords>(function(c"NVSDK_NGX_D3D12_GetCapabilityParameters")?),
                Ngx {
                    new_words: std::mem::transmute::<usize, NewWords>(function(c"NVSDK_NGX_D3D12_AllocateParameters")?),
                    end_words: std::mem::transmute::<usize, EndWords>(function(c"NVSDK_NGX_D3D12_DestroyParameters")?),
                    make: std::mem::transmute::<usize, Make>(function(c"NVSDK_NGX_D3D12_CreateFeature")?),
                    run: std::mem::transmute::<usize, Run>(function(c"NVSDK_NGX_D3D12_EvaluateFeature")?),
                    release: std::mem::transmute::<usize, Release>(function(c"NVSDK_NGX_D3D12_ReleaseFeature")?),
                    order: ORDERS[0],
                },
            )
        };
        // Kept for good: the core may look at them later.
        let folder: &'static HSTRING = Box::leak(Box::new(HSTRING::from(beside.join(super::FOLDER).as_path())));
        let folders: &'static [*const u16; 1] = Box::leak(Box::new([folder.as_ptr()]));
        let info: &'static Info =
            Box::leak(Box::new(Info { folders: folders.as_ptr(), count: 1, internal: null_mut(), says: 0, level: 0, only_there: false }));
        let data = HSTRING::from(std::env::temp_dir().as_path());
        // SAFETY: terminated texts, a live device and an `Info` that stays.
        let result = unsafe { begin(PROJECT.as_ptr().cast(), OWN_ENGINE, c"1.0".as_ptr().cast(), data.as_ptr(), device.as_raw(), API, info) };
        if !well(result) {
            return Err(why("dlss-ngx-begin", format!("NGX does not begin on this card ({result:#x})")));
        }
        ngx.order = ngx.order().ok_or_else(|| why("dlss-ngx-table", "NGX has its functions in an unknown order"))?;
        let mut object = null_mut();
        // SAFETY: a place for the object.
        let result = unsafe { abilities(&mut object) };
        if !well(result) || object.is_null() {
            return Err(why("dlss-ngx-abilities", format!("NGX does not say what it can do ({result:#x})")));
        }
        let words = Words { object, order: ngx.order };
        let answers = [
            [c"SuperSampling.Available", c"SuperSampling.NeedsUpdatedDriver", c"SuperSampling.FeatureInitResult"],
            [c"FrameGeneration.Available", c"FrameGeneration.NeedsUpdatedDriver", c"FrameGeneration.FeatureInitResult"],
            [
                c"SuperSamplingDenoising.Available",
                c"SuperSamplingDenoising.NeedsUpdatedDriver",
                c"SuperSamplingDenoising.FeatureInitResult",
            ],
        ]
        .map(|names| can(names.map(|name| words.get(ngx.order.get_i32, name))));
        ngx.end(words);
        let core = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        Ok((ngx, answers, format!("{core}{}", if older { ", with the package for RTX 20 and 30" } else { "" })))
    }

    /// The order in which a number of each kind comes back as it was put in.
    fn order(&self) -> Option<Order> {
        ORDERS.into_iter().find(|order| {
            let Ok(object) = self.object() else { return false };
            let words = Words { object, order: *order };
            words.number(c"enginehook.whole", 0x1234_5678);
            words.real(c"enginehook.real", 2.5);
            let same = words.get(order.get_u32, c"enginehook.whole") == Some(0x1234_5678)
                && words.get(order.get_f32, c"enginehook.real") == Some(2.5f32.to_bits());
            self.end(words);
            same
        })
    }

    fn object(&self) -> Result<*mut Object, u32> {
        let mut object = null_mut();
        // SAFETY: a place for the object.
        let result = unsafe { (self.new_words)(&mut object) };
        if well(result) && !object.is_null() { Ok(object) } else { Err(result) }
    }

    pub(crate) fn words(&self) -> Result<Words, u32> {
        Ok(Words { object: self.object()?, order: self.order })
    }

    pub(crate) fn end(&self, words: Words) {
        // SAFETY: an object of the core's nobody uses from here on.
        unsafe { (self.end_words)(words.object) };
    }

    /// Makes the `feature` that `words` describe, on the open `list`.
    pub(crate) fn make(&self, list: &ID3D12GraphicsCommandList, feature: i32, words: Words) -> Result<usize, u32> {
        let mut made = null_mut();
        // SAFETY: an open list, a live object and a place for the handle.
        let result = unsafe { (self.make)(list.as_raw(), feature, words.object, &mut made) };
        if well(result) && !made.is_null() { Ok(made as usize) } else { Err(result) }
    }

    /// # Safety
    /// `made` is live, `list` open, and what `words` name stays until the card
    /// ran the list.
    pub(crate) unsafe fn run(&self, list: &ID3D12GraphicsCommandList, made: usize, words: Words) -> Result<(), u32> {
        // SAFETY: by contract.
        let result = unsafe { (self.run)(list.as_raw(), made as *const c_void, words.object, null_mut()) };
        if well(result) { Ok(()) } else { Err(result) }
    }

    /// # Safety
    /// The card is through with every list `made` was used in, and nobody uses
    /// it again.
    pub(crate) unsafe fn release(&self, made: usize) {
        // SAFETY: by contract.
        unsafe { (self.release)(made as *mut c_void) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_says_whether_it_went_well() {
        assert!(well(1) && well(0) && !well(0xBAD0_0001) && !well(0xBAD0_000B));
    }

    #[test]
    fn a_card_without_it_is_named() {
        assert_eq!(can([Some(1), Some(0), Some(1)]), Ok(()));
        assert_eq!(can([Some(1), Some(1), None]).unwrap_err().name, "dlss-driver-old");
        let refused = can([Some(0), Some(0), Some(0xBAD0_000B)]).unwrap_err();
        assert_eq!(refused.name, "dlss-unsupported");
        assert!(refused.detail.contains("0xbad0000b"));
        assert_eq!(can([None; 3]).unwrap_err().name, "dlss-unsupported");
    }

    #[test]
    fn optional_preload_never_blocks_the_driver() {
        assert!(!preload(false, || panic!("ordinary upscaling must not load the package")));
        assert!(!preload(true, || Err(why("dlss-package", "could not load"))));
        assert!(preload(true, || Ok(true)));
    }

    #[test]
    fn a_package_without_its_files_is_refused_and_none_is_no_fault() {
        let folder = tempfile::tempdir().unwrap();
        assert_eq!(load_older_cards(folder.path()), Ok(false));
        std::fs::create_dir_all(folder.path().join("dlss-int8")).unwrap();
        std::fs::write(folder.path().join(OLDER_CARDS), b"").unwrap();
        let refused = load_older_cards(folder.path()).unwrap_err();
        assert!(!preload(true, || load_older_cards(folder.path())));
        assert_eq!(refused.name, "dlss-package");
        assert!(refused.detail.contains("backend/sm86_backend.dll"));
    }
}
