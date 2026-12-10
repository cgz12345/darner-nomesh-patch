# RDNA1 stability audit — experimental branch

Base: repository commit `9d3f5f4dd7e2a6c2440b1ee9f533a2bf6ddbaf83`, upstream LARP `f2d29fea48a920b608c2e750d25ebfe06e0288c2`. This is an experimental source branch, not a release. The underlying RDNA1 hang is not yet proven fixed.

## Default correctness changes

- Parse PSV0 using its runtime-info input count and actual signature-record stride/field offsets. Resolve the semantic across both vertex and primitive output namespaces before falling back to an unambiguous packed row. Reject absent or incomplete SV_Position instead of writing a fake zero position.
- Load packed indices and integer attributes as integer DXIL raw loads; reject an entire primitive when any of its three indices is outside the vertex record range.
- Bound group counts by the actual slot allocation (including zero capacity), avoid narrowing before checking indirect arguments, reject misaligned argument/count addresses, and exclude image-writing/root-UAV stages from reordered batching.
- Order the compact PREP phase before indirect-source reads, and saturate the compact index count as well as its writes to avoid out-of-bounds indexed draws.
- Add DRED PREP/CS/draw markers for the immediate path.

## Optional isolation switches (all off unless set)

| Variable | Meaning |
|---|---|
| `LARP_MESH_EMU_VALIDATE_VS=1` | Run the installed dxil.dll validator on a copy of each generated unpack VS before PSO creation; log exceptions and periodic counts; do not change the shader used by the game. |
| `LARP_MESH_EMU_CLEAR=1` | Initialize each vertex/primitive attribute record in the mesh CS, including a finite off-screen default position; may reduce performance. |
| `LARP_MESH_EMU_GUARD_POS=1` | Reject a whole triangle when any corner position contains a NaN or infinity; may reduce performance. |
| `LARP_MESH_EMU_HEAP_FIRST_LANE=1` | Extend first-lane scalarization of uniform dynamic heap handles to emulated mesh CS only. |
| `LARP_HEAP_NONUNIFORM=3e28ebd6128bd351,3e7c51f5a390d0f0` | Explicitly mark dynamic heap handles nonuniform in the listed compute/mesh shaders; diagnostic only. `1` selects only 3e28ebd6128bd351. |
| `LARP_MESH_EMU_COHERENT_VIEWS=1` | Apply existing barrier-based globally coherent UAV policy to emulated mesh CS as well (requires coherence enabled via AMD detection or `LARP_COHERENT_VIEWS=1`). |
| `LARP_MESH_EMU_GROUP_CAP=256` | Limit groups per output slot; direct dispatches split, indirect dispatches can be truncated, so this is diagnostic, not a correctness/performance recommendation. |
| `LARP_MESH_EMU_SKIP_DRAW=1` | Execute emulated mesh compute work but skip the corresponding graphics draws on both paths. Image will be incomplete and later title workloads may differ. |

Shader translation switches are included in the shader-cache fingerprint. Do not combine the first-lane and nonuniform tests initially. Close/restart the title between runs.

## Local Windows regression plan

```powershell
git fetch origin rdna1-mesh-stability-audit
git worktree add --detach ../larp-rdna1-audit origin/rdna1-mesh-stability-audit
cd ../larp-rdna1-audit/larp
cargo test -p larp-shader --lib
$env:LARP_D3D12_DEBUG = '1'
$env:LARP_D3D12_GBV = '1'
cargo test --release -p larp-gpu --lib v100_mesh_emu_full_e2e_test -- --nocapture
cargo test --release -p larp-gpu --lib mesh_group_cap_never_exceeds_allocation
cargo test --release -p larp-gpu --lib mesh_indirect_count_and_compact_capacity_are_bounded
cargo test --release -p larp-gpu --lib ambient::tests
cargo test --release -p larp-gpu --lib sparse_tile_mappings
cargo build --release -p larp
```

On V100, compare with the base in a distinct shader/pipeline cache; run in-world with default options, then batch=0 and compact=1 separately (GBV for targeted regressions, not normal FPS measurements). Enable `LARP_MESH_EMU_VALIDATE_VS=1` with a valid SDK dxil.dll and collect any generated VS errors with shader pair names. Repeat offline corpus translation/validation under the existing AMD-forced settings. Record compiler/validator failures, image correctness, FPS, and DRED/debug errors. Do not publish a binary just because compilation succeeds.

On physical RX 5600 XT/5700 XT (gfx1010), reproduce the same scene/driver/settings on base and branch, then test one variable at a time: VS validation, clear, position guard, mesh first-lane, hash-specific nonuniform, coherent views, batch=0, compact=1, group cap 256, skip draw. Use DRED/debug layer and compare hang time, last completed breadcrumb, shader pair, and page-fault VA. A skip-draw run is a coarse CS-vs-raster discriminator, not a fix. On 6 GB use stream budget 3000, not oversized mesh-slot allocations.

The existing corpus results do not validate generated unpack VS or gfx1010 driver codegen; ring reuse across queues and indirect-source state remain suspects. Wave-size/rounding and broad discard edits were not changed without evidence. Do not change TDR or suppress shader hashes to claim the root cause has been solved. Keep game binaries and shader dumps local.

## Verification performed in the cloud

Source diff review and patch round-trip against a clean checkout of upstream `f2d29fea48a920b608c2e750d25ebfe06e0288c2`. This environment lacks the Rust/MSVC toolchain and a D3D12 GPU; Rust compilation and GPU execution are pending local verification.


## Follow-up: #12 GTX 1070 and #14 RX 5700 XT

The December 9 attachments for [#12](https://github.com/cgz12345/larp-nomesh-patch/issues/12#issuecomment-7556804525) and [#14](https://github.com/cgz12345/larp-nomesh-patch/issues/14) both end with 0x887A0006, DRED disabled. The GTX 1070 was running for approximately 64 minutes including startup, at about 14 FPS shortly before failure; the RX 5700 XT failed approximately 123 seconds after process startup. Both use 8 MiB x 64 mesh output slots, no compact path. Their stream budgets were 3500 and 2460 MB, respectively.

The logs record reads in `shadow.rs:3093` crossing GPU-owned (taken) buffers: 26 reported messages on GTX and 17 on AMD, not total occurrences (the report is rate limited). The GTX report additionally contains 19 explicit window-reach messages from `memory.rs:316`, plus unmapped-page warnings, while both logs contain GPU-owned-window overlap. These common upstream paths deserve independent investigation; overlap by itself can be harmless if the shader never dereferences that part of the window. Neither the same HRESULT nor the presence of common mesh hashes in outstanding submissions proves the same root cause.

### Additional code changes

- Address-directory mapping asks for a full 64 KiB page directly instead of creating a potentially unusable narrow or unsized shadow first.
- An idle numbered copy reactivated later in the same command list now advances a separate refresh epoch; copies skipped while idle are no longer marked as already refreshed/declared written. This fixes the missed refresh when no new descriptor number was handed out.
- The write-combined heap can optionally use the existing mirrored-buffer route instead of persistently taking GPU-write buffers. This is an A/B isolation switch, not an established fix for copy aliasing. It leaves native alias-pool ownership intact.

| Variable | Effect |
|---|---|
| `LARP_WCHEAP_MIRROR=1` | Ordinary WC-heap GPU-write buffers fall back to the existing mirrored path, while specialized readback objects remain unchanged. |
| `LARP_WCHEAP_MIRROR=all` | Also disables specialized taken readback objects; use only as a second, more invasive diagnostic run. |
| `LARP_MEMORY_REFRESH_IDLE=1` | Refresh and declare writes for all numbered copies a list can reach rather than skip idle copies; may add enormous refresh/copy-back overhead. Diagnostic only. |

Run `cargo test -p larp-gpu --lib naming_an_idle_copy_reopens_the_refresh_epoch_once` and `cargo test -p larp-gpu --lib write_combined_heap_mirror_modes_are_explicit` in addition to the earlier suite. Compare default vs one switch at a time on the V100, GTX 1070 and RDNA1, in particular DRED, window-reach/stale-read counts, unmapped-page warnings, visual correctness, crash time and memory/FPS. Do not infer resolution from suppressed warnings alone. The raw-address directory still cannot faithfully represent a page containing multiple independently owned sub-page buffers; a general solution would need a GPU-visible sub-page mapping design and synchronization. No game assets or logs are included.


## Third audit: shared ring and binding safety

- The mesh output, indirect arguments, slot map and compact buffers are process-global. Host graphics and compute queues both use direct command lists. A late submission touching these buffers now waits on the other queue's most recent mesh submission fence; only mesh submissions are ordered against one another. Unrelated work does not trigger this dependency. The recorded-list marker survives close and repeat execution, and is cleared on reset. Same-queue ordering and explicit transitions to COMMON at close are retained. This closes an untracked resource dependency, but does not establish that it caused #12 or #14.
- Stages that access the raw memory directory or acceleration structures are no longer deferred into the reordered batch. Their ordinary immediate binding path retains the associated dependencies. Missing CBVs use the same zero buffer as null views instead of inheriting stale bindings. Missing required stride/shift tables cause the emulated draw to fail rather than submit an undefined root binding.
- Indirect preparation bounds the number of records by both the actual readable bytes and the shader's 32-bit byte offsets. It requests only the span containing the X dwords the console supplies, validates argument/count coverage, and caps records to the PREP shader's 4096-record limit. The existing maximum group capacity per indirect dispatch can still truncate oversized batches; direct dispatches split.
- Optional COMPACT falls back to normal drawing if its index buffer cannot hold every possible triangle or its dispatch would exceed the D3D12 limit. The direct PREP path no longer binds one resource to both UAV roots, and its state transitions now match the indirect path. DRED markers identify PREP_COMPACT and COMPACT. COMPACT remains opt-in because the atomic allocation order is not guaranteed to preserve the original primitive order (not safe for order-dependent blending, stencil or depth ties).
- With COMPACT disabled, its per-slot allocation is reduced to 64 KiB (from 2 MiB at the default output size). This saves about 124 MiB of allocated buffer width across 64 slots, without changing the ordinary mesh-output buffer size.
- `LARP_MESH_EMU_BATCH_LIMIT=1|4|16|64` limits the number of draws per deferred batch, independently of the group cap, with no intentional geometry truncation. Default is 64. Use this to isolate cross-phase ordering/driver behavior without disabling the batched path.

Compare default against the previous branch commit. Run the new bounded-indirect/compact unit test, the existing GPU ring-wrap E2E test at default and separately with COMPACT enabled, then the title with the normal two-queue mode, `LARP_ONE_QUEUE=1`, and each BATCH_LIMIT value independently. Test both single-record and counted indirect draws; verify no D3D12 state mismatch and no new missing geometry. Check queue waits, frame timing and GPU memory usage in addition to DRED. The new fence covers cross-queue overlap, not all possible driver or upstream raw-address issues.


## Fourth audit: rendering and equivalent-work optimizations

These are default changes; players do not need to set more options.

- On GPUs without hardware barycentrics, standard interpolation pairs that an attribute also reads per vertex now retain the original perspective, linear, centroid or sample interpolation mode rather than forcing perspective-center. When a physical input row is read in mixed ways, use its first recognized native interpolation mode. Computed custom weights or true individual vertex values still cannot be faithfully reconstructed from a single interpolated input; the fallback retains an interpolated base and zero vertex differences. Native-barycentrics GPUs are unchanged.
- Unpack VS no longer repeats the selected vertex bounds check after the whole triangle has already passed all three bounds checks. The optional all-corner finite-position check is unchanged.
- Consecutive draws within each batch phase now skip redundant title root constants and CBV/SRV/table binding calls only if the PSO, root signature, parameter indices, kinds and all values are exactly equal. The emulated output buffer, base group and slot-map bindings remain emitted for each draw. No geometry or shading is skipped.

For the phone specifically, the existing evidence distinguishes black or malformed UVs from a correctly drawn screen that becomes too dim outdoors. The native interpolation correction targets the former and may also affect texture flicker. The latter might involve exposure or material lighting; the code also shows that exposure texture readbacks are intentionally asynchronous. Their role in this fault has not been established. Avoid modifying all title exposure values or synchronizing every readback as an unverified workaround.

Use the existing diagnostic capture capability (diagnostics build, `LARP_CAPTURE=<directory>`, F7) to capture the same camera in bright daylight with the phone open and closed; use graphics debugging to identify the actual phone color target and pixel shader hash, not a shared G-buffer or lighting pass. Test native TAA without FSR/FG first; on FSR test the already existing `LARP_FSR_AUTO_EXPOSURE=0` separately. There is one new internal diagnostic: `LARP_PS_COLOR_SCALE=<exact 16-hex PS hash>:<scale>` (e.g. 2 or 4) scales only floating-point SV_Target0 RGB for that shader, not alpha or other targets; unset means no change. This is a targeted experiment after identifying the shader, NOT a confirmed phone fix. Both shader translation changes are covered by the shader cache fingerprint, with separate caches required for A/B runs. Do not distribute capture assets.

Additional tests: `cargo test -p larp-shader --lib ps_color_scale_requires_exact_hash_and_finite_value` and `cargo test --release -p larp-gpu --lib mesh_root_binding_comparison_requires_exact_match`. Compare native FPS, GPU/CPU frame time, 1% lows and screenshots against the same scene and settings (FSR and frame generation off for the primary comparison). Re-test phone at noon, dusk and indoors; test close-range and distant lights on GTX/Pascal and V100. Check all interpolation-related translation failures against the previous branch before claiming a rendering fix.

### Nonempty GPU draw and compaction regression

The test report at `f0a4157` predates this test correction: its original GPU E2E test used uninitialized argument/output buffers, did not assert the debug-layer result, and did not select the compact pipelines when COMPACT was enabled. Do not treat that report as proof of nonempty or compact draws. Rerun the same E2E command in separate processes with COMPACT off and on. The updated test initializes two indirect records and five groups of mesh output, runs 128 nonempty draws including ring reuse, verifies indirect counts and compacted index values by GPU readback, checks device removal and debug errors, and times out on a stalled fence. It exercises the individual GPU pipelines, not the title's complete batching/translation pipeline. No runtime defaults are changed by this test correction.


## LARP 1.3.0 integration

The base is the official stable release, with the newer NVIDIA USER_ZERO flicker workaround retained from the former base. Selected upstream AMD 1.3.0 changes include small shadow-copy buffer packing on native Windows AMD cards below a 10 GiB budget, the AMD default pipeline compiler worker cap of eight (explicit settings still win), AMD-only UAV fences before spilled BVH builder atomics, and cache digests that include the forced-wave32 fallback rules and effective coherent-view/BVH settings. This is not a wholesale merge of AMD experimental version overrides or pipeline-skipping behavior.

The render CI job creates a synthetic 64 x 64 floating-point offscreen image on Microsoft's WARP adapter for three camera offsets, comparing the actual generated unpack VS against a DXC-compiled reference VS under the same pixel shader. It checks perspective color, screen-linear UV, per-primitive material, clip-space depth, multiple groups, cull-bit and invalid-index triangles. Non-finite pixels, numerical mismatches, device errors, timeouts and D3D12 debug-layer errors fail the test. No game files or real AMD hardware are required. This does not validate RDNA1 driver execution, FSR frame generation or the game's phone material/exposure path.

The CPU reproduction can also run without Windows: compile the fixture pixel shader using DXC, run the Rust render_fixture example against it, validate the resulting unpack VS with DXV, then run render_cpu.py on the DXC disassembly. The interpreter intentionally supports only the emitted operations used by this fixture; the rasterizer compares synthetic pixels, not the actual AMD driver.
