# Whole-frame benchmark and view-dependent lighting regression

The released baseline is 0.7.0 commit `7ee26524a3f9e7cbcf254dc9af7e9bec6d2c4f16`. The workflow extracts its actual ambient HLSL and runs it identically to the candidate. It does not load or redistribute title assets.

The procedural floor/wall scene has a fixed red emitter and a smooth reflective surface. A deterministic 32-frame downward/upward camera path moves the emitter outside the viewport while its ground-truth floor highlight remains visible. The scene generator provides reversed depth and visible radiance; the production keep/mean/place/gather/raise/miss-fill shaders execute on D3D12. A final GPU composite models the title's subsequent screen-space reflection hit overwrite and writes both the synthetic output and a geometric reference. This is a complete **synthetic lighting frame**, not the complete original game or an implementation of its proprietary renderer. The analytic screen hit model is deliberately simple and does not validate the title's screen-trace shader, material sampling, full mesh/streaming, or frame generation.

The output records GPU timestamp intervals for every stage and total, fence-completed serial wall time (excluding readback), and per-frame red-channel contrast relative to the known persistent geometric reflection. The reference and actual composite share diffuse so that the metric isolates the reflection component; changing diffuse cannot fake a reflection fix. WARP numbers are software-renderer timings, not hardware/real-game FPS. Run on a physical adapter at matching resolution to measure this fixture. The game must separately pass the native whole-game capture in [nomesh-benchmark.md](nomesh-benchmark.md).

CPU sanity command: `python tools/frame-pipeline-report.py --assert-reproduction`. This models the known neutral miss behavior, not execution of the released GPU shader. It establishes geometry/metric validity: 23 visible frames and 9 offscreen frames, 100% and 0% red-contrast retention respectively.

Windows CI compiles the D3D12 test against Agility 1.620.2 with the debug layer, runs the release then candidate, and exports CSV and JSON. Locally use its same build commands and `frame_pipeline.exe --frame baseline.hlsl baseline 1920 1080 hardware:0`, then repeat for candidate with identical settings. Choose the DXGI adapter index for the intended GPU. For GPU performance use repeated alternating runs, not a single WARP run; the serial-fence fixture is not pipelined gameplay. Do not consider a candidate an improvement solely because it lifts neutral global brightness.

A later lighting change needs to improve offscreen red retention and reduce offscreen RMSE, preserve visible reflection, avoid spreading wrong light to unrelated pixels, and pass D3D12 validation. A performance change must reduce total frame time rather than just one pass, with stable output. Real game validation still requires fixed save, route, resolution, SR and FG disabled; use V100 with cache warmed and at least three A/B pairs, and include white-glare, mirror, indoor/exposure and traffic-light scenes.

## Measured baseline (WARP, 256x144, 32 frames)

The release run on Windows reported 47.26 ms mean GPU frame time, 56.02 ms p99, 36.03 ms median gather and 8.44 ms median raise. There were 23 on-screen and 9 offscreen source frames; visible red contrast retention was 1.0, offscreen 0.0, and offscreen red RMSE 0.41150. The AO/neutral-hold candidate ran at 46.07 ms mean GPU time but did not improve red retention or RMSE. These are measured synthetic WARP results, not V100 FPS.

## Experimental controls

`LARP_AMBIENT_COHERENT_GATHER=1` enables a 2x2 weighted spatial-cell aggregate only for similar depth and color regions. Incoherent cells are processed individually. `LARP_AMBIENT_WORLD_CACHE=1` enables four sparse world-space bright chromatic proxies in non-RT mode. Radiance and depth must have matching frame and validated camera pose. A cached source expires within 2.2 seconds, with strict discontinuity/teleport invalidation; no last-frame reflection pixels are reused. A depth-validated low-resolution directional estimate contributes only near/outside the current view, is bounded, and does not perform real ray tracing or occlusion. Both switches are experimental and default off until gameplay validation; the neutral miss fallback remains when exact opaque depth/camera inputs cannot be identified.

The fixture can enable these exact production shader variants with `LARP_FIXTURE_COHERENT=1` and `LARP_FIXTURE_WORLD=1`. It writes raw synthetic actual/reference frames to compare diffuse errors independently of the reflection fix. The gate requires an offscreen red retention above 0.10, reduced offscreen RMSE, retained visible reflection, bounded diffuse p99 error and low red spill beyond the reference highlight.

## Real-game temporal rendering measurements

For a traffic-light scene, capture at least two frames before, during and after the turn, **in a separate quality run** with the same fixed time of day, save, exposure settings and FG off. Track the same physical reflector and a nearby unaffected surface in each screenshot using per-frame polygon coordinates; do not use identical pixel coordinates when the camera moves. Create a JSON file with this structure (repeat the frame object for all phases, using real coordinates/times):

```json
{"scene":"traffic signal","frame_generation":"off","signal":"red","frames":[{"time_s":0,"visibility":"on","image":"frame000.png","target_polygon":[[100,200],[160,200],[160,230],[100,230]],"control_polygon":[[200,200],[260,200],[260,230],[200,230]]}]}
```

Run `python tools/temporal-light-report.py capture.json --out temporal.json`. It reports local color contrast normalized to the control luminance, offscreen/return retention, luminance, clipped fraction, and blue-white fraction. Report all of these alongside the native FPS capture. This is an image-observation metric, not a measurement of physical scene radiance.

For repeated hardware A/B fixture measurement (after building the same executable and extracting both sources), run:

```powershell
python tools/run-frame-pipeline.py --exe frame_pipeline.exe --baseline baseline.hlsl --candidate candidate.hlsl --out bench/fixture-v100 --adapter hardware:0 --width 1920 --height 1080 --pairs 3 --coherent --world
```

The runner alternates order A/B, B/A, A/B and reports median paired total GPU time change and red retention difference. It disables raw-frame disk output while retaining GPU timing and quality metrics; run the 256x144 CI-style image-quality test separately.

First experiment: the dynamic nested coherent-gather loop reduced diffuse error (p99 absolute error 0.000122) but **increased** total WARP GPU time by about 19%. It is rejected. The chromatic proxy simultaneously improved offscreen retention to 0.2962 and reduced red RMSE to 0.30758 (25.3% less), with low red spill (outside-reference p99 0.00522). The next experiment replaces the nested loop with a single 64-lane prefix compaction of coherent/incoherent cells and a contiguous gather list. The report now separates world-only and packed-gather-only configurations and records actual packed cell count.

## Packed-gather result (Windows D3D12 WARP, same-run 32-frame A/B, 256x144)

| Configuration | Mean GPU ms | P99 GPU ms | Median gather ms | Median sampled cells | Offscreen red retention | Offscreen red RMSE |
|---|---:|---:|---:|---:|---:|---:|
| Released 0.7.0 | 72.34 | 81.13 | 55.13 | 2304 | 0.000 | 0.41150 |
| Candidate, switches off | 72.20 | 82.39 | 55.56 | 2304 | 0.000 | 0.41150 |
| World cache only | 73.25 | 83.37 | 56.44 | 2304 | 0.296 | 0.30758 |
| Packed gather only | 61.36 | 70.85 | 46.34 | 1735.5 | 0.000 | 0.41150 |
| Both | 62.35 | 74.88 | 47.13 | 1735.5 | 0.296 | 0.30758 |

Combined mean GPU frame time is 13.8% lower than release, and the red reflection error is 25.3% lower; visible reflection retention is 1.0 for every configuration. The p99 diffuse absolute error versus the released shaders is 0.000122 in linear RGB; outside-reference red p99 rises from 0.00443 to 0.00522. The frame-discontinuity test clears cached reflection immediately. Source: [workflow 48815257388](https://github.com/cgz12345/larp-nomesh-patch/actions/runs/48815257388). These values are synthetic WARP measurements. No V100 FPS gain or real-game fix is claimed.

The development package's experimental profile can be started with `Play-LARP-NoMesh.cmd -ViewLightTest`. It enables both tested algorithms and disables built-in frame generation. Ordinary launch retains the existing defaults. At the same save and settings, compare a normal launch with the test profile (and separately with FG off for the baseline); check the log for `world lighting cache: validated opaque depth and camera`. If this message never appears, the actual game's depth/camera binding was not confirmed and the safe neutral fallback remains. Use the native real-game benchmark and screenshot analysis above, not the synthetic equivalent FPS, for release qualification.

## Second-stage performance variants

The non-RT, non-hybrid resolve path now has an opt-in paired Gather/Resolve PSO with cached probe depth and exponent-bit RGB9E5 packing. It retains the default 80x45 grid unless explicitly selected. Trial grids of 64x36 and 48x27 reduce probe counts to 2,304 and 1,296 respectively. The production environment controls are `LARP_AMBIENT_FAST_RESOLVE=1` and `LARP_AMBIENT_PROBE_GRID=64` or `48`. These are experimental, not default settings. The 640x360 complex fixture adds occluders and differently colored diffuse surfaces and compares each candidate against the same 80x45 packed-gather/world-cache configuration. Quality evaluation checks diffuse p99 and p99.9, visible and offscreen red contrast, and spatial spill. Hardware A/B accepts `--fast-resolve --probes 64 --complex` (or 48/80).

### Measured complex-scene result (640x360 WARP, same run)

| Variant | Mean GPU ms | P99 GPU ms | Median gather ms | Median resolve ms | Diffuse p99 error | Diffuse p99.9 error |
|---|---:|---:|---:|---:|---:|---:|
| Packed/world, 80x45 | 141.60 | 154.40 | 48.18 | 75.39 | 0 | 0 |
| Fast resolve, 80x45 | 141.28 | 158.59 | 50.78 | 72.65 | 0 | 0 |
| Fast resolve, 64x36 | 121.45 | 139.06 | 31.52 | 72.22 | 0.00122 | 0.00684 |
| Fast resolve, 48x27 | 109.49 | 120.55 | 19.20 | 72.92 | 0.00195 | 0.01025 |

All three pass the configured quality thresholds; red retention is unchanged at 0.30282. The 48x27 variant reduces total frame GPU time 22.68% relative to the previous experimental profile, not relative to 0.7.0. Fast resolve at fixed grid is almost neutral overall. Source: [workflow 48817333277](https://github.com/cgz12345/larp-nomesh-patch/actions/runs/48817333277). The experimental launcher now uses 48x27; normal settings are unchanged. The next trials use 8 or 6 stratified disk samples instead of 12 for depth AO (`LARP_AMBIENT_AO_TAPS`, default 12). A reduced tap count is not enabled until measured against the full quality gate.
