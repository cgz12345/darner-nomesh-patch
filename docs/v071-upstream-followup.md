# 0.7.1 upstream compatibility follow-up

This branch is independent of the complete Vodka migration. No new user-facing switches, higher descriptor limits or global exposure overrides are required. All upstream backports below retain their original scope.

| Backport | Source | Scope |
| --- | --- | --- |
| VOP1 operandless decoding and CMPX EXEC correction | [LARP #2068](https://github.com/larpcity/larp/pull/2068), be8a6e7 | Correct shader instruction semantics |
| Wave32 accumulator and DPP row-mask correction | [LARP #2096](https://github.com/larpcity/larp/pull/2096), ddeceb8 | Correct lane-dependent operations |
| Region ballot and wrapped lane reads | [LARP #5604](https://github.com/larpcity/larp/pull/5604), ee93df2 | Correct cross-half wave emulation |
| Retired staging descriptor nulling and raw-buffer shift reset | [LARP #5145](https://github.com/larpcity/larp/pull/5145), 3fe1d51 | Clear after last use, before reuse; upstream tested on RX 9070 XT |
| Fog tile bounds | [LARP #2998](https://github.com/larpcity/larp/pull/2998), 622825d | Prevent padded tiles entering fog lists |
| Portable shader-validator linking | [LARP #5378](https://github.com/larpcity/larp/pull/5378), 7aca524 | Enable regression tests |
| Daylight phone emissive | [cicicitroen/pascal-gtx10 9b242c6](https://github.com/cicicitroen/pascal-gtx10/commit/9b242c6976cceec5484661d396ded74ea64af719) (GPL-3.0-or-later) | Three exact ISA replacements only for 7040-byte program FNV 9d883fdae7bbeed0 on the existing clean-miss path |
| Local mesh cache dependency | NoMesh audit | Include scoped own_bits digest for mesh shaders, including mesh-to-vertex lowering |

The phone shader writes emissive multiplied by reciprocal lux; the lighting pass multiplies by lux again. Exposure alone then strongly darkens the display at noon. The Pascal fork measured this path and reported in-game readability with a lux-dependent emissive correction. The exact same shader replacements are used here, gated by the existing clean-miss mode; normal DXR rendering is untouched. This is not a general fix for all phone, ATM, or UI shaders. The source fork also has reports of other screens remaining problematic.

## Prior fixes and separate mechanisms

- [LARP #2259](https://github.com/larpcity/larp/pull/2259): photo readback barrier already in the prior crash patch.
- [LARP #2085](https://github.com/larpcity/larp/issues/2085) and [#4626](https://github.com/larpcity/larp/issues/4626): reported early descriptor sweeping races in experimental sweep implementations. The exact deferred-kept sweep code is absent from this branch. Do not import it or increase heap limits merely to suppress a warning. #4626 also found an excessively low streaming budget could starve UI maps. Independent category budgets are already preserved here.
- [LARP #1005](https://github.com/larpcity/larp/issues/1005): missing UI atlas data in the user's installation can masquerade as a renderer bug; verify the original installation rather than distribute assets.
- [LARP #5638](https://github.com/larpcity/larp/pull/5638): promising sun-shadow count replacement, still under upstream review; intentionally not enabled here.
- [LARP #5601](https://github.com/larpcity/larp/pull/5601): experimental shadow translation with measured overhead and no clear visual benefit; intentionally not included.
- Other forks report phone calls silent when convolution is skipped. NoMesh's existing reverb-off path is dry pass-through, not the silent-output switch of larp-amd. APU sample-rate conversion is present. If call audio is missing, compare with LARP_DSP_REVERB=1 before changing the audio pipeline.

## Regression checklist

- Open phone repeatedly at noon, dusk and night with a Pascal, Volta or RDNA1 card; compare the same save on RTX/RDNA2+ with the normal DXR path.
- Open map, phone, gallery and pause menu after extended streaming; take and view photos.
- Repeat the Donnie rescue and car collision reports with diagnostics; check device removal and DRED.
- Rotate the camera across sky/fog boundaries and compare no-mesh and supported mesh paths.
- Verify shadows, ATM and other emissive screens separately; do not infer correctness from the phone test.
- Run shader unit, fog and cache-source tests and the Windows build. Local GPU diagnostic test type-checking is not a hardware replay.
