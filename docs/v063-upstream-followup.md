# v0.6.3 development: upstream and cross-project follow-up

This is development work, not a release.

## Changes

- Preserve direct mouse motion across slow frames (up to one second), explicitly drop it in menu, map, wheel, pause and stick contexts, and reset the blend latch when leaving direct camera control. Addresses the low-FPS input symptom, not the other graphical issues in #18.
- Associate alias-pool layout members with the reservation epoch; reject out-of-range members and remove stale records when title addresses are reused. Log the released layout-owner size, which is not necessarily immediately recovered physical VRAM.
- Remove three temporary vectors per FSR dispatch. Preserve required resource checks, order of transitions and restoration. Based on [upstream #3756](https://github.com/larpcity/larp/pull/3756).
- Reject overflowing title buffer sizes and oversized initial copies before allocation, including checked rounding. Based on [upstream #4096](https://github.com/larpcity/larp/pull/4096).
- Rebuild cached alias texture copy footprints when either resource description changes; preserve in-flight buffer ownership and force the copy on a rebuild. Based on [upstream #1998](https://github.com/larpcity/larp/pull/1998).
- Do not truncate GPU memory directory offsets past 32 bits; leave invalid pages unmapped. Based on [upstream #4974](https://github.com/larpcity/larp/pull/4974), without allocating a temporary fill vector.

## Open evidence and priorities

| Reports | Finding | Status |
| --- | --- | --- |
| [#34](https://github.com/cgz12345/larp-nomesh-patch/issues/34), upstream [#5467](https://github.com/larpcity/larp/issues/5467), [#3453](https://github.com/larpcity/larp/issues/3453) | Same streaming-pool assertion, `0x80000003` at image offset `0x2279daa`. | v0.6.2 bounded prestream reserve and pressure handling reduce risk, not guaranteed to avoid the title assertion. |
| [#35](https://github.com/cgz12345/larp-nomesh-patch/issues/35), upstream [#5144](https://github.com/larpcity/larp/issues/5144), [#3064](https://github.com/larpcity/larp/issues/3064), [#2634](https://github.com/larpcity/larp/pull/2634) | Long-session degradation and frame-reset alias lifetimes are plausible related issues. | Generation-aware bookkeeping added. Existing deferred GPU retirement remains. Full upstream migration/descriptor cleanup needs separate review; not a proven fix for the reported crash. |
| [#36](https://github.com/cgz12345/larp-nomesh-patch/issues/36), [#31](https://github.com/cgz12345/larp-nomesh-patch/issues/31) | Loading crash on Radeon VII, driver/device removal on GTX 1070. | No matching confirmed root cause. Keep open; retest with latest development version and diagnostics. |
| [#37](https://github.com/cgz12345/larp-nomesh-patch/issues/37) | RX 590 lacks Enhanced Barriers. | Previous development commit adds legacy fallback; its CI passed. Physical Polaris tests still required. |
| [#18](https://github.com/cgz12345/larp-nomesh-patch/issues/18), [#16](https://github.com/cgz12345/larp-nomesh-patch/issues/16), upstream [#4729](https://github.com/larpcity/larp/issues/4729) | Temporal ghosting also occurs on native mesh GPUs; possible motion-vector/viewport mismatch. | Not proven fixed by mouse or FSR allocation changes. |
| [#12](https://github.com/cgz12345/larp-nomesh-patch/issues/12), upstream [#4602](https://github.com/larpcity/larp/issues/4602), [#5839](https://github.com/larpcity/larp/issues/5839) | Tile-classification count/list disagreement and blocky lighting on modern GPUs. | [#5638](https://github.com/larpcity/larp/pull/5638) reports matching tile counts on Linux, but has no Windows/AMD verification and reports launch instability. Do not blanket-enable the experimental replacement. |
| Upstream [#5859](https://github.com/larpcity/larp/issues/5859) | RC4 RTX 5070 report notes collision-related FPS drops and headlight/fire artifacts. | Not evidence of identical collision crashes, or a confirmed fix. |

## New and updated projects

- [larp-pascal-gtx1050ti](https://github.com/paulotoddy234-coder/larp-pascal-gtx1050ti): recent [commit](https://github.com/paulotoddy234-coder/larp-pascal-gtx1050ti/commit/13f1623) credits four fixes from NoMesh. Worth comparing Pascal-specific tests, not evidence of independent faster emulation.
- [larp-nomesh-patch-linux](https://github.com/dxomg/larp-nomesh-patch-linux): downstream fork with Proton launch/package work; useful when supporting Linux. No Windows speed comparison.
- [DropItLikeItsHot](https://github.com/RicerBoy/DropItLikeItsHot): general compatibility and performance fork; [#185](https://github.com/RicerBoy/DropItLikeItsHot/issues/185) does not establish a working no-mesh path. Investigate upload slabs, pre-prepared buffers, retained WC mappings, periodic memory-scan stalls and tiled allocation separately, against the existing benchmark and correctness gates.
- [vodka](https://github.com/skuza-oss/vodka): general fork; [recent commit](https://github.com/skuza-oss/vodka/commit/8c65543e1b02bdb7c3c84e28a6f285f5685c7121) covers pipeline warmup, smoke/RR artifacts and launcher improvements. Upstream #4602 includes a favorable visual report, not a matched A/B. Worth comparing memory and warmup implementation.
- [RX5700XT fork](https://github.com/flayt351/larp-nomesh-patchRX5700XT) and [Astinix fork](https://github.com/Astinix/larp-nomesh-patch): inspected main heads matched our earlier release. No independent optimization identified on those heads.

Prior FF7 and older compatibility-layer findings remain in [nomesh-cross-project-audit.md](nomesh-cross-project-audit.md). Do not import unrelated game assets or assume a performance gain from another workload. Compare native FPS, p99 frame time, copyback, GPU phases, peak local/shared memory and visual correctness under matched conditions. Track latest upstream RC4 separately rather than replacing our modified renderer wholesale.

## Validation

Replayed the patch series and compared vendored changed files. New Windows test gates cover slow camera frames, alias generation filtering, all 128 FSR resource-presence masks, buffer overflow, texture description changes and offset conversion. The current Linux environment lacks Rust and cannot run these new native tests; the Windows CI and physical GPU tests remain separate gates. No issue is closed purely on these code changes.

## Temporal pipeline follow-up

[Issue #18 latest Ditto FG feedback](https://github.com/cgz12345/larp-nomesh-patch/issues/18#issuecomment-7609741179) describes severe low-FPS ghosting. [The next report](https://github.com/cgz12345/larp-nomesh-patch/issues/18#issuecomment-7610050512) describes a crash with Ditto Quality upscaling and FSR 2x. These reports are not exclusive to one provider. #16 also reports long-session artifacts, #21 a frame-generation crash, and #35 a long session with external Lossless Scaling.

- DLSS SR, FSR SR and Ditto SR share temporal epoch tracking, frame-time sanitation, resource extent validation, and restart history after failed or skipped dispatches, major render-size changes or title frame resets. NGX's existing dynamic feature recreation is retained. The optional DLSS SR jitter sign override does not leak into an unrelated frame-generation backend.
- Native DLSS-G, FSR FG, Ditto FG, MVFG and Streamline reject stale pre-reset inputs and incompatible motion/depth descriptions. The native present path seeds history without showing a synthetic frame at a reset. All providers skip gaps above 125 ms; existing stricter FSR/Ditto 45 ms cadence guard remains. Stable 15–20 FPS remains eligible for MVFG and DLSS-G, but no interpolation quality is guaranteed.
- Camera aspect must fit the active render dimensions; an explicitly invalid camera is not silently substituted in Streamline. The explicit existing no-camera diagnostic remains available.
- Streamline's four-copy pool could starve after holding four prior input textures. Scale retention with the proxy swap-chain depth, keep four extra pool slots, and retire evicted copies only after in-flight work finishes, following [upstream #4409](https://github.com/larpcity/larp/pull/4409). Late copies cannot overwrite current-epoch inputs.
- The HUDless capture path discards recordings from abandoned title lists and consumes each submitted batch once. Pre-reset copies cannot be picked for the current frame even if a texture address is reused.
- New regression cases cover epoch/time resets, camera aspect, shape/signature changes, pool headroom, cross-backend cadence and stale HUDless copy selection. Native GPU output quality, motion/jitter convention and external Lossless Scaling still require real scene testing. A lack of artifacts in WARP does not validate the vendor SDKs or low-FPS game behavior.

## Memory allocator and Polaris follow-up

- The RX 590 report (#37) is from v0.6.1, before the experimental legacy barrier backend. This follow-up validates a candidate's command-list compatibility before retaining it and stops title launch with a GPU initialization error instead of allowing a misleading WaterTarget readback failure. Physical Polaris validation remains necessary.
- Buffer heaps use best-fit free ranges, serialize only new heap creation for each memory kind, size card heaps to known available room, and retry failed growth after a short backoff rather than disabling the allocator permanently.
- Descriptor entries use a deduplicated reverse index and unlink both resources of a UAV when either is released, avoiding accumulated counter-resource entries.
- Under memory pressure, completed idle upload arenas and empty owned-copy slabs can be released. Live resources and in-flight submissions are not reclaimed.
- Cross-project ideas: [DropItLikeItsHot](https://github.com/RicerBoy/DropItLikeItsHot) (pressure-driven heap reclamation, allocator packing), adapted to our existing resource ownership and retirement rules. No new launch switches.

## Pressure-driven allocator follow-up

- Reclaim physically empty D3D12MA texture heap blocks when local usage reaches 87.5% of the effective budget, even if no subsequent texture is released. Keep live placements and minimum pool sizes intact; detach under the allocator lock and destroy outside it, up to four blocks per pool per maintenance pass.
- Pack descriptor records into 1024-entry pages, prioritizing the fullest non-full page. Under system commit pressure, release empty page storage but retain generation metadata, so stale title records cannot point to newly allocated views.
- Reuse unused upload-arena tails before recycling a completed arena or retaining a concurrently created allocation. Existing submission fences still control when occupied bytes can be overwritten.
- Under system commit pressure, evict cache-only pipelines oldest first, with bounded batch sizes of 256/1024/2048 and idle windows of 600/300/120 frames. Preserve title-held references, recently used pipelines and startup/preload work; do not evict live host pipelines behind borrowed references.
- Add regression gates for page reuse and stale generations, upload tail packing, oldest-first cache eviction, pressure thresholds and WARP texture-pool reclamation. No new switches. Real GPU memory and frame-time changes remain to be measured.

[Issue #17 latest feedback](https://github.com/cgz12345/larp-nomesh-patch/issues/17#issuecomment-7614883725): GTX 1080 Ti fullscreen works via Alt+Enter; v0.4.0 had more stable visuals but a black phone screen, while v0.5.0–v0.6.0 improved FPS with interior/clothing shadow and texture artifacts. The v0.5.0 release combined an upstream update, mesh changes and indirect-lighting changes, so none is yet isolated as the cause. Screenshots and v0.6.1/v0.6.2 results are pending; allocator improvements are not evidence this visual regression is fixed.

## Issue #17 visual regression audit

Comparing the v0.4.0 and v0.5.0 tags isolates several relevant default changes. The non-DXR GI gather was reduced from 160x90 to 80x45 when the hybrid PSOs existed, regardless of whether reprojected depth history was valid. The additive reprojected term bypassed the estimate's level and ambient-occlusion multiplier. It also interpolated ray contributions across depth discontinuities. These are concrete correctness/quality risks in the new path, not proof they explain every reported visual artifact.

The resolve now dispatches the full grid, selects the half grid only with valid adjacent camera/depth history, and skips whole unused groups on the half grid. Invalid history restores the original dense gather. Ray tracing is skipped when camera validation fails. Ray contributions use the identical level and openness scale as the base estimate; invalid or zero-confidence inputs preserve the base, and depth mismatch smoothly reduces the ray weight (3–10% relative depth). This threshold is conservative and not game-calibrated. Tests cover full-grid fallback, populated probes, the actual HLSL blend, invalid inputs and unchanged scale. There is no change to direct shadows, existing phone code or launch options.

Additional candidates, not reverted: the v0.5.0 launcher re-enabled three previously skipped irradiance/screen-probe dispatches via clean-miss HLSL variants; the reflection sky retention changed from the old launcher override of 0.12 to 0.0; FSR/exposure/history changes may affect actual texture reconstruction. The v0.5.0 full-shadow default is already more conservative than v0.4.0's far preset, but saved settings still take precedence. Indexed, compact and fast mesh alternatives remain opt-in, and AMD-only quad/position changes do not explain a default GTX 1080 Ti regression. Compare both versions with full shadows, native TAA, FG off, independent caches and identical save/camera/weather. Separately isolate the above passes with screenshots and shader hashes before changing direct-shadow logic or phone rendering.

## Irradiance clean-miss investigation (#17)

The three passes skipped by the v0.4.0 launcher were enabled in v0.5.0 with the new no-ray sidecars. Their HLSL changes themselves were the common query wrapper, not a newly implemented geometric visibility algorithm. The wrapper returns no committed hit, no candidate iteration, and the original ray maximum.

- `f607780aa8e502d0` (IrradianceCache_ShadowTrace_WithFar): both near and far committed-status paths resolve to false in the non-DXR variant. The final typed buffer store resolves to the bit pattern 0x3f000000 (0.5) for each active probe, versus zero for a committed occlusion hit. The value is the title's encoding, not a calibrated visibility factor. Inactive entries are not written. This is an inherent missing-occlusion limitation, not an uninitialized query result.
- `f22a76fcb967ee59` (ScreenProbes_TraceRays_RayBinning_BVH_Mixed_ShaderBinning_WithFar): five query sites; the miss path retains the ray's entry distance, sets hit-derived fields to miss sentinels, and may still write packed probe records and bin counts. Do not skip the dispatch merely because its rays miss; doing so also drops non-ray work.
- `b58eb3ca6ee46427` (IrradianceCache_GatherVBuffer_WithFar): eight query sites; non-ray branches, probe records, atlas-border texels and counters remain. No incorrectly initialized committed-status field was identified. Without the game's actual inputs, the downstream effect of all-miss records cannot be certified. Neither pass should be indiscriminately disabled.

The shadow pass has only probe buffers, volume parameters and light direction bound; it has no verified screen-depth or raster-shadow-map binding. A meaningful replacement requires known scene visibility data and its parameter/coordinate contract. Do not fabricate a constant partial visibility or bind an unrelated depth resource. The v0.4.0 skip behavior can leave old/uninitialized output and is not a physically valid reference.

Added a CPU source/encoding contract test and a Windows WARP execution fixture that compiles the actual `f607780aa8e502d0` no-ray HLSL, supplies synthetic descriptor/root data, exercises both regular and alternate probe indexing, and checks active writes versus untouched inactive sentinels. The fixture is designed to prove output semantics, not reproduce game lighting. No production shader behavior or launcher default was changed in this audit.

To isolate #17 in real game captures, first compare the current development binary with native TAA, full shadows and FG off. In separate diagnostic processes only, use the existing `LARP_SKIP_PIPELINES` with each individual hash (not all at once), independent shader caches, identical save/camera/time/weather, and collect paired screenshots and logs. A skipped shader is a diagnostic counterfactual, not a candidate shipping fix. If the shadow pass is implicated, inspect its actual output and downstream consumer, then identify the real raster shadow/depth resource before prototyping a screen-space or shadow-map visibility replacement. Retain actual game captures locally; do not commit them.

## Windows lighting regression and Issue #12 follow-up

The Windows compatibility job for 2c8decc failed in both the WARP render fixture and the production ambient tests. FXC treated the UAV-derived probe-grid selection as potentially varying; the early group exit before a group synchronization could therefore not compile. All lanes now participate in the fixed tile synchronization loop. Out-of-grid lanes do not perform the expensive gather arithmetic or write probes. The full fallback grid and half-grid valid-history path remain unchanged.

Issue #12 reports that FSR and Ditto frame generation frequently do not operate with v0.6.2. The previous 45 ms cadence limit disabled interpolation below about 22 native FPS, even when the frame rate was steady. The revised limit allows stable 50–60 ms frames, rejects large relative timing jumps, and retains the reset/skip paths for slower frames and discontinuities. A separate cadence counter and one-time diagnostic distinguish this from immediate readback, missing camera or missing motion inputs. FSR/Ditto still support one generated frame per native frame; 3x/4x are not advertised as available on these backends. Actual interpolation quality must still be checked at 17–22 native FPS.

The two newest crash-log attachments from Issue #12 were unavailable through the current connection. The 15-minute crash and the earlier crash after settings changes are not yet attributed to a specific fault; do not close the issue or claim that adjusting cadence fixes those crashes.
