# Cross-project NoMesh audit (local experiment)

Base: v0.5.3, commit `a6d6bb5`. This work is not a release. The full source is under `larp/`. For a pinned upstream checkout, apply the existing compatibility patch, the barycentrics experimental patch, then `patches/larp-nomesh-fast-performance-experimental.patch` in that order. All three were checked and applied to a clean `f2d29fea48a920b608c2e750d25ebfe06e0288c2` checkout; the 12 changed source files match the vendored source byte-for-byte. The original two patches remain unchanged.

## What was adopted

| Reference | Result in this branch |
|---|---|
| [Carl Llewellyn's fork](https://github.com/Carl-Llewellyn/larp) | Validated index-only compute plus recomputed vertex shader, indexed and per-corner variants. Unsupported shader behavior is rejected, with original translation retained. |
| [Jimmy's FF7 Mesh Shaderless](https://github.com/JimmyMcThiccus/FF7-Rebirth-Mesh-Shaderless-patch) | Adopted single-record argument preparation for indirect fast mesh draws. Draws requiring a count buffer, multiple records, or more index capacity than available retain the existing path. |
| [Agustin's FF7 LegacyGPUCompat](https://github.com/agustinmorantes/FF7RebirthLegacyGPUCompat) | Added per-phase GPU timing to the existing profiler and reduced the default scratch pool on small memory budgets. Its packed atomic append approach, half-size attributes, and retry-on-overflow are not blindly transplanted: they can alter ordering, precision, or geometry coverage. |
| [Old Wolf's RX 580 fork](https://github.com/bymsec/victory-rx580) | Logical lane identity and finite triangle culling already exist here. Its large-draw evidence supports retaining per-slot geometry capacity before shrinking a slot. |
| [VIctory-RDNA1-Hybrid](https://github.com/frojo2211-ctrl/VIctory-RDNA1-Hybrid) | Reviewed synchronization and synthetic hardware tests. The project's simple tests are not proof of complete game compatibility; reported residency failures and unresolved synchronization errors remain relevant. |
| [deVIant](https://github.com/DanShag/deVIant) | Reviewed batching, repeated binding elimination and draw preparation. Existing conservative batching is retained. Improved copyback range aggregation and allocation reuse rather than importing a separate draw scheduler. |
| [larp-amd](https://github.com/iceboerg00/larp-amd) | Reviewed descriptor heap limits and first-lane/waterfall handling. Equivalent restrictions already exist; no duplicate AMD workaround or unproven descriptor manipulation. |

## Issue 13

The v0.5.3 log shows roughly 463 ms/frame of copyback and a median around 2.1 FPS in the reported interval, with low estimated GPU utilization. Separately, local video memory usage exceeded the reported DXGI budget. This establishes a CPU/copyback and residency bottleneck to investigate, not the cause of every crash.

- A byte-exact AVX2 changed-run visitor eliminates repeated per-run SIMD setup and temporary vectors; scalar fallback remains.
- Copyback merges only the bytes actually changed by the card. When the entire destination is a known committed heap range, guarded in-place writes avoid one kernel write per run. For on-demand heaps the range must be inside one live allocation while its lock is held. Otherwise use the original kernel write.
- The existing write notifications and guard lock cover the entire write; bytes in gaps are never written.
- Consolidate interval lists in place, index per-shadow relay work, reuse merge scratch storage, and report copyback cost breakdown and sustained streaming-budget starvation.
- Keep write-combined mirror policy unchanged; its explicit switch remains useful for the one-variable A/B requested in the issue.

A standalone CPU microbenchmark of the changed-run visitor on a 64 KiB synthetic input measured approximately 148 to 21 microseconds for float-like changes and 286 to 45 microseconds for alternating changes. Equal buffers were similar, and sparse and dense cases were slightly slower in this run. These are CPU kernel measurements, not game FPS or Windows syscall measurements.

## Memory and switches

At the default 8 MiB output size, small memory budgets (up to 8 GiB) use 32 slots instead of 64: output allocation 512 to 256 MiB, estimated total aligned scratch allocation 524 to 262 MiB (including the normal compact placeholders, indirect buffers and slot maps). Fast/compact mode uses larger index buffers. The chosen ring and estimated pool are logged.

Try fewer slots before smaller output buffers when allocation fails. Never allocate the scratch pool above a quarter of known memory, or above 2 GiB when both memory figures are unknown. If the per-slot size must fall, log the reduction because large indirect draws may be clipped. This does not guarantee that all game resources fit the video memory budget.

`LARP_MESH_EMU_BATCH=0` now permits compact mode on eligible single draws without combining different draws. `LARP_MESH_EMU_COMPACT=1` remains optional and falls back if the index allocation cannot fit the draw. `LARP_MESH_FAST=1` takes precedence over compaction only where the validated experimental pipeline is eligible. Wine and explicit full record clearing use the baseline. AMD/position-guard mode requires a validated triangle-guard geometry stage; unsupported signatures use the baseline. Invalid or incompatible combinations do not bypass those safeguards.

The launcher retains its defaults but no longer overrides explicit mesh/barycentric/no-RT/reverb/debug settings, VRAM size, replacement/FSR paths, resolution/display mode, or supported shadow and prompt overrides. Explicit launcher arguments take precedence over inherited shadow/prompt values.

## Validation

Completed on Linux:
- `cargo test -p larp-shader --lib`: 81 passed, 4 ignored.
- `cargo test -p larp-game --lib`: 53 passed.
- `cargo test -p larp-core --lib`: 33 passed.
- `python tools/test-nomesh-cpu.py`: 15 passed (extracts platform-independent functions and their unit tests from the actual source, including 65,536 AVX2 change masks and scalar comparison, merge preservation, budgets, capacities and switch combinations).
- Windows MSVC-target Rust type checks of larp-gpu including tests, both default and diagnostics features. The host's required D3D12MA C++ compilation was temporarily omitted for type checking only, then restored. BLAKE3 pure feature was used.

- Sequential application of all three patches to the pinned upstream checkout and byte comparison of 12 changed source files: passed.

Not completed here: Windows native linking and shader replacement build (DXC and Windows C++ SDK unavailable), PowerShell execution, D3D12 Debug Layer/GPU validation, real game frame timing and peak VRAM. These require the target environment and are release gates.

On Windows from the repository root:

```powershell
.\tests\nomesh-switch-matrix.ps1
.\tests\nomesh-switch-matrix.ps1 -Gpu
```

The first invocation checks launcher defaults, inherited overrides and argument priority using a dummy executable script. The second also exercises the existing synthetic mesh E2E for eight runtime flag combinations and verifies GPU execution rather than accepting a no-adapter skip. That E2E checks preparation, compacted indices and indirect argument readback; it does not execute title shaders through every fast/batch variant.

For real GPU A/B tests keep game scene, resolution, streaming budget, save, and cache state constant. First test without upscaling/FG, then test individually:

| Feature | Cases |
|---|---|
| Mesh | Batch 0/1, compact 0/1, fast 0/1; synthetic plus actual shared-memory, direct, single/multi-record/counted indirect shaders |
| Frame generation | Off, FSR 2x, MVFG 2x/3x, each with compatible upscaler; native FPS and generated FPS separately |
| Lighting | Ambient floor and specular off/default, full shadows/far/keep=1/off, daylight/night, interiors and phone; exposure reset and positive/negative EV |
| Hardware | GTX 10 series, Volta/V100, RX 5000/RDNA1; native mesh and barycentric path on capable GPUs |
| AMD isolation | WC mirror auto/off, batch off, first lane, waterfall, position guard, coherent views, barycentric emulation individually |
| UI/audio | Controller and keyboard icons, F10 menu, FPS overlay, first person, display modes, reverb on/off |
| Memory | 6/8/16 GB pools, compare peak allocated and resident bytes, DXGI budget, streaming refusal rate, loading times |

Record native FPS, 1% low, CPU wait/copyback, GPU phase ms, peak allocated/resident bytes and DXGI budget. Use DRED and debug layer during correctness runs; repeat without debug overhead for performance runs. Compare scenes visually with equivalent settings and review GPU errors, geometry, shader refusals and device removal before claiming improvement. Do not enable the experimental fast path by default until GPU validation confirms it improves real workloads without visual regressions.
