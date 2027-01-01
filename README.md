# EngineHook-NV (`enginehooker`)

**An NVIDIA-focused fork of EngineHook 3.2, engineered and tuned on an RTX 3080 10 GB (Ampere SM86 Wave32) + Ryzen 7 5700X (8C/16T DDR4) for native PC Direct3D 12 play.**

[Start Here](#start-here) · [Highlights](#quick-highlights-vs-upstream-enginehook-32) · [Quick Build](#quick-build-nvidia-build--mandatory-flag) · [Changes From Upstream](docs/CHANGES_FROM_UPSTREAM.md) · [Findings & Dead Lanes](docs/FINDINGS.md) · [Build & Display Presets](docs/PRESETS_AND_SETUP.md) · [All Docs](docs/README.md)

> **Private Fork & License Notice (GPL-3.0-or-later):**
> This repository is an independent continuation of **EngineHook 3.2** (2026-12-29), which runs the console RAGE title natively on PC Direct3D 12 without unified-memory emulation. All source code remains free software under GPL-3.0-or-later (see [LICENSE](LICENSE) and [NOTICE](NOTICE)).
> **This repository contains source code and documentation only** — no game files, saves, shader caches, or proprietary NVIDIA/Microsoft/AMD binaries are included.

---

## Start Here

New to this fork? Read in this order:

1. **[Changes From Upstream EngineHook 3.2](docs/CHANGES_FROM_UPSTREAM.md)** — Subsystem-by-subsystem breakdown of everything added or rewritten, with clickable links straight into the Rust/HLSL code.
2. **[Engineering Findings, Benchmarks & Dead Lanes](docs/FINDINGS.md)** — Real RTX 3080 10 GB + Ryzen 5700X playtest telemetry, root-cause postmortems (the `room = 0.00` missing-building/phone-freeze deadlock, rain artifact A/B proof, shader-cache invalidation rules), our v3 roadmap, and every dead lane you should **not** waste time retrying.
3. **[Building, Display Presets & Private GitHub Setup](docs/PRESETS_AND_SETUP.md)** — Exact build command, runtime DLL checklist, and tested **2K Monitor (16:9 VRR)** and **4K TV (`4096×2160` 17:9)** `.cmd` presets.
4. **[Full Documentation Index](docs/README.md)** — Index covering both EngineHook-NV docs and all upstream EngineHook 3.2 guides ([Getting Started](docs/getting-started.md), [Architecture](docs/architecture.md), [Shaders](docs/shaders/README.md), [Building](docs/building.md), [Debugging Logs](docs/debugging.md), [Mods](docs/modding.md)).

---

## Quick Highlights vs. Upstream EngineHook 3.2

Click any row to jump directly to its implementation breakdown:

| Area | Upstream EngineHook 3.2 | EngineHook-NV (This Fork) |
| :--- | :--- | :--- |
| **[10 GB VRAM Longevity](docs/CHANGES_FROM_UPSTREAM.md#1-10-gb-vram-longevity-hole-recovery-budget-32-mib-slabs--sparse-block-compactor)** | `64 MiB` texture/accel slabs; `reuse_room = 0` permanent deadlock at full card | **`32 MiB`** `Accel`/`Textures`/`Movable` slabs + **`hole_room` / `LiveMark` / `content_fit`** (`200 ms` poll) + **live GPU-to-GPU sparse-block texture compactor** ([`compact.rs`](crates/enginehook-adapter/src/dstorage/textures/compact.rs)) + per-minute `by_kind` VRAM breakdown |
| **[DLSS Super Resolution](docs/CHANGES_FROM_UPSTREAM.md#2-direct-ngx-dlss-super-resolution-preset-k--ray-reconstruction-ngx-feature-13)** | Basic DLSS via Streamline / experimental NVIDIA build | Direct-NGX `_nvngx.dll` path, **Preset `K`** default, non-fatal `WARN_OUT_OF_VRAM` handling (`100%` frame coverage) |
| **[DLSS Ray Reconstruction](docs/CHANGES_FROM_UPSTREAM.md#2-direct-ngx-dlss-super-resolution-preset-k--ray-reconstruction-ngx-feature-13)** | Not present | Full **NGX Feature 13** integration ([`dlss/rr.rs`](crates/enginehook-d3d12/src/dlss/rr.rs) + [`dlss_rr_guides.hlsl`](crates/enginehook-d3d12/shaders/dlss_rr_guides.hlsl)), BLAKE3 reflection-filter PSO matching, verified `DLSSD.SpecularHitDistance` binding, lock-free surface ring |
| **[Low Latency & Telemetry](docs/CHANGES_FROM_UPSTREAM.md#3-direct-nvapi-nvidia-reflex-real-pcl--thermal-telemetry)** | AMD Anti-Lag 2 only | Direct `nvapi64.dll` **NVIDIA Reflex** ([`reflex.rs`](crates/enginehook-d3d12/src/reflex.rs)), FIFO frame queue, `GetLatency` real PCL, driver `minimumIntervalUs` cap when FG is OFF, 1 Hz GPU °C (`D3DKMT`) + passive HWiNFO64 CPU °C on F9 HUD |
| **[Frame Generation](docs/CHANGES_FROM_UPSTREAM.md#4-zero-jitter-hud-frame-generation-fixed-60--apartrs)** | Basic Streamline FG (HUD jitter / 500 ms sleep stall) | Dedicated UI-isolated [`apart.rs`](crates/enginehook-d3d12/src/present/lane/apart.rs) pipeline + **`Fixed 60`** (`30 base → 60 shown`) mode + Reflex sleep bypass when FG is active |
| **[Xbox Impulse Triggers & Pad Menu](docs/CHANGES_FROM_UPSTREAM.md#5-native-xbox-adaptive--impulse-triggers)** | DualSense haptics; basic XInput rumble; keyboard-only F10 open | Native **Xbox Impulse Triggers** ([`impulse.rs`](crates/enginehook-pads/src/impulse.rs), [`impulse_triggers.rs`](crates/enginehook-adapter/src/impulse_triggers.rs)) + **`LB + RB + D-Pad Up`** gamepad chord to toggle the F10 menu from the couch ([`menu_pad.rs`](crates/enginehook-hle/src/modules/gameinput/menu_pad.rs)) |
| **[Live Weather Switcher](docs/CHANGES_FROM_UPSTREAM.md#6-live-save-safe-f10-weather-switcher)** | `fix_weather` / `fix_dry_rain` only | Live, **save-safe F10 Weather Switcher** ([`weather.rs`](crates/enginehook-adapter/src/title_fixes/weather.rs)) — 12 weather presets resolved by JOAAT hash, reverts cleanly to `Game` |
| **[TV / 17:9 Aspect Ratios](docs/CHANGES_FROM_UPSTREAM.md#7-native-179-4k-tv-resolutions--complete-nvidia-settings-ui)** | 16:9 + ultrawide (`21:9` / `32:9`) | Added **`4096×2160`** and **`2736×1440` (`17:9`)** ([`wide.rs`](crates/enginehook-settings/src/wide.rs)) for edge-to-edge zero-black-bars playback on 4K DCI TVs within 10 GB VRAM |
| **[CPU & Driver Ergonomics](docs/CHANGES_FROM_UPSTREAM.md#8-cpu-scheduling--nvidia-driver-ergonomics)** | Default priorities & batched submits | NVAPI DRS `2048 MiB` shader heap, title thread lift + audio worker split, `job_spin = auto`, `early_submit = on` |

---

## Quick Build (NVIDIA Build — Mandatory Flag)

Always compile with **`--features nvidia`**. Omitting it builds the default AMD flavour, which refuses NVIDIA GPUs at startup (`standard-device-not-amd`).

```cmd
cmd /c "set CARGO_BUILD_JOBS=6&& cargo build --release --bin enginehook --features nvidia 2>&1"
```

Output binary: `target\release\enginehook.exe`

Run the core VRAM, allocator, Reflex, settings, and compaction unit test suites before staging:

```cmd
cmd /c "set CARGO_BUILD_JOBS=6&& cargo test -p enginehook-core && cargo test -p enginehook-d3d12 --features nvidia -- resource::alloc:: machine::memory:: reflex:: && cargo test -p enginehook-adapter -- dstorage::textures:: title_fixes:: && cargo test -p enginehook-settings"
```

See **[Building, Display Presets & Setup](docs/PRESETS_AND_SETUP.md)** for required runtime DLLs and tested 2K Monitor / 4K TV `.cmd` presets.

---

## Upstream EngineHook 3.2 Overview

The core architecture below is inherited from EngineHook 3.2:

- **A native PC title.** EngineHook steps in where the engine creates, fills, and uses its graphics resources, placing GPU-only resources directly in local VRAM instead of emulating console unified memory.
- **Pre-input frame pacing.** A single pacer ([`present/pacer.rs`](crates/enginehook-d3d12/src/present/pacer.rs)) holds frames *before* keyboard, mouse, and controller input are sampled rather than stacking multiple post-input limiters.
- **Shader decompiler ([`enginehook-decompiler`](crates/enginehook-decompiler)).** Decompiles console GFX10/RDNA2 machine code into structured IR, runs vendor-aware optimization and Wave64→Wave32 (`pairs`) lowering, and emits DXIL SM 6.6/6.7 for Direct3D 12.
- **Asynchronous pipeline compilation.** Prewarms known PSOs ahead of launch and compiles newly discovered pipelines asynchronously in the background.
- **DirectStorage asset pipeline.** Streams textures and geometry chunks from NVMe straight into VRAM and unpacks them on the GPU ([`dstorage/`](crates/enginehook-adapter/src/dstorage)), retaining recently dropped assets and shrinking/compacting live mipchains under VRAM pressure.
- **In-memory script & engine fixes ([`title_fixes/`](crates/enginehook-adapter/src/title_fixes)).** Patches known mission, timing, weather, and rendering bugs in memory at load time without modifying any game files on disk.

For deep architectural details, see [docs/architecture.md](docs/architecture.md) and [docs/shaders/README.md](docs/shaders/README.md).
