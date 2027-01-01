# EngineHook-NV

**An NVIDIA-focused fork of EngineHook 3.2, engineered and tuned on an RTX 3080 10 GB (Ampere SM86 Wave32) + Ryzen 7 5700X (8C/16T DDR4) for native PC Direct3D 12 play.**

> **Private Fork & License Notice (GPL-3.0-or-later):**
> This repository is an independent continuation of **EngineHook 3.2** (2026-12-29), which runs the console RAGE title natively on PC Direct3D 12 without unified-memory emulation. All source code remains free software under GPL-3.0-or-later (see [LICENSE](LICENSE) and [NOTICE](NOTICE)).
> **This repository contains source code and documentation only** — no game files, saves, shader caches, or proprietary NVIDIA/Microsoft/AMD binaries are included.

---

## Start Here (What Changed & What We Learned)

If you are reading this repo to learn how the port works and what it took to get a 10 GB Ampere GPU running cleanly for multi-hour sessions:

1. **[Changes From Upstream EngineHook 3.2](docs/CHANGES_FROM_UPSTREAM.md)** — Subsystem-by-subsystem breakdown of everything added or rewritten (Direct-NGX DLSS Preset K & Ray Reconstruction, Direct NVAPI Reflex + PCL/Thermal HUD, 10 GB VRAM deadlock & sparse-block compactor, Xbox Impulse Triggers, live F10 weather switcher, `17:9` 4K TV output, CPU scheduling).
2. **[Engineering Findings, Benchmarks & Dead Lanes](docs/FINDINGS.md)** — Real RTX 3080 10 GB + Ryzen 5700X playtest telemetry, root-cause postmortems (the `room = 0.00` missing-building/phone-freeze deadlock, rain artifact A/B proof, shader-cache invalidation rules), our v3 roadmap, and every dead lane you should **not** waste time retrying.
3. **[Building, Display Presets & Private GitHub Setup](docs/PRESETS_AND_SETUP.md)** — Exact build command, runtime DLL checklist, tested **2K Monitor (16:9 VRR)** and **4K TV (`4096×2160` 17:9)** `.cmd` presets, and step-by-step instructions for publishing this fork as a private GitHub repository.
4. **[Upstream EngineHook Architecture & Docs](docs/README.md)** — Original EngineHook 3.2 architecture, shader decompiler, modding, and debugging guides.

---

## Quick Highlights vs. Upstream EngineHook 3.2

| Area | Upstream EngineHook 3.2 | EngineHook-NV (This Fork) |
| :--- | :--- | :--- |
| **DLSS Super Resolution** | Basic DLSS via Streamline / experimental NVIDIA build | Direct-NGX `_nvngx.dll` path, **Preset `K`** default, non-fatal `WARN_OUT_OF_VRAM` handling (`100%` frame coverage) |
| **DLSS Ray Reconstruction** | Not present | Full **NGX Feature 13** integration (`dlss/rr.rs` + `dlss_rr_guides.hlsl`), BLAKE3 reflection-filter PSO matching, verified `DLSSD.SpecularHitDistance` binding, lock-free surface ring |
| **Low Latency & Telemetry** | AMD Anti-Lag 2 only | Direct `nvapi64.dll` **NVIDIA Reflex** (`SetSleepMode`, `Sleep`, 6 markers, FIFO frame queue, `GetLatency` real PCL), driver `minimumIntervalUs` cap when FG is OFF, 1 Hz GPU °C (`D3DKMT`) + passive HWiNFO64 CPU °C on F9 HUD |
| **Frame Generation** | Basic Streamline FG (HUD jitter / 500 ms sleep stall) | Dedicated UI-isolated `apart.rs` pipeline + **`Fixed 60`** (`30 base → 60 shown`) mode + Reflex sleep bypass when FG is active |
| **10 GB VRAM Longevity** | `64 MiB` texture/accel slabs; `reuse_room = 0` permanent deadlock at full card | **`32 MiB`** `Accel`/`Textures`/`Movable` slabs + **`hole_room` / `LiveMark` / `content_fit`** (polled every `200 ms`) + **live GPU-to-GPU sparse-block texture compactor** (`compact.rs`) + per-minute `by_kind` VRAM breakdown |
| **Controllers** | DualSense haptics; basic XInput rumble | Native **Xbox Impulse Triggers** (DualSense `pad_effects` translation + hash-verified vehicle-physics synthesizer + rate-limited WGI motor writer) |
| **Weather & Testing** | `fix_weather` / `fix_dry_rain` only | Live, **save-safe F10 Weather Switcher** (12 weather presets resolved at runtime by JOAAT hash, reverts cleanly to `Game`) |
| **TV / Aspect Ratios** | 16:9 + ultrawide (`21:9` / `32:9`) | Added **`4096×2160`** and **`2736×1440` (`17:9`)** for edge-to-edge zero-black-bars playback on 4K DCI TVs within 10 GB VRAM |
| **F10 & Launcher UI** | Missing NVIDIA knobs | Full F10 + Launcher exposure for Reflex, DLSS Preset, DLSS RR + Preset + Reflection Filter, `job_spin`, `texture_detail`, Weather Switcher |

---

## Quick Build (NVIDIA Build — Mandatory Flag)

Always compile with **`--features nvidia`**. Omitting it builds the default AMD flavour, which refuses NVIDIA GPUs at startup (`standard-device-not-amd`).

```cmd
cmd /c "set CARGO_BUILD_JOBS=6&& cargo build --release --bin enginehook --features nvidia 2>&1"
```

Output binary: `target\release\enginehook.exe`

Run the core VRAM, allocator, and compaction test suites before staging:

```cmd
cmd /c "set CARGO_BUILD_JOBS=6&& cargo test -p enginehook-core && cargo test -p enginehook-d3d12 --features nvidia -- resource::alloc:: machine::memory:: reflex:: && cargo test -p enginehook-adapter -- dstorage::textures:: title_fixes:: && cargo test -p enginehook-settings"
```

See [docs/PRESETS_AND_SETUP.md](docs/PRESETS_AND_SETUP.md) for required runtime DLLs, 2K/4K display presets, and private GitHub setup.

---

## Upstream EngineHook 3.2 Overview

The core architecture below is inherited from EngineHook 3.2:

- **A native PC title.** EngineHook steps in where the engine creates, fills, and uses its graphics resources, placing GPU-only resources directly in local VRAM instead of emulating console unified memory.
- **Pre-input frame pacing.** A single pacer (`present/pacer.rs`) holds frames *before* keyboard, mouse, and controller input are sampled rather than stacking multiple post-input limiters.
- **Shader decompiler (`enginehook-decompiler`).** Decompiles console GFX10/RDNA2 machine code into structured IR, runs vendor-aware optimization and Wave64→Wave32 (`pairs`) lowering, and emits DXIL SM 6.6/6.7 for Direct3D 12.
- **Asynchronous pipeline compilation.** Prewarms known PSOs ahead of launch and compiles newly discovered pipelines asynchronously in the background.
- **DirectStorage asset pipeline.** Streams textures and geometry chunks from NVMe straight into VRAM and unpacks them on the GPU (`dstorage/`), retaining recently dropped assets and shrinking/compacting live mipchains under VRAM pressure.
- **In-memory script & engine fixes (`title_fixes/`).** Patches known mission, timing, weather, and rendering bugs in memory at load time without modifying any game files on disk.

For deep architectural details, see [docs/architecture.md](docs/architecture.md) and [docs/shaders/README.md](docs/shaders/README.md).
