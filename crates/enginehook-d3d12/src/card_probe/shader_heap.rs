//! How large the NVIDIA driver makes its heap of compiled programs for this
//! executable: read from the driver's own profiles, and raised to 2048 MiB at
//! startup when the profile has less than 1024 MiB.
//!
//! The driver's default is 512 MiB. Darner and larp report that this title
//! fills it with the pipelines it binds right after the loading screen, and that
//! the device is then lost with `0x887A0005`; a profile setting makes it 1024
//! or 2048 MiB (`docs/building.md`). The setting's number, the interface ids
//! and the structure sizes are theirs (GPL-3.0); NVIDIA documents the calls
//! (NVAPI, driver settings).

use std::ffi::c_void;

use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::core::{s, w};

/// The heap's size in bytes (`2048 MiB` target, `1024 MiB` minimum acceptable).
const SETTING: u32 = 0x001A_BC0F;
const ENOUGH: u32 = 1 << 30;
const WANTED: u32 = 2048 << 20;
const PROFILE_NAME: &str = "EngineHook (shader heap)";
/// A name in the driver's profiles, in UTF-16 units.
const NAME: usize = 2048;
/// `NVDRS_PROFILE_V1`: version, name, four words.
const PROFILE_WORDS: usize = 1 + NAME / 2 + 4;
/// `NVDRS_APPLICATION_V1`: version, flag, three names.
const APPLICATION: usize = 2 + 3 * NAME / 2;
/// `NVDRS_SETTING_V1`: version, name, five words, the default and the present
/// value of 4,100 bytes each.
const SETTING_WORDS: usize = 1 + NAME / 2 + 5 + 2 * 1025;
/// The word the present value starts at.
const PRESENT: usize = SETTING_WORDS - 1025;
/// Word offsets inside `NVDRS_SETTING_V1` for writing a DWORD setting.
const SETTING_ID_WORD: usize = 1 + NAME / 2;
const SETTING_TYPE_WORD: usize = SETTING_ID_WORD + 1;

const INITIALIZE: u32 = 0x0150_E828;
const CREATE_SESSION: u32 = 0x0694_D52E;
const DESTROY_SESSION: u32 = 0xDAD9_CFF8;
const LOAD_SETTINGS: u32 = 0x375D_BD6B;
const SAVE_SETTINGS: u32 = 0xFCBC_7E14;
const FIND_APPLICATION: u32 = 0xEEE5_66B2;
const FIND_PROFILE_BY_NAME: u32 = 0x7E4A_9A0B;
const CREATE_PROFILE: u32 = 0xCC17_6068;
const CREATE_APPLICATION: u32 = 0x4347_A9DE;
const GET_SETTING: u32 = 0x73BF_8338;
const SET_SETTING: u32 = 0x577D_D202;

/// The driver's answers for "in no profile", "not set there", and "admin needed".
const NO_APPLICATION: i32 = -166;
const NO_PROFILE: i32 = -163;
const NO_SETTING: i32 = -160;
const ADMIN_REQUIRED: i32 = -137;

type Query = unsafe extern "C" fn(u32) -> *mut c_void;
type Handle = *mut c_void;

/// A structure's first word: its size and version 1.
const fn stamped(words: usize) -> u32 {
    (words * 4) as u32 | 1 << 16
}

/// What the driver answers for this executable, in the words of the log.
pub(super) fn words() -> String {
    match read() {
        Ok(Some(bytes)) => format!("{} MiB", bytes >> 20),
        Ok(None) => "not set, the driver's own 512 MiB".to_owned(),
        Err(step) => format!("not known ({step})"),
    }
}

fn encode_name(s: &str) -> [u16; NAME] {
    let mut buf = [0u16; NAME];
    for (to, unit) in buf[..NAME - 1].iter_mut().zip(s.encode_utf16()) {
        *to = unit;
    }
    buf
}

/// A path without Windows' verbatim prefix (`\\?\`), as the driver names programs.
fn plain(path: &str) -> &str {
    path.strip_prefix(r"\\?\").filter(|rest| rest.as_bytes().get(1) == Some(&b':')).unwrap_or(path)
}

/// Ensures this executable's NVIDIA DRS profile requests at least `1024 MiB`
/// (`2048 MiB` written) for the driver's compiled-shader heap (`0x001A_BC0F`).
/// Fails soft (logs once, never stops boot) when non-admin (`-137`) or non-NVIDIA.
pub fn ensure_heap() {
    match read() {
        Ok(Some(bytes)) if bytes >= ENOUGH => return,
        Err(step) => {
            tracing::warn!(step = %step, "NVIDIA shader heap profile could not be read; leaving it unchanged");
            return;
        }
        _ => {}
    }
    match write_heap() {
        Ok(bytes) => tracing::info!(
            mib = bytes >> 20,
            profile = PROFILE_NAME,
            "registered NVIDIA shader heap profile for this executable"
        ),
        Err((ADMIN_REQUIRED, _)) => tracing::warn!(
            "NVIDIA shader heap is below 1024 MiB and writing the DRS profile requires administrator rights; run once as Administrator to allow 2048 MiB"
        ),
        Err((code, step)) => tracing::warn!(code, step, "NVIDIA shader heap profile update skipped"),
    }
}

fn write_heap() -> Result<u32, (i32, &'static str)> {
    let exe = std::env::current_exe().map_err(|_| (0, "executable"))?;
    let exe_name = exe.file_name().and_then(|n| n.to_str()).ok_or((0, "filename"))?;
    let exe_path = exe.to_str().map(plain).ok_or((0, "path"))?;
    let app_name = encode_name(exe_name);
    let mut app_path = encode_name(exe_path);
    let mut profile_name = encode_name(PROFILE_NAME);
    let query = unsafe {
        let library = LoadLibraryExW(w!("nvapi64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).map_err(|_| (0, "nvapi64"))?;
        GetProcAddress(library, s!("nvapi_QueryInterface")).ok_or((0, "nvapi_QueryInterface"))?
    };
    let query: Query = unsafe { std::mem::transmute(query) };
    let call = |id: u32, step: &'static str| -> Result<*mut c_void, (i32, &'static str)> {
        let at = unsafe { query(id) };
        if at.is_null() { Err((0, step)) } else { Ok(at) }
    };
    let done = |status: i32, step: &'static str| if status == 0 { Ok(()) } else { Err((status, step)) };
    unsafe {
        let initialize: unsafe extern "C" fn() -> i32 = std::mem::transmute(call(INITIALIZE, "init")?);
        let create_sess: unsafe extern "C" fn(*mut Handle) -> i32 = std::mem::transmute(call(CREATE_SESSION, "session")?);
        let destroy_sess: unsafe extern "C" fn(Handle) -> i32 = std::mem::transmute(call(DESTROY_SESSION, "destroy")?);
        let load: unsafe extern "C" fn(Handle) -> i32 = std::mem::transmute(call(LOAD_SETTINGS, "load")?);
        let save: unsafe extern "C" fn(Handle) -> i32 = std::mem::transmute(call(SAVE_SETTINGS, "save")?);
        let find_app: unsafe extern "C" fn(Handle, *mut u16, *mut Handle, *mut u32) -> i32 = std::mem::transmute(call(FIND_APPLICATION, "find_app")?);
        let find_prof: unsafe extern "C" fn(Handle, *mut u16, *mut Handle) -> i32 = std::mem::transmute(call(FIND_PROFILE_BY_NAME, "find_profile")?);
        let create_prof: unsafe extern "C" fn(Handle, *mut u32, *mut Handle) -> i32 = std::mem::transmute(call(CREATE_PROFILE, "create_profile")?);
        let create_app: unsafe extern "C" fn(Handle, Handle, *mut u32) -> i32 = std::mem::transmute(call(CREATE_APPLICATION, "create_app")?);
        let set_setting: unsafe extern "C" fn(Handle, Handle, *mut u32) -> i32 = std::mem::transmute(call(SET_SETTING, "set_setting")?);
        done(initialize(), "initialize")?;
        let mut session: Handle = std::ptr::null_mut();
        done(create_sess(&mut session), "create_session")?;
        let res = (|| {
            done(load(session), "load_settings")?;
            let mut profile: Handle = std::ptr::null_mut();
            let mut app = vec![0u32; APPLICATION];
            app[0] = stamped(APPLICATION);
            match find_app(session, app_path.as_mut_ptr(), &mut profile, app.as_mut_ptr()) {
                0 => {}
                NO_APPLICATION => {
                    match find_prof(session, profile_name.as_mut_ptr(), &mut profile) {
                        0 => {}
                        NO_PROFILE => {
                            let mut prof = vec![0u32; PROFILE_WORDS];
                            prof[0] = stamped(PROFILE_WORDS);
                            std::ptr::copy_nonoverlapping(profile_name.as_ptr(), prof[1..].as_mut_ptr().cast::<u16>(), NAME);
                            done(create_prof(session, prof.as_mut_ptr(), &mut profile), "create_profile")?;
                        }
                        s => return Err((s, "find_profile")),
                    }
                    let mut new_app = vec![0u32; APPLICATION];
                    new_app[0] = stamped(APPLICATION);
                    std::ptr::copy_nonoverlapping(app_name.as_ptr(), new_app[2..].as_mut_ptr().cast::<u16>(), NAME);
                    done(create_app(session, profile, new_app.as_mut_ptr()), "create_application")?;
                }
                s => return Err((s, "find_application")),
            }
            let mut setting = vec![0u32; SETTING_WORDS];
            setting[0] = stamped(SETTING_WORDS);
            setting[SETTING_ID_WORD] = SETTING;
            setting[SETTING_TYPE_WORD] = 0; // NVDRS_DWORD_TYPE
            setting[PRESENT] = WANTED;
            done(set_setting(session, profile, setting.as_mut_ptr()), "set_setting")?;
            done(save(session), "save_settings")?;
            Ok(WANTED)
        })();
        destroy_sess(session);
        res
    }
}

/// The set size in bytes; `None` where no profile sets one.
fn read() -> Result<Option<u32>, String> {
    let exe = std::env::current_exe().map_err(|_| "executable")?;
    let full = exe.to_str().map(plain).ok_or("path")?;
    let mut name = [0u16; NAME];
    for (to, unit) in name[..NAME - 1].iter_mut().zip(full.encode_utf16()) {
        *to = unit;
    }
    // SAFETY: the driver's own library, from the system folder; it stays loaded.
    let query = unsafe {
        let library = LoadLibraryExW(w!("nvapi64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).map_err(|_| "nvapi64")?;
        GetProcAddress(library, s!("nvapi_QueryInterface")).ok_or("nvapi_QueryInterface")?
    };
    // SAFETY: the export's documented signature.
    let query: Query = unsafe { std::mem::transmute(query) };
    let call = |id: u32| {
        // SAFETY: a plain value; null for an id the driver has not.
        let at = unsafe { query(id) };
        if at.is_null() { Err(format!("no {id:#x}")) } else { Ok(at) }
    };
    let done = |status: i32, step: &str| if status == 0 { Ok(()) } else { Err(format!("{step} {status}")) };
    // SAFETY: each id is transmuted to its documented signature; every pointer
    // is to a live local at least as long as the version word it carries says.
    unsafe {
        let initialize: unsafe extern "C" fn() -> i32 = std::mem::transmute(call(INITIALIZE)?);
        let create: unsafe extern "C" fn(*mut Handle) -> i32 = std::mem::transmute(call(CREATE_SESSION)?);
        let destroy: unsafe extern "C" fn(Handle) -> i32 = std::mem::transmute(call(DESTROY_SESSION)?);
        let load: unsafe extern "C" fn(Handle) -> i32 = std::mem::transmute(call(LOAD_SETTINGS)?);
        let find: unsafe extern "C" fn(Handle, *const u16, *mut Handle, *mut u32) -> i32 = std::mem::transmute(call(FIND_APPLICATION)?);
        let get: unsafe extern "C" fn(Handle, Handle, u32, *mut u32) -> i32 = std::mem::transmute(call(GET_SETTING)?);
        done(initialize(), "initialize")?;
        let mut session: Handle = std::ptr::null_mut();
        done(create(&mut session), "session")?;
        let answer = (|| {
            done(load(session), "load")?;
            let mut profile: Handle = std::ptr::null_mut();
            let mut application = vec![0u32; APPLICATION];
            application[0] = stamped(APPLICATION);
            match find(session, name.as_ptr(), &mut profile, application.as_mut_ptr()) {
                NO_APPLICATION => return Ok(None),
                status => done(status, "application")?,
            }
            let mut setting = vec![0u32; SETTING_WORDS];
            setting[0] = stamped(SETTING_WORDS);
            match get(session, profile, SETTING, setting.as_mut_ptr()) {
                NO_SETTING => Ok(None),
                status => done(status, "setting").map(|()| Some(setting[PRESENT])),
            }
        })();
        destroy(session);
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sizes the driver checks in the version word (`nvapi.h`).
    #[test]
    fn the_structures_have_the_drivers_sizes() {
        assert_eq!(stamped(APPLICATION), 12_296 | 1 << 16);
        assert_eq!(stamped(SETTING_WORDS), 12_320 | 1 << 16);
        assert_eq!(PRESENT * 4, 12_320 - 4_100);
    }

    /// On a computer without the driver the line says so and nothing fails.
    #[test]
    fn a_computer_without_the_driver_is_not_known() {
        if read().is_err() {
            assert!(words().starts_with("not known ("), "{}", words());
        }
    }

    #[test]
    fn the_heap_profile_has_the_expected_size_and_name() {
        assert_eq!(stamped(PROFILE_WORDS), 4_116 | 1 << 16);
        assert_eq!(stamped(APPLICATION), 12_296 | 1 << 16);
        assert_eq!(stamped(SETTING_WORDS), 12_320 | 1 << 16);
        assert_eq!(PROFILE_NAME, "EngineHook (shader heap)");
        assert_eq!((ENOUGH, WANTED), (1 << 30, 2048 << 20));
        let name = encode_name(PROFILE_NAME);
        let end = name.iter().position(|&unit| unit == 0).unwrap();
        assert_eq!(String::from_utf16_lossy(&name[..end]), PROFILE_NAME);
    }
}
