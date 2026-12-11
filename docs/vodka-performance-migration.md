# Vodka performance migration (experimental)

Base: NoMesh `v063-legacy-barriers` at `2c8deccb05a08bad10f5cb5d1bbb54979476f81e`. Reference: [skuza-oss/vodka v0.5.5](https://github.com/skuza-oss/vodka/tree/8c65543e1b02bdb7c3c84e28a6f285f5685c7121), GPL-3.0-or-later. The BCPack SIMD implementation and original differential tests are adapted from that revision, preserving the scalar decoder and the BC7 dictionary policy.

## Landed in this experiment

- Runtime-dispatched AVX2 BCPack entropy decode for BC1/3/4/5/6/7; scalar fallback on machines without AVX2. Bit lookup tables and fixed histories preserve the decoded values. No higher CPU instruction set is imposed on the executable.
- Host texture publication uses a write-once cell with serialized first creation. Unlike publishing before notification, the factory queues the initial upload and descriptor notification **before** the fast readable state is published. Uninitialized reads still synchronize with creation; retirement continues exclusively on resource destruction.
- Optional `vodka-perf` Cargo profile (fat LTO, one codegen unit), preserving standard release profile. Optional PGO build helper, with per-commit, architecture and compiler profile isolation; no PGO claims until real training.

## Validation

Local Linux x86-64 AVX2, Rust 1.98.1:
- 58 format tests passed under the fat-LTO profile (7 ignored across unit and integration suites). Includes all six compressed formats, short tails, malformed inputs, truncation, fuzz, and the original scalar bit-lookup formulas.
- Two publication tests passed independently: simultaneous creation publishes once after initialization; failed/absent creation and exclusive retirement are supported.
- All 38 incremental patches applied to the pinned upstream `f2d29fea48a920b608c2e750d25ebfe06e0288c2`; the changed source files matched the vendored tree.
- Full native Windows GPU regression has not been executed locally. Windows CI is enabled on this branch. The Linux shader test links Windows DXIL validator functions and cannot complete here; this is not a GPU or shader-accuracy pass.

Synthetic BCPack complete decoding throughput, median of five runs. Units MiB/s, scalar and SIMD on the same CPU and generated streams. Not gameplay FPS.

| Format | Scalar | AVX2 | Ratio |
| --- | ---: | ---: | ---: |
| BC1 | 51.7 | 148.7 | 2.87x |
| BC3 | 54.1 | 166.7 | 3.08x |
| BC4 | 51.5 | 151.7 | 2.94x |
| BC5 | 53.2 | 163.6 | 3.08x |
| BC6 | 31.9 | 81.1 | 2.55x |
| BC7 | 31.8 | 83.6 | 2.63x |

Higher-entropy inputs gave 2.87–3.42x. The independent scalar backend in the new decoder shares the new lookup-table and history optimizations, so this is not a measurement of the entire old executable.

Publication microbenchmark: same shared Arc cloned 250,000 times per worker, alternating five trials, median. At 1/2/4/8 workers, Mutex vs Published took 5.294/2.643, 21.637/7.471, 61.339/18.062 and 186.868/37.587 ms respectively. This isolates CPU contention and is not a frame benchmark.

## Deliberately not adopted yet

- Vodka's AVX2 safecopy assembly: Windows COFF assembly compiled and Linux win64-ABI byte boundaries matched in a temporary harness. On the local CPU, 4 KiB–4 MiB copies were 0.75–0.95x the existing REP MOVSB implementation. Reject rather than enable an unmeasured per-CPU regression.
- Descriptor lock-free fast path: the current striped implementation retains descriptors/resource lifetimes under its own locking policy. A simple copy of Vodka's ready-generation mirror would require auditing every invalidation and slot-retirement path, particularly NoMesh/AMD.
- Deferred command lists: integrate only after defining owned recording packets, COM retention across recording and submission, root-state and descriptor snapshot rules, queue ordering, NoMesh three-phase dispatch, and legacy barrier compatibility; keep current synchronous path as control. Vodka's 0.5.2 and 0.5.3 fixed lifetime and compute barrier regressions in this area.
- Shader changes, asynchronous compute, DXR, and replacement shaders are not switched on or changed by this patch. Preserve existing shader cache rules, visual behavior and AMD/Wine compatibility.

## Physical benchmark protocol

A/B against the base revision using identical settings, save, console preset, render scale, cache state and frame generation off. Run at least three alternating 120-second passes, one fixed scene and one high-streaming city route; capture native median and p99 frame time, CPU prep, GPU time, RAM/VRAM peak and post-load stability. Repeat on V100/GTX 10 and RDNA1 before enabling further changes. Run D3D12 debug-layer regression and compare offscreen outputs.

For fat LTO without PGO (run from repository root):

```powershell
python tools/vodka-profile.py fat
```

For instrumented and optimized builds:

```powershell
rustup component add llvm-tools-preview --toolchain 1.98.1
python tools/vodka-profile.py generate
python tools/vodka-profile.py train --game-args run "<your-title-path>" --execute --console series-s
python tools/vodka-profile.py use
```

Use the printed instrumented executable directory and provide the same legally obtained D3D12/other runtime files and replacement shaders as a usual package. Train both CPU-heavy city and GPU-heavy scenes, exiting normally to flush raw profiles. Do not reuse raw profiles from different revisions, targets or compiler versions. Do not upload game assets or instrumented profile data to the repository. Compare the optimized executable separately from the stock release and fat-only build; actual PGO has not been trained in this environment.

## Stage 2: descriptor, upload and exact integer optimisation

- Imported the 256-bit monotonic descriptor range filter with an exact contiguous overlap scan. Publication occurs before insertion and retains the existing sequence-log check; no resource references, generation rules or retirement behavior are changed. Three portable tests (including 60,000 randomized queries and concurrent publication) passed. Sparse-query microbenchmark: 2.385 ms -> 0.548 ms (4.35x), 65,536 queries over 64 ranges.
- Added hash tags to the placed-shape index, with full shape equality still required; the NoMesh descriptor table's recycling and limit remain intact.
- The upload planner skips scratch allocation and sorting for gapped, ordered, interleaved writes to up to eight independent destinations. Contiguous per-destination ranges fall back to the established coalescer to avoid losing batching. Four portable copy-stream tests passed (byte/class/source-offset oracle and 1,200 randomized workloads). Synthetic 4096-upload planning and emission (200 passes): 18.587 ms -> 1.799 ms (10.33x); not GPU throughput.
- Cap idle reusable staging arenas at four spares per pool, preserving best-tail reuse and pressure retirement. Queued or unsignaled arenas are never reclaimed.
- Fold exact integer cast chains, preserving non-equivalent sign-extension followed by zero-extension. Five pure bitcode optimiser tests passed locally (Windows validator entries were linked with abort-only test stubs, never called). Full native DXIL validation is left to Windows CI; no floating-point reassociation, native FP16, or wave-dependent lowering changes.
- Incorporate the same ambient group-sync/FG fixes as current compatibility branch 9bc5a7f. Previous Windows CI rejected the preexisting nonuniform gather early-return (FXC X4026); every thread now reaches the fixed tile barriers, with only valid probes writing output. No change to the actual probe weights.
