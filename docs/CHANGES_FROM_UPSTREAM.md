# Changes From Upstream EngineHook 3.2

[← Back to README (Start Here)](../README.md#start-here) · [Docs Index](README.md) · [Next: Findings & Dead Lanes →](FINDINGS.md)

This document details every engineering change made in **EngineHook-NV** on top of upstream **EngineHook 3.2** (2026-12-29), explaining *why* each change exists, *how* it works under the hood, and linking directly to the implementing files.

**Jump to section:**
[1. 10 GB VRAM Longevity & Compaction](#1-10-gb-vram-longevity-hole-recovery-budget-32-mib-slabs--sparse-block-compactor) · [2. Direct-NGX DLSS & RR](#2-direct-ngx-dlss-super-resolution-preset-k--ray-reconstruction-ngx-feature-13) · [3. Direct NVAPI Reflex & Telemetry](#3-direct-nvapi-nvidia-reflex-real-pcl--thermal-telemetry) · [4. Zero-Jitter HUD FG](#4-zero-jitter-hud-frame-generation-fixed-60--apartrs) · [5. Xbox Impulse Triggers](#5-native-xbox-adaptive--impulse-triggers) · [6. Live F10 Weather Switcher](#6-live-save-safe-f10-weather-switcher) · [7. 17:9 TV Output & Settings UI](#7-native-179-4k-tv-resolutions--complete-nvidia-settings-ui) · [8. CPU & Driver Ergonomics](#8-cpu-scheduling--nvidia-driver-ergonomics)

---

## 1. 10 GB VRAM Longevity: Hole-Recovery Budget, 32 MiB Slabs & Sparse-Block Compactor

### The Problem We Hit on RTX 3080 10 GB
Windows 11 gives the process an ~`8.4–8.9 GiB` DXGI local VRAM budget on a 10 GB card. Even when lowering internal render resolution to `1368×720` (`2736×1440` DLSS Performance) with `dlss_rr = off` and `texture_detail = 70%`, long play sessions still hit a **permanent streaming deadlock** (full log postmortem in [Findings §1](FINDINGS.md#1-why-10-gb-gpus-deadlock-into-missing-buildings--hung-scripts--even-at-720p-internal)):

```text
memory: VRAM 8.5 of 8.5 GiB (title's limit 6.6, room 0.00, free in texture blocks 0.86)
last 61 s: game read 0.6 MiB/s, loads waiting 0, title without room 100%
```

**Why it deadlocked:**
1. Upstream [`budget.rs`](../crates/enginehook-core/src/budget.rs) computed `reuse_room` as half of `min(spare, os_budget - used - REUSE_KEEP)`. Once process usage reached `os_budget`, `left` became `0` → **`room = 0.00`**.
2. The game reacted by evicting `650–910 MiB` of textures, building facades, and UI assets to free space.
3. Because those evicted textures lived inside shared `64 MiB` `Textures` heaps alongside non-movable title textures and a few surviving streamed textures, **the heaps never emptied back to Windows**. Process `used` stayed at `8.5 GiB`, so `room` stayed **`0.00` permanently**.
4. **Visible symptoms:** Missing buildings (floating AC units/signs), black storefronts, clay roads, black phone screens, and **game scripts hanging indefinitely** (unable to close the phone with `B` or stuck in scenes like meditation because the script waits for a streamed asset that is never allowed to load back).

### Our 3-Part Fix (Zero Shader-Cache Rebuild)
Adapted from `codyrainy1/Engine-Hook-Enhanced` commit `df7119c3` (also measured on an RTX 3080 10 GB) and combined with our `32 MiB` pool slab optimization:

1. **Halved Medium Pool Slabs (`64 MiB → 32 MiB`) for `Accel`, `Textures`, and `Movable`:**
   - [`crates/enginehook-d3d12/src/resource/alloc/heaps.rs`](../crates/enginehook-d3d12/src/resource/alloc/heaps.rs) (`ACCEL_BLOCK_DIV = 2`, `TEXTURE_BLOCK_DIV = 2`, `HeapCategory::Movable`).
   - Upstream halved `Buffers` and `Build` to `32 MiB`, but left `Accel` (RT BLAS) and `Textures` at `64 MiB` — trapping `165+ MiB` dead in RT structures (`344 MiB held / 179 MiB used`) and making half-full texture heaps twice as hard to empty.
   - `medium_max` (`32 MiB`) fits cleanly inside `32 MiB` slabs (a `4096×4096` BC7 mipchain is `22 MiB`), so zero streaming assets spill to slow dedicated kernel heaps, and sparse blocks empty 2× faster.
2. **Eviction-Recovery Hole Budget (`hole_room` + `LiveMark` + `content_fit`):**
   - [`crates/enginehook-core/src/budget.rs`](../crates/enginehook-core/src/budget.rs), [`crates/enginehook-d3d12/src/resource/alloc/pool.rs`](../crates/enginehook-d3d12/src/resource/alloc/pool.rs) (`largest_holes`, `has_room`, `block_used`), [`crates/enginehook-d3d12/src/resource/alloc/streamed.rs`](../crates/enginehook-d3d12/src/resource/alloc/streamed.rs), [`crates/enginehook-d3d12/src/machine/memory/memory_watch.rs`](../crates/enginehook-d3d12/src/machine/memory/memory_watch.rs).
   - Raises `REUSE_KEEP` from `128 MiB` → **`512 MiB`** (stops gradual creep past Windows' DXGI budget) and keeps `MARGIN_MIN = 1536 MiB` (`+384 MiB` dynamic `FG_MARGIN_EXTRA` when FG is active).
   - Polls `allocator.streamed_holes()` every **`200 ms`** (`HOLES_MS`) on the heap reserve thread (`TICK_MS = 50 ms`).
   - Tracks `LiveMark` (peak live streamed bytes held while budget had room) clamped by `content_fit` (`3/4` of what DXGI budget leaves outside non-streamed memory, floored at `mark / 2`) and publishes up to `HOLE_ROOM = 64 MiB` per admission from `usable / 2` (the sum of each streamed block's largest contiguous hole).
   - **Result:** Even when `os_budget` is completely full, evicted buildings, phone UI, and script-awaited assets can **always reload back into freed holes** without allocating new VRAM.
3. **Isolated `HeapCategory::Movable` + Live GPU-to-GPU Sparse-Block Compactor:**
   - [`crates/enginehook-contract/src/plan.rs`](../crates/enginehook-contract/src/plan.rs) (`TextureFlags::streamed`), [`crates/enginehook-adapter/src/dstorage/textures/slot.rs`](../crates/enginehook-adapter/src/dstorage/textures/slot.rs), [`given_up.rs`](../crates/enginehook-adapter/src/dstorage/textures/given_up.rs), [`compact.rs`](../crates/enginehook-adapter/src/dstorage/textures/compact.rs), [`tests_compact.rs`](../crates/enginehook-adapter/src/dstorage/textures/tests_compact.rs), [`retention.rs`](../crates/enginehook-adapter/src/dstorage/retention.rs), [`crates/enginehook-core/src/resources/given_up.rs`](../crates/enginehook-core/src/resources/given_up.rs), [`retained.rs`](../crates/enginehook-core/src/resources/retained.rs).
   - Marks DirectStorage streamed-slot textures with `streamed = true` so they allocate into dedicated `32 MiB` `HeapCategory::Movable` blocks (isolated from unmovable title textures).
   - Files at-rest textures with `bytes = 0` (`Listed`) and runs `compact::tend` every `5 s` in play (or `1 s` while over DXGI budget): picks blocks `<= 50%` full (emptiest first), copies surviving textures GPU-to-GPU into strictly denser blocks (`BlockUse::denser_than` guarantees strict one-way convergence and zero new heap allocations), atomically swaps the slot record + SRV on the drain thread, and returns now-empty `32 MiB` blocks back to Windows.
   - Added per-minute VRAM breakdown by pool kind ([`by_kind.rs`](../crates/enginehook-d3d12/src/machine/memory/by_kind.rs), [`shared_ledger.rs`](../crates/enginehook-d3d12/src/machine/memory/shared_ledger.rs)) and updated F9 overlay accounting ([`overlay/panel/system.rs`](../crates/enginehook-d3d12/src/overlay/panel/system.rs)).

---

## 2. Direct-NGX DLSS Super Resolution (Preset `K`) & Ray Reconstruction (`NGX Feature 13`)

### Why We Moved Off Streamline for SR & RR
Direct `_nvngx.dll` NGX calls eliminate Streamline interposer overhead, avoid Streamline's strict fatal `OUT_OF_VRAM` aborts, and allow tight integration with EngineHook's native D3D12 command lists and descriptor rings.

### Implementation
- **Core NGX & DLSS SR:** [`crates/enginehook-d3d12/src/dlss.rs`](../crates/enginehook-d3d12/src/dlss.rs), [`dlss/ngx.rs`](../crates/enginehook-d3d12/src/dlss/ngx.rs), [`dlss/upscale.rs`](../crates/enginehook-d3d12/src/dlss/upscale.rs), [`crates/enginehook-adapter/src/fsr4/dlss.rs`](../crates/enginehook-adapter/src/fsr4/dlss.rs).
  - Pins **DLSS Preset `K`** as the default across all scales (sharp Ampere Transformer reconstruction; `L`/`M` selectable in F10/INI).
  - Treats `NVSDK_NGX_Result_FAIL_OutOfVRAM` warnings gracefully instead of tearing down DLSS mid-session.
- **DLSS Ray Reconstruction (`NGX Feature 13`):**
  - [`crates/enginehook-d3d12/src/dlss/rr.rs`](../crates/enginehook-d3d12/src/dlss/rr.rs), [`crates/enginehook-d3d12/shaders/dlss_rr_guides.hlsl`](../crates/enginehook-d3d12/shaders/dlss_rr_guides.hlsl), [`crates/enginehook-adapter/src/title_fixes/rr_filters.rs`](../crates/enginehook-adapter/src/title_fixes/rr_filters.rs), [`crates/enginehook-d3d12/src/pipeline/make/objects.rs`](../crates/enginehook-d3d12/src/pipeline/make/objects.rs), [`console/list/binds.rs`](../crates/enginehook-d3d12/src/console/list/binds.rs), [`carry.rs`](../crates/enginehook-d3d12/src/console/list/carry.rs), [`dispatch.rs`](../crates/enginehook-d3d12/src/console/list/dispatch.rs), [`work.rs`](../crates/enginehook-d3d12/src/console/list/work.rs).
  - Captures G-buffer targets from the title's RTVs and matches the title's reflection-filter compute & graphics passes at PSO creation using BLAKE3-be64 shader hashes (`FILTERED_GROUPS`, `FILTERED_VS`, `FILTERED_PIXELS`) — zero CPU work when `dlss_rr = off`.
  - Dispatches [`dlss_rr_guides.hlsl`](../crates/enginehook-d3d12/shaders/dlss_rr_guides.hlsl) to synthesize `DiffuseAlbedo`, `SpecularAlbedo`, `NormalRoughness`, and `SpecularHitDistance` guides using verified `WorldToView` / `ViewToClip` camera matrices, binding `DLSSD.SpecularHitDistance` directly to NGX Feature 13 (auto-exposure bit cleared since exposure comes from the guide).
  - Uses a lock-free/low-contention surface ring (fixing an earlier mutex contention bug that dropped RR runs to ~4 FPS).

---

## 3. Direct NVAPI NVIDIA Reflex, Real PCL & Thermal Telemetry

### Implementation
- **Direct NVAPI Reflex:** [`crates/enginehook-d3d12/src/reflex.rs`](../crates/enginehook-d3d12/src/reflex.rs), [`crates/enginehook-adapter/src/antilag.rs`](../crates/enginehook-adapter/src/antilag.rs), [`frame_start/mod.rs`](../crates/enginehook-adapter/src/frame_start/mod.rs).
  - Dynamically loads `nvapi64.dll` from `System32` and resolves `NvAPI_Initialize`, `NvAPI_D3D_SetSleepMode`, `NvAPI_D3D_Sleep`, `NvAPI_D3D_SetLatencyMarker`, and `NvAPI_D3D_GetLatency` by interface ID.
  - Emits all 6 Reflex markers (`SimulationStart`, `SimulationEnd`, `RenderSubmitStart`, `SubmitEnd`, `PresentStart`, `PresentEnd`) using a bounded **`SUBMIT_QUEUE` FIFO** (depth 8) instead of a single `AtomicU64`, ensuring frame IDs stay paired 1:1 when tick `N+1` overlaps `Present` of frame `N`.
  - When **FG is OFF**: delegates plain FPS caps (e.g., `30 FPS` → `33,333 µs`) to `minimumIntervalUs` via `reflex::limit()`, preventing double-sleep jitter between EngineHook's pacer and `NvAPI_D3D_Sleep`.
  - When **FG is ON (`FG_APART`)**: skips `NvAPI_D3D_Sleep` and clears `minimumIntervalUs = 0` so driver sleep never conflicts with `apart.rs`'s 2-present-per-tick cadence (eliminates the known ~500 ms FG stall — see [Dead Lanes](FINDINGS.md#dead-lanes-verified--do-not-retry)).
- **F9 Performance Panel Telemetry:** [`crates/enginehook-d3d12/src/machine/card/card_clocks.rs`](../crates/enginehook-d3d12/src/machine/card/card_clocks.rs), [`overlay/panel.rs`](../crates/enginehook-d3d12/src/overlay/panel.rs), [`overlay/panel/system.rs`](../crates/enginehook-d3d12/src/overlay/panel/system.rs), [`overlay/panel/figures.rs`](../crates/enginehook-d3d12/src/overlay/panel/figures.rs), [`overlay/panel/draw.rs`](../crates/enginehook-d3d12/src/overlay/panel/draw.rs).
  - Exposes GPU temperature directly from `D3DKMTQueryAdapterInfo(KMTQAITYPE_ADAPTERPERFDATA)` (already polled at 1 Hz, zero admin rights / zero Ring0 drivers).
  - Adds a passive, read-only `Global\HWiNFO_SENS_SM2` shared-memory reader for optional Ryzen CPU `Tctl/Tdie` °C (omits cleanly when HWiNFO64 is not running).
  - Displays real Reflex PC Latency (`NvAPI_D3D_GetLatency`) on F9 (note: NVIDIA's own Alt+R overlay reports `PCL (av) 0 ms` because it expects mouse-click `PC_LATENCY_PING` markers).

---

## 4. Zero-Jitter HUD Frame Generation (`Fixed 60` / `apart.rs`)

- **Files:** [`crates/enginehook-d3d12/src/framegen.rs`](../crates/enginehook-d3d12/src/framegen.rs), [`framegen/camera.rs`](../crates/enginehook-d3d12/src/framegen/camera.rs), [`framegen/capture.rs`](../crates/enginehook-d3d12/src/framegen/capture.rs), [`present/lane/apart.rs`](../crates/enginehook-d3d12/src/present/lane/apart.rs), [`shaders/compose.hlsl`](../crates/enginehook-d3d12/shaders/compose.hlsl), [`shaders/frame_generation_capture.hlsl`](../crates/enginehook-d3d12/shaders/frame_generation_capture.hlsl), [`shaders/frame_generation_shrink.hlsl`](../crates/enginehook-d3d12/shaders/frame_generation_shrink.hlsl), [`crates/enginehook-adapter/src/framegen/mod.rs`](../crates/enginehook-adapter/src/framegen/mod.rs), [`crates/enginehook-settings/src/tests/frame_generation.rs`](../crates/enginehook-settings/src/tests/frame_generation.rs).
- Separates the premultiplied-alpha HUD plane cleanly so generated frames don't warp/jitter minimap or UI text during camera pans.
- Adds **`FrameGeneration::Fixed60`** (`30.0 FPS` base cap × 2× FG = locked `60 FPS`) and dynamic `FG_MARGIN_EXTRA = 384 MiB` VRAM reserve in [`budget.rs`](../crates/enginehook-core/src/budget.rs).

---

## 5. Native Xbox Adaptive / Impulse Triggers

- **Files:** [`crates/enginehook-pads/src/impulse.rs`](../crates/enginehook-pads/src/impulse.rs), [`trigger.rs`](../crates/enginehook-pads/src/trigger.rs), [`slots.rs`](../crates/enginehook-pads/src/slots.rs), [`xinput/trigger_motors.rs`](../crates/enginehook-pads/src/xinput/trigger_motors.rs), [`crates/enginehook-adapter/src/impulse_triggers.rs`](../crates/enginehook-adapter/src/impulse_triggers.rs).
- Translates Beach RAGE's native DualSense `Weapon` / `Resistance` / `Vibration` `pad_effects` into tactile Xbox impulse trigger vibration (`Trigger::xbox_shake`), blended with native rumble via `max()`.
- Ports a safe, hash-verified 6-native vehicle-physics reader (`impulse_triggers.rs` + `impulse.rs`) synthesizing throttle rumble, ABS brake pulses, launch wheelspin, lateral drift, upshift kicks, engine-damage sputter, crashes, and landings (soft-fails cleanly if offsets ever differ, disabled during benchmarks).
- Hardens the `Windows.Gaming.Input` trigger writer (`20 ms` minimum cadence, `250 ms` keepalive, `1%` quantization dedupe, `2×` zero-rest resend) to prevent USB/Bluetooth packet drops.
- **Gamepad F10 Menu Chord (`LB + RB + D-Pad Up`):** [`crates/enginehook-hle/src/modules/gameinput/menu_pad.rs`](../crates/enginehook-hle/src/modules/gameinput/menu_pad.rs) & [`crates/enginehook-settings/src/hub/pointer.rs`](../crates/enginehook-settings/src/hub/pointer.rs) (`toggle_menu_by_pad`) — lets couch/TV players open and close the F10 settings menu directly from a controller with rising-edge latching, controller prompts active immediately, staggered-release tab/cursor suppression, and full button masking so `D-Pad Up` never accidentally opens the in-game phone.

---

## 6. Live Save-Safe F10 Weather Switcher

- **Files:** [`crates/enginehook-adapter/src/title_fixes/weather.rs`](../crates/enginehook-adapter/src/title_fixes/weather.rs), [`install.rs`](../crates/enginehook-adapter/src/title_fixes/install.rs), [`tests.rs`](../crates/enginehook-adapter/src/title_fixes/tests.rs), [`sites/title-fixes.toml`](../crates/enginehook-adapter/sites/title-fixes.toml), [`crates/enginehook-settings/src/model.rs`](../crates/enginehook-settings/src/model.rs), [`hub.rs`](../crates/enginehook-settings/src/hub.rs), [`menu.rs`](../crates/enginehook-settings/src/menu.rs), [`layout.rs`](../crates/enginehook-settings/src/layout.rs).
- Adds a **Weather tester** row directly in the F10 menu supporting `Game` (natural/unforced) plus 12 live weather presets (`Extra Sunny`, `Clear`, `Clouds`, `Smog`, `Foggy`, `Overcast`, `Rain`, `Thunder`, `Clearing`, `Neutral`, `Hurricane`, `Halloween`).
- Resolves weather indices dynamically at runtime via JOAAT hash and injects only the live weather override without mutating story-progression save flags — switching back to `Game` restores normal story weather cleanly.

---

## 7. Native `17:9` 4K TV Resolutions & Complete NVIDIA Settings UI

- **17:9 TV Output:** [`crates/enginehook-settings/src/wide.rs`](../crates/enginehook-settings/src/wide.rs), [`file.rs`](../crates/enginehook-settings/src/file.rs).
  - Added `wide_output = 4096x2160` and `wide_output = 2736x1440` (`17:9` exact match for 4K DCI TVs so fullscreen fills edge-to-edge with zero black bars; see [Findings §2](FINDINGS.md#2-true-40962160-vs-27361440-179-on-a-4k-tv)).
- **F10 Menu & Launcher Parity:** [`crates/enginehook-settings/src/model.rs`](../crates/enginehook-settings/src/model.rs), [`hub.rs`](../crates/enginehook-settings/src/hub.rs), [`menu.rs`](../crates/enginehook-settings/src/menu.rs), [`menu_view.rs`](../crates/enginehook-settings/src/menu_view.rs), [`layout.rs`](../crates/enginehook-settings/src/layout.rs), [`file.rs`](../crates/enginehook-settings/src/file.rs), [`apps/enginehook/src/launcher/options.rs`](../apps/enginehook/src/launcher/options.rs).
  - Exposes `reflex` (`off`/`on`/`boost`), `dlss_preset` (`k`/`l`/`m`), `dlss_rr` (`off`/`on`), `dlss_rr_preset`, `dlss_rr_reflections`, `job_spin` (`off`/`auto`/`on`), `texture_detail` (`50–100%`), `early_submit`, and `weather_tester` with full persistence in `data/enginehook-settings.ini`.

---

## 8. CPU Scheduling & NVIDIA Driver Ergonomics

- **NVIDIA DRS 2048 MiB Shader Heap:** [`crates/enginehook-d3d12/src/card_probe.rs`](../crates/enginehook-d3d12/src/card_probe.rs) — automatically configures the NVIDIA driver profile's shader heap size so large PSO counts don't thrash.
- **Title Thread Priority Lift & Audio Worker Split:** [`crates/enginehook-hle/src/modules/kernel/priority.rs`](../crates/enginehook-hle/src/modules/kernel/priority.rs), [`apu.rs`](../crates/enginehook-hle/src/modules/apu.rs), [`apu/workers.rs`](../crates/enginehook-hle/src/modules/apu/workers.rs) — lifts `IDLE..=BELOW_NORMAL` title worker threads to `NORMAL` and splits Opus decode (`NORMAL`) from urgent DSP convolution (`HIGHEST`).
- **Adaptive Job Spin:** [`crates/enginehook-adapter/src/job_wake/mod.rs`](../crates/enginehook-adapter/src/job_wake/mod.rs) — `job_spin = auto` avoids wasteful CPU heat at locked `30 FPS` while spinning job workers when uncapped (`>35 FPS`).
- **Early Command-List Submission (`early_submit = on`):** [`crates/enginehook-adapter/src/early_submit/mod.rs`](../crates/enginehook-adapter/src/early_submit/mod.rs) — enabled across all our [2K/4K presets](PRESETS_AND_SETUP.md#3-recommended-presets-rtx-3080-10-gb--locked-30-fps-console-smooth) to prevent render-thread batching bubbles from starving the GPU.

---

[← Back to README (Start Here)](../README.md#start-here) · [Next: Engineering Findings & Dead Lanes →](FINDINGS.md)
