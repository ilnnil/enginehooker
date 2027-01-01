//! Whether the driver still has the cache a finished preparation filled, asked at
//! a start before any device is made.
//!
//! D3D12 does not say it: `D3D12_FEATURE_SHADER_CACHE` tells what a driver can do,
//! and the driver's own cache answers no question about what it holds. The time a
//! create takes needs a device and a limit that is a guess.
//!
//! The AMD driver keeps the code in files named by our application's name
//! ([`super::super::driver_files`]), made as a process opens its device and from then on
//! written on in place. So they are older than the mark of any preparation that
//! ended with them, and two signs are sure ([`judge`]):
//! - they are all younger than the mark: they were made anew after it;
//! - none is there, and an earlier start of this Windows user saw some ([`FILE`]).
//!
//! Anything else is not known, and then nothing is prepared: one line in the log
//! says so. The files are looked at, never opened, written or deleted. Another
//! flavour has no name to look for: not known, too.

use std::io;
use std::path::Path;
use std::time::SystemTime;

use enginehook_cache::{Sealed, read_sealed, write_sealed};

/// Which Windows users' driver files were seen, by generation: in the
/// pipelines' folder, which all users of the PC share, as the driver's is not.
const FILE: &str = "driver-files.seen";
const TAG: u64 = 1;

/// What the files say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::pipeline) enum Held {
    /// Files from before the mark are there.
    There,
    /// The driver no longer has what the preparation had it compile.
    Gone(&'static str),
    /// Nothing says it surely.
    Unknown(&'static str),
}

/// The driver's files of one application name.
pub(in crate::pipeline) struct Files {
    /// When each was made.
    made: io::Result<Vec<SystemTime>>,
    /// The user and the generation, as a line of [`FILE`].
    line: String,
}

impl Files {
    /// Those in the folder `dir` whose name begins with `key`, for `generation`.
    #[cfg_attr(not(feature = "amd"), allow(dead_code))]
    fn of(dir: &Path, key: &str, generation: &str) -> Self {
        let user = xxhash_rust::xxh3::xxh3_64(dir.to_string_lossy().to_lowercase().as_bytes());
        Self { made: made(dir, key), line: format!("{generation} {user:016x}") }
    }

    /// The driver's for the application name of this process; `None`: this
    /// flavour or this PC has none.
    #[cfg(feature = "amd")]
    pub(in crate::pipeline) fn now() -> Option<Self> {
        use crate::driver_cache::{dxc_cache, game_name, name_hash};
        let generation = super::super::driver_cache_generation()?;
        Some(Self::of(&dxc_cache()?, &format!("{:08x}", name_hash(&game_name(generation))), generation))
    }

    #[cfg(feature = "nvidia")]
    pub(in crate::pipeline) fn now() -> Option<Self> {
        let exe = std::env::current_exe().ok()?;
        let name = exe.file_name()?.to_str()?;
        let key = nvidia_exe_key(name);
        Some(Self::of_nvidia(&nvidia_dx_cache()?, &key, "nvidia"))
    }

    #[cfg(not(any(feature = "amd", feature = "nvidia")))]
    pub(in crate::pipeline) fn now() -> Option<Self> {
        None
    }

    #[cfg(feature = "nvidia")]
    fn of_nvidia(dir: &Path, key: &str, generation: &str) -> Self {
        let user = xxhash_rust::xxh3::xxh3_64(dir.to_string_lossy().to_lowercase().as_bytes());
        Self { made: made_nvidia(dir, key), line: format!("{generation} {user:016x}") }
    }

    fn seen(&self, folder: &Path) -> bool {
        lines(folder).contains(&self.line)
    }

    /// Writes down in `folder` that these files are there, or that they no longer
    /// are. A failure is logged: a later reset is then seen one start later.
    pub(in crate::pipeline) fn note(&self, folder: &Path) {
        let Ok(made) = &self.made else { return };
        let had = lines(folder);
        let of = |line: &str| line.split(' ').next().map(str::to_owned);
        // Those of an earlier generation say nothing any more.
        let mut now: Vec<String> = had.iter().filter(|line| **line != self.line && of(line) == of(&self.line)).cloned().collect();
        if !made.is_empty() {
            now.push(self.line.clone());
        }
        now.sort();
        if now != had
            && let Err(refusal) = write_sealed(&folder.join(FILE), TAG, now.join("\n").as_bytes())
        {
            tracing::warn!(refusal = refusal.name(), "pipeline: that the driver's cache files are there is not written down");
        }
    }

    /// Whether the driver has what a preparation that ended at `marked` left.
    pub(in crate::pipeline) fn held(&self, folder: &Path, marked: SystemTime) -> Held {
        match &self.made {
            Ok(made) => judge(made, marked, SystemTime::now(), self.seen(folder)),
            Err(error) => {
                tracing::info!(%error, "pipeline: the driver's cache files not looked at");
                Held::Unknown("the driver's cache folder cannot be read")
            }
        }
    }
}

fn lines(folder: &Path) -> Vec<String> {
    match read_sealed(&folder.join(FILE), TAG) {
        Ok(Sealed::Payload(bytes)) => String::from_utf8_lossy(&bytes).lines().map(str::to_owned).collect(),
        _ => Vec::new(),
    }
}

/// When each file of `dir` whose first part is `key` was made; none without the
/// folder.
fn made(dir: &Path, key: &str) -> io::Result<Vec<SystemTime>> {
    let listing = match std::fs::read_dir(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        listing => listing?,
    };
    let mut found = Vec::new();
    for entry in listing {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().split('.').next().is_some_and(|first| first.eq_ignore_ascii_case(key)) {
            found.push(entry.metadata()?.created()?);
        }
    }
    Ok(found)
}

/// The NVIDIA driver cache folder of this Windows user.
#[cfg(feature = "nvidia")]
fn nvidia_dx_cache() -> Option<std::path::PathBuf> {
    Some(std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("NVIDIA").join("DXCache"))
}

/// NVIDIA's eight-hex-digit application key: MurmurHash3_x64_128 with the
/// driver's seeds over the lower-case executable file name.
#[cfg(feature = "nvidia")]
fn nvidia_exe_key(exe_file_name: &str) -> String {
    let lower = exe_file_name.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut h1 = 0x9368_e53c_2f6a_f274u64;
    let mut h2 = 0x586d_cd20_8f7c_d3fdu64;
    let mut c1 = 0x87c3_7b91_1142_53d5u64;
    let mut c2 = 0x4cf5_ad43_2745_937fu64;
    for chunk in bytes.chunks(16) {
        let mut block = [0u8; 16];
        block[..chunk.len()].copy_from_slice(chunk);
        let k1 = u64::from_le_bytes(block[..8].try_into().expect("eight bytes"));
        let k2 = u64::from_le_bytes(block[8..].try_into().expect("eight bytes"));
        let k1 = k1.wrapping_mul(c1).rotate_left(23).wrapping_mul(c2);
        h1 ^= k1;
        h1 = h1.wrapping_add(h2);
        h2 = h2.rotate_left(41);
        let k2 = k2.wrapping_mul(c2).rotate_left(23).wrapping_mul(c1);
        h2 ^= k2;
        h2 = h2.wrapping_add(h1);
        h1 = h1.wrapping_mul(3).wrapping_add(0x52dc_e729);
        h2 = h2.wrapping_mul(3).wrapping_add(0x3849_5ab5);
        c1 = c1.wrapping_mul(5).wrapping_add(0x7b7d_159c);
        c2 = c2.wrapping_mul(5).wrapping_add(0x6bce_6396);
    }
    h2 ^= bytes.len() as u64;
    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);
    fn fmix(mut k: u64) -> u64 {
        k ^= k >> 33;
        k = k.wrapping_mul(0xff51_afd7_ed55_8ccd);
        k ^= k >> 33;
        k = k.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        k ^ (k >> 33)
    }
    format!("{:08x}", fmix(h1).wrapping_add(fmix(h2)) as u32)
}

/// When each NVIDIA cache file of `dir` for `key` was made.
#[cfg(feature = "nvidia")]
fn made_nvidia(dir: &Path, key: &str) -> io::Result<Vec<SystemTime>> {
    let listing = match std::fs::read_dir(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        listing => listing?,
    };
    let mut found = Vec::new();
    for entry in listing {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.len() == 21
            && name[..16].bytes().all(|b| b.is_ascii_hexdigit())
            && name[16..].eq_ignore_ascii_case(".nvph")
            && name[8..16].eq_ignore_ascii_case(key)
        {
            found.push(entry.metadata()?.created()?);
        }
    }
    Ok(found)
}

/// What files `made` then say of a preparation that ended at `marked`. `seen`:
/// an earlier start of this user saw files of this name.
fn judge(made: &[SystemTime], marked: SystemTime, now: SystemTime, seen: bool) -> Held {
    match made.iter().min() {
        None if seen => Held::Gone("its files are gone"),
        None => Held::Unknown("it has no files of ours, and none were ever seen"),
        Some(first) if *first > now || marked > now => Held::Unknown("the clock was set back"),
        Some(first) if *first > marked => Held::Gone("its files were made anew after the preparation"),
        Some(_) => Held::There,
    }
}

#[cfg(test)]
#[path = "tests/driver_held.rs"]
mod tests;

#[cfg(all(test, feature = "nvidia"))]
mod nvidia_tests {
    use super::*;

    #[test]
    fn nvidia_exe_key_and_cache_names_match_real_driver_files() {
        let darner = nvidia_exe_key("darner.exe");
        let enginehook = nvidia_exe_key("enginehook-nv-v2.exe");
        assert_eq!(darner, "97ae1d80");
        assert_eq!(enginehook, "2d0cd2b0");
        assert_eq!(nvidia_exe_key("Darner.EXE"), "97ae1d80");

        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join(format!("0002a9dd{darner}.nvph")), b"x").unwrap();
        std::fs::write(folder.path().join(format!("0002a9dd{enginehook}.nvph")), b"x").unwrap();
        std::fs::write(folder.path().join("0002a9dddeadbeef.nvph"), b"x").unwrap();
        std::fs::write(folder.path().join(format!("0002a9dd{darner}.nvphx")), b"x").unwrap();
        assert_eq!(made_nvidia(folder.path(), &darner).unwrap().len(), 1);
        assert_eq!(made_nvidia(folder.path(), &enginehook).unwrap().len(), 1);
        assert_eq!(made_nvidia(folder.path(), "deadbeef").unwrap().len(), 1);
    }
}
