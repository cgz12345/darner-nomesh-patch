# View-dependent lighting and performance test (not a release)

Baseline: v0.7.0. An initial V100 regression report was corrected: native FPS appears similar, not one third lower. No measured gameplay speedup over v0.6.0 has been established.

The screen-space radiance and reflection paths do not contain off-screen objects. A traffic light leaving the view can disappear from the game's native screen-space reflections; a neutral missing-ray fallback cannot recreate its geometry, direction, chromaticity or shadow. Do not claim this build restores off-screen reflections.

The candidate retains a weak, direction-change-triggered neutral luminance floor for continuous nearby camera motion. It decays in wall-clock time and is discarded for translation, invalid camera, discontinuity or long frame gap. It is bounded to 0.04 before the existing light scale, never reuses stale screen pixels, cannot supply a colored highlight, and does not change actual screen-space reflection hits. No new GPU dispatch or full-resolution history texture is added.

The ambient occlusion pass still uses 12 samples at the same golden-angle positions. It rotates precomputed offsets by one sine/cosine pair instead of performing 12 per-pixel angle evaluations and square roots. Pixel rounding can differ at floating-point boundaries. The change must be timed on physical hardware.

Test warm-cache v0.6.0, v0.7.0, and this candidate with FG off, identical SR choice, scale, output resolution and save. Test both a stationary scene and a traffic-light reflection while panning; log native FPS, GPU time and p99 frame time. Enable LARP_CARD_TIMES=1 in a separate profiling run to isolate the ambient diffuse, radiance, volume and reflection timings. Do not compare generated FPS or cold-cache first launches. If this candidate adds haze or fails to improve the visible transition, reject the luminance floor.
