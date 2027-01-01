//! Reads the player's vehicle + real wheel slip after each script update
//! (`scrThread::UpdateAll` at `0x4f6_77a0`, build `b99f876b`) and hands it to
//! `enginehook_pads::impulse` (ImpulseTriggersVI 0.2.0 model).
//!
//! - Uses Darner's verified `UPDATE_ALL = 0x4f6_77a0` (does not collide with
//!   EngineHook's `0x3de_c110` benchmark hook).
//! - Every script native RVA is verified by its argument-count guard hash and
//!   the entry prologue is verified byte-for-byte before detouring.
//! - Wheel slip (`wheels`) is read through `ReadProcessMemory` so any transient
//!   or non-wheeled entity (boat, aircraft) fails soft and falls back to body
//!   physics cleanly.

use std::cell::RefCell;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

use enginehook_pads::impulse::{self, Vehicle};
use enginehook_seam::detour;
use enginehook_seam::sitetable::ImageIdentity;

const IMAGE_BLAKE3: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const IMAGE_SIZE: usize = 120_181_760;

/// `scrThread::UpdateAll(rcx)`: `push r15; push r14; push rsi; push rdi; push rbp; push rbx; sub rsp, 0x28`.
const UPDATE_ALL_RVA: usize = 0x4f6_77a0;
const UPDATE_ALL_PROLOGUE: [u8; 12] = [
    0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x28,
];

#[derive(Clone, Copy, Debug)]
struct Native {
    name: &'static str,
    rva: usize,
    hash: u64,
}

const PLAYER_PED_ID: Native = Native { name: "PLAYER_PED_ID", rva: 0x450_4480, hash: 0x6471_f11f_f69d_8a77 };
const GET_VEHICLE_PED_IS_IN: Native =
    Native { name: "GET_VEHICLE_PED_IS_IN", rva: 0x4bf_5050, hash: 0xe5d1_5782_9f6b_52fe };
const GET_ENTITY_SPEED: Native =
    Native { name: "GET_ENTITY_SPEED", rva: 0x3c0_a900, hash: 0x5acc_207e_0494_5aef };
const GET_ENTITY_SPEED_VECTOR: Native =
    Native { name: "GET_ENTITY_SPEED_VECTOR", rva: 0x3c0_a880, hash: 0x95be_623a_0d24_f67e };
const IS_ENTITY_IN_AIR: Native =
    Native { name: "IS_ENTITY_IN_AIR", rva: 0x3c0_ded0, hash: 0xb68d_ff49_7791_c813 };
const GET_VEHICLE_ENGINE_HEALTH: Native =
    Native { name: "GET_VEHICLE_ENGINE_HEALTH", rva: 0x4a8_65d0, hash: 0xbc4d_df7e_6f24_0053 };

const NATIVES: [Native; 6] = [
    PLAYER_PED_ID,
    GET_VEHICLE_PED_IS_IN,
    GET_ENTITY_SPEED,
    GET_ENTITY_SPEED_VECTOR,
    IS_ENTITY_IN_AIR,
    GET_VEHICLE_ENGINE_HEALTH,
];

static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static BASE: AtomicUsize = AtomicUsize::new(0);
static LOGGED_FIRST: AtomicBool = AtomicBool::new(false);
static CLOCK: LazyLock<Instant> = LazyLock::new(Instant::now);

thread_local! {
    static WHEELS: RefCell<wheels::Detector> = RefCell::default();
}

fn wheels_enabled() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| {
        std::env::var("ENGINEHOOK_IMPULSE_WHEELS")
            .ok()
            .is_none_or(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false"))
    });
    *ON
}

/// Installs the after-script-update vehicle + wheel-slip poll. Fails soft on
/// any image/hash mismatch so boot is never interrupted.
pub fn install(image_base: usize, observed: &ImageIdentity) {
    if !impulse::enabled() {
        return;
    }
    let size = observed.size.map_or(IMAGE_SIZE, |s| s as usize);
    if image_base == 0
        || !observed.blake3.eq_ignore_ascii_case(IMAGE_BLAKE3)
        || size != IMAGE_SIZE
        || image_base.checked_add(size).is_none()
    {
        tracing::warn!(
            image = %observed.blake3,
            size = observed.size,
            "impulse triggers: image does not match b99f876b; vehicle feedback stays off"
        );
        return;
    }
    let Some(entry) = image_base.checked_add(UPDATE_ALL_RVA) else {
        tracing::warn!("impulse triggers: update entry address overflowed");
        return;
    };
    for native in NATIVES {
        let Some(at) = image_base.checked_add(native.rva) else {
            return;
        };
        // SAFETY: bounded read inside verified image.
        let found = unsafe { stub_hash(image_base, size, at) };
        if found != Some(native.hash) {
            tracing::warn!(
                native = native.name,
                rva = format_args!("{:#x}", native.rva),
                "impulse triggers: script native hash mismatch; vehicle feedback stays off"
            );
            return;
        }
    }
    // SAFETY: entry + 12 bytes lie inside verified image.
    let prologue = unsafe { bytes(image_base, size, entry, UPDATE_ALL_PROLOGUE.len()) };
    if prologue != Some(&UPDATE_ALL_PROLOGUE[..]) {
        tracing::warn!("impulse triggers: scrThread::UpdateAll prologue mismatch; vehicle feedback stays off");
        return;
    }
    BASE.store(image_base, Ordering::Release);
    // SAFETY: 12-byte non-RIP-relative prologue, exact `extern "system" fn(usize) -> usize` ABI.
    if let Err(error) = unsafe {
        detour(
            entry,
            &UPDATE_ALL_PROLOGUE,
            &[],
            update_all as *const () as usize,
            &ORIGINAL,
        )
    } {
        BASE.store(0, Ordering::Release);
        tracing::warn!(?error, "impulse triggers: could not detour scrThread::UpdateAll");
        return;
    }
    tracing::info!(
        wheels = wheels_enabled(),
        "impulse triggers: ImpulseTriggersVI active on scrThread::UpdateAll"
    );
}

extern "system" fn update_all(threads: usize) -> usize {
    let original = ORIGINAL.load(Ordering::Acquire);
    let answer = if original == 0 {
        0
    } else {
        // SAFETY: detour relay with exact original signature.
        let run: extern "system" fn(usize) -> usize = unsafe { std::mem::transmute(original) };
        run(threads)
    };
    let _ = std::panic::catch_unwind(poll_vehicle);
    answer
}

fn poll_vehicle() {
    if !impulse::active() || !impulse::wants_vehicle() {
        return;
    }
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    // SAFETY: on the title's script thread right after `UpdateAll`; image & natives verified.
    let vehicle = unsafe { read_vehicle(base) };
    if let Some(ref v) = vehicle
        && !LOGGED_FIRST.swap(true, Ordering::Relaxed)
    {
        tracing::info!(
            wheels = v.slip.is_some(),
            speed = v.speed,
            health = v.engine_health,
            "impulse triggers: first vehicle reading"
        );
    }
    impulse::set_vehicle(vehicle);
}

fn low(word: u64) -> f32 {
    f32::from_bits(word as u32)
}

unsafe fn read_vehicle(base: usize) -> Option<Vehicle> {
    // SAFETY: verified natives on the script thread after its update.
    unsafe {
        let [a, b, ..] = call(base, PLAYER_PED_ID, &[]);
        if (a, b) == (0, 0) {
            return None;
        }
        let [a, b, ..] = call(base, GET_VEHICLE_PED_IS_IN, &[a, b, 0]);
        if (a, b) == (0, 0) {
            return None;
        }
        let health = low(call(base, GET_VEHICLE_ENGINE_HEALTH, &[a, b])[0]);
        let local = call(base, GET_ENTITY_SPEED_VECTOR, &[a, b, 1]);
        let slip = if wheels_enabled() {
            let (brake, throttle) = impulse::pad_triggers();
            let now_ms = CLOCK.elapsed().as_millis() as u64;
            WHEELS.with(|w| w.borrow_mut().read(base, throttle, brake, now_ms))
        } else {
            None
        };
        Some(Vehicle {
            airborne: call(base, IS_ENTITY_IN_AIR, &[a, b])[0] & 0xff != 0,
            speed: low(call(base, GET_ENTITY_SPEED, &[a, b])[0]),
            local: [low(local[0]), low(local[0] >> 32), low(local[1])],
            engine_health: if health > 1.0 { health / 1000.0 } else { health },
            slip,
        })
    }
}

#[repr(C, align(16))]
struct Context {
    args_at: *mut u64,
    ret_at: *mut u64,
    count: i32,
    reserved: u32,
    _pad: u64,
    args: [u64; 32],
    ret: [u64; 4],
}

const _: () = {
    assert!(std::mem::offset_of!(Context, count) == 0x10);
    assert!(std::mem::offset_of!(Context, args) == 0x20);
    assert!(std::mem::offset_of!(Context, ret) == 0x120);
};

unsafe fn call(base: usize, native: Native, args: &[u64]) -> [u64; 4] {
    let mut context = Context {
        args_at: std::ptr::null_mut(),
        ret_at: std::ptr::null_mut(),
        count: args.len().min(32) as i32,
        reserved: 0,
        _pad: 0,
        args: [0; 32],
        ret: [0; 4],
    };
    let count = args.len().min(32);
    context.args[..count].copy_from_slice(&args[..count]);
    context.args_at = context.args.as_mut_ptr();
    context.ret_at = context.ret.as_mut_ptr();
    // SAFETY: verified script native handler with standard RAGE call context ABI.
    let handler: extern "system" fn(*mut Context) = unsafe { std::mem::transmute(base + native.rva) };
    handler(&mut context);
    context.ret
}

unsafe fn bytes(base: usize, size: usize, at: usize, len: usize) -> Option<&'static [u8]> {
    let end = base.checked_add(size)?;
    (at >= base && at.checked_add(len)? <= end)
        .then(|| unsafe { std::slice::from_raw_parts(at as *const u8, len) })
}

unsafe fn stub_hash(base: usize, size: usize, at: usize) -> Option<u64> {
    // SAFETY: bounded to verified mapped image.
    let code = unsafe { bytes(base, size, at, 64) }?;
    let guard = (0..code.len() - 10).find(|&i| code[i..i + 4] == [0x83, 0x79, 0x10, 0x00])?;
    let mut target = None;
    for j in guard + 4..(guard + 16).min(code.len() - 1) {
        if code[j] == 0x78 {
            target = Some((at + j + 2).wrapping_add_signed(isize::from(code[j + 1] as i8)));
            break;
        }
        if j + 6 <= code.len() && code[j] == 0x0f && code[j + 1] == 0x88 {
            let rel = i32::from_le_bytes([code[j + 2], code[j + 3], code[j + 4], code[j + 5]]);
            target = Some((at + j + 6).wrapping_add_signed(rel as isize));
            break;
        }
    }
    // SAFETY: bounded to verified mapped image.
    let branch = unsafe { bytes(base, size, target?, 26) }?;
    (0..16)
        .find(|&j| branch[j] == 0x48 && (0xb8..=0xbf).contains(&branch[j + 1]))
        .map(|j| u64::from_le_bytes(branch[j + 2..j + 10].try_into().unwrap()))
        .filter(|&hash| hash != 0)
}

/// Real vehicle wheel-slip detector ported from Darner's `impulse/wheels.rs`
/// (ImpulseTriggersVI 0.2.0 / DriveLab, GPL-3.0-or-later). Every pointer read
/// goes through `ReadProcessMemory` so invalid/despawned entities only return
/// `None` and fall back cleanly to body physics.
mod wheels {
    use enginehook_pads::impulse::WheelSlip;

    const LOCAL_PLAYER: usize = 0x0ab5_6e38;
    const ENTITY_TYPE_VEHICLE: u8 = 2;
    const ENTITY_TYPE_PED: u8 = 3;
    const INVALID_HANDLE_IDX: u32 = 0x0001_ffff;

    const PED_COMP_STRIDE: usize = 0x0abb_eecc;
    const PED_COMP_MAP: usize = 0x0abb_eed8;
    const PED_COMP_POOLS: usize = 0x0abb_eee8;
    const PED_COMP_VEH_ALT: usize = 0x46;
    const PED_COMP_VEHICLE: usize = 0x47;
    const PED_IN_VEHICLE_BIT: u32 = 0x20;

    const COMP_WIDTH: usize = 0x0abb_dfe4;
    const COMP_MAP: usize = 0x0abb_dff0;
    const COMP_POOLS: usize = 0x0abb_e000;
    const COMP_WHEELS: usize = 50;
    const WHEELS_SIZE: u64 = 0x400;
    const WHEELS_VTABLE: u64 = 0x654_5ed0;
    const MOST: usize = 16;

    #[derive(Clone, Copy, Debug, Default)]
    struct Wheel {
        address: u64,
        driven: bool,
        touches: bool,
        rolling: f32,
        road: f32,
        slip: f32,
        side: f32,
        consistent: bool,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    enum Event {
        #[default]
        None,
        Spin,
        Brake,
        Lock,
    }

    #[derive(Clone, Copy, Debug, Default)]
    struct Seen {
        address: u64,
        last_ms: u64,
        kind: Event,
        since_ms: u64,
        times: u32,
        found: Event,
    }

    #[derive(Clone, Copy, Debug, Default)]
    pub(super) struct Detector {
        vehicle: u32,
        seen: [Seen; MOST],
    }

    fn ptr_ok(at: u64) -> bool {
        at >= 0x1_0000 && (at >> 47) == 0 && (at & 3) == 0
    }

    fn ptr_ok_u16(at: u64) -> bool {
        at >= 0x1_0000 && (at >> 47) == 0 && (at & 1) == 0
    }

    fn f32_at(b: &[u8], at: usize) -> f32 {
        f32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
    }

    fn u32_at(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
    }

    fn u64_at(b: &[u8], at: usize) -> u64 {
        u64::from_le_bytes([
            b[at], b[at + 1], b[at + 2], b[at + 3], b[at + 4], b[at + 5], b[at + 6], b[at + 7],
        ])
    }

    fn rpm<const N: usize>(at: u64) -> Option<[u8; N]> {
        use windows_sys::Win32::System::{
            Diagnostics::Debug::ReadProcessMemory, Threading::GetCurrentProcess,
        };
        if at < 0x1_0000 || (at >> 47) != 0 {
            return None;
        }
        let mut out = [0u8; N];
        let mut got = 0usize;
        // SAFETY: `ReadProcessMemory` safely returns FALSE on any unmapped page.
        let ok = unsafe {
            ReadProcessMemory(
                GetCurrentProcess(),
                at as *const _,
                out.as_mut_ptr().cast(),
                N,
                &mut got,
            )
        };
        (ok != 0 && got == N).then_some(out)
    }

    fn read_u8(at: u64) -> Option<u8> {
        rpm::<1>(at).map(|b| b[0])
    }

    fn read_u16(at: u64) -> Option<u16> {
        rpm::<2>(at).map(u16::from_le_bytes)
    }

    fn read_u32(at: u64) -> Option<u32> {
        rpm::<4>(at).map(u32::from_le_bytes)
    }

    fn read_u64(at: u64) -> Option<u64> {
        rpm::<8>(at).map(u64::from_le_bytes)
    }

    fn read_f32(at: u64) -> Option<f32> {
        rpm::<4>(at).map(f32::from_le_bytes)
    }

    fn ecs_slot_with_size(
        ent_idx: usize,
        stride: usize,
        map: u64,
        pools: u64,
        comp_id: usize,
    ) -> Option<(u64, u64)> {
        if ent_idx == INVALID_HANDLE_IDX as usize
            || !(1..=512).contains(&stride)
            || comp_id >= stride
            || !ptr_ok_u16(map)
            || !ptr_ok(pools)
        {
            return None;
        }
        let slot = read_u16(map.checked_add(((ent_idx * stride + comp_id) * 2) as u64)?)?;
        if slot == 0xffff {
            return None;
        }
        let entry = pools.checked_add((comp_id * 16) as u64)?;
        let pool_base = read_u64(entry)?;
        let elem_size = read_u64(entry + 8)?;
        if !ptr_ok(pool_base) || !(1..=0x4_0000).contains(&elem_size) {
            return None;
        }
        let comp = pool_base.checked_add(u64::from(slot).checked_mul(elem_size)?)?;
        ptr_ok(comp).then_some((comp, elem_size))
    }

    fn players_vehicle(base: usize) -> Option<(u64, u32)> {
        let player = read_u64((base + LOCAL_PLAYER) as u64)?;
        if !ptr_ok(player) || read_u8(player + 0x30)? != ENTITY_TYPE_PED {
            return None;
        }
        let ped_handle = read_u32(player + 0x9c)?;
        if (ped_handle & 0x003e_0000) != 0x0006_0000 {
            return None;
        }
        let ent_idx = (ped_handle & INVALID_HANDLE_IDX) as usize;
        let stride = read_u32((base + PED_COMP_STRIDE) as u64)? as usize;
        let map = read_u64((base + PED_COMP_MAP) as u64)?;
        let pools = read_u64((base + PED_COMP_POOLS) as u64)?;

        let mut veh = None;
        if let Some((comp, _)) = ecs_slot_with_size(ent_idx, stride, map, pools, PED_COMP_VEHICLE)
            && read_u32(comp + 0x10)? & PED_IN_VEHICLE_BIT != 0
        {
            let v = read_u64(comp + 0x898)?;
            if ptr_ok(v) && read_u8(v + 0x30) == Some(ENTITY_TYPE_VEHICLE) {
                veh = Some(v);
            }
        }
        if veh.is_none()
            && let Some((comp, _)) = ecs_slot_with_size(ent_idx, stride, map, pools, PED_COMP_VEH_ALT)
            && read_u8(comp + 0xdb2)? & 1 != 0
        {
            let v = read_u64(comp + 0xda0)?;
            if ptr_ok(v) && read_u8(v + 0x30) == Some(ENTITY_TYPE_VEHICLE) {
                veh = Some(v);
            }
        }
        let entity = veh? & !0x0f;
        let handle = read_u32(entity + 0x9c)?;
        Some((entity, handle))
    }

    fn wheels_of(base: usize, entity: u64, handle: u32, out: &mut [Wheel; MOST]) -> Option<usize> {
        if (handle & 0x003e_0000) != 0x0004_0000 {
            return None;
        }
        let stride = read_u32((base + COMP_WIDTH) as u64)? as usize;
        let map = read_u64((base + COMP_MAP) as u64)?;
        let pools = read_u64((base + COMP_POOLS) as u64)?;
        let (comp, size) = ecs_slot_with_size((handle & INVALID_HANDLE_IDX) as usize, stride, map, pools, COMP_WHEELS)?;
        if size != WHEELS_SIZE {
            return None;
        }
        let head = rpm::<0xa0>(comp)?;
        let count = u32_at(&head, 0x94) as usize;
        if u64_at(&head, 0) != base as u64 + WHEELS_VTABLE
            || u64_at(&head, 8) & !15 != entity
            || !(1..=MOST).contains(&count)
        {
            return None;
        }
        let list = u64_at(&head, 0x98);
        for (i, wheel) in out[..count].iter_mut().enumerate() {
            let address = read_u64(list.checked_add(8 * i as u64)?)?;
            let meta = rpm::<0x40>(address.checked_add(0x1160)?)?;
            if u64_at(&meta, 0) & !15 != entity || u64_at(&meta, 0x28) != address {
                return None;
            }
            *wheel = decode(
                address,
                read_f32(address + 0x14)?,
                &rpm::<0x40>(address + 0xb60)?,
                u32_at(&meta, 0x38),
                read_f32(address + 0x1290)?,
                read_u32(address + 0xa0)?,
            )?;
        }
        Some(count)
    }

    fn decode(
        address: u64,
        omega: f32,
        slip: &[u8; 0x40],
        flags: u32,
        radius: f32,
        contacts: u32,
    ) -> Option<Wheel> {
        let (side, along) = (f32_at(slip, 0), f32_at(slip, 4));
        let (across, road) = (f32_at(slip, 0x30), f32_at(slip, 0x34));
        if ![omega, radius, side, along, across, road].iter().all(|v| v.is_finite())
            || !(0.1..=3.0).contains(&radius)
            || omega.abs() > 1000.0
            || along.abs() > 10.001
            || across.abs().max(road.abs()) > 300.0
            || contacts > 16
        {
            return None;
        }
        let rolling = omega * radius;
        let expected = ((rolling - road) / road.abs().max(0.3)).clamp(-10.0, 10.0);
        let way = 1.0f32.copysign(if road.abs() > 0.3 { road } else { rolling });
        Some(Wheel {
            address,
            driven: flags & 0x10 != 0,
            touches: contacts != 0,
            rolling,
            road,
            slip: along * way,
            side,
            consistent: (along - expected).abs() <= 0.08 + 0.15 * along.abs(),
        })
    }

    fn classify(w: &Wheel, throttle: f32, brake: f32, before: Event) -> Event {
        if !w.touches || !w.consistent {
            return Event::None;
        }
        let (road, rolling) = (w.road.abs(), w.rolling.abs());
        let braking = if w.road < -1.0 { throttle } else { brake };
        if braking > 0.1 && road >= 3.0 {
            if w.slip <= -0.85 && rolling <= (road * 0.1).max(0.4) {
                return Event::Lock;
            }
            let from = if matches!(before, Event::Brake | Event::Lock) { -0.1 } else { -0.18 };
            if w.slip <= from && road - rolling.min(road) >= 1.0 {
                return Event::Brake;
            }
        }
        let from = if before == Event::Spin { 0.1 } else { 0.18 };
        if w.driven && w.slip >= from && rolling - road >= 1.0 && (road >= 1.0 || rolling >= 3.0) {
            return Event::Spin;
        }
        Event::None
    }

    impl Detector {
        pub(super) fn read(&mut self, base: usize, throttle: f32, brake: f32, now_ms: u64) -> Option<WheelSlip> {
            let (entity, handle) = players_vehicle(base)?;
            let mut wheels = [Wheel::default(); MOST];
            let count = wheels_of(base, entity, handle, &mut wheels)?;
            Some(self.update(handle, &wheels[..count], throttle, brake, now_ms))
        }

        fn update(&mut self, vehicle: u32, wheels: &[Wheel], throttle: f32, brake: f32, now_ms: u64) -> WheelSlip {
            if vehicle != self.vehicle {
                *self = Self { vehicle, ..Self::default() };
            }
            let mut out = WheelSlip::default();
            let (mut spins, mut drive, mut side, mut driven) = (false, 0.0, 0.0, 0u32);
            for (w, seen) in wheels.iter().zip(&mut self.seen) {
                if seen.address != w.address || now_ms.saturating_sub(seen.last_ms) > 300 {
                    *seen = Seen { address: w.address, since_ms: now_ms, ..Seen::default() };
                }
                seen.last_ms = now_ms;
                let does = classify(w, throttle, brake, seen.found);
                let kind = if does == Event::Lock { Event::Brake } else { does };
                if kind != seen.kind {
                    (seen.kind, seen.since_ms, seen.times) = (kind, now_ms, 0);
                }
                seen.times += 1;
                let lasted = now_ms.saturating_sub(seen.since_ms);
                let sure = seen.times >= 2 && (lasted >= 80 || (kind == Event::Spin && w.slip >= 0.65 && lasted >= 25));
                seen.found = if sure { does } else { Event::None };
                if !w.touches || !w.consistent {
                    continue;
                }
                spins |= seen.found == Event::Spin;
                if matches!(seen.found, Event::Brake | Event::Lock) {
                    out.brake = out.brake.max((-w.slip).clamp(0.0, 1.0));
                }
                if w.driven {
                    driven += 1;
                    drive += w.slip.clamp(0.0, 1.0);
                    side += w.side.abs();
                }
            }
            if driven > 0 {
                out.drive = if spins { drive / driven as f32 } else { 0.0 };
                out.side = side / driven as f32;
            }
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_matches_rage_native_abi() {
        assert_eq!(std::mem::offset_of!(Context, args_at), 0x0);
        assert_eq!(std::mem::offset_of!(Context, ret_at), 0x8);
        assert_eq!(std::mem::offset_of!(Context, count), 0x10);
        assert_eq!(std::mem::offset_of!(Context, args), 0x20);
        assert_eq!(std::mem::offset_of!(Context, ret), 0x120);
    }

    #[test]
    fn guard_stub_hash_and_bounds_check() {
        let mut code = vec![0x83, 0x79, 0x10, 0x00, 0x78, 0x02, 0xc3, 0xc3, 0x48, 0xb8];
        code.extend(0x1122_3344_5566_7788u64.to_le_bytes());
        code.resize(128, 0xcc);
        let base = code.as_ptr() as usize;
        assert_eq!(unsafe { stub_hash(base, code.len(), base) }, Some(0x1122_3344_5566_7788));
        assert_eq!(unsafe { stub_hash(base, code.len(), base + code.len()) }, None);
    }
}
