# Non-RT lighting parameter audit

The replacement GI is an estimate from visible screen radiance, not a physically equivalent implementation of the title's ray-traced GI. There is no game capture with identical scene, camera, exposure and RT on/off available for numerical calibration here.

| Setting | Automatic non-RT value | Assessment |
| --- | --- | --- |
| Diffuse estimate | 0.72 | Empirical radiance multiplier; retain pending calibrated comparison. |
| Room hold | 0.45 | Mixes the slow room mean into the spatial estimate, reducing camera-driven light loss; can retain stale illumination. |
| Diffuse floor | 0.15 cap, 0.02 minimum before AO | Heuristic black-room fallback, not guaranteed stock exposure. The luminance response is flat below 0.08, proportional from 0.08 to 0.6, and capped above 0.6. Set `LARP_AMBIENT_FLOOR=0` for a no-floor comparison. |
| Alpha volume light | 0.5 | Empirical cap on transparent-surface light; may affect foliage and particles. |
| Air | 1.0 | No arbitrary extra multiplier; separate near-room cap limits haze. |
| Reflections | 0.75,0.0 | Screen-space fallback, with no additional retained sky fraction by default. The launcher previously forced 0.75,0.12 even when the user explicitly set a different value. Removed that override. |

The floor's local open factor remains bounded by the AO path (0.55 to 1 in normal operation). Invalid room RGB and luminance, and invalid AO openness, are now sanitized before they participate in the diffuse estimate and floor. The zero-floor setting remains zero. Valid nonnegative inputs retain their previous behavior. Shader-specific `LARP_PS_COLOR_SCALE` is opt-in and already included in the translation cache key. It must not be enabled globally to compensate for missing GI.

For a game-side comparison, use fixed camera poses, native TAA, no frame generation, identical exposure and identical weather/time; sample dark rooms, open doors, daylight, nighttime, water, foliage, and the phone UI. Compare the native DXR path when available against non-RT with default parameters, floor disabled, and explicit hold disabled in separate runs. Record linear HDR luminance percentiles before tone mapping, along with clipped pixels and exposure over time. Tune individual parameters only against these measurements rather than replacing one arbitrary multiplier with another.
