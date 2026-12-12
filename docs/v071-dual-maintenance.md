# 0.7.1 dual-branch comparison

## Changes in this checkpoint

- Device removal is not fence completion. A UINT64_MAX completed fence is rejected before retirement and copyback; failure diagnostics include removal reason and DRED. No new queue depth restriction.
- XeSS prebuild starts asynchronously when auto exposure fixes the creation flags. Variable exposure input keeps the original synchronous build; initialization remains the synchronization point.
- Indirect mesh windows are an opt-in experiment (`LARP_MESH_INDIRECT_SPLIT=1`), only for batch-safe, single-record dispatches including a count buffer. The prep shader preserves original group IDs across windows. General multiple-record and UAV-writing indirect paths still have the previous limit; a full GPU correctness and perf test is required before promotion.
- Issue #45: the non-RT uniform reflection turn-hold now cannot exceed 125% of the current conservative miss-fill estimate. This avoids a stale bright camera sample becoming a full-screen chrome-like reflection after viewing darkness. Diffuse turn hold is unchanged; this is a targeted candidate, not a proven reproduction.
- World-cache sample matching additionally checks far plane and rejects nonfinite reflected values. `-ViewLightTest` now isolates the existing world light cache (with FG off), rather than also changing three unrelated probe algorithms. It remains an approximation and cannot infer unseen traffic-light state transitions.
- Frame CSV adds process-wide cumulative successful application Present counts (native and explicitly generated), plus nonzero return codes. Title-frame interval remains a separate metric. This does not count SDK-internal generated frames (such as Streamline/XeFG) or prove scanout; use PresentMon/ETW for displayed cadence.
- Ported DILIH's physical heap allocation tracking and eviction ranking behind its original `LARP_KEPT_BY_HEAP=1` switch; only under pressure, prefer whole releasable heaps using actual allocated bytes. Existing caps/retirement/trim and Vodka size classes are unchanged. New native WARP test asserts an allocation is counted until its resource releases.
- Single-record counted prep now reads the count and emits arguments directly instead of writing one slot-map entry for every group. The synthetic D3D12 test includes a nonzero window and count-zero.
- Default batch mode, original resource lifecycle, and native hardware rendering paths are maintained.

## Performance_070 evidence and test priorities

The provided V100 trace reports ~8.07 ms mesh compute, ~5.73 ms raster, ~1.54 ms preparation, with the GPU saturated. Different draws/frame and variable views invalidate close FPS cross-configuration comparisons; the 60-to-147-ms no-batch regression strongly supports keeping batching. Lower resolution showed no benefit in that trial, not a universal conclusion. GPU timestamp resolve/readback overhead is diagnostic-only; repeat FPS measurements without CARD_TIMES. Independent compute overlap is not automatically a win: mesh outputs are consumed by the next raster phase, dependencies must be preserved, and Volta's compute/raster compete for shared resources.

Compare one variable per run, using identical save data, scripted input, camera, resolution, output/FG choices, driver, warmed pipeline cache and matching shadow settings; never count removing geometry as an optimization. Repeat baseline A/B/A at least three times.

| Candidate | Switch | Main metric |
|---|---|---|
| Baseline | batch=1, no experimental switches | frame time, 1% low, draws, memory |
| Indexed unpack | LARP_MESH_EMU_INDEXED=1 | raster phase, geometry equivalence |
| Fused indexing | LARP_MESH_EMU_INDEXED=2 | compute + raster, geometry equivalence |
| Shader output pruning | LARP_MESH_PRUNE_OUTPUTS=1 | compute/raster, nonzero pruned count |
| Depth-only packing | LARP_MESH_PRUNE_OUTPUTS=2 | compute and bandwidth on depth passes |
| Fast path | LARP_MESH_FAST=1 | compute/raster, no missing geometry |
| Larger scratch | LARP_MESH_EMU_MB=16 or 32 | memory, dispatch counts, geometry coverage |
| Scoped barriers | LARP_MESH_SCOPED_BARRIERS=1 | prepare, between lists, validation errors |
| Heap-aware eviction | LARP_KEPT_BY_HEAP=1 | long-run memory pressure, released heap bytes |
| World light | LARP_AMBIENT_WORLD_CACHE=1 | color retention, darkness/no ghosting |

Start with only one candidate, reset it for the next run. Use LARP_CARD_TIMES=1 and LARP_CARD_MESH_PIPELINES=1 for a separate profiling run, with LARP_BENCH_CSV pointing to a new path. Keep FG cadence and render rate separately; a single cadence guard log is not evidence of permanent interpolation disablement.

- Missing or unsupported mono impulse responses now use the existing dry gain path instead of silence. Vodka preserves asynchronous processing and copies overlapping synchronous input before convolution. Stereo formats are left unchanged pending confirmed input-buffer layout.

## Validation

Portable extracted Rust regressions passed: LARP 68, Vodka 27; benchmark analyzer 13. Windows-target typecheck (Rust, including diagnostic tests) passed in both trees, with native C/C++ compilation bypassed locally. Native Windows build, WARP checks and final packaging are tracked by the two branch CI workflows; physical NVIDIA/AMD game rendering and soak tests remain required. No benchmark savings claimed.
