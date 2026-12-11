# 0.7.1 architecture and mechanism review

Scope: the independent crash-fix tree at local 43b62f99 (remote 7fd98478ad1c2320ee404cd5dcad9539c7fb68c4); all major NoMesh additions, their interaction with the vendored LARP runtime, and the 67 existing incremental patches. This is not a new line-by-line certification of every upstream file. The Vodka integration branch remains independent.

Reference revisions actually inspected: [LARP 2447376](https://github.com/larpcity/larp/tree/2447376c3800e553599b5b6ec4f2ad8c5fa2e3d9), [Vodka 8c65543](https://github.com/skuza-oss/vodka/tree/8c65543e1b02bdb7c3c84e28a6f285f5685c7121), [Pascal-GTX10 c9ebe03](https://github.com/cicicitroen/pascal-gtx10/tree/c9ebe03ae821de851b0ec4f6c7a3b1228426157f). Earlier comparisons and adopted changes are indexed in [cross-project audit](nomesh-cross-project-audit.md), [Vodka migration](vodka-performance-migration.md), and [upstream follow-up](v071-upstream-followup.md). Measurements in those reports are historical, not new game tests.

## Findings in priority order

| Priority | Source / finding | Decision |
| --- | --- | --- |
| P1 fixed | `shader_cache.rs::build` and `pipeline/manifest.rs::translation_settings_for` duplicate the host translation settings. The warm manifest omitted host_wave64_only. | Share the settings hash; retain distinct source/rule/serialization hashes and native PSO adapter/driver/PIX scoping. Add a wave-width regression assertion. Existing cache entries have a new identity once. |
| P1 fixed | Launcher sets DSP convolution to 0 although runtime and README default to 1. Reports #13 and #42 of quiet telephone speech make the discrepancy relevant. | Restore runtime default, keep explicit 0 opt-out. No claim that phone audio is fixed; test both configurations. |
| P1 open | `modules/dsp.rs::valid` accepts stereo and 512-frame convolution; `convolution.rs::from_desc` supports mono 1024 only. Unsupported convolution reaches zero fill and successful completion. | Capture stream kind/shape and IR validity in a phone reproduction; implement supported variants using existing convolution once their ABI is verified, not an arbitrary stereo mix or blanket volume increase. |
| P1 open | `xess.rs::dispatch`: range/exposure checks can reject repeatedly without the fatal SDK path's disable/reset. `dlss.rs::dispatch` returns FFX_ERROR; it does not create a substitute output. | Validate title inputs and dynamic-resolution changes; test reset/recreation at a supported render size and existing backend recovery. Avoid partially dispatching or silently marking stale output valid. |
| P1 investigate | #44 device removal after 10 submissions / 262 lists. `host.rs::execute_late` adds the submitted list count to flying before checking the 256 default watermark. | Document soft watermark, not hard cap. Collect GPU progress and list/allocator/descriptor/byte high water. Do not infer causality from the log or add arbitrary blocking before submission. Prior upstream notes show a 128 list threshold can cause severe idle/wait regressions. |
| P2 open | Mesh ring allocation can fall back to smaller output slots, clipping large draws; indirect preparation assumes one-dimensional dispatch and bounded capacity. | Keep existing checks and diagnostics; verify large draws and capacity refusals. Do not reduce per-draw capacity merely to cut VRAM. |
| P2 fixed | Four scheduling/profiling/DSP-only variables contributed to warm manifest blob identity even though they do not change title PSO descriptions. | Exclude CARD_MESH_PIPELINES, MAX_INFLIGHT_LISTS, MESH_SCOPED_BARRIERS and DSP_REVERB, with regression test. Other unclassified keys remain conservative. |
| P2 investigate | XeSS builds pipelines synchronously on first use; possible cold-use hitch. | Measure cold dispatch and cache separately; consider supported asynchronous SDK preparation once parameters and resource ownership are known. |
| P2 open | Many optional mesh and ambient paths compound each other's results; LARP_VIEW_LIGHT_TEST bundles coherent gather, world cache, 48-wide probes and fast resolve. | Isolate one factor at a time. Keep baseline/control. Do not promote or delete competing paths without hardware evidence. |

P1 denotes a correctness or potentially persistent user-visible failure; P2 denotes architectural debt, bounded risks or missing performance evidence. GPU crash cause is not established.

## Subsystem decisions

| Mechanism | Disposition / rationale |
| --- | --- |
| Capability detection, Wave64-only, barycentrics, AMD waterfall/quad/lane, legacy barriers | Keep and capability-gate. These solve distinct hardware/driver requirements, not duplicate performance preferences. Exact upstream semantic fixes and reported descriptor retirement fixes are already backported. |
| Mesh ring, batch preparation, cross-queue fencing | Keep. `mesh_emu_push` flushes prior uses of a colliding slot; list closure restores COMMON and host cross-queue submission has a mesh dependency. Per-draw CPU waits would repeat the synchronization and destroy batching. Verify with D3D12 validation. |
| Mesh compact, indexed/fused/pruned, fast recompute, depth packing, scoped barriers, root deltas | Experimental selection. Compact writes less, fast can recompute more ALU per vertex, packing trades bytes for precision, and scoped barriers require correct subresource assumptions. Compare against baseline and retain at most one winning strategy per hardware capability unless distinct workload classes justify more. Remove superseded alternatives only after migration/regression gates. |
| Slot count, group limit, indirect bounds, finite-position guard | Keep safety. Current 8 MiB/slot and 32/64 slots estimate ~262/524 MiB aligned baseline scratch, capped by memory policy. Do not conflate total slots and per-draw geometric capacity. |
| Shadow mesh skip and pipeline disable | Diagnostics/explicit quality sacrifice only. A square render target does not uniquely identify a shadow pass; must never be a default performance optimization. |
| Shader cache + PSO blob cache + warm manifest | Keep three different data/lifetime purposes; consolidate shared identity only. Native blob isolation in `pipeline/blobs.rs` includes adapter, driver, PIX mode and fallback if unavailable. Exact shader rules stay per-program. |
| Upload planner, AVX2 changed-runs/BCPack, placed-view lookup, generation/retirement | Retain byte-equivalent improvements with scalar/fallback paths; do not import redundant descriptor managers. Reclaim only after correct last-use fence. |
| Pager category budgets, pressure, heap trim and staging pool reuse | Keep independent resource and residency accounting. D3D12MA already performs heap allocation. Small-card pressure defaults only on known <10 GiB hardware; use hysteresis/actual budget rather than a globally aggressive texture drop. Do not add a parallel allocator. |
| View mirror / release-held / untouched-list elimination | Keep existing guarded implementation; validate descriptor generation, actual no-op lists and ownership at submit boundaries. Benchmark all as CPU optimizations, distinguish copyback, list preparation, and GPU wait. |
| Deferred Close / general thin command replay | Deferred Close is optional and bounded, not a replacement for full scheduling. Vodka's owned packets, resource retention and replay model are the preferred coherent architecture to evaluate on its own branch. Never stack two deferred schedulers. |
| Frame generation (DLSSG, FSR/Ditto, MVFG) | Preserve individual vendor APIs and approximate MVFG fallback, share cadence, history invalidation and ordered allocator lifetime wherever equivalent. The bounded 8-allocator FG queue is necessary but not proof against device removal. Avoid separately adding another present proxy into this branch. |
| FG cadence and low-native-FPS support | Keep explicit low-FPS control as an experiment, baseline off. A 250-ms allowed native interval is not latency equivalence to high native FPS. Track native and generated frames separately; reject invalid motion/history across discontinuities. |
| SR (DLSS, FSR/Ditto, XeSS) | Keep shared title bridge/history/reset policy and distinct SDK context/descriptor ABIs. XeSS is a new auto fallback after prior choices; validate output, supported size, exposure, motion-vector conventions and availability. Do not assume an unsuccessful SDK dispatch produces a valid image. |
| Non-RT lighting | Keep exact clean-miss, phone emissive, fog corrections; retain one bounded baseline diffuse/reflection fallback for no-RT hardware. Screen-space inputs are not offscreen geometry and cannot reproduce real RT. Global exposure changes are not correct substitutes. |
| Ambient history, world cache, coherent/packed gather, probe-grid, rough reflection | Experimental. Reprojection/world caches are approximations and stale offscreen data can leak. Choose by visual error, temporal stability and GPU duration, not just pass count; do not enable on normal RT path by default. |
| Audio/HLE and input UI | Restore audio correctness/default, retain opt-out. Verify actual stream semantics before extending DSP. Keep input and UI fixes of exact ABI/resource scope; no blanket shader boosts. |
| Diagnostics and packaging | Keep DRED, debug layer, GBV, trace and reproducible benchmark scripts. Keep debug out of performance comparisons. Preserve pinned SDKs, runtime optionality and patch replay; after Vodka migration stabilize, resnapshot one upstream base rather than indefinitely layering patches. |

## Cross-project reuse policy

- **LARP:** preferred source for ISA, PSO scope, sparse/readback, descriptor retirement, fog and HLE ABI. [Prior backport inventory](v071-upstream-followup.md) identifies exact upstream commits. The relevant fixes already in this branch must not be reapplied under another name.
- **Vodka:** BCPack, range filters, upload plans, descriptor read-side improvements are already adopted. Its broader thin-list replay architecture can be better for driver CPU overhead than our incremental changes, but whole-pipeline behavior and compatibility need matched physical testing. Full migration belongs to the independent branch.
- **Pascal-GTX10:** use the exact narrow daylight phone shader replacement already adopted. It does not prove every emissive surface or ATM corrected. Do not duplicate with global exposure.
- **FF7 meshless projects (JimmyMcThiccus, agustinmorantes):** single-record argument prep and less intermediate data are useful already adopted ideas; an atomic append packing algorithm can change ordering/precision and must not be copied wholesale. Their shader and game invariants differ from ours.
- **larp-amd / victory-rx580 / deVIant / VIctory-RDNA1-Hybrid:** prior audits identify descriptor limits, lane semantics, finite culling and batching. Most corresponding safeguards already exist. Audio skip is known to affect world-speaker paths in larp-amd; use the title ABI/reference before redesigning DSP. Links and details in the cross-project audit.
- **D3D12MA:** use the existing allocator; budget tracking and safe deferred reuse are different responsibilities. No new allocator or new environment variable added.

## Performance evidence and limits

Historical measurements (not new real-GPU A/B results):
- V100 profile: ~30–33 ms translated shaders, ~12–15 ms mesh, ~4.5–5.5 ms submission gap in the profiled scene; timestamps are not necessarily additive across overlapping phases. See [benchmark notes](nomesh-benchmark.md).
- WARP synthetic 256x144 ambient: 72.34 to 62.35 ms (~13.8% reduction). Not a physical GPU benchmark.
- Vodka BCPack synthetic 2.55–3.08x, descriptor sparse-query filter 4.35x, synthetic gapped upload planner 10.33x. These do not translate into equivalent game FPS gains.
- Vodka safecopy candidate 0.75–0.95x current REP MOVSB on the tested local CPU: do not adopt merely because it is from another project.

The current patch is for consistency, not a claimed FPS optimization. Cache identity changes cause a one-time cold retranslation; changing the four runtime-only variables within the same executable no longer invalidates the manifest. Re-enabling audio convolution may cost CPU time but is the documented and upstream behavior; measure rather than hide the cost.

## Gate for consolidation and promotion

1. Compare 0.7.0, this 0.7.1 branch, and Vodka branch on identical saves, resolution, render scale, console preset, streaming budget, and warmed caches. Use native FPS, p50/p99 frame time, GPU per-pass duration, CPU submission and copyback, peak allocated/resident memory, and list/allocator/fence progress.
2. Real GPUs: Pascal, V100, RDNA1, Wave64-only AMD where supported, and a mesh/RT-capable control. Repeat an identical city route and fixed scene at least three times. Use debug/DRED separately from speed runs.
3. Reproduce #44 crash scene with FG off, then one generator at a time. Compare the exact phone speech on/off reverb, phone display at noon/night, collisions, photo/gallery/map and long streaming. Include resolution changes and repeated context switches for every SR backend.
4. Mesh: baseline versus one strategy at a time, include large/indirect/counted draws, sparse mappings, batch on/off and geometry coverage. Lighting: same camera, exposure and motion; compare interior/outdoor, day/night, disocclusion, offscreen changes and zero-reference errors. Do not enable bundled test profiles as production defaults.
5. Promote only improvements with repeatable native performance benefits and no validated correctness regressions; eliminate superseded alternatives after a winning migration. Do not add another synchronization scheme, allocator or shader replacement for the same problem.

See verification below for what ran locally. Native Windows GPU execution and real game performance/cause-of-crash remain release gates.

## Verification

- Portable CPU regression harness (actual source extraction): 63 passed.
- `cargo test --locked -p larp-shader --lib --features blake3/pure`: 129 passed, 4 ignored.
- Windows MSVC-target Rust check, including GPU library tests and diagnostics, passed. D3D12MA native C++ compilation alone was temporarily omitted on Linux; build.rs was restored. DXC shader compilation remained enabled. This is not native linking or GPU execution.
- Appended patch applied to the existing 67-patch replay from the pinned base; both changed runtime files match byte-for-byte.
- The Windows switch-inheritance and warm-manifest tests are included in the existing CI workflow; local PowerShell and native Windows GPU execution were not available.
