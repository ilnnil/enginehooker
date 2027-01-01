# Documentation

[← Back to README (Start Here)](../README.md#start-here)

## EngineHook-NV (This Fork)

- [Start Here (Root README)](../README.md#start-here): fork summary, comparison table, and quick build command
- [Changes from upstream EngineHook 3.2](CHANGES_FROM_UPSTREAM.md): every subsystem added or modified in this fork, linked directly to source files
- [Engineering findings, benchmarks & dead lanes](FINDINGS.md): RTX 3080 10 GB / Ryzen 5700X root-cause discoveries, VRAM deadlock analysis, and v3 roadmap
- [Building, display presets & private GitHub setup](PRESETS_AND_SETUP.md): NVIDIA build flags, runtime DLLs, 2K/4K presets, and private repo push guide

## Upstream EngineHook 3.2 Guides

- [Getting started](getting-started.md): build EngineHook and start the game
- [Upscalers](upscaler.md): how to use DLSS, which is built in, and how to add XeSS and others
- [Building](building.md): tools, build options, caches and tests
- [Reading a log](debugging.md): find out why the program stopped, record the time of every frame
- [Mods](modding.md): the mods folder for players, the form of a mod for authors
- [GPU events](gpu-events.md): the names of passes in a profiler

## Contributing & Internals

- [Contributing](../CONTRIBUTING.md): what a change must meet
- [Architecture](architecture.md): layers, terms and rules
- [Shaders](shaders/README.md): how the GFX10 → DXIL decompiler works
- [Development](development.md): how to work on a change
- [Translating](translating.md): the language files, for translators
- [Tools](../tools/README.md): the scripts in `tools/`

What the repository may contain: [asset policy](asset-policy.md), [legal](legal.md), [LICENSE](../LICENSE), [NOTICE](../NOTICE).
