# Building, Display Presets & Private GitHub Setup

[← Back to README (Start Here)](../README.md#start-here) · [← Findings & Dead Lanes](FINDINGS.md) · [Docs Index](README.md)

Everything you need to compile **EngineHook-NV**, supply the required runtime DLLs, run clean **2K Monitor** or **4K TV** presets, and maintain this private GitHub repository (`https://github.com/ilnnil/enginehooker.git`).

**Jump to section:**
[1. Building From Source](#1-building-from-source-windows-11) · [2. Runtime Folder & DLLs](#2-runtime-folder-layout--required-dlls) · [3. 2K & 4K Presets](#3-recommended-presets-rtx-3080-10-gb--locked-30-fps-console-smooth) · [4. Private GitHub Setup](#4-publishing-to-a-private-github-repository)

---

## 1. Building From Source (Windows 11)

### Prerequisites
- Rust toolchain matching [`rust-toolchain.toml`](../rust-toolchain.toml) (`rustup`)
- Visual Studio 2022 Build Tools (Desktop Development with C++ + Windows 11 SDK)
- `curl` and `tar` (built into Windows 11 — used by [`crates/enginehook-d3d12/build_vendor.rs`](../crates/enginehook-d3d12/build_vendor.rs) to download and SHA-256-verify D3D12 Agility SDK, DXC, DirectStorage, and FidelityFX SDK into `vendor/`)

See upstream [docs/building.md](building.md) and [docs/getting-started.md](getting-started.md) for additional toolchain details.

### Release Build Command (NVIDIA Flavour)
> **Critical:** Always pass `--features nvidia`. A plain `cargo build --release` compiles the default AMD flavour and refuses NVIDIA GPUs at startup (`standard-device-not-amd`).

From the repository root (PowerShell or CMD):

```cmd
cmd /c "set CARGO_BUILD_JOBS=6&& cargo build --release --bin enginehook --features nvidia 2>&1"
```

- Output: `target\release\enginehook.exe`
- **Verify you built the NVIDIA flavour:** Confirm `nvidia-device-not-nvidia` is present in the binary (and check the startup log line shows `flavour=nvidia`).

### Unit Test Verification
```cmd
cmd /c "set CARGO_BUILD_JOBS=6&& cargo test -p enginehook-core && cargo test -p enginehook-d3d12 --features nvidia -- resource::alloc:: machine::memory:: reflex:: && cargo test -p enginehook-adapter -- dstorage::textures:: title_fixes:: && cargo test -p enginehook-settings"
```

---

## 2. Runtime Folder Layout & Required DLLs

Never commit runtime DLLs, game data, or saves into Git. Place `enginehook.exe` in its own runtime folder alongside:

| File | Required? | Purpose |
| :--- | :--- | :--- |
| `enginehook.exe` | Required | Built from `target\release\enginehook.exe` |
| `dstorage.dll`, `dstoragecore.dll` | Required | Microsoft DirectStorage 1.4 runtime (copied from `vendor/`) |
| `amd_fidelityfx_loader_dx12.dll`, `amd_fidelityfx_upscaler_dx12.dll` | Optional | AMD FSR 4 fallback (copied from `vendor/`) |
| `nvngx_dlss.dll` | Required for DLSS SR | NVIDIA DLSS 3.7+ / 4 Super Resolution DLL (also loaded via driver `_nvngx.dll`) |
| `nvngx_dlssd.dll` | Required for DLSS RR | NVIDIA DLSS Ray Reconstruction DLL (`dlss_rr = on`) |
| `dlssg_for_sm86` package (`nvngx_dlssg.dll`) | Optional (RTX 20/30 FG only) | Needed only if enabling `frame_generation` on Ampere/Turing GPUs |

Point `enginehook.toml` (copied from [`enginehook.example.toml`](../enginehook.example.toml)) at your legally owned copy of the game and your SSD cache directory.

---

## 3. Recommended Presets (RTX 3080 10 GB · Locked 30 FPS Console-Smooth)

All four presets enable **`reflex = on`**, **`dlss_preset = k`**, **`early_submit = on`**, **`job_spin = auto`**, **`fix_weather = on`**, **`fix_dry_rain = on`**, and **`fix_script_time = on`** (see [Findings §2–§3](FINDINGS.md#2-true-40962160-vs-27361440-179-on-a-4k-tv) for why these exact scales are chosen).

| Preset | Display | `wide_output` / `internal_resolution` | `present` | `render_scale` | `dlss_rr` | `texture_detail` |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **2K Monitor (Recommended)** | `2560×1440` (16:9, G-Sync/VRR) | `off` / `1440p` | `tearing` | `67` (`1715×965`) | `off` | `80` |
| **2K Monitor + RR** | `2560×1440` (16:9, G-Sync/VRR) | `off` / `1440p` | `tearing` | `59` (`1510×850`) | `on` (Preset `E`) | `80` |
| **4K TV (Recommended)** | `4096×2160` (17:9, 60 Hz) | `2736x1440` / `1440p` | `vsync` | `67` (`1824×960`) | `off` | `80` |
| **4K TV + RR** | `4096×2160` (17:9, 60 Hz) | `2736x1440` / `1440p` | `vsync` | `59` (`1616×848`) | `on` (Preset `E`) | `70` |

### Safe `.cmd` Launcher Pattern (Zero Duplicate INI Keys!)
EngineHook's INI parser ([`crates/enginehook-settings/src/file.rs`](../crates/enginehook-settings/src/file.rs)) strictly rejects duplicate keys, and keys like `early_submit` are omitted when `off`. Always **upsert** keys using single-quote-only PowerShell inside `.cmd` (avoiding `cmd.exe` double-quote mangling):

```bat
@echo off
cd /d "%~dp0"
powershell -NoProfile -Command "$p='data\enginehook-settings.ini'; $t=Get-Content $p -Raw; $m=@{'dlss_preset'='k';'dlss_rr'='off';'dlss_rr_preset'='e';'dlss_rr_reflections'='filtered';'early_submit'='on';'fix_dry_rain'='on';'fix_script_time'='on';'fix_weather'='on';'fps_cap'='30';'frame_generation'='off';'internal_resolution'='1440p';'job_spin'='auto';'present'='tearing';'reflex'='on';'render_scale'='67';'texture_detail'='80';'upscaler'='dlss';'wide_output'='off'}; foreach($k in $m.Keys){$v=$m[$k]; if($t -match ('(?m)^'+$k+'\s*=')){$t=$t -replace ('(?m)^'+$k+'\s*=.*'),($k+' = '+$v)}else{$t=$t.TrimEnd()+[Environment]::NewLine+$k+' = '+$v+[Environment]::NewLine}}; Set-Content $p $t -NoNewline"
"%~dp0enginehook.exe" play
```

*(For the 4K TV preset, change `'present'='vsync'` and `'wide_output'='2736x1440'`; for RR On, set `'dlss_rr'='on'`, `'render_scale'='59'`, and `'texture_detail'='70'` on TV.)*

---

## 4. Publishing to a Private GitHub Repository

This source folder ships with an airtight [`.gitignore`](../.gitignore) that excludes `/target/`, `/vendor/`, `/data/`, `/backups/`, `*.exe`, `*.dll`, `*.pdb`, `*.log`, `*.csv`, `*.cmd`, `*.ini`, and all game/media archive formats.

### Step-by-Step (Run Inside `EngineHook-NV-v2-src`)

1. **Initialize Git and audit every staged file before committing:**
   ```powershell
   cd "C:\Users\Megamind\Desktop\new native builds\EngineHook-NV-v2-src"
   git init -b main
   git status
   ```
   > **Sanity check:** Verify `git status` shows **zero** `.exe`, `.dll`, `.log`, `.csv`, `target/`, `vendor/`, `data/`, or game files.

2. **Create the initial commit:**
   ```powershell
   git add .
   git commit -m "EngineHook-NV (enginehooker): Direct-NGX DLSS/RR, NVAPI Reflex, 10GB VRAM compaction, Xbox impulse triggers, F10 weather & 17:9 TV support"
   ```

3. **Connect and push to the private repository (`https://github.com/ilnnil/enginehooker.git`):**
   ```powershell
   git remote add origin https://github.com/ilnnil/enginehooker.git
   git push -u origin main
   ```

4. **Invite your homie:**
   - Open https://github.com/ilnnil/enginehooker/settings/access → **Add people** → enter their GitHub username.
   - They clone it privately (`git clone https://github.com/ilnnil/enginehooker.git`), run `cargo build --release --bin enginehook --features nvidia`, read [Changes From Upstream](CHANGES_FROM_UPSTREAM.md) and [Findings & Dead Lanes](FINDINGS.md), and drop in their own runtime DLLs + game path.

---

[← Back to README (Start Here)](../README.md#start-here) · [Docs Index](README.md) · [Changes From Upstream](CHANGES_FROM_UPSTREAM.md)
