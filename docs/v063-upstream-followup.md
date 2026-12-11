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
