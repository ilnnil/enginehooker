//! What the panel asks the system, once a second and only on its worker:
//! processor times, the GPU's load, and memory.

use std::time::Instant;

use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
use windows::Win32::Graphics::Direct3D12::ID3D12Device;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, GetSystemTimes, GetThreadId, GetThreadTimes,
    THREAD_QUERY_LIMITED_INFORMATION,
};
use windows::core::w;

use super::figures::{Held, Load, Memory, Thermals};
use crate::measure::gpu_load::{GpuLoad, busiest_engine};
use crate::residency::Budget;
use crate::resource::alloc::HeapCategory;
use crate::machine::idle_looks;
use crate::machine::memory::{held, memory_watch};

#[link(name = "ntdll")]
unsafe extern "system" {
    /// The thread of `process` after `thread` (null: the first), opened.
    fn NtGetNextThread(process: HANDLE, thread: HANDLE, access: u32, attributes: u32, flags: u32, next: *mut HANDLE) -> i32;
}

fn ticks(time: FILETIME) -> u64 {
    u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime)
}

/// Running processor times, in 100 ns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Times {
    /// This process, over all its threads.
    pub program: u64,
    /// The whole PC: without and with its idle time.
    pub busy: u64,
    pub all: u64,
}

fn times() -> Option<Times> {
    let [mut made, mut ended, mut kernel, mut user] = [FILETIME::default(); 4];
    let [mut idle, mut all_kernel, mut all_user] = [FILETIME::default(); 3];
    // SAFETY: the pseudo handle of this process and live out values.
    unsafe {
        GetProcessTimes(GetCurrentProcess(), &mut made, &mut ended, &mut kernel, &mut user).ok()?;
        GetSystemTimes(Some(&mut idle), Some(&mut all_kernel), Some(&mut all_user)).ok()?;
    }
    // The system's kernel time holds its idle time.
    let all = ticks(all_kernel) + ticks(all_user);
    Some(Times { program: ticks(kernel) + ticks(user), busy: all.saturating_sub(ticks(idle)), all })
}

/// This program's and the whole PC's share of all processors, in percent.
pub fn shares(before: Times, now: Times) -> Option<(f32, f32)> {
    let all = now.all.saturating_sub(before.all);
    let percent = |part: u64| (part as f64 * 100.0 / all as f64).min(100.0) as f32;
    (all > 0).then(|| (percent(now.program.saturating_sub(before.program)), percent(now.busy.saturating_sub(before.busy))))
}

/// The processor time and id of every thread of this process, without the time
/// it only looked for work ([`idle_looks`]), and the name of the one that ran
/// the most since `before` with its time.
fn busiest(before: &[(u32, u64)], now: &mut Vec<(u32, u64)>) -> Option<(u64, String)> {
    now.clear();
    let mut most: Option<(u64, HANDLE)> = None;
    let mut at = HANDLE::default();
    loop {
        let mut next = HANDLE::default();
        // SAFETY: the pseudo handle of this process, null or a live thread
        // handle, and a live out value.
        let status = unsafe {
            NtGetNextThread(GetCurrentProcess(), at, THREAD_QUERY_LIMITED_INFORMATION.0, 0, 0, &mut next)
        };
        if !at.is_invalid() && most.is_none_or(|(_, kept)| kept != at) {
            // SAFETY: a handle this loop opened and nothing keeps.
            let _ = unsafe { CloseHandle(at) };
        }
        if status < 0 {
            break;
        }
        at = next;
        let [mut made, mut ended, mut kernel, mut user] = [FILETIME::default(); 4];
        // SAFETY: a live thread handle with query access; live out values.
        let read = unsafe { GetThreadTimes(at, &mut made, &mut ended, &mut kernel, &mut user) };
        if read.is_err() {
            continue;
        }
        // SAFETY: as above.
        let id = unsafe { GetThreadId(at) };
        let total = (ticks(kernel) + ticks(user)).saturating_sub(idle_looks::of(id));
        now.push((id, total));
        let Some(&(_, old)) = before.iter().find(|(known, _)| *known == id) else { continue };
        let ran = total.saturating_sub(old);
        if most.is_none_or(|(best, _)| ran > best)
            && let Some((_, kept)) = most.replace((ran, at))
        {
            // SAFETY: the handle kept until now, not the one in hand.
            let _ = unsafe { CloseHandle(kept) };
        }
    }
    let (ran, thread) = most?;
    let name = crate::thread_name::of(thread);
    // SAFETY: the handle kept above, closed once.
    let _ = unsafe { CloseHandle(thread) };
    Some((ran, name))
}

/// Reads CPU package/Tctl temperature in °C from HWiNFO64's read-only shared
/// memory mapping, when HWiNFO64 is running with shared memory enabled.
fn hwinfo_cpu_temp() -> Option<u32> {
    use windows::Win32::System::Memory::{
        FILE_MAP_READ, MEMORY_BASIC_INFORMATION, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, VirtualQuery,
    };
    for name in [w!("Global\\HWiNFO_SENS_SM2"), w!("Local\\HWiNFO_SENS_SM2")] {
        // SAFETY: NUL-terminated mapping name, read-only open.
        let Ok(handle) = (unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, name) }) else {
            continue;
        };
        // SAFETY: valid mapping handle, read-only view.
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_READ, 0, 0, 0) };
        let result = if !view.Value.is_null() {
            let mut info = MEMORY_BASIC_INFORMATION::default();
            // SAFETY: view points into the mapped range; query its readable bounds.
            let queried = unsafe {
                VirtualQuery(
                    Some(view.Value as *const std::ffi::c_void),
                    &mut info,
                    size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            let found = if queried >= size_of::<MEMORY_BASIC_INFORMATION>() && info.RegionSize >= 44 {
                // SAFETY: VirtualQuery confirmed `info.RegionSize` readable bytes at `view.Value`.
                let bytes = unsafe { std::slice::from_raw_parts(view.Value.cast::<u8>(), info.RegionSize) };
                parse_hwinfo_cpu_temp(bytes)
            } else {
                None
            };
            // SAFETY: paired with `MapViewOfFile` above.
            unsafe {
                let _ = UnmapViewOfFile(view);
            }
            found
        } else {
            None
        };
        // SAFETY: handle opened above.
        unsafe {
            let _ = CloseHandle(handle);
        }
        if result.is_some() {
            return result;
        }
    }
    None
}

/// Parses HWiNFO64 `HWiNFO_SENSORS_SHARED_MEM2` bytes for a CPU temperature.
fn parse_hwinfo_cpu_temp(bytes: &[u8]) -> Option<u32> {
    if bytes.len() < 44 {
        return None;
    }
    let u32_at = |off: usize| -> Option<u32> {
        let slice: [u8; 4] = bytes.get(off..off.checked_add(4)?)?.try_into().ok()?;
        Some(u32::from_le_bytes(slice))
    };
    // "HWiS" little-endian signature.
    if u32_at(0)? != 0x5369_5748 {
        return None;
    }
    let offset = u32_at(32)? as usize;
    let elem_size = u32_at(36)? as usize;
    let count = (u32_at(40)? as usize).min(4096);
    if elem_size < 292 || offset >= bytes.len() {
        return None;
    }
    let mut best: Option<(u8, u32)> = None;
    for i in 0..count {
        let base = offset.checked_add(i.checked_mul(elem_size)?)?;
        let end = base.checked_add(292)?;
        if end > bytes.len() {
            break;
        }
        // SENSOR_TYPE_TEMP == 1.
        if u32_at(base)? != 1 {
            continue;
        }
        let label_bytes = &bytes[base + 12..base + 140];
        let nul = label_bytes.iter().position(|&b| b == 0).unwrap_or(label_bytes.len());
        let label = std::str::from_utf8(&label_bytes[..nul]).unwrap_or("").to_ascii_lowercase();
        let rank = if label.contains("tctl/tdie") || label.contains("cpu package") {
            3
        } else if label.contains("cpu (tctl") || label.contains("cpu die") || label.contains("tdie") || label.contains("core max") {
            2
        } else if label.contains("cpu")
            && !label.contains("gpu")
            && !label.contains("vrm")
            && !label.contains("fan")
            && !label.contains("socket")
        {
            1
        } else {
            0
        };
        if rank == 0 {
            continue;
        }
        let val_bytes: [u8; 8] = bytes[base + 284..base + 292].try_into().ok()?;
        let val = f64::from_le_bytes(val_bytes);
        if !val.is_finite() || !(1.0..=125.0).contains(&val) {
            continue;
        }
        let celsius = plausible_celsius(val.round() as u32)?;
        if best.is_none_or(|(r, _)| rank > r) {
            best = Some((rank, celsius));
            if rank == 3 {
                break;
            }
        }
    }
    best.map(|(_, c)| c)
}

fn plausible_celsius(celsius: u32) -> Option<u32> {
    (1..=125).contains(&celsius).then_some(celsius)
}

/// The reader's memory between two seconds.
pub struct System {
    budget: Option<Budget>,
    gpu: Option<GpuLoad>,
    at: Instant,
    times: Option<Times>,
    threads: Vec<(u32, u64)>,
    spare: Vec<(u32, u64)>,
}

impl System {
    /// Opens the readers. One the system refuses is said once; its figures
    /// stay blank.
    pub fn open(device: &ID3D12Device) -> System {
        let gpu = GpuLoad::open(Some(device)).inspect_err(|why| tracing::warn!(why, "performance panel: GPU load not read")).ok();
        let budget = Budget::for_device(device)
            .inspect_err(|why| tracing::warn!(%why, "performance panel: video memory not read"))
            .ok();
        System { budget, gpu, at: Instant::now(), times: None, threads: Vec::new(), spare: Vec::new() }
    }

    /// The names of the PC's parts, for a game in `folder`.
    pub fn parts(&self, folder: &[u16]) -> super::parts::Parts {
        super::parts::read(self.budget.as_ref().and_then(Budget::card_name), folder)
    }

    /// The shares since the last call; blank at the first one after
    /// [`System::forget`].
    pub fn load(&mut self) -> Load {
        idle_looks::set_read(true);
        let mut out = Load::default();
        let gpu = self.gpu.as_mut().and_then(GpuLoad::read);
        let now = times();
        let wall = self.at.elapsed().as_nanos() as f64 / 100.0;
        self.at = Instant::now();
        let busiest = busiest(&self.threads, &mut self.spare);
        std::mem::swap(&mut self.threads, &mut self.spare);
        let before = std::mem::replace(&mut self.times, now);
        let Some((program, pc)) = before.zip(now).and_then(|(before, now)| shares(before, now)) else { return out };
        (out.program, out.pc) = (Some(program), Some(pc));
        // The busiest engine, as Task Manager's one figure.
        out.gpu = gpu.map(|engines| busiest_engine(engines) as f32);
        if let Some((ran, name)) = busiest {
            (out.thread, out.thread_name) = (Some((ran as f64 * 100.0 / wall).min(100.0) as f32), name);
        }
        out
    }

    /// Shown again after a pause: no share over the time between.
    pub fn forget(&mut self) {
        idle_looks::set_read(false);
        self.times = None;
        self.threads.clear();
    }

    pub fn memory(&self) -> Memory {
        let system = memory_watch::system();
        let video = self.budget.as_ref().and_then(|budget| budget.read().ok()).unwrap_or_default();
        let held = Held {
            textures: held::bytes(HeapCategory::Textures) + held::bytes(HeapCategory::Movable),
            buffers: held::bytes(HeapCategory::Buffers),
            ray_tracing: held::bytes(HeapCategory::Accel) + held::bytes(HeapCategory::Build),
            targets: held::bytes(HeapCategory::Written) + held::bytes(HeapCategory::RtDs) + held::bytes(HeapCategory::Msaa),
        };
        Memory {
            vram: video.local.usage,
            vram_budget: video.local.budget,
            vram_card: self.budget.as_ref().and_then(Budget::card_bytes).unwrap_or_default(),
            held,
            shared: video.shared.usage,
            ram: system.working_set,
            ram_free: system.ram_free,
            commit: system.private,
            commit_left: system.commit_left,
        }
    }

    /// Temperatures and real Reflex latency for the panel, from atomics and a
    /// passive read-only HWiNFO64 mapping.
    pub fn thermals(&self) -> Thermals {
        Thermals {
            gpu_c: crate::machine::card::card_clocks::temperature_c(),
            cpu_c: hwinfo_cpu_temp().map(u64::from),
            pcl_ms: crate::reflex::pcl_ms(),
            reflex: crate::reflex::active(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hwinfo_cpu_temp_picks_cpu_tctl_tdie() {
        let mut buf = vec![0u8; 44 + 2 * 316];
        buf[0..4].copy_from_slice(&0x5369_5748u32.to_le_bytes());
        buf[32..36].copy_from_slice(&44u32.to_le_bytes());
        buf[36..40].copy_from_slice(&316u32.to_le_bytes());
        buf[40..44].copy_from_slice(&2u32.to_le_bytes());
        // Entry 0: GPU temperature (ignored).
        let e0 = 44;
        buf[e0..e0 + 4].copy_from_slice(&1u32.to_le_bytes());
        buf[e0 + 12..e0 + 27].copy_from_slice(b"GPU Temperature");
        buf[e0 + 284..e0 + 292].copy_from_slice(&71.0f64.to_le_bytes());
        // Entry 1: Ryzen Tctl/Tdie.
        let e1 = 44 + 316;
        buf[e1..e1 + 4].copy_from_slice(&1u32.to_le_bytes());
        buf[e1 + 12..e1 + 27].copy_from_slice(b"CPU (Tctl/Tdie)");
        buf[e1 + 284..e1 + 292].copy_from_slice(&64.6f64.to_le_bytes());
        assert_eq!(parse_hwinfo_cpu_temp(&buf), Some(65));
        // A corrupted signature is rejected.
        buf[0] = 0;
        assert_eq!(parse_hwinfo_cpu_temp(&buf), None);
    }
}
