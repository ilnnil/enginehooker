//! NVIDIA's Ray Reconstruction beside DLSS super resolution. Off by default;
//! `ENGINEHOOK_DLSS_RR=1` (or `on` / `true`) overrides the configured switch.
//!
//! When it runs, the title's G-buffer pass is noted from its render-target
//! views, the reflection filter pass supplies `hit_in` (`R16G16_FLOAT`) and
//! `owner_in` (`R32_UINT`), the verified title camera supplies `WorldToView` /
//! `ViewToClip` / exact `N·V`, four guide textures are built with our compute
//! pass (`shaders/dlss_rr_guides.hlsl`), and NGX feature 13 evaluates the
//! picture with those guides. When surfaces or the feature are absent,
//! `try_run` returns `false` and `upscale` runs plain super resolution.

use std::collections::{HashMap, VecDeque};
use std::ffi::CStr;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError, RwLock};

use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use super::ngx::{Ngx, RAY_RECONSTRUCTION, Words};
use super::upscale::{self, Picture};
use super::Features;
use crate::framegen::camera::Matrices;
use crate::pipeline::{ShaderBytecode, ShaderStage};
use crate::present::{State, transition};

static GUIDE_CODE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/dlss_rr_guides.dxil"));

const DEFAULT_RR_PRESET: u32 = 5;

/// DLSS create flags for Ray Reconstruction: exposure comes from the guide,
/// so the AutoExposure bit (64) is cleared while the rest match super resolution.
fn rr_feature_flags(flags: u32) -> u32 {
    upscale::feature_flags(flags, true) & !(1 << 6)
}

const MAX_FAILURES: u32 = 15;
const FRAMES: u64 = 16;
const FRESH: u64 = 12;
const SURFACE_RING: usize = 16;
const TABLES: u32 = 8;
const PER_TABLE: u32 = 10; // 6 SRVs (t0..t5) + 4 UAVs (u0..u3)
const GUIDE_WORDS: usize = 18;
const NOV: f32 = 0.5;

/// Reflection-filter pipeline roles tagged on `PipelineObject` at PSO creation.
pub const ROLE_NONE: u8 = 0;
pub const ROLE_FILTERED_COMPUTE: u8 = 1;
pub const ROLE_FILTERED_GRAPHICS: u8 = 2;

/// Darner blake3-be64 shader hashes for the title's reflection filter passes.
const FILTERED_GROUPS: u64 = 0x6338_1c32_50b2_87fa;
const FILTERED_VS: u64 = 0x66d4_8483_2187_660b;
const FILTERED_PIXELS: [u64; 2] = [0xb0b1_3939_3368_8a5a, 0x791a_92af_b55b_daf6];

fn shader_hash(bytes: &[u8]) -> u64 {
    let hash = blake3::hash(bytes);
    u64::from_be_bytes(*hash.as_bytes().first_chunk::<8>().expect("32 >= 8"))
}

fn classify_compute_hash(hash: u64) -> u8 {
    if hash == FILTERED_GROUPS { ROLE_FILTERED_COMPUTE } else { ROLE_NONE }
}

fn classify_graphics_hashes(vs: Option<u64>, ps: Option<u64>) -> u8 {
    match (vs, ps) {
        (Some(FILTERED_VS), Some(p)) if FILTERED_PIXELS.contains(&p) => ROLE_FILTERED_GRAPHICS,
        _ => ROLE_NONE,
    }
}

/// Tags a compute pipeline at PSO creation; zero work when RR is disabled.
pub fn classify_compute_shader(bytes: &[u8]) -> u8 {
    if !wanted() {
        return ROLE_NONE;
    }
    let role = classify_compute_hash(shader_hash(bytes));
    if role != ROLE_NONE {
        enginehook_telemetry::once! {
            tracing::info!(role, "dlss: RR matched reflection filter compute shader (FILTERED_GROUPS)");
        }
    }
    role
}

/// Tags a graphics pipeline at PSO creation; zero work when RR is disabled.
pub fn classify_graphics_shaders(stages: &[ShaderBytecode<'_>]) -> u8 {
    if !wanted() {
        return ROLE_NONE;
    }
    let mut vs = None;
    let mut ps = None;
    for stage in stages {
        match stage.stage {
            ShaderStage::Vertex => vs = Some(shader_hash(stage.bytes)),
            ShaderStage::Pixel => ps = Some(shader_hash(stage.bytes)),
            _ => {}
        }
    }
    let role = classify_graphics_hashes(vs, ps);
    if role != ROLE_NONE {
        enginehook_telemetry::once! {
            tracing::info!(role, "dlss: RR matched reflection filter graphics shader (FILTERED)");
        }
    }
    role
}

fn wanted_in(value: Option<&str>) -> bool {
    value.map(str::trim).is_some_and(|v| v.eq_ignore_ascii_case("1") || v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true"))
}

static WANTED: AtomicBool = AtomicBool::new(false);
static RAW_FULL: AtomicBool = AtomicBool::new(false);

/// Sets whether Ray Reconstruction is asked for before the game runs; an
/// explicitly set `ENGINEHOOK_DLSS_RR` still wins.
pub fn set_wanted(on: bool) {
    WANTED.store(on, Ordering::Release);
}

pub fn wanted() -> bool {
    static ENV: std::sync::LazyLock<Option<bool>> = std::sync::LazyLock::new(|| {
        std::env::var("ENGINEHOOK_DLSS_RR").ok().map(|value| wanted_in(Some(value.as_str())))
    });
    (*ENV).unwrap_or_else(|| WANTED.load(Ordering::Acquire))
}

/// Records whether raw full-grid reflection bypass patches are active (bit 31
/// ray-sent flag and negative-distance sky miss encoding in `hit_in`/`owner_in`).
pub fn set_raw_full(on: bool) {
    RAW_FULL.store(on, Ordering::Release);
}

fn raw_full() -> bool {
    RAW_FULL.load(Ordering::Acquire)
}

fn preset_in(value: Option<&str>) -> u32 {
    let Some(raw) = value.map(str::trim).filter(|s| !s.is_empty()) else { return DEFAULT_RR_PRESET };
    if raw.eq_ignore_ascii_case("default") || raw.eq_ignore_ascii_case("auto") || raw == "0" {
        return 0;
    }
    match raw.to_ascii_uppercase().as_str() {
        "D" | "4" => 4,
        "E" | "5" => 5,
        "F" | "6" => 6,
        _ => DEFAULT_RR_PRESET,
    }
}

/// Boot-time RR preset; an explicitly set `ENGINEHOOK_DLSS_RR_PRESET` still wins.
static PRESET: AtomicU32 = AtomicU32::new(DEFAULT_RR_PRESET);

/// Sets the Ray Reconstruction preset before the upscaler is made.
pub fn set_preset(preset: u32) {
    PRESET.store(preset, Ordering::Release);
}

fn preset() -> u32 {
    static ENV: std::sync::LazyLock<Option<u32>> = std::sync::LazyLock::new(|| {
        std::env::var("ENGINEHOOK_DLSS_RR_PRESET").ok().map(|value| preset_in(Some(value.as_str())))
    });
    (*ENV).unwrap_or_else(|| PRESET.load(Ordering::Acquire))
}

#[cfg(test)]
fn preset_with(env: Option<&str>, configured: impl FnOnce() -> u32) -> u32 {
    match env {
        Some(value) => preset_in(Some(value)),
        None => configured(),
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone)]
struct ViewInfo {
    resource: ID3D12Resource,
    format: i32,
    width: u32,
    height: u32,
}

impl ViewInfo {
    fn of(resource: &ID3D12Resource, format: i32) -> Self {
        // SAFETY: a live resource, asked once when the view is made.
        let d = unsafe { resource.GetDesc() };
        Self { resource: resource.clone(), format, width: d.Width as u32, height: d.Height }
    }

    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

struct Surfaces {
    size: (u32, u32),
    textures: [ID3D12Resource; 3],
}

struct Mirrored {
    frame: u64,
    depth_raw: usize,
    size: (u32, u32),
    hit: ID3D12Resource,
    owner: ID3D12Resource,
}

/// 65,536-bit (8 KiB) lock-free 2-hash bloom filter over CPU source handles of
/// tracked reflection `R16G16_FLOAT` / `R32_UINT` Texture2D SRVs. With only a
/// few dozen tracked reflection textures, false-positive rate is < 3e-6, so
/// >99.999% of descriptor fills/copies take zero locks and zero allocations.
const BLOOM_WORDS: usize = 1024;
const BLOOM_BITS: usize = BLOOM_WORDS * 64;
static SRV_BLOOM: [AtomicU64; BLOOM_WORDS] = [const { AtomicU64::new(0) }; BLOOM_WORDS];
static SRV_TRACKED_COUNT: AtomicU32 = AtomicU32::new(0);

/// Dense lock-free identity-heap slot table (`1_048_576` slots × 2 B = 2 MiB,
/// lazily allocated only when RR is enabled) plus a 128-byte dirty-page bitset
/// (`1024` slots per page) so untracked fills skip touching the 2 MiB array.
const PLACED_SLOT_COUNT: usize = 1 << 20;
const PAGE_SHIFT: usize = 10;
const PAGE_WORDS: usize = (PLACED_SLOT_COUNT >> PAGE_SHIFT) / 64;
static PLACED_SLOTS: OnceLock<Box<[AtomicU16]>> = OnceLock::new();
static PLACED_PAGES: [AtomicU64; PAGE_WORDS] = [const { AtomicU64::new(0) }; PAGE_WORDS];

/// Small read-mostly table of tracked reflection SRVs (typically ~10–40 entries).
#[derive(Default)]
struct SrvTable {
    by_handle: HashMap<usize, u16>,
    entries: Vec<ViewInfo>,
}

static SRV_TABLE: OnceLock<RwLock<SrvTable>> = OnceLock::new();

fn srv_table() -> &'static RwLock<SrvTable> {
    SRV_TABLE.get_or_init(|| RwLock::new(SrvTable::default()))
}

fn placed_slots() -> &'static [AtomicU16] {
    PLACED_SLOTS
        .get_or_init(|| (0..PLACED_SLOT_COUNT).map(|_| AtomicU16::new(0)).collect::<Vec<_>>().into_boxed_slice())
}

#[inline]
fn page_dirty(index: u32) -> bool {
    let page = (index as usize) >> PAGE_SHIFT;
    let word = page >> 6;
    word < PAGE_WORDS && (PLACED_PAGES[word].load(Ordering::Relaxed) & (1u64 << (page & 63))) != 0
}

#[inline]
fn mark_page_dirty(index: u32) {
    let page = (index as usize) >> PAGE_SHIFT;
    let word = page >> 6;
    if word < PAGE_WORDS {
        let mask = 1u64 << (page & 63);
        if PLACED_PAGES[word].load(Ordering::Relaxed) & mask == 0 {
            PLACED_PAGES[word].fetch_or(mask, Ordering::Relaxed);
        }
    }
}

#[inline]
fn placed_slot_store(index: u32, id: u16) {
    let slots = placed_slots();
    if let Some(slot) = slots.get(index as usize) {
        if id != 0 {
            mark_page_dirty(index);
            slot.store(id, Ordering::Relaxed);
        } else if page_dirty(index) && slot.load(Ordering::Relaxed) != 0 {
            slot.store(0, Ordering::Relaxed);
        }
    }
}

#[inline]
fn placed_slot_load(index: u32) -> u16 {
    if !page_dirty(index) {
        return 0;
    }
    PLACED_SLOTS.get().and_then(|s| s.get(index as usize)).map_or(0, |slot| slot.load(Ordering::Relaxed))
}

#[inline]
fn bloom_hashes(handle: usize) -> [(usize, u64); 2] {
    let x = (handle as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let y = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let idx1 = ((x >> 48) as usize) & (BLOOM_BITS - 1);
    let idx2 = ((y >> 48) as usize) & (BLOOM_BITS - 1);
    [(idx1 >> 6, 1u64 << (idx1 & 63)), (idx2 >> 6, 1u64 << (idx2 & 63))]
}

#[inline]
fn bloom_set(handle: usize) {
    for (word, mask) in bloom_hashes(handle) {
        SRV_BLOOM[word].fetch_or(mask, Ordering::Release);
    }
}

#[inline]
fn bloom_maybe(handle: usize) -> bool {
    let [(w1, m1), (w2, m2)] = bloom_hashes(handle);
    (SRV_BLOOM[w1].load(Ordering::Relaxed) & m1) != 0 && (SRV_BLOOM[w2].load(Ordering::Relaxed) & m2) != 0
}

/// Whether `format` is one of the reflection-filter SRV formats RR tracks
/// (`R16G16_FLOAT` hit distance or `R32_UINT` ray owner).
#[inline]
pub fn tracks_srv_format(format: i32) -> bool {
    matches!(DXGI_FORMAT(format), DXGI_FORMAT_R16G16_FLOAT | DXGI_FORMAT_R32_UINT)
}

#[derive(Default)]
struct Capture {
    rtvs: HashMap<usize, ViewInfo>,
    dsvs: HashMap<usize, ViewInfo>,
    surfaces: HashMap<usize, Surfaces>,
    order: VecDeque<usize>,
    /// Recent reflection-filter `hit_in` + `owner_in` captures.
    mirrored: VecDeque<Mirrored>,
}

static CAPTURE: OnceLock<Mutex<Capture>> = OnceLock::new();

fn capture() -> &'static Mutex<Capture> {
    CAPTURE.get_or_init(|| Mutex::new(Capture::default()))
}

/// Noted from `CreateRenderTargetView`; the native handle is `note`'s key.
pub fn note_rtv(handle: usize, resource: Option<&ID3D12Resource>, format: i32) {
    if !wanted() {
        return;
    }
    let mut c = lock(capture());
    match resource {
        Some(r) => c.rtvs.insert(handle, ViewInfo::of(r, format)),
        None => c.rtvs.remove(&handle),
    };
}

/// Noted from `CreateDepthStencilView`; keyed like `note_om`'s depth handle.
pub fn note_dsv(handle: usize, resource: &ID3D12Resource, format: i32) {
    if !wanted() {
        return;
    }
    lock(capture()).dsvs.insert(handle, ViewInfo::of(resource, format));
}

/// Noted from `CreateShaderResourceView` for candidate reflection 2D SRVs.
/// Filters to `R16G16_FLOAT` / `R32_UINT` textures >= 256x144 so the tracked
/// table stays tiny (~10–40 entries) and descriptor fills stay lock-free.
pub fn note_srv(src_handle: usize, placed_index: Option<u32>, resource: &ID3D12Resource, view_format: i32) {
    if !wanted() {
        return;
    }
    // SAFETY: live resource for this view-creation call.
    let d = unsafe { resource.GetDesc() };
    let fmt = if view_format != 0 { view_format } else { d.Format.0 };
    if !tracks_srv_format(fmt) || d.Width < 256 || d.Height < 144 {
        forget_srv(src_handle, placed_index);
        return;
    }
    let raw = resource.as_raw();
    let (w, h) = (d.Width as u32, d.Height);
    let id = {
        let mut table = srv_table().write().unwrap_or_else(PoisonError::into_inner);
        let existing = table
            .entries
            .iter()
            .position(|e| e.resource.as_raw() == raw && e.format == fmt && e.width == w && e.height == h)
            .map(|idx| (idx + 1) as u16);
        let id = match existing {
            Some(id) => id,
            None => {
                if table.entries.len() >= u16::MAX as usize {
                    return;
                }
                table.entries.push(ViewInfo { resource: resource.clone(), format: fmt, width: w, height: h });
                table.entries.len() as u16
            }
        };
        if table.by_handle.insert(src_handle, id).is_none() {
            SRV_TRACKED_COUNT.fetch_add(1, Ordering::Release);
        }
        id
    };
    bloom_set(src_handle);
    if let Some(index) = placed_index {
        placed_slot_store(index, id);
    }
}

/// Clears any stale tracked entry if a previously tracked SRV slot is overwritten
/// with an untracked format/resource. Completely lock-free for >99.999% of calls.
pub fn forget_srv(src_handle: usize, placed_index: Option<u32>) {
    if let Some(index) = placed_index {
        placed_slot_store(index, 0);
    }
    if SRV_TRACKED_COUNT.load(Ordering::Acquire) == 0 || !bloom_maybe(src_handle) {
        return;
    }
    let present = srv_table().read().unwrap_or_else(PoisonError::into_inner).by_handle.contains_key(&src_handle);
    if present {
        let mut table = srv_table().write().unwrap_or_else(PoisonError::into_inner);
        if table.by_handle.remove(&src_handle).is_some() {
            SRV_TRACKED_COUNT.fetch_sub(1, Ordering::Release);
        }
    }
}

/// Propagates tracked reflection SRVs across `FillBatch::submit` / `submit_shared`.
/// Lock-free and allocation-free on the hot path across all recording threads.
pub fn note_srv_fill(words: &[(u32, u32)], sources: &[D3D12_CPU_DESCRIPTOR_HANDLE]) {
    if SRV_TRACKED_COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    let slots = placed_slots();
    let mut any_hit = false;
    for (&(index, _), src) in words.iter().zip(sources) {
        if bloom_maybe(src.ptr) {
            any_hit = true;
        } else if page_dirty(index)
            && let Some(slot) = slots.get(index as usize)
            && slot.load(Ordering::Relaxed) != 0
        {
            slot.store(0, Ordering::Relaxed);
        }
    }
    if !any_hit {
        return;
    }
    let table = srv_table().read().unwrap_or_else(PoisonError::into_inner);
    for (&(index, _), src) in words.iter().zip(sources) {
        if bloom_maybe(src.ptr) {
            let id = table.by_handle.get(&src.ptr).copied().unwrap_or(0);
            placed_slot_store(index, id);
        }
    }
}

/// Propagates tracked reflection SRVs across `CopyDescriptorsSimple`.
/// Lock-free and allocation-free unless a source hits the 65,536-bit bloom filter.
pub fn note_srv_copy(src_start: usize, dst_placed: Option<u32>, dst_native: Option<usize>, count: u32) {
    if SRV_TRACKED_COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    let stride = crate::descriptor::ENGINE_DESCRIPTOR_BYTES as usize;
    let mut any_hit = false;
    for k in 0..count {
        let src = src_start + k as usize * stride;
        if bloom_maybe(src) {
            any_hit = true;
        } else if let Some(base) = dst_placed {
            placed_slot_store(base + k, 0);
        }
    }
    if !any_hit {
        return;
    }
    let mut native_updates: Vec<(usize, u16)> = Vec::new();
    {
        let table = srv_table().read().unwrap_or_else(PoisonError::into_inner);
        for k in 0..count {
            let src = src_start + k as usize * stride;
            if !bloom_maybe(src) {
                continue;
            }
            let id = table.by_handle.get(&src).copied().unwrap_or(0);
            if let Some(base) = dst_placed {
                placed_slot_store(base + k, id);
            }
            if let Some(dst_base) = dst_native {
                let dst = dst_base + k as usize * stride;
                if id != 0 {
                    if table.by_handle.get(&dst).copied() != Some(id) {
                        native_updates.push((dst, id));
                    }
                } else if bloom_maybe(dst) && table.by_handle.contains_key(&dst) {
                    native_updates.push((dst, 0));
                }
            }
        }
    }
    if !native_updates.is_empty() {
        let mut table = srv_table().write().unwrap_or_else(PoisonError::into_inner);
        for (dst, id) in native_updates {
            if id != 0 {
                if table.by_handle.insert(dst, id).is_none() {
                    SRV_TRACKED_COUNT.fetch_add(1, Ordering::Release);
                }
                bloom_set(dst);
            } else if table.by_handle.remove(&dst).is_some() {
                SRV_TRACKED_COUNT.fetch_sub(1, Ordering::Release);
            }
        }
    }
}

fn note_filtered(_word0: Option<u32>, word1: Option<u32>, hit_slot: u32, owner_slot: u32, viewport: Option<(u32, u32)>) {
    let Some(w1) = word1 else { return };
    let table1 = w1 / crate::descriptor::ENGINE_DESCRIPTOR_BYTES;
    let hit_id = placed_slot_load(table1 + hit_slot);
    let owner_id = placed_slot_load(table1 + owner_slot);
    if hit_id == 0 || owner_id == 0 {
        enginehook_telemetry::once! {
            tracing::info!(
                w1,
                table1,
                hit_slot,
                owner_slot,
                hit_id,
                owner_id,
                tracked = SRV_TRACKED_COUNT.load(Ordering::Relaxed),
                "dlss: RR reflection filter dispatch saw untracked hit/owner slots"
            );
        }
        return;
    }
    let (hit, owner) = {
        let table = srv_table().read().unwrap_or_else(PoisonError::into_inner);
        let Some(hit) = table.entries.get((hit_id - 1) as usize).cloned() else { return };
        let Some(owner) = table.entries.get((owner_id - 1) as usize).cloned() else { return };
        (hit, owner)
    };
    if hit.format != DXGI_FORMAT_R16G16_FLOAT.0 || owner.format != DXGI_FORMAT_R32_UINT.0 || hit.size() != owner.size() {
        enginehook_telemetry::once! {
            tracing::info!(
                hit_fmt = hit.format,
                owner_fmt = owner.format,
                hit_size = ?hit.size(),
                owner_size = ?owner.size(),
                "dlss: RR reflection filter slot format/size mismatch"
            );
        }
        return;
    }
    let frame = crate::console::device::frame_token();
    let size = viewport.unwrap_or_else(|| hit.size());
    let mut c = lock(capture());
    c.mirrored.retain(|m| m.size != size);
    if c.mirrored.len() >= SURFACE_RING {
        c.mirrored.pop_front();
    }
    c.mirrored.push_back(Mirrored {
        frame,
        depth_raw: 0,
        size,
        hit: hit.resource,
        owner: owner.resource,
    });
}

/// Noted from `Dispatch` when the bound compute pipeline is `FILTERED_GROUPS`.
pub fn note_filtered_compute(word0: Option<u32>, word1: Option<u32>) {
    note_filtered(word0, word1, 2, 4, None);
}

/// Noted from `Draw*` when the bound graphics pipeline is `FILTERED`.
pub fn note_filtered_graphics(word0: Option<u32>, word1: Option<u32>, viewport: Option<(u32, u32)>) {
    note_filtered(word0, word1, 1, 4, viewport);
}

fn mirrored_fits(hit_size: (u32, u32), render: (u32, u32)) -> bool {
    let half = (render.0.div_ceil(2), render.1.div_ceil(2));
    hit_size == render || hit_size == half
}

fn find_mirrored(depth_raw: usize, render: (u32, u32), token: u64) -> Option<[ID3D12Resource; 2]> {
    let c = lock(capture());
    let fits = |m: &&Mirrored| {
        if token.abs_diff(m.frame) > FRESH {
            return false;
        }
        // SAFETY: live D3D12 resources held in the ring.
        let (hd, od) = unsafe { (m.hit.GetDesc(), m.owner.GetDesc()) };
        let hs = (hd.Width as u32, hd.Height);
        let os = (od.Width as u32, od.Height);
        hs == os && mirrored_fits(hs, render)
    };
    let chosen = c
        .mirrored
        .iter()
        .rev()
        .find(|m| m.depth_raw == depth_raw && fits(m))
        .or_else(|| c.mirrored.iter().rev().find(|m| fits(m)))?;
    Some([chosen.hit.clone(), chosen.owner.clone()])
}

/// Noted from `OMSetRenderTargets` with six colour targets: the title's
/// deferred G-buffer (`R8G8B8A8_UNORM_SRGB` then five `R8G8B8A8_UNORM`, all at
/// depth's size). Only the first three planes are kept (albedo, normal, spec).
pub fn note_om(colors: &[D3D12_CPU_DESCRIPTOR_HANDLE], depth: D3D12_CPU_DESCRIPTOR_HANDLE) {
    if !wanted() {
        return;
    }
    if colors.len() != 6 {
        return;
    }
    let mut c = lock(capture());
    let Some(depth_info) = c.dsvs.get(&depth.ptr).cloned() else { return };
    let mut found: Vec<ViewInfo> = Vec::with_capacity(3);
    let mut formats_ok = true;
    let mut sizes_ok = true;
    for (i, handle) in colors.iter().enumerate() {
        let Some(info) = c.rtvs.get(&handle.ptr) else {
            formats_ok = false;
            break;
        };
        let want = if i == 0 { DXGI_FORMAT_R8G8B8A8_UNORM_SRGB.0 } else { DXGI_FORMAT_R8G8B8A8_UNORM.0 };
        formats_ok &= info.format == want;
        sizes_ok &= info.size() == depth_info.size();
        if i < 3 {
            found.push(info.clone());
        }
    }
    if !formats_ok || !sizes_ok || found.len() != 3 {
        return;
    }
    let key = depth_info.resource.as_raw() as usize;
    c.order.retain(|k| *k != key);
    c.surfaces.insert(
        key,
        Surfaces { size: depth_info.size(), textures: [found[0].resource.clone(), found[1].resource.clone(), found[2].resource.clone()] },
    );
    c.order.push_back(key);
    while c.order.len() > SURFACE_RING {
        if let Some(old) = c.order.pop_front() {
            c.surfaces.remove(&old);
        }
    }
}

fn find_surfaces(depth_raw: usize, size: (u32, u32)) -> Option<[ID3D12Resource; 3]> {
    let c = lock(capture());
    if let Some(s) = c.surfaces.get(&depth_raw)
        && s.size == size
    {
        return Some([s.textures[0].clone(), s.textures[1].clone(), s.textures[2].clone()]);
    }
    for key in c.order.iter().rev() {
        if let Some(s) = c.surfaces.get(key)
            && s.size == size
        {
            return Some([s.textures[0].clone(), s.textures[1].clone(), s.textures[2].clone()]);
        }
    }
    None
}

const GUIDE_FORMATS: [DXGI_FORMAT; 4] = [
    DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_FORMAT_R16_FLOAT,
];

struct GuideSet {
    size: (u32, u32),
    textures: [ID3D12Resource; 4],
    state: State,
}

struct GuidePass {
    device: ID3D12Device,
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    heap: ID3D12DescriptorHeap,
    step: u32,
    guides: Option<GuideSet>,
    retired: Vec<(u64, Vec<ID3D12Resource>)>,
}

fn guide_constants(size: (u32, u32), nov: f32, camera: Option<&Matrices>, hit_flags: u32) -> [u32; GUIDE_WORDS] {
    let mut w = [0u32; GUIDE_WORDS];
    w[0] = size.0;
    w[1] = size.1;
    w[2] = nov.to_bits();
    if let Some(cam) = camera {
        w[3] = 1;
        w[4] = cam.right[0].to_bits();
        w[5] = cam.right[1].to_bits();
        w[6] = cam.right[2].to_bits();
        w[7] = cam.scale_x.to_bits();
        w[8] = cam.up[0].to_bits();
        w[9] = cam.up[1].to_bits();
        w[10] = cam.up[2].to_bits();
        w[11] = cam.scale_y.to_bits();
        w[12] = cam.back[0].to_bits();
        w[13] = cam.back[1].to_bits();
        w[14] = cam.back[2].to_bits();
        w[15] = hit_flags;
        w[16] = cam.depth_scale.to_bits();
        w[17] = cam.depth_bias.to_bits();
    }
    w
}

fn guide_root_signature(device: &ID3D12Device) -> Result<ID3D12RootSignature, String> {
    let range = |kind, reg: u32, n: u32, at| D3D12_DESCRIPTOR_RANGE {
        RangeType: kind,
        NumDescriptors: n,
        BaseShaderRegister: reg,
        RegisterSpace: 0,
        OffsetInDescriptorsFromTableStart: at,
    };
    let ranges = [
        range(D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 0, 6, 0),
        range(D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 0, 4, 6),
    ];
    let parameters = [
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                    NumDescriptorRanges: ranges.len() as u32,
                    pDescriptorRanges: ranges.as_ptr(),
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 0,
                    RegisterSpace: 0,
                    Num32BitValues: GUIDE_WORDS as u32,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
    ];
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: parameters.len() as u32,
        pParameters: parameters.as_ptr(),
        ..Default::default()
    };
    let mut blob: Option<ID3DBlob> = None;
    // SAFETY: `desc` and its arrays live for the call.
    unsafe { D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1_0, &mut blob, None) }
        .map_err(|e| format!("root-sig: {e}"))?;
    let blob = blob.ok_or_else(|| "root-sig: no blob".to_owned())?;
    // SAFETY: the blob is alive for the borrow, the device live.
    unsafe {
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device.CreateRootSignature(0, bytes).map_err(|e| format!("create-root-sig: {e}"))
    }
}

impl GuidePass {
    fn new(device: &ID3D12Device) -> Result<Self, String> {
        let root = guide_root_signature(device)?;
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            // SAFETY: a borrowed pointer in a `ManuallyDrop` slot; `root` outlives it.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: GUIDE_CODE.as_ptr().cast(), BytecodeLength: GUIDE_CODE.len() },
            ..Default::default()
        };
        let heap = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: PER_TABLE * TABLES,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            NodeMask: 0,
        };
        // SAFETY: a live device and complete descriptions.
        unsafe {
            let pso = device.CreateComputePipelineState(&desc).map_err(|e| format!("pso: {e}"))?;
            let heap: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&heap).map_err(|e| format!("heap: {e}"))?;
            let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
            Ok(Self { device: device.clone(), root, pso, heap, step, guides: None, retired: Vec::new() })
        }
    }

    fn make_guides(&self, size: (u32, u32)) -> Result<[ID3D12Resource; 4], String> {
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let mut out: Vec<ID3D12Resource> = Vec::with_capacity(4);
        for format in GUIDE_FORMATS {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: size.0.into(),
                Height: size.1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            };
            let mut made: Option<ID3D12Resource> = None;
            // SAFETY: a live device and complete descriptions.
            unsafe {
                hr2(self.device.CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    None,
                    &mut made,
                ))?;
            }
            out.push(made.ok_or_else(|| "guide: null resource".to_owned())?);
        }
        out.try_into().map_err(|_| "guide: count mismatch".to_owned())
    }

    fn guides_for(&mut self, size: (u32, u32), token: u64) -> Result<[ID3D12Resource; 4], String> {
        self.retired.retain(|(left, _)| token.saturating_sub(*left) <= 16);
        if let Some(g) = self.guides.as_ref()
            && g.size == size
        {
            return Ok(g.textures.clone());
        }
        if let Some(old) = self.guides.take() {
            self.retired.push((token, old.textures.to_vec()));
        }
        let textures = self.make_guides(size)?;
        self.guides = Some(GuideSet {
            size,
            textures: textures.clone(),
            state: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        });
        Ok(textures)
    }

    /// Converts `inputs` (albedo, normals+gloss, specular) and optional reflection
    /// hit/owner + depth textures into four RR guides (`albedo`, `spec_albedo`,
    /// `normals+roughness`, `hit_distance`). Resting state of the guides after a
    /// call is `NON_PIXEL_SHADER_RESOURCE`.
    #[allow(clippy::too_many_arguments)]
    fn record(
        &mut self,
        list: &ID3D12GraphicsCommandList,
        inputs: [&ID3D12Resource; 3],
        mirrored: Option<[&ID3D12Resource; 2]>,
        depth: Option<(&ID3D12Resource, DXGI_FORMAT)>,
        size: (u32, u32),
        token: u64,
        nov: f32,
        camera: Option<&Matrices>,
        raw_full_grid: bool,
    ) -> Result<[ID3D12Resource; 4], String> {
        let textures = self.guides_for(size, token)?;
        let table = (token % u64::from(TABLES)) as u32;
        let first = PER_TABLE * table;
        let srv = |format: DXGI_FORMAT| D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, PlaneSlice: 0, ResourceMinLODClamp: 0.0 },
            },
        };
        let s0 = srv(DXGI_FORMAT_R8G8B8A8_UNORM_SRGB);
        let s1 = srv(DXGI_FORMAT_R8G8B8A8_UNORM);
        let s2 = srv(DXGI_FORMAT_R8G8B8A8_UNORM);
        let s3 = srv(DXGI_FORMAT_R16G16_FLOAT);
        let s4 = srv(DXGI_FORMAT_R32_UINT);
        let s5 = srv(depth.map_or(DXGI_FORMAT_R32_FLOAT, |(_, f)| f));
        let views = [s0, s1, s2];
        let has_hit = camera.is_some() && mirrored.is_some() && depth.is_some();
        let hit_flags = u32::from(has_hit) | (u32::from(has_hit && raw_full_grid) << 1);
        let constants = guide_constants(size, nov, camera, hit_flags);

        // SAFETY: descriptors in our heap; resources live for the list.
        unsafe {
            let start = self.heap.GetCPUDescriptorHandleForHeapStart().ptr;
            let slot = |n: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start + ((first + n) * self.step) as usize };
            for i in 0..3 {
                self.device.CreateShaderResourceView(inputs[i], Some(&views[i]), slot(i as u32));
            }
            match mirrored {
                Some([hit, owner]) => {
                    self.device.CreateShaderResourceView(hit, Some(&s3), slot(3));
                    self.device.CreateShaderResourceView(owner, Some(&s4), slot(4));
                }
                None => {
                    self.device.CreateShaderResourceView(None::<&ID3D12Resource>, Some(&s3), slot(3));
                    self.device.CreateShaderResourceView(None::<&ID3D12Resource>, Some(&s4), slot(4));
                }
            }
            match depth {
                Some((d, _)) => self.device.CreateShaderResourceView(d, Some(&s5), slot(5)),
                None => self.device.CreateShaderResourceView(None::<&ID3D12Resource>, Some(&s5), slot(5)),
            }
            for i in 0..4 {
                self.device.CreateUnorderedAccessView(&textures[i], None, None, slot(6 + i as u32));
            }
            let mut before: Vec<D3D12_RESOURCE_BARRIER> = Vec::with_capacity(4);
            let mut after: Vec<D3D12_RESOURCE_BARRIER> = Vec::with_capacity(4);
            if let Some(g) = self.guides.as_ref() {
                for t in &g.textures {
                    if g.state != D3D12_RESOURCE_STATE_UNORDERED_ACCESS {
                        before.push(transition(t, g.state, D3D12_RESOURCE_STATE_UNORDERED_ACCESS));
                    }
                    after.push(transition(t, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE));
                }
                if !before.is_empty() {
                    list.ResourceBarrier(&before);
                }
            }
            list.SetDescriptorHeaps(&[Some(self.heap.clone())]);
            list.SetComputeRootSignature(&self.root);
            list.SetPipelineState(&self.pso);
            list.SetComputeRootDescriptorTable(
                0,
                D3D12_GPU_DESCRIPTOR_HANDLE { ptr: self.heap.GetGPUDescriptorHandleForHeapStart().ptr + u64::from(first * self.step) },
            );
            list.SetComputeRoot32BitConstants(1, GUIDE_WORDS as u32, constants.as_ptr().cast(), 0);
            list.Dispatch(size.0.div_ceil(8), size.1.div_ceil(8), 1);
            list.ResourceBarrier(&after);
            if let Some(g) = self.guides.as_mut() {
                g.state = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
            }
        }
        Ok(textures)
    }
}

fn hr2(result: windows::core::Result<()>) -> Result<(), String> {
    result.map_err(|e| format!("d3d12: {e}"))
}

static GUIDES: Mutex<Option<GuidePass>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct For {
    render: (u32, u32),
    output: (u32, u32),
    flags: u32,
    preset: u32,
}

struct Feature {
    made: usize,
    words: Words,
}

static RR: Mutex<Features<For, Feature>> = Mutex::new(Features::new());
static FAILURES: AtomicU32 = AtomicU32::new(0);

const PRESET_NAMES: [&CStr; 6] = [
    c"RayReconstruction.Hint.Render.Preset.DLAA",
    c"RayReconstruction.Hint.Render.Preset.Quality",
    c"RayReconstruction.Hint.Render.Preset.Balanced",
    c"RayReconstruction.Hint.Render.Preset.Performance",
    c"RayReconstruction.Hint.Render.Preset.UltraPerformance",
    c"RayReconstruction.Hint.Render.Preset.UltraQuality",
];

const SUBRECT_BASE: [(&CStr, &CStr); 12] = [
    (c"DLSS.Input.DiffuseAlbedo.Subrect.Base.X", c"DLSS.Input.DiffuseAlbedo.Subrect.Base.Y"),
    (c"DLSS.Input.SpecularAlbedo.Subrect.Base.X", c"DLSS.Input.SpecularAlbedo.Subrect.Base.Y"),
    (c"DLSS.Input.Normals.Subrect.Base.X", c"DLSS.Input.Normals.Subrect.Base.Y"),
    (c"DLSS.Input.Roughness.Subrect.Base.X", c"DLSS.Input.Roughness.Subrect.Base.Y"),
    (c"DLSSD.SpecularHitDistance.Subrect.Base.X", c"DLSSD.SpecularHitDistance.Subrect.Base.Y"),
    (c"DLSSD.ColorBeforeTransparency.Subrect.Base.X", c"DLSSD.ColorBeforeTransparency.Subrect.Base.Y"),
    (c"DLSSD.DepthOfFieldGuide.Subrect.Base.X", c"DLSSD.DepthOfFieldGuide.Subrect.Base.Y"),
    (c"DLSSD.ScreenSpaceSubsurfaceScatteringGuide.Subrect.Base.X", c"DLSSD.ScreenSpaceSubsurfaceScatteringGuide.Subrect.Base.Y"),
    (c"DLSSD.ResponsivityMask.Subrect.Base.X", c"DLSSD.ResponsivityMask.Subrect.Base.Y"),
    (c"DLSS.TransparencyLayer.Subrect.Base.X", c"DLSS.TransparencyLayer.Subrect.Base.Y"),
    (c"DLSS.TransparencyLayerMvecs.Subrect.Base.X", c"DLSS.TransparencyLayerMvecs.Subrect.Base.Y"),
    (c"GBuffer.Normals.Subrect.Base.X", c"GBuffer.Normals.Subrect.Base.Y"),
];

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
            (c"DLSS.Roughness.Mode", 1),
            (c"DLSS.Use.HW.Depth", 1),
        ] {
            words.number(name, value);
        }
        for name in PRESET_NAMES {
            words.number(name, made_for.preset);
        }
        for (name, value) in [
            (c"PerfQualityValue", upscale::quality(made_for.render.0, made_for.output.0)),
            (c"DLSS.Feature.Create.Flags", made_for.flags),
            (c"DLSS.Enable.Output.Subrects", 0),
            (c"FreeMemOnReleaseFeature", 1),
            (c"DLSS.Denoise.Mode", 1),
        ] {
            words.whole(name, value as i32);
        }
        match ngx.make(list, RAY_RECONSTRUCTION, words) {
            Ok(made) => Ok(Feature { made, words }),
            Err(code) => {
                ngx.end(words);
                Err(code)
            }
        }
    }

    fn tell(&self, picture: &Picture<'_>, guides: [&ID3D12Resource; 4], has_hit_distance: bool, anew: bool) {
        let w = self.words;
        w.resource(c"Color", Some(picture.color));
        w.resource(c"Output", Some(picture.output));
        w.resource(c"Depth", Some(picture.depth));
        w.resource(c"MotionVectors", Some(picture.motion));
        w.resource(c"ExposureTexture", picture.exposure);
        let scale = picture.motion_scale.map(|v| upscale::sound(v, v != 0.0, 1.0));
        for (name, value) in [
            (c"Jitter.Offset.X", upscale::sound(picture.jitter[0], true, 0.0)),
            (c"Jitter.Offset.Y", upscale::sound(picture.jitter[1], true, 0.0)),
            (c"MV.Scale.X", scale[0]),
            (c"MV.Scale.Y", scale[1]),
            (c"Sharpness", 0.0),
            (c"DLSS.Pre.Exposure", upscale::sound(picture.pre_exposure, picture.pre_exposure > 0.0, 1.0)),
            (c"DLSS.Exposure.Scale", 1.0),
            (c"FrameTimeDeltaInMsec", upscale::sound(picture.frame_ms, picture.frame_ms >= 0.0, 16.667)),
        ] {
            w.real(name, value);
        }
        w.whole(c"Reset", anew.into());
        w.number(c"DLSS.Render.Subrect.Dimensions.Width", picture.render.0);
        w.number(c"DLSS.Render.Subrect.Dimensions.Height", picture.render.1);
        w.resource(c"DLSS.Input.DiffuseAlbedo", Some(guides[0]));
        w.resource(c"DLSS.Input.SpecularAlbedo", Some(guides[1]));
        w.resource(c"GBuffer.Normals", Some(guides[2]));
        w.resource(c"GBuffer.Roughness", None);
        w.resource(c"DLSSD.SpecularHitDistance", has_hit_distance.then_some(guides[3]));
        for (x, y) in SUBRECT_BASE {
            w.number(x, 0);
            w.number(y, 0);
        }
    }
}

fn identity() -> [[f32; 4]; 4] {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn retire_rr(ngx: &Ngx, rr: &mut Features<For, Feature>, token: u64) {
    for feature in rr.retired(|left| token.saturating_sub(left) > FRAMES) {
        // SAFETY: features from lists of frames the card has finished.
        unsafe { ngx.release(feature.made) };
        ngx.end(feature.words);
    }
}

fn failed() -> bool {
    FAILURES.fetch_add(1, Ordering::Relaxed);
    false
}

/// Runs ray reconstruction on `list`, or answers `false` for plain super
/// resolution. Stops trying after `MAX_FAILURES` failures in a row.
pub(crate) fn try_run(ngx: &Ngx, list: &ID3D12GraphicsCommandList, picture: &Picture<'_>, token: u64) -> bool {
    if !wanted() || FAILURES.load(Ordering::Relaxed) >= MAX_FAILURES {
        return false;
    }
    let Some(core) = super::begun() else { return failed() };
    if core.denoises().is_err() {
        return failed();
    }
    let mut device: Option<ID3D12Device> = None;
    // SAFETY: a live command list on the calling thread.
    if unsafe { list.GetDevice(&mut device) }.is_err() {
        return failed();
    }
    let Some(device) = device else { return failed() };
    let render = picture.render;
    let depth_raw = picture.depth.as_raw() as usize;
    let Some(inputs) = find_surfaces(depth_raw, render) else {
        return false;
    };
    let near_is_one = picture.flags & (1 << 3) != 0;
    let camera = picture.camera.map(|c| c.matrices(near_is_one));
    // SAFETY: `picture.depth` is a live D3D12 resource for this call.
    let depth_fmt = crate::framegen::capture::depth_view(unsafe { picture.depth.GetDesc() }.Format);
    let mirrored = find_mirrored(depth_raw, render, token);
    let has_hit_distance = camera.is_some() && mirrored.is_some() && depth_fmt.is_some();
    if camera.is_some() {
        enginehook_telemetry::once! {
            tracing::info!(?render, near_is_one, "dlss: RR using verified title camera (WorldToView/ViewToClip + exact N·V)");
        }
    }
    if has_hit_distance {
        enginehook_telemetry::once! {
            tracing::info!(?render, raw_full = raw_full(), "dlss: RR binding DLSSD.SpecularHitDistance from reflection pass");
        }
    }

    let guides = {
        let mut slot = lock(&GUIDES);
        if slot.is_none() {
            match GuidePass::new(&device) {
                Ok(pass) => *slot = Some(pass),
                Err(e) => {
                    tracing::warn!(error = %e, "dlss: RR guide pass could not be made; plain super resolution runs");
                    return failed();
                }
            }
        }
        let pass = slot.as_mut().expect("made above");
        let mirrored_refs = mirrored.as_ref().map(|[h, o]| [h, o]);
        let depth_arg = depth_fmt.map(|fmt| (picture.depth, fmt));
        match pass.record(
            list,
            [&inputs[0], &inputs[1], &inputs[2]],
            mirrored_refs,
            depth_arg,
            render,
            token,
            NOV,
            camera.as_ref(),
            raw_full(),
        ) {
            Ok(g) => g,
            Err(e) => {
                tracing::warn!(error = %e, "dlss: RR guide pass failed; plain super resolution runs");
                return failed();
            }
        }
    };

    let mut rr = lock(&RR);
    retire_rr(ngx, &mut rr, token);
    let larger = |a: (u32, u32), b: (u32, u32)| (a.0.max(b.0), a.1.max(b.1));
    let made_for = For {
        render: larger(picture.max_render, picture.render),
        output: picture.max_upscale,
        flags: rr_feature_flags(picture.flags),
        preset: preset(),
    };
    let (feature, anew) = match rr.select(made_for, token, || {
        let began = std::time::Instant::now();
        let feature = Feature::new(ngx, list, made_for)?;
        tracing::info!(
            ?made_for,
            ms = began.elapsed().as_millis() as u64,
            "dlss: ray reconstruction is made"
        );
        Ok(feature)
    }) {
        Ok(ok) => ok,
        Err(code) => {
            tracing::warn!(code = format_args!("{code:#x}"), "dlss: ray reconstruction feature failed; plain super resolution runs");
            return failed();
        }
    };
    feature.tell(picture, [&guides[0], &guides[1], &guides[2], &guides[3]], has_hit_distance, anew || picture.reset);
    let (world_to_view, view_to_clip) = match camera {
        Some(m) => (m.world_to_view, m.view_to_clip),
        None => (identity(), identity()),
    };
    feature.words.pointer(c"WorldToViewMatrix", world_to_view.as_ptr().cast());
    feature.words.pointer(c"ViewToClipMatrix", view_to_clip.as_ptr().cast());
    // SAFETY: a live feature with its own words, on an open list; the stack
    // matrices outlive `ngx.run`, which reads them while it records.
    match unsafe { ngx.run(list, feature.made, feature.words) } {
        Ok(()) => {
            FAILURES.store(0, Ordering::Relaxed);
            true
        }
        Err(code) => {
            tracing::warn!(code = format_args!("{code:#x}"), "dlss: ray reconstruction evaluation failed; plain super resolution runs");
            failed()
        }
    }
}

/// Releases what ray reconstruction holds: called from `upscale::let_go()`.
///
/// # Safety
/// The card is through with every list `try_run` recorded, and none is open.
pub(crate) unsafe fn let_go(ngx: &Ngx) {
    let mut rr = lock(&RR);
    rr.leave(0);
    for feature in rr.retired(|_| true) {
        // SAFETY: by contract, and gone from here.
        unsafe { ngx.release(feature.made) };
        ngx.end(feature.words);
    }
    *lock(&GUIDES) = None;
    let mut c = lock(capture());
    c.surfaces.clear();
    c.order.clear();
    c.mirrored.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rr_switch_parses_1_on_and_true_only() {
        for on in ["1", "on", "ON", "true", "True", " true "] {
            assert!(wanted_in(Some(on)), "{on}");
        }
        for off in [None, Some(""), Some("0"), Some("off"), Some("false"), Some("yes"), Some("2")] {
            assert!(!wanted_in(off), "{off:?}");
        }
    }

    #[test]
    fn the_rr_preset_defaults_to_e_and_parses_d_e_f_and_default() {
        assert_eq!(preset_in(None), 5);
        assert_eq!(preset_in(Some("default")), 0);
        assert_eq!(preset_in(Some("auto")), 0);
        assert_eq!(preset_in(Some("0")), 0);
        assert_eq!(preset_in(Some("D")), 4);
        assert_eq!(preset_in(Some("e")), 5);
        assert_eq!(preset_in(Some("f")), 6);
        assert_eq!(preset_in(Some("junk")), 5);
        assert_eq!(preset_with(None, || 5), 5);
        assert_eq!(preset_with(Some("auto"), || 5), 0);
        assert_eq!(preset_with(Some("f"), || 5), 6);
    }

    #[test]
    fn reflex_env_overrides_configured_mode_only_when_explicit() {
        use crate::reflex::{Mode, boost_wanted_in, wanted_in as reflex_wanted};
        assert!(reflex_wanted(None, Mode::On));
        assert!(reflex_wanted(None, Mode::Boost));
        assert!(!reflex_wanted(None, Mode::Off));
        assert!(!reflex_wanted(Some("0"), Mode::Boost));
        assert!(reflex_wanted(Some("on"), Mode::Off));
        assert!(boost_wanted_in(None, Mode::Boost));
        assert!(!boost_wanted_in(None, Mode::On));
        assert!(!boost_wanted_in(Some("0"), Mode::Boost));
        assert!(boost_wanted_in(Some("1"), Mode::On));
    }

    #[test]
    fn guide_dxil_is_embedded() {
        assert!(GUIDE_CODE.len() > 256, "the build script compiled the guide shader");
    }

    #[test]
    fn rr_feature_flags_clear_auto_exposure() {
        assert_ne!(upscale::feature_flags(0x20, true) & (1 << 6), 0);
        assert_eq!(rr_feature_flags(0x20) & (1 << 6), 0);
        assert_eq!(rr_feature_flags(0x20) & !(1 << 6), upscale::feature_flags(0x20, true) & !(1 << 6));
    }

    #[test]
    fn reflection_filter_shader_hashes_classify_roles() {
        assert_eq!(classify_compute_hash(FILTERED_GROUPS), ROLE_FILTERED_COMPUTE);
        assert_eq!(classify_compute_hash(0x1234), ROLE_NONE);
        assert_eq!(classify_graphics_hashes(Some(FILTERED_VS), Some(FILTERED_PIXELS[0])), ROLE_FILTERED_GRAPHICS);
        assert_eq!(classify_graphics_hashes(Some(FILTERED_VS), Some(FILTERED_PIXELS[1])), ROLE_FILTERED_GRAPHICS);
        assert_eq!(classify_graphics_hashes(Some(FILTERED_VS), Some(0x9999)), ROLE_NONE);
        assert_eq!(classify_graphics_hashes(Some(0x1111), Some(FILTERED_PIXELS[0])), ROLE_NONE);
    }

    #[test]
    fn mirrored_size_matching_accepts_full_and_half_grids_only() {
        assert!(mirrored_fits((1706, 960), (1706, 960)));
        assert!(mirrored_fits((853, 480), (1706, 960)));
        assert!(mirrored_fits((853, 481), (1705, 961)));
        assert!(!mirrored_fits((640, 360), (1706, 960)));
    }

    #[test]
    fn bloom_and_srv_format_tracking_filter_correctly() {
        assert!(tracks_srv_format(DXGI_FORMAT_R16G16_FLOAT.0));
        assert!(tracks_srv_format(DXGI_FORMAT_R32_UINT.0));
        assert!(!tracks_srv_format(DXGI_FORMAT_R32_FLOAT.0));
        assert!(!tracks_srv_format(DXGI_FORMAT_R8G8B8A8_UNORM.0));
        let h = 0x1234_5678_9ab0usize;
        let other = 0x5678_1234_def0usize;
        bloom_set(h);
        assert!(bloom_maybe(h));
        assert!(!bloom_maybe(other));
        placed_slot_store(42_000, 7);
        assert_eq!(placed_slot_load(42_000), 7);
        placed_slot_store(42_000, 0);
        assert_eq!(placed_slot_load(42_000), 0);
    }

    fn encode_like_the_title(n: [f32; 3], gloss: u8) -> [u8; 4] {
        let l1 = n[0].abs() + n[1].abs() + n[2].abs();
        let folded = (-n[2] / l1).clamp(0.0, 1.0);
        let oct = |c: f32| {
            let v = c / l1;
            v + if v >= 0.0 { folded } else { -folded }
        };
        let q = |v: f32| (v * 2047.5 + 2047.5) as u32;
        let p = q(oct(n[1])) << 12 | q(oct(n[0]));
        [gloss, (p & 0xff) as u8, (p >> 8 & 0xff) as u8, (p >> 16 & 0xff) as u8]
    }

    fn env_brdf_approx2(specular: [f32; 3], alpha: f32, nov: f32) -> [f32; 3] {
        let nov = nov.abs();
        let x = [1.0, nov, nov * nov, nov * nov * nov];
        let y = [1.0, alpha, alpha * alpha, alpha * alpha * alpha];
        let m1 = [[0.99044_f32, -1.28514], [1.29678, -0.755907]];
        let m2 = [[1.0_f32, 2.92338, 59.4188], [20.3225, -27.0302, 222.592], [121.563, 626.13, 316.627]];
        let m3 = [[0.0365463_f32, 3.32707], [9.0632, -9.04756]];
        let m4 = [[1.0_f32, 3.59685, -1.36772], [9.04401, -16.3174, 9.22949], [5.56589, 19.7886, -20.2123]];
        let mul2 = |m: [[f32; 2]; 2], v: [f32; 2]| [m[0][0] * v[0] + m[0][1] * v[1], m[1][0] * v[0] + m[1][1] * v[1]];
        let mul3 = |m: [[f32; 3]; 3], v: [f32; 3]| [0, 1, 2].map(|r| m[r][0] * v[0] + m[r][1] * v[1] + m[r][2] * v[2]);
        let dot2 = |a: [f32; 2], b: [f32; 2]| a[0] * b[0] + a[1] * b[1];
        let dot3 = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        let mut bias = dot2(mul2(m1, [x[0], x[1]]), [y[0], y[1]]) / dot3(mul3(m2, [x[0], x[1], x[3]]), [y[0], y[1], y[3]]);
        let scale = dot2(mul2(m3, [x[0], x[1]]), [y[0], y[1]]) / dot3(mul3(m4, [x[0], x[2], x[3]]), [y[0], y[1], y[3]]);
        bias *= (specular[1] * 50.0).clamp(0.0, 1.0);
        specular.map(|s| s * scale.max(0.0) + bias.max(0.0))
    }

    fn f32_to_f16(v: f32) -> u16 {
        let bits = v.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
        let mant = bits & 0x007f_ffff;
        if exp <= 0 {
            sign
        } else if exp >= 31 {
            sign | 0x7c00
        } else {
            sign | ((exp as u16) << 10) | ((mant >> 13) as u16)
        }
    }

    fn f16_to_f32(h: u16) -> f32 {
        let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
        let exp = ((h >> 10) & 0x1f) as i32;
        let mant = (h & 0x3ff) as f32;
        if exp == 0 {
            sign * mant * 2.0f32.powi(-24)
        } else if exp == 31 {
            if mant == 0.0 { sign * f32::INFINITY } else { f32::NAN }
        } else {
            sign * (1.0 + mant / 1024.0) * 2.0f32.powi(exp - 15)
        }
    }

    fn upload_bytes(
        device: &ID3D12Device,
        queue: &ID3D12CommandQueue,
        w: u32,
        h: u32,
        format: DXGI_FORMAT,
        bpp: usize,
        rows: &[u8],
    ) -> ID3D12Resource {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: w.into(),
            Height: h,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let default_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let upload_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() };
        let pitch = (w as usize * bpp).div_ceil(256) * 256;
        let upload_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: (pitch * h as usize) as u64,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        unsafe {
            let mut tex: Option<ID3D12Resource> = None;
            device.CreateCommittedResource(&default_heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut tex).unwrap();
            let tex = tex.unwrap();
            let mut upload: Option<ID3D12Resource> = None;
            device.CreateCommittedResource(&upload_heap, D3D12_HEAP_FLAG_NONE, &upload_desc, D3D12_RESOURCE_STATE_GENERIC_READ, None, &mut upload).unwrap();
            let upload = upload.unwrap();
            let mut at: *mut std::ffi::c_void = std::ptr::null_mut();
            upload.Map(0, None, Some(&mut at)).unwrap();
            let dst_bytes = at.cast::<u8>();
            for y in 0..h as usize {
                let row_len = w as usize * bpp;
                std::ptr::copy_nonoverlapping(rows.as_ptr().add(y * row_len), dst_bytes.add(y * pitch), row_len);
            }
            upload.Unmap(0, None);
            let al: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &al, None).unwrap();
            let src = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&upload),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: format, Width: w, Height: h, Depth: 1, RowPitch: pitch as u32 },
                    },
                },
            };
            let dst = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&tex),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
            std::mem::forget((src.pResource, dst.pResource));
            list.ResourceBarrier(&[transition(&tex, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
            list.Close().unwrap();
            let raw: ID3D12CommandList = Interface::cast(&list).unwrap();
            queue.ExecuteCommandLists(&[Some(raw)]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            queue.Signal(&fence, 1).unwrap();
            crate::fence::wait_raw(&fence, 1, 1, 10_000).unwrap();
            tex
        }
    }

    fn readback_guides(
        device: &ID3D12Device,
        queue: &ID3D12CommandQueue,
        run: &ID3D12GraphicsCommandList,
        guides: &[ID3D12Resource; 4],
        w: u32,
        h: u32,
    ) -> [ID3D12Resource; 4] {
        let readback_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
        let footprint_size = 256u64 * u64::from(h);
        let read_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: footprint_size,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let mut outs: Vec<ID3D12Resource> = Vec::with_capacity(4);
        unsafe {
            for (g, &format) in guides.iter().zip(&GUIDE_FORMATS) {
                let mut b: Option<ID3D12Resource> = None;
                device.CreateCommittedResource(&readback_heap, D3D12_HEAP_FLAG_NONE, &read_desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut b).unwrap();
                let buf = b.unwrap();
                outs.push(buf.clone());
                let src = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(g),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                let dst = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&buf),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: format, Width: w, Height: h, Depth: 1, RowPitch: 256 },
                        },
                    },
                };
                run.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
                std::mem::forget((src.pResource, dst.pResource));
            }
            run.Close().unwrap();
            let raw_list: ID3D12CommandList = Interface::cast(run).unwrap();
            queue.ExecuteCommandLists(&[Some(raw_list)]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            queue.Signal(&fence, 1).unwrap();
            crate::fence::wait_raw(&fence, 1, 1, 10_000).unwrap();
        }
        outs.try_into().unwrap()
    }

    fn texel_rgba16f(buf: &ID3D12Resource, x: usize, y: usize) -> [f32; 4] {
        unsafe {
            let mut at: *mut std::ffi::c_void = std::ptr::null_mut();
            buf.Map(0, None, Some(&mut at)).unwrap();
            let p = at.cast::<u8>().add(y * 256 + x * 8).cast::<u16>();
            let v = [f16_to_f32(p.read()), f16_to_f32(p.add(1).read()), f16_to_f32(p.add(2).read()), f16_to_f32(p.add(3).read())];
            buf.Unmap(0, None);
            v
        }
    }

    fn texel_r16f(buf: &ID3D12Resource, x: usize, y: usize) -> f32 {
        unsafe {
            let mut at: *mut std::ffi::c_void = std::ptr::null_mut();
            buf.Map(0, None, Some(&mut at)).unwrap();
            let p = at.cast::<u8>().add(y * 256 + x * 2).cast::<u16>();
            let v = f16_to_f32(p.read());
            buf.Unmap(0, None);
            v
        }
    }

    fn flatten_u8_4(pixels: &[[u8; 4]]) -> Vec<u8> {
        pixels.iter().flat_map(|p| *p).collect()
    }

    #[test]
    fn the_guide_shader_decodes_sky_and_known_texels_on_warp() {
        let device = &enginehook_contract::test_card::warp().device();
        let mut pass = GuidePass::new(device).expect("the guide pass");
        let (w, h) = (16u32, 8u32);
        let mut albedo_in = vec![[0u8; 4]; (w * h) as usize];
        let mut normals_in = vec![[0u8; 4]; (w * h) as usize];
        let mut spec_in = vec![[0u8; 4]; (w * h) as usize];
        albedo_in[1] = [64, 128, 192, 255];
        let n_raw = [0.3_f32, -0.4, 0.85];
        let n_len = (n_raw[0] * n_raw[0] + n_raw[1] * n_raw[1] + n_raw[2] * n_raw[2]).sqrt();
        let n_unit = [n_raw[0] / n_len, n_raw[1] / n_len, n_raw[2] / n_len];
        normals_in[1] = encode_like_the_title(n_unit, 200);
        spec_in[1] = [128, 64, 32, 255];
        normals_in[2] = [100, 0, 0, 0];

        unsafe {
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default()).unwrap();
            let t_albedo = upload_bytes(device, &queue, w, h, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, 4, &flatten_u8_4(&albedo_in));
            let t_normal = upload_bytes(device, &queue, w, h, DXGI_FORMAT_R8G8B8A8_UNORM, 4, &flatten_u8_4(&normals_in));
            let t_spec = upload_bytes(device, &queue, w, h, DXGI_FORMAT_R8G8B8A8_UNORM, 4, &flatten_u8_4(&spec_in));

            let al: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let run: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &al, None).unwrap();
            let guides = pass.record(&run, [&t_albedo, &t_normal, &t_spec], None, None, (w, h), 0, NOV, None, false).expect("guide record");
            let outs = readback_guides(device, &queue, &run, &guides, w, h);

            let al0 = texel_rgba16f(&outs[0], 0, 0);
            let sp0 = texel_rgba16f(&outs[1], 0, 0);
            let nm0 = texel_rgba16f(&outs[2], 0, 0);
            let hd0 = texel_r16f(&outs[3], 0, 0);
            for (got, want) in [(al0, [0.5, 0.5, 0.5, 1.0]), (sp0, [0.0, 0.0, 0.0, 1.0]), (nm0, [0.0; 4])] {
                for i in 0..4 {
                    assert!((got[i] - want[i]).abs() < 0.002, "sky texel {i}: got {got:?} want {want:?}");
                }
            }
            assert!((hd0 - 65504.0).abs() < 1.0, "sky hit distance {hd0}");
            assert_eq!(texel_r16f(&outs[3], 1, 0), 0.0, "no mirrored bound => hit_out = 0");

            let want_al = [64.0f32, 128.0, 192.0].map(|c| {
                let s = c / 255.0;
                if s <= 0.04045 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
            });
            let got_al = texel_rgba16f(&outs[0], 1, 0);
            for i in 0..3 {
                assert!((got_al[i] - want_al[i]).abs() < 0.01, "albedo[{i}]: got {got_al:?} want {want_al:?}");
            }
            assert!((got_al[3] - 1.0).abs() < 0.002);

            let roughness = 1.0 - 200.0 / 255.0;
            let got_nm = texel_rgba16f(&outs[2], 1, 0);
            assert!((got_nm[3] - roughness).abs() < 0.003, "roughness: {got_nm:?} vs {roughness}");
            let nlen = (got_nm[0] * got_nm[0] + got_nm[1] * got_nm[1] + got_nm[2] * got_nm[2]).sqrt();
            assert!((nlen - 1.0).abs() < 0.005, "unit normal length {nlen}");
            for i in 0..3 {
                assert!((got_nm[i] - n_unit[i]).abs() < 0.01, "normal[{i}]: got {got_nm:?} want {n_unit:?}");
            }

            let sp = [128.0f32 / 255.0, 64.0 / 255.0, 32.0 / 255.0];
            let f0 = sp.map(|s| (s * s) * (2.0 - s * s));
            let want_sp = env_brdf_approx2(f0, roughness * roughness, NOV);
            let got_sp = texel_rgba16f(&outs[1], 1, 0);
            for i in 0..3 {
                assert!((got_sp[i] - want_sp[i]).abs() < 0.01, "spec_albedo[{i}]: got {got_sp:?} want {want_sp:?}");
            }
        }
    }

    #[test]
    fn the_guide_shader_computes_camera_nov_and_full_grid_halo_on_warp() {
        use crate::framegen::camera::Camera;
        let device = &enginehook_contract::test_card::warp().device();
        let mut pass = GuidePass::new(device).expect("the guide pass");
        let (w, h) = (16u32, 8u32);
        let cam = Camera {
            axes: [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]],
            near: 0.15,
            far: 1000.0,
            angle: 60.0,
            aspect: 2.0,
        };
        let mats = cam.matrices(true);

        let mut albedo_in = vec![[128u8; 4]; (w * h) as usize];
        let mut normals_in = vec![[0u8; 4]; (w * h) as usize];
        let mut spec_in = vec![[200u8, 160, 120, 255]; (w * h) as usize];
        let n_face = [0.0f32, 0.0, 1.0]; // faces straight back at camera (+z = back)
        let n_other = [1.0f32, 0.0, 0.0]; // perpendicular normal (must NOT receive halo fill)
        for px in [1usize, 2, 15] {
            normals_in[px] = encode_like_the_title(n_face, 220);
        }
        normals_in[3] = encode_like_the_title(n_other, 220);
        albedo_in[0] = [0; 4];
        spec_in[0] = [0; 4];

        // Depth at linear z = 10.0: d = depth_scale / 10.0 - depth_bias.
        let d_val = mats.depth_scale / 10.0 - mats.depth_bias;
        let depth_f32 = vec![d_val; (w * h) as usize];
        let depth_bytes: Vec<u8> = depth_f32.iter().flat_map(|f| f.to_le_bytes()).collect();

        // Full-grid hit_in (R16G16F): pixel (1,0) has direct hit 12.5; pixel (2,0) & (3,0) missing (0.0).
        let mut hit_bytes = vec![0u8; (w * h) as usize * 4];
        let h12 = f32_to_f16(12.5).to_le_bytes();
        hit_bytes[4] = h12[0];
        hit_bytes[5] = h12[1];
        // owner_in (R32U): 0 = traced (bit 29 clear).
        let owner_bytes = vec![0u8; (w * h) as usize * 4];

        unsafe {
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default()).unwrap();
            let t_albedo = upload_bytes(device, &queue, w, h, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, 4, &flatten_u8_4(&albedo_in));
            let t_normal = upload_bytes(device, &queue, w, h, DXGI_FORMAT_R8G8B8A8_UNORM, 4, &flatten_u8_4(&normals_in));
            let t_spec = upload_bytes(device, &queue, w, h, DXGI_FORMAT_R8G8B8A8_UNORM, 4, &flatten_u8_4(&spec_in));
            let t_hit = upload_bytes(device, &queue, w, h, DXGI_FORMAT_R16G16_FLOAT, 4, &hit_bytes);
            let t_owner = upload_bytes(device, &queue, w, h, DXGI_FORMAT_R32_UINT, 4, &owner_bytes);
            let t_depth = upload_bytes(device, &queue, w, h, DXGI_FORMAT_R32_FLOAT, 4, &depth_bytes);

            let al: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let run: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &al, None).unwrap();
            let guides = pass
                .record(
                    &run,
                    [&t_albedo, &t_normal, &t_spec],
                    Some([&t_hit, &t_owner]),
                    Some((&t_depth, DXGI_FORMAT_R32_FLOAT)),
                    (w, h),
                    1,
                    NOV,
                    Some(&mats),
                    false,
                )
                .expect("guide record with camera+full hit");
            let outs = readback_guides(device, &queue, &run, &guides, w, h);

            // Pixel (1,0): direct hit = 12.5.
            assert!((texel_r16f(&outs[3], 1, 0) - 12.5).abs() < 0.05, "direct hit");
            // Pixel (2,0): missing hit, matching depth & normal => 12x12 halo fills 12.5.
            assert!((texel_r16f(&outs[3], 2, 0) - 12.5).abs() < 0.05, "halo fill hit");
            // Pixel (3,0): perpendicular normal => halo rejects, stays 0.0.
            assert_eq!(texel_r16f(&outs[3], 3, 0), 0.0, "normal mismatch rejects halo");

            // Off-center pixel (15,0): real camera N·V != 0.5, verify analytical EnvBRDFApprox2 match.
            let ndc_x = (15.5 / w as f32) * 2.0 - 1.0;
            let ndc_y = 1.0 - (0.5 / h as f32) * 2.0;
            let rx = ndc_x / mats.scale_x;
            let ry = ndc_y / mats.scale_y;
            let rz = -1.0f32;
            let rlen = (rx * rx + ry * ry + rz * rz).sqrt();
            let nov_real = (-rz / rlen).clamp(0.0, 1.0);
            assert!((nov_real - NOV).abs() > 0.1, "off-center pixel must differ meaningfully from fallback 0.5");
            let sp = [200.0 / 255.0, 160.0 / 255.0, 120.0 / 255.0];
            let f0 = sp.map(|s| (s * s) * (2.0 - s * s));
            let rough = 1.0 - 220.0 / 255.0;
            let want = env_brdf_approx2(f0, rough * rough, nov_real);
            let got = texel_rgba16f(&outs[1], 15, 0);
            for i in 0..3 {
                assert!((got[i] - want[i]).abs() < 0.01, "camera N·V spec[{i}]: got {got:?} want {want:?} (nov={nov_real})");
            }
        }
    }

    #[test]
    fn the_guide_shader_decodes_half_grid_owner_hit_distance_on_warp() {
        use crate::framegen::camera::Camera;
        let device = &enginehook_contract::test_card::warp().device();
        let mut pass = GuidePass::new(device).expect("the guide pass");
        let (w, h) = (16u32, 8u32);
        let (hw, hh) = (w / 2, h / 2);
        let cam = Camera {
            axes: [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]],
            near: 0.15,
            far: 1000.0,
            angle: 60.0,
            aspect: 2.0,
        };
        let mats = cam.matrices(true);

        let albedo_in = vec![[128u8; 4]; (w * h) as usize];
        let normals_in = vec![encode_like_the_title([0.0, 0.0, 1.0], 200); (w * h) as usize];
        let spec_in = vec![[128u8; 4]; (w * h) as usize];
        let d_val = mats.depth_scale / 15.0 - mats.depth_bias;
        let depth_bytes: Vec<u8> = vec![d_val; (w * h) as usize].into_iter().flat_map(f32::to_le_bytes).collect();

        // Half-grid cell (1,0) covers pixels (2..4, 0..2); owner bits (24=0, 25=0) => owner pixel (2,0), hit = 7.25.
        let mut hit_bytes = vec![0u8; (hw * hh) as usize * 4];
        let h7 = f32_to_f16(7.25).to_le_bytes();
        hit_bytes[4] = h7[0];
        hit_bytes[5] = h7[1];
        // Mark all other cells as untraceable (bit 29 set), cell (1,0) traced with owner offset (0,0).
        let mut owners = vec![0x2000_0000u32; (hw * hh) as usize];
        owners[1] = 0u32;
        let owner_bytes: Vec<u8> = owners.into_iter().flat_map(u32::to_le_bytes).collect();

        unsafe {
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default()).unwrap();
            let t_albedo = upload_bytes(device, &queue, w, h, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, 4, &flatten_u8_4(&albedo_in));
            let t_normal = upload_bytes(device, &queue, w, h, DXGI_FORMAT_R8G8B8A8_UNORM, 4, &flatten_u8_4(&normals_in));
            let t_spec = upload_bytes(device, &queue, w, h, DXGI_FORMAT_R8G8B8A8_UNORM, 4, &flatten_u8_4(&spec_in));
            let t_hit = upload_bytes(device, &queue, hw, hh, DXGI_FORMAT_R16G16_FLOAT, 4, &hit_bytes);
            let t_owner = upload_bytes(device, &queue, hw, hh, DXGI_FORMAT_R32_UINT, 4, &owner_bytes);
            let t_depth = upload_bytes(device, &queue, w, h, DXGI_FORMAT_R32_FLOAT, 4, &depth_bytes);

            let al: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let run: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &al, None).unwrap();
            let guides = pass
                .record(
                    &run,
                    [&t_albedo, &t_normal, &t_spec],
                    Some([&t_hit, &t_owner]),
                    Some((&t_depth, DXGI_FORMAT_R32_FLOAT)),
                    (w, h),
                    2,
                    NOV,
                    Some(&mats),
                    false,
                )
                .expect("guide record with half-grid hit");
            let outs = readback_guides(device, &queue, &run, &guides, w, h);

            assert!((texel_r16f(&outs[3], 2, 0) - 7.25).abs() < 0.05, "half-grid owner pixel (2,0)");
            assert!((texel_r16f(&outs[3], 3, 0) - 7.25).abs() < 0.05, "half-grid neighbor pixel (3,0)");
            assert_eq!(texel_r16f(&outs[3], 15, 7), 0.0, "far pixel with no traced neighbor stays 0");
        }
    }
}
