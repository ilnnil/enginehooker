# Engineering Findings, Benchmarks & Dead Lanes

[← Back to README (Start Here)](../README.md#start-here) · [← Changes From Upstream](CHANGES_FROM_UPSTREAM.md) · [Next: Build & Presets →](PRESETS_AND_SETUP.md)

A distilled technical log of everything we measured, proved, broke, fixed, and ruled out while tuning **EngineHook-NV** on real hardware. Read this before optimizing anything — it will save you dozens of hours.

**Jump to section:**
[Test Rig](#reference-test-rig) · [Key Discoveries](#key-discoveries-code--log-verified) · [Dead Lanes](#dead-lanes-verified--do-not-retry) · [Planned v3 Roadmap](#planned-v3-research-roadmap-not-yet-merged)

---

## Reference Test Rig

| Component | Spec |
| :--- | :--- |
| **CPU** | AMD Ryzen 7 5700X (8C/16T Zen 3, 32 MiB L3 non-X3D, AVX2 + FMA, no AVX-512) |
| **RAM** | 16 GB DDR4 |
| **GPU** | NVIDIA GeForce RTX 3080 10 GB (Ampere SM86, native Wave32, DXGI local budget `~8.4–8.9 GiB`) |
| **Driver / OS** | NVIDIA `621.47` · Windows 11 `26300` |
| **Storage** | NVMe SSD + DirectStorage 1.4 |
| **Displays** | 2K Monitor (`2560×1440` 16:9, G-Sync/VRR) & 4K TV (`4096×2160` 17:9 @ 60 Hz) |

---

## Key Discoveries (Code & Log Verified)

### 1. Why 10 GB GPUs Deadlock Into Missing Buildings & Hung Scripts — Even at 720p Internal
During multi-hour overnight runs (including a 3.8-hour, `406,692`-frame crash-free session), we hit missing buildings, floating AC units, clay roads, black phone screens, and the phone refusing to close for 15+ seconds while mashing `B`.

**Surprising finding:** Lowering render resolution all the way to `1368×720` (`2736×1440` DLSS 50%), turning `dlss_rr = off`, and dropping `texture_detail = 70%` **did not prevent it**. The play logs proved why:

- `enginehook-play-20270101-085814-17396.log`:
  - `VRAM 8.5 of 8.6 GiB (title's limit 6.7, room 0.00, free in texture blocks 0.65)`
  - `last 60 s: game read 0.6 MiB/s, loads waiting 0, title without room 100%`
- `enginehook-play-20270101-093556-4952.log` + `enginehook-frames-20270101-094217.csv` (captured live while stuck trying to close the phone):
  - `VRAM 8.5 of 8.5 GiB (title's limit 6.6, room 0.00, free in texture blocks 0.86), title without room 98%`
  - `vram_mib = 8683` vs `vram_budget_mib = 8577` (`over_vram_budget = 1`), yet GPU load was only `47%` and CPU `41%` at `30 FPS`.

**Root cause:** Fragmented `64 MiB` texture heaps trapped `650–890 MiB` of free holes inside live blocks that never returned to Windows, driving `reuse_room` to `0` permanently. Once `room = 0.00`, the title evicted textures to coarsest LODs and **could never reload them back into its own freed holes**, causing Beach RAGE scripts waiting on phone/scene assets to wait indefinitely.

**Fix & Lesson:** On 8–10 GB GPUs, *resolution scaling alone cannot cure heap fragmentation*. You need **hole-aware reload budgeting ([`budget.rs`](../crates/enginehook-core/src/budget.rs))**, **smaller `32 MiB` slabs ([`heaps.rs`](../crates/enginehook-d3d12/src/resource/alloc/heaps.rs))**, and **live sparse-block compaction ([`compact.rs`](../crates/enginehook-adapter/src/dstorage/textures/compact.rs))** — full design in [Changes From Upstream §1](CHANGES_FROM_UPSTREAM.md#1-10-gb-vram-longevity-hole-recovery-budget-32-mib-slabs--sparse-block-compactor).

---

### 2. True `4096×2160` vs. `2736×1440` (`17:9`) on a 4K TV
- On a TV running Windows at native `4096×2160` (`17:9` aspect ratio), any `16:9` game resolution (`2560×1440`, `3840×2160`) produces permanent side black bars because EngineHook strictly preserves aspect ratio.
- Outputting true `4096×2160` (even with DLSS) inflates swap-chain, G-buffer, and post-process render targets enough to push a 10 GB RTX 3080 straight over its `~8.5 GiB` DXGI budget.
- **Solution:** `wide_output = 2736x1440` ([`wide.rs`](../crates/enginehook-settings/src/wide.rs)) matches `4096×2160`'s exact `17:9` aspect ratio (zero black bars edge-to-edge on the TV) while keeping render-target VRAM nearly identical to 1440p (`+6.8%` pixels vs `2560×1440` instead of `+140%`).

---

### 3. Close-Up Cutscene Drops (`21 FPS`) & DLSS Ray Reconstruction Cost
- In our 3.8-hour `dlss_rr = off` session (`2736×1440`, `DLSS 67%`), `98%` of all `406,692` frames ran locked at `30 FPS` (`33.6 ms` mean). Every single dip (`38–40 ms`) coincided with `VRAM 8.6–8.7 / 8.6 GiB` (Windows WDDM paging targets across PCIe).
- With **`dlss_rr = on`** ([`dlss/rr.rs`](../crates/enginehook-d3d12/src/dlss/rr.rs)), NGX Feature 13 denoising adds ~`6–8 ms` of GPU shading time and ~`400–600 MiB` of working/guide VRAM. At `DLSS 67%` (`1824×960` → `2736×1440`) during full-screen hair/DOF close-up cutscenes (`title.hair = high`, `title.deep_surface = high`, `title.soft_shadows = high`), that combination pushed frames down to `21 FPS` (`47 ms`).
- **Fix:** Pairing **RR On** with **`render_scale = 59` (DLSS Balanced)** (`1616×848` on TV / `1510×850` on 2K monitor) + **`texture_detail = 70`** on TV + **`early_submit = on`** + **VRAM compaction** restores ~25% GPU headroom and ~300 MiB VRAM while keeping crisp visuals at locked `30 FPS` (see [Presets](PRESETS_AND_SETUP.md#3-recommended-presets-rtx-3080-10-gb--locked-30-fps-console-smooth)).
- **Thermals at locked 30 FPS:** GPU typically runs `57–69 °C` and CPU `60–65 °C` (nearly identical with RR on or off once locked to 30 FPS, provided VRAM stays under budget).

---

### 4. Daylight Rain "Artifact Dots" Forensics (A/B Proven!)
During daytime rain, faint dark/speckled streaks appear against bright sky/foliage and initially looked like a DLSS or Ray Reconstruction artifact.
- **Controlled A/B test:** Switched upscaler from **DLSS** → **Rockstar's own console temporal upscaler (`TAA2U`)** in heavy rain using our live [F10 Weather Switcher](CHANGES_FROM_UPSTREAM.md#6-live-save-safe-f10-weather-switcher).
- **Result:** The exact same dark daytime rain streaks appeared under Rockstar's native upscaler too — **proving they are Beach RAGE's own rain shader**, not a DLSS/RR regression. Enabling `fix_dry_rain = on` ("Add missing raindrops") ensures raindrops are actually visible in dry-rain weather states.

---

### 5. Why Insomniac-Style Velocity Texture Prefetching Does *Not* Fit PC NVMe + 10 GB VRAM
- PS4 Spider-Man used player-velocity trajectory prediction to hide **5,400 RPM mechanical HDD seek latency** (`12–15 ms`, ~90 MB/s) into unified GDDR5.
- On PC with **NVMe + DirectStorage 1.4**, our logs consistently show **`loads waiting 0`**. Disk I/O is not the bottleneck — **VRAM capacity (`8.5 GiB` usable) is**.
- EngineHook's existing [`dstorage/textures/ahead.rs`](../crates/enginehook-adapter/src/dstorage/textures/ahead.rs) only pre-creates empty D3D12 placed resource shells (capped at `32 MiB`) to hide ~10.7 µs `CreatePlacedResource` CPU call cost. Speculatively pre-loading textures ahead of the player would burn the last ~150 MiB of free VRAM and trigger WDDM PCIe thrashing.

---

### 6. Shader Cache Invalidation Rules (Save Yourself 20 Minutes!)
Verified directly from [`crates/enginehook-d3d12/src/pipeline/prepare/disk.rs`](../crates/enginehook-d3d12/src/pipeline/prepare/disk.rs) and [`stage/savings.rs`](../crates/enginehook-d3d12/src/pipeline/stage/savings.rs):
- **Per-shader rows in [`crates/enginehook-shader-tuning/src/lib.rs`](../crates/enginehook-shader-tuning/src/lib.rs)** are hashed *only* into the specific shader digest(s) they target. Editing or toggling a row in `[shaders.savings]` inside `enginehook.toml` recompiles **only 1–16 shaders (< 2 seconds)** and preserves 99.98% of your ~79,000 cached PSOs.
- **Global passes in [`crates/enginehook-decompiler/src/`](../crates/enginehook-decompiler/src)** (or toggling global passes in [`decompiler/src/savings.rs`](../crates/enginehook-decompiler/src/savings.rs)) change `stage_identity` (`p2`) and force a **full ~79,000-PSO re-translation & prewarm (~15–25 minutes)**.
- **Rule:** Never drip-feed global decompiler edits — bundle them into a single planned **v3** release.

---

## Dead Lanes (Verified — Do Not Retry)

| Dead Lane | Why It Failed / Should Not Be Retried |
| :--- | :--- |
| **`NvAPI_D3D12_SetNvShaderExtnSlotSpace` (`NvShfl`)** | **Zero gain on SM 6.6/6.7:** `dx.op.waveReadLaneAt` / `waveActive*` already compile directly to hardware `SHFL.*` SASS on Ampere SM86. Worse, it mutates device-global state (requiring a mutex that serializes 14-thread PSO compilation) and steals 1 DWORD from tight 63–64 DWORD root signatures. |
| **Calling `NvAPI_D3D_Sleep` or `minimumIntervalUs` while FG (`apart.rs`) is ON** | [`apart.rs`](../crates/enginehook-d3d12/src/present/lane/apart.rs) presents 2 frames per game tick on `window_queue`; driver-side Reflex sleep desyncs from `apart.rs`'s half-frame pacing and causes ~500 ms pauses. Always let [`pacer.rs`](../crates/enginehook-d3d12/src/present/pacer.rs) cap base FPS when FG is active. |
| **Disabling `CORRECTIONS` or `Faults::NVIDIA` shader rules** | `repair-tiles-outside`, `nans_dropped`, `rows_stale`, `reciprocals_off`, `points_cut`, and `meets_all` prevent real GPU hangs, TDRs, and corrupted geometry on NVIDIA drivers. |
| **NPC `entity_rates` simulation throttling** | Drops distant NPCs/crowds down to `7.5–15 Hz` — breaks console simulation fidelity for marginal gain at 30 FPS. |
| **Forcing Native `1440p` (no upscaler) or True `4096×2160` on 10 GB VRAM** | Pushes total footprint past Windows' `~8.5 GiB` budget, triggering WDDM eviction, PCIe stalls, and low-poly LOD collapse. |
| **Non-interleaved one-shot A/B benchmarks** | Thermal drift, background Windows tasks, and streaming state vary across sequential runs; only trust interleaved A/B arms or multi-minute matched logs. |

---

## Planned v3 Research Roadmap (Not Yet Merged)

1. **Tier 0 (Zero-Rebuild Config A/B in `enginehook.toml` `[shaders.savings]`):**
   - Test toggling the AMD-tuned opaque-branch hoists (`reads-antialias`, `reads-temporal`, `reads-reflections` in [`enginehook-shader-tuning/src/lib.rs`](../crates/enginehook-shader-tuning/src/lib.rs)) OFF on Ampere SM86 to measure whether removing AMD VGPR-bucket hoists reduces SM86 register spills.
2. **Tier 1B (Zero Shader-Cache Rebuild — Lossless CPU Win for Non-X3D DDR4 CPUs):**
   - Port Darner's lossless `fast_sim::simulation` behind an opt-in INI flag (`fast_sim = on/off`): `_mm_prefetch` on child pool links (hides DDR4 L3 misses on 5700X), AVX+FMA transforms, and lock-free atomic work-stealing ranges.
3. **Tier 2B (Single Bundled Decompiler v3 Milestone — 1× Full ~20 min Prewarm):**
   - **16-byte `rawBufferLoad`/`rawBufferStore` alignment (`LDG.E.128`):** Currently [`write/dxil/emit/ops.rs`](../crates/enginehook-decompiler/src/write/dxil/emit/ops.rs) hardcodes `align = 4` even after `neighbours` coalesces `vec4` loads. Proving 16B alignment (`low_zeros >= 4`, `fixed % 16 == 0`, aligned view start) turns 4× scalar `LDG.E` into 1× `LDG.E.128` (measured ~5× faster on raw-buffer passes on NVIDIA).
   - **Native Wave32 Escape (`own_bits` + broader [`pairs/order.rs`](../crates/enginehook-decompiler/src/write/dxil/lower/pairs/order.rs) `of_one_thread`):** Lets scalarized light/tile `WaveActiveBitOr` loops run natively in Wave32 instead of 2× virtual-lane Wave64 pairing, halving VGPR pressure on SM86 compute shaders.

---

[← Back to README (Start Here)](../README.md#start-here) · [← Changes From Upstream](CHANGES_FROM_UPSTREAM.md) · [Next: Build & Display Presets →](PRESETS_AND_SETUP.md)
