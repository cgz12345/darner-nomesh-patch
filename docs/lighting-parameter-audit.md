# Non-RT lighting parameter audit

The replacement GI is an estimate from visible screen radiance, not a physically equivalent implementation of the title's ray-traced GI. There is no game capture with identical scene, camera, exposure and RT on/off available for numerical calibration here.

| Setting | Automatic non-RT value | Assessment |
| --- | --- | --- |
| Diffuse estimate | 0.72 | Empirical radiance multiplier; retain pending calibrated comparison. |
| Room hold | 0.45 | Mixes the slow room mean into the spatial estimate, reducing camera-driven light loss; can retain stale illumination. |
| Diffuse floor | 0.15 cap, 0.01 minimum before AO | Heuristic black-room fallback, not guaranteed stock exposure. The luminance response is flat below 0.04, proportional from 0.04 to 0.6, and capped above 0.6. Set `LARP_AMBIENT_FLOOR=0` for a no-floor comparison. |
| Alpha volume light | 0.5 | Empirical cap on transparent-surface light; may affect foliage and particles. |
| Air | 1.0 | No arbitrary extra multiplier; separate near-room cap limits haze. |
| Reflections | 0.75,0.0 | Screen-space fallback, with no additional retained sky fraction by default. The launcher previously forced 0.75,0.12 even when the user explicitly set a different value. Removed that override. |

The floor's local open factor remains bounded by the AO path (0.55 to 1 in normal operation). Invalid room RGB and luminance, and invalid AO openness, are now sanitized before they participate in the diffuse estimate and floor. The zero-floor setting remains zero. Valid nonnegative inputs retain their previous behavior. Shader-specific `LARP_PS_COLOR_SCALE` is opt-in and already included in the translation cache key. It must not be enabled globally to compensate for missing GI.

For a game-side comparison, use fixed camera poses, native TAA, no frame generation, identical exposure and identical weather/time; sample dark rooms, open doors, daylight, nighttime, water, foliage, and the phone UI. Compare the native DXR path when available against non-RT with default parameters, floor disabled, and explicit hold disabled in separate runs. Record linear HDR luminance percentiles before tone mapping, along with clipped pixels and exposure over time. Tune individual parameters only against these measurements rather than replacing one arbitrary multiplier with another.

## Repeatable paired calibration

`tools/calibrate-lighting.py` ranks actual captures rather than inventing a new default. It supports SDR RGB screenshots (converted from sRGB to display-linear) or explicitly exported linear RGB NumPy arrays. Do not mix formats. Native game images, capture files, saves and caches must stay local and must not be committed.

Use one DXR 1.1 GPU (for example an RTX 3060) with the same binary, same save/time/weather, resolution, native TAA, no frame generation, stable exposure and identical camera poses. The launcher no longer sets `LARP_RT_MISS` unconditionally: `0` on a capable card uses the title's ray-query path, while `1` disables both queries and the RT builder, enabling the genuine non-RT fallback. Unset keeps the hardware-dependent behavior. Verify the startup logs and that the reference has working ray tracing. A LARP DXR capture is a closer target than the synthetic room but is not necessarily identical to the original console; an aligned original console capture can be used as the reference instead.

Install dependencies with `python -m pip install numpy pillow`. Run from the checkout:

```powershell
New-Item -ItemType Directory -Force .\lighting-calibration | Out-Null
python tools/calibrate-lighting.py plan lighting-calibration/manifest.json --quick
python tools/calibrate-lighting.py environment lighting-calibration/manifest.json reference
python tools/calibrate-lighting.py environment lighting-calibration/manifest.json baseline
```

The environment command prints PowerShell assignments for the indicated profile; apply them in the shell launching the game. Use independent caches for RT and non-RT. The quick plan tests the current defaults and six alternatives (diffuse, room hold, floor); the full plan also evaluates alpha, air and reflections. Capture the listed scenes and matched frame sequences to the paths in the manifest. The diagnostics build (`cargo build --release -p larp --features diagnostics`) supports `LARP_CAPTURE=<local folder>` and F7 for a frame capture; ordinary lossless SDR screenshots also work. Mask moving HUD, dynamic NPCs and non-matching regions when necessary using the optional white-included grayscale mask field. Keep a final independent validation set for any repeated search. Actual game-side exposure should be matched or the resulting brightness tuning may be misleading. SDR screenshots can only rank perceived output; prefer linear HDR captures for numerical photometric calibration.

```powershell
python tools/calibrate-lighting.py fit lighting-calibration/manifest.json --output lighting-calibration/result.json
```

The score includes log-luminance, chromaticity, spatial gradients and frame-to-frame differences, weighting each scene equally. Selection uses training scenes only; a candidate must improve held-out scenes relative to baseline without materially regressing any scene. It outputs the ranked scores, per-scene error components and recommended environment. To refine the search, generate a new manifest with `--center <previous-result.json>` in a separate folder. Each search evaluates only captured profiles; there is no guarantee of a global optimum. Use actual paired game reference images for final photometric calibration. A conservative minimum-floor adjustment is separately validated by the synthetic physics fixture below; it remains unverified in the game.

Verification: the synthetic calibration unit tests recover a known injected optimum, reject a candidate that regresses on validation scenes, reject invalid image pairs, and detect temporal instability. These verify calibration logic, not any game lighting factor.

## Independent physics fixture (no game assets)

`tools/lighting-physics-fixture.py` performs independent cosine-weighted hemisphere ray tracing of original analytic scenes, with shadow-tested Lambertian surfaces and point lights. It reconstructs the diffuse estimate's KEEP, PLACE, GATHER, RAISE, depth AO and slow room-mean equations on the CPU. The production sizes are 64x36 radiance cells and 160x90 directional probes; the comparison images are 96x54 and the reference uses 192 samples/pixel. This is a one-bounce surrogate, not the console renderer: the direct radiance input, sky-only leftover, camera cut, exposure, geometry and materials are synthetic; the outgoing radiance lacks real-game feedback and the other passes (specular, volumetric alpha, air/GI) are not calibrated here.

The broad grid search tested 1,760 profiles (22 levels x 10 holds x 8 floor caps). The unconstrained static/temporal mean optimum `0.90,0.10,0.005` worsened occluded and daylight views; it was rejected. The focused sweep retained `0.72,0.45,0.15` and tested the minimum floor alone. A 0.01 minimum improved the training and validation mean scores by 13.6% and 15.0%, respectively, and none of the ten view scores worsened. Temporal test means were 0.912 -> 0.869 (training) and 1.139 -> 1.139 (validation), with samples at 1, 4, 15, 30 and 60 frames after camera cuts. An independent second test at 256 samples/pixel held the chosen coefficients fixed on four additional views: a completely unlit room, two open/shaded street views, and a colored interior. All four passed the no-regression check. The unlit room's fake luminance was halved from 0.01909 to 0.00954, the outdoor scores were unchanged, and the colored room error improved from 0.81221 to 0.76877.

Only the minimum floor changes in production (0.02 -> 0.01); the 0.15 cap, proportional factor 0.25, 0.72 diffuse share and 0.45 hold are unchanged. It preserves the safety-floor mechanism rather than disabling it. This is synthetic evidence supporting a conservative improvement, not proof of original-game photometric equivalence.

```sh
OPENBLAS_NUM_THREADS=1 OMP_NUM_THREADS=1 python tools/lighting-physics-fixture.py --output lighting-calibration/physics --samples 192 --full-grid --focused
OPENBLAS_NUM_THREADS=1 OMP_NUM_THREADS=1 python tools/lighting-physics-fixture.py --output lighting-calibration/physics --samples 256 --full-grid --candidate 0.72 0.45 0.15 0.01
```

The minimum-floor change does not directly write a phone texture, an emissive material, or global exposure. At room luminance >= 0.08 the old and new floor equations agree exactly; below that threshold the floor can decrease, and the indirect-light cap derived from it can also decrease. An in-world phone material using diffuse light may therefore still be affected indirectly in dim scenes. The synthetic fixture does not simulate the title's phone shader or exposure. Preserve the existing targeted phone diagnostics; do not claim this as a phone fix or guarantee that no phone-specific regression exists.
