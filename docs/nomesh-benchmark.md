# NoMesh performance and correctness benchmark

The benchmark is opt-in. It records the real title present intervals and the actual fast-path and dropped-draw counters, not generated FPS. Local/shared DXGI usage is sampled about once per second; these are sampled peaks, not exact allocation high-water marks. The ordinary launch does not create CSV files. GPU timestamps use the existing fence-verified card profiler; profile separately because the instrumentation has overhead. No game binaries, screenshots or caches belong in the repository.

## Reference hierarchy

1. Run the existing production shader/geometry regressions (Windows WARP render fixture, production compaction readback, D3D12 debug layer, and switch matrix). They have deterministic references and catch geometry/culling/ordering errors; passing them does not prove all title shaders are correct.
2. For a fixed real scene, record baseline and candidate native frame timings with identical resolution, settings, save, camera, driver, clock/power settings and warmed or cold cache state. Do at least two paired runs in ABBA sequence. Repeat on GTX 10 series, Volta and RDNA1 separately; do not combine hardware.
3. Capture corresponding clean screenshots after the speed measurement, with matching camera, time of day, animation and UI state. Use a native known-good reference where available. An identical black/broken baseline does not prove correct rendering. Exact pixel comparison is appropriate for deterministic synthetic fixtures; for temporal game frames use explicit tolerances and visually review changes.
4. Collect GPU phase timings in a separate profiling run.

## Example (Windows PowerShell)

From the repository root, install Python 3.10+ and Pillow: `python -m pip install pillow`. Copy `docs/nomesh-benchmark-scenario.example.json` and fill in the real hardware, driver, scene, settings and screenshot thresholds before testing. The `--build` identifier should be a commit SHA or binary SHA-256; keep settings identical. The example uses direct launch; add the actual game launch arguments, or invoke our launcher via PowerShell.

```powershell
python tools/nomesh-bench.py record --run bench/A1 --scenario scenario.json --build BASELINE_SHA --mode baseline --fast 0 --duration 60 -- C:\larp\larp.exe C:\game\title.exe
```

When the game has reached the fixed scene and shader cache/streaming has settled, from another terminal:

```powershell
python tools/nomesh-bench.py mark --run bench/A1
```

A mark uses the current capture clock and starts five seconds later. Return to the game before the start, keep the scene fixed for 60 seconds, then capture the named screenshots into `bench/A1/quality/` (`scene.png`, etc.) and close normally. The actual local and shared memory, dropped draws and candidate fast hits are measured inside that window. No multi-swap-chain measurements are silently combined; specify `--window` if necessary.

Repeat with candidate B1, B2, baseline A2. Candidate can also be a different build with `--fast 0` when testing unrelated streaming optimizations.

```powershell
python tools/nomesh-bench.py compare --baseline bench/A1 bench/A2 --candidate bench/B1 bench/B2 --out bench/report.json
```

The report contains mean native FPS, 1% low (inverse mean of slowest 1% frame times), median/p95/p99/worst frame time, stutter counts, sampled GPU-local and shared usage, dropped draws per frame, fast draws, MAE/RMSE/PSNR and pixel error fractions. The default acceptance gates require at least 3% FPS improvement in every pair, at most 3% 1%-low regression, at most 128 MiB sampled memory increase, no additional dropped draws, no observed crash markers, real fast-path activity if enabled, and every named screenshot within its explicit thresholds. Use `--min-fps-improvement 0` for a correctness-only comparison. No performance claim follows from a passing Python unit test.

Optional: use `roi: [x,y,width,height]` and `min_nonblack_fraction` for known-visible phone UI, shadows or other critical areas. To compare with an independent golden image, put `golden/<label>.png` next to the scenario JSON and supply its lowercase SHA-256 as `golden_sha256` in the label's criteria. Both baseline and candidate must meet the golden gate; this deliberately does not hide a broken baseline. Perf sessions do not automatically capture screenshots because GPU readback can distort timing.

For separate phase profiling, add `--profile` to the record invocation and repeat the mark. Then:

```powershell
python tools/nomesh-bench.py profile --run bench/ProfileA bench/ProfileB --out bench/phases.json
```

This uses actual GPU timestamps by phase and averages only complete reporting intervals contained in the measured window, weighted by frame count. Graphics and compute queue times can overlap, so do not sum them to predict FPS. Profiling runs are rejected by the headline FPS comparison.

## Local system tests

```powershell
python tools/test-nomesh-bench.py
rustc --edition 2024 tests/benchmark-capture.rs -o benchmark-capture.exe
$env:LARP_BENCH_CSV = Join-Path (Get-Location) 'test-frames.csv'
.\benchmark-capture.exe enabled
Remove-Item Env:LARP_BENCH_CSV
```

The mock capture verifies the actual production CSV writer and escaping, independent of Windows D3D12. The Python tests include negative cases: incomplete data, image mismatch, missing fast execution and missing geometry draws. Real GPU accuracy and speed require the Windows tests and fixed scene runs above.

## FF7 candidate branch

The `ff7-fast-benchmark` branch adds a compact index/per-primitive scratch layout for the fast path, minimizes hardware-indexed writes when shader interface and DXIL validation permit, preserves the original indirect capacity before selecting the fast variant, and combines direct transition calls without removing the required barriers. The unchanged general path remains the fallback. The fast mode is still explicit `LARP_MESH_FAST=1` and remains excluded on Wine. Later development permits guarded AMD Windows pipelines only after shader validation.

For an algorithm-to-algorithm comparison, use `--fast 1` on both the baseline (`fsr-fg-fixes`) and candidate builds. For compatibility-versus-fast comparison, use 0 against 1. Neither variant should become default before the corresponding GPU correctness and representative scene measurements pass. Apply `patches/larp-nomesh-ff7-fast-benchmark.patch` after all eight preceding patches.

The subsequent `larp-nomesh-fast-indirect-experimental.patch` extends the gated fast path to multi-record and counted indirect draws, using the same group map in compute and vertex reconstruction; the E2E fixture now checks that map and every indexed argument field. The fast path still requires safe shader bindings and sufficient scratch capacity.

### Additional build and scene regressions

Discussion #28 (GTX 1070) is a command-list recording failure, not a confirmed GPU hang. The four words logged in `args` are the command signature descriptors (type plus up to three fields), not the GPU indirect arguments. Do not blacklist the uninitialized union fields. Test with `LARP_MESH_EMU_COMPACT=0` and then with 1, changing nothing else, and correlate the command-list ID with any indirect refusal. All refusals count in the benchmark.

Issue #14: cycle FSR settings in the same scene, using the same change sequence in baseline and candidate. Record native frame intervals and the first, two-second, and ten-second post-change memory reports; do not interpret transient history reset or sampled memory growth alone as a leak.

Issue #13: upstream larpcity/larp #3729, #2156 and #4603 report the Series S focus-mask corruption on native mesh-capable hardware as well. The shared-address textures may have different extents. Compare Series S at low render scale, Series S at native render scale, and Series X in the same focus scene, FG off. Also check the gun-store overlay and exterior exposure. Discard-to-zero is not a complete mask reconstruction; the proposed upstream raw-address resource-sharing patch must not be copied wholesale without validating object lifetimes, alias transitions and descriptors.

### Focus, frame generation, and CPU overhead candidate

Apply `patches/larp-nomesh-focus-mvfg-performance-experimental.patch` after the indirect diagnostics patch. `LARP_FOCUS_MASK_CLEAR=1` is a default-off diagnostic derived from upstream larpcity/larp #3729: only full-resource discards of single-sample, single-layer, single-mip 1920x1080 RGBA8 or RG8 textures transitioning to a read layout are eligible. A shared zero upload buffer is used instead of recreating or aliasing the title's resources. Check whether corruption disappears and whether outlines are lost; compare against the same scene with the switch off. This is not a repair of the actual focus mask.

MVFG now distinguishes depth/render size from motion vector size, converts motion to the depth grid, and keeps replaced depth/vector history alive until the present fence completes. Test equal-size and unequal-size motion grids, both directions of scale changes, and driving/phone scenes with FG off and on. The portable test checks the actual Rust/HLSL constant layout and a CPU coordinate reference, not GPU output.

The patch also excludes operational benchmark/watchdog/diagnostic flags from the pipeline manifest, integrates contributor itszzshotz's #25 diagnostic hot-path ideas, and reuses cleared mesh batch allocations. Compare native FPS, 1% low and memory using identical warmed caches and switches. On command-list close failure the log now includes mesh usage, flush count, batch mode and compact mode. None of these changes constitute a confirmed hardware fix for #28 until the D3D12 debug-layer and actual gameplay tests pass.

### CPU write-back and per-root recording candidate

Apply `patches/larp-nomesh-cpu-root-delta-experimental.patch` after the focus/MVFG patch. For AVX2-capable x86-64 CPUs, the first/last changed-byte search uses 32-byte equality masks and bit scans. Empty, short, and unsupported CPU paths retain the original scalar semantics. A first/last-byte check handles changes at page boundaries. Deferred Mesh draws sharing a root signature and PSO now rebind only changed root-argument blocks or views. The first draw and every root/PSO change still fully bind; output, base and map bindings remain explicit.

Actual Rust-kernel microbenchmark (old functions retained as baseline):

```
python tools/bench-nomesh-diff.py
```

Independent C++ reference benchmark (GCC, x86-64, AVX2 CPU):

```
g++ -O3 -std=c++20 -march=x86-64 tests/nomesh-diff-reference.cpp -o nomesh-diff-reference
./nomesh-diff-reference
```

Linux AMD EPYC 9V45, GCC 14, 64 KiB pages, 64 pages, 300 repetitions and median of nine alternating runs. Reference implementations matched on 1,069,152 correctness cases.

| Reference workload | Baseline ns/page | Candidate ns/page | Speedup |
|---|---:|---:|---:|
| Equal | 1560.52 | 1474.86 | 1.058x |
| Single change in middle | 1789.55 | 1624.47 | 1.102x |
| Sparse changes | 1227.88 | 1032.84 | 1.189x |
| Dense changes | 3.86 | 3.94 | 0.981x |
| Changes at both edges | 3.94 | 3.84 | 1.027x |

The C++ baseline models the existing Rust fixed-block equality and byte search; the candidate models the AVX2 masks and boundary checks. These are native CPU timings of the reference algorithm, not measurements of the compiled Rust code, D3D12 driver, or gameplay. Actual Rust microbenchmark, D3D12 debug-layer and hardware scene runs remain required. The root-binding regression models 128 draws, eight views, one changing view per draw and four full binds: 1,024 previous view-write calls versus 156 candidate calls (84.77% fewer) with identical recorded root-view state. This excludes constants and fixed mesh-specific bindings and is an operation-count comparison, not a frame-rate estimate.

For whole-game comparison use baseline revision `a5a3ee1` and the revision containing this patch, identical fast mode, graphics settings, save, driver and warmed cache. Run A1/B1/B2/A2 and use the existing benchmark comparison and phase profiler. Do not change settings or switch fast path between A/B when testing this CPU optimization.

The v0.6.1 release guard adds `LARP_MESH_ROOT_DELTA=1` as an explicit opt-in; the original whole-stage binding policy is the default until device A/B validation. Record both runs with the same fast-path setting and only vary this runtime flag. This flag does not invalidate shader caches.

## 0.7.1 whole-project CPU scheduling audit

The submission planner and late-blocked checks previously traversed every in-flight owner range for each alias query, including repeated scans when every intersecting write belonged to the queried owner. The new `OtherWrites` index retains a linear scan for small lists or the first 15 queries; on 128 or more ranges and repeated queries it sorts by start and constructs the two largest end positions for different owners per prefix. A half-open overlap or unique-owner query then uses binary search, with the same readback owner zero, owner exclusions, and interval boundaries. This does not relax barriers, change the queue order, allow extra in-flight work or skip any write. It is tested against linear scans on randomized, nested, boundary and single-owner cases. The large owner-only synthetic workload includes index construction in timing. The planner also uses a hash map for writing-flight owner lookup; copyback deduplicates resources with a set only above 32 items. Mesh pipeline feature switches are cached once per process.

Use the existing `record --profile` and `profile` commands to get GPU phase time plus `frames.cpu.csv` cumulative CPU wall-clock durations and call counts for submission, card-order planning, blocked checking, copyback recording, Mesh batch recording, upload send and descriptor sweep. CPU phases are inclusive and can overlap across threads, so their totals are **not** an additive frame time. The profiler is off for ordinary performance runs. The profile report isolates the marked interval, and old builds without CPU data remain readable. Use real-game A/B FPS measurements (not the microbenchmark) to establish end-to-end gain.

The global scheduling microbenchmark (Linux runner, 8192 ranges and 8192 owner-only queries, median of five) measured 23.250 ms linear versus 0.172 ms indexed, including index construction. Randomized and boundary checks and CPU capture passed in [workflow 48819057854](https://github.com/cgz12345/larp-nomesh-patch/actions/runs/48819057854). This deliberately stresses a worst-case range-query pattern; it is not a gameplay frame-time estimate.

For Mesh, shader metadata's read-only/batch-safety predicates are now computed once at PSO construction, not for every direct/indirect draw. Power-of-two vertex capacities up to 512 use an exact packed-index invalid-bit mask in the generated unpack VS instead of three individual range comparisons and a signed cull comparison. Non-power-of-two capacities retain the original checks. All three primitive indices and the cull bit remain checked; reserved bits, finite offscreen culling and AMD position guards retain previous behavior. The generated bytecode is part of the existing PSO identity. Native validation must include unpack shader rendering and AMD guards; no GPU speed claim without target measurement.

## 0.7.1 GPU performance matrix

The historical V100 graphics-queue profile with shadow skipping measured roughly 30–33 ms in translated title shaders, 12–15 ms in mesh compute/unpack, and 4.5–5.5 ms in submission gaps. These are workload observations, not independently additive speedup promises.

Keep the same save, camera, resolution, upscaler and warmed shader cache; turn FG off. Run ABBA for each individual candidate. The record command fixes full shadow coverage, and the default options retain the control path. Candidate switches:

| Candidate | Additional record option | Target | Verification |
| --- | --- | --- | --- |
| Scoped UAV | `--mesh-scoped 1` | GPU synchronization | Counter in marked frame window |
| Pruned mesh output | `--mesh-prune 1` | Intermediate writes, dead output arithmetic, depth-only shadow passes | Counter in marked frame window |
| Ordered index | `--mesh-indexed 1` | Duplicate vertex invocation, direct PREP removal | Counter in marked frame window |
| Inline direct index | `--mesh-indexed 2` | Additional index-generation dispatch and packed-index traffic | Separate fused-draw counter |
| Index-only/recomputed VS | `--fast 1` | Mesh scratch traffic | Counter in marked frame window |
| Experimental control-flow optimizer | `--shader-opt 255` | Translated shader instruction count and live values | Fixed settings and image comparisons |
| Block-local cheap ALU reuse | `--shader-opt 383` | Avoid extending cheap intermediate values across control-flow blocks; trading rematerialization for potential occupancy | Shader validation, same-GPU counters and image comparisons |
| Host float lowering | `--host-float 1` | Translated shader instruction count | Fixed settings and image comparisons |

Use separate `--profile` runs to rank GPU phases, not for headline FPS. The profile reports inclusive CPU phases and GPU time ranked by measured cost. Require two paired windows with at least 3% repeatable native FPS improvement, no dropped-draw regression, no greater than 3% 1% low regression, and the predeclared screenshot criteria. No candidate is enabled by default until measured on real hardware. Register allocation and wave occupancy must still be inspected with vendor counters on the actual GPU, rather than inferred from DXIL size.

For a separate expensive attribution run, add `--profile --profile-mesh-pipelines`. Batched mesh compute and unpack/raster marks then identify the exact pipeline shader names instead of aggregating every mesh draw into two coarse phases. Use the ranked GPU profile to pick the hottest programs for hardware shader analysis. Never use this mode for headline FPS comparisons.


## 0.7.1 depth-only Mesh output packing

`--mesh-prune 2` is a separate default-off candidate: only native-translated mesh pipelines with no pixel shader, no color targets, exactly one complete float4 position and no additional raster system values qualify. The producer and generated unpack vertex shader use the same 16-byte vertex record and no per-primitive attributes; the packed primitive indices and finite-position checks are unchanged. The original root/binding interface must match, both DXIL shaders must validate, and both PSOs must be created successfully before selecting the pair. Any rejected candidate preserves both baseline PSOs. This variant does not combine with the recomputed fast VS path. Mode 1 remains the earlier layout-preserving pruning method. In mode 2 the existing pruned-draw counter specifically counts actual packed draws. The pipeline log prints original and packed bytes/group. It is not a reduction of the allocated ring slot size, and it does not guarantee a proportional reduction of GPU memory traffic.

For a 64-vertex, 64-primitive group with eight vertex dwords and four primitive dwords, the intermediate group layout falls from 3,328 to 1,280 bytes (61.54% smaller). An 8 MiB slot can contain 2,520 versus 4,096 groups (after the existing group cap), but actual draw splitting and speed depend on the captured workloads. The compiler regression checks layout remapping, unsupported raster outputs, generated compute and unpack shaders and translation scope reset. Run ABBA with `--mesh-prune 0` against `--mesh-prune 2`; compare the packed draw count, Mesh GPU phase, native FPS, p99 and shadow screenshots. Test `--mesh-prune 1` independently to isolate the effect of packing from dead export elimination.

## 0.7.1 inline direct Mesh index export

Mode 2 retains ordered vertex reuse but emits the three hardware indices in the original Mesh compute shader, instead of writing packed indices then rereading them in a second dispatch. Direct batches with compatible vertex-only raster outputs, sufficient index capacity, unchanged bindings, validated DXIL and a successfully created PSO use `DrawIndexedInstanced` with the known count. Invalid or culled triangles keep their three zero indices and original primitive order. Indirect dispatches, AMD/finite-position guards, Wine, output-pruned, fast recompute and unsupported pipelines retain the ordered or baseline path. This saves one compute dispatch per eligible direct batch, but can replace narrow packed stores with wider scattered writes; physical GPU timing is required.

Compare `--mesh-indexed 1` with `--mesh-indexed 2` (both `--fast 0 --mesh-prune 0`) to isolate inline export; also compare mode 0 to mode 2 for total indexed-path benefit. The benchmark rejects mode 2 runs with no actual inline draws. Shader unit tests check the layout and translation scope, and the D3D12 synthetic fixture checks offset UAV binding, sentinel indices, original triangle order and direct draw submission; synthetic timings are not gameplay performance.

### Estimating the difference from 0.7.0

The actual 0.7.0 release baseline is `7ee26524a3f9e7cbcf254dc9af7e9bec6d2c4f16`. The 256x144 synthetic WARP lighting comparison measured 72.34 ms versus 62.35 ms (13.81% less time, 16.02% higher reciprocal throughput for that fixture only). The later 640x360 fixture measured 141.60 ms versus 109.49 ms against an earlier experimental candidate, not the 0.7.0 release. Neither result measures native gameplay FPS. Default settings do not enable the unqualified GPU candidates.

For a conditional frame-time budget: let F be the measured native baseline frame time and S the non-overlapping critical-path time saved after qualification. FPS gain = F/(F-S)-1. The historical V100 profile had about 12–15 ms in Mesh compute/unpack, 30–33 ms in translated title shaders, and 4.5–5.5 ms gaps. These are not a matched 0.7.0 profile; timings from overlapping queues cannot simply be summed. Illustratively, if a 50 ms frame contains 14 ms of critical-path Mesh time, a 10%, 20%, or 30% reduction of that phase saves 1.4, 2.8, or 4.2 ms, corresponding to +2.88%, +5.93%, or +9.17% native FPS. If a 100 ms frame realizes the same absolute savings, the gains are +1.42%, +2.88%, or +4.38%. If translated shader optimization separately removes 3 ms on the same critical path, use 4.4–7.2 ms total only after measuring that there is no overlap. No fixed native FPS uplift versus 0.7.0 can be asserted until an identical-scene hardware ABBA run passes, including a default-versus-default comparison and an explicitly labeled experimental versus baseline comparison.


## Whole-pipeline frame-time qualification

The general DXIL optimizer now narrows raw 32-bit buffer reads after dead-code elimination to the smallest legal prefix covering all surviving data components. This applies to the normal translated shader path (existing DEAD flag), not just ambient or Mesh shaders. It never changes a byte offset, alignment, typed/structured read, store, atomic, or any read whose status/aggregate is observed. An existing wide read can become identical to a scalar read, allowing the existing read-reuse pass to eliminate a duplicate only under its existing memory-effect rules. The shader source fingerprint includes the optimizer; no old-cache alias is introduced. The generated synthetic component-budget fixture requests 20 dwords before and 14 after under deliberately mixed live-channel patterns; this is an operation count, not measured GPU traffic or millisecond gain. Native compiler optimizations may already remove some unused components.

The report now records actual mean/median/p99 native frame milliseconds saved in every paired run (positive is faster), in addition to FPS and quality. It records the explicit renderer environment inherited at direct process launch, including ambient and Mesh switches; wrapper scripts that override flags must be described in the scenario settings. Debug/DRED/GPU-validation environments are rejected for headline runs.

Qualify the same two builds on multiple fixed scenes, for example garage, dense outdoor traffic and an indoor/light-turn scene. After each ABBA comparison:

```powershell
python tools/nomesh-bench.py suite --report bench/garage.json bench/outdoor.json bench/indoor.json --out bench/whole-pipeline.json
```

The suite requires matching GPU/driver and baseline/candidate profiles, separate scene names and at least two pairs per scene. It reports actual milliseconds saved, per-scene baseline/candidate mean, and worst paired regression; a faster garage cannot hide a slower outdoor scene. The release baseline should be the exact 0.7.0 build `7ee26524a3f9e7cbcf254dc9af7e9bec6d2c4f16`; do not substitute a post-release experimental build. Headline FPS comparisons use native presentation intervals, FG off, identical visual settings and warmed caches. Per-phase GPU profiling remains separate because its instrumentation adds overhead and queue durations can overlap.
