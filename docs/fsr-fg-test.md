# FSR 3.1 experimental integration

Based on v0.6.0. Ports the stacked upstream screen-edge, vehicle and low-real-FPS fixes (Forgejo PRs 3968, 3969 and 4131; head f94489c3f630c7c227da0f1ee0385c408844521e, contributors c0ldpiston and P2xe1). Retains NoMesh fence-removal handling, HUD-less shape validation and GPU timing zones. The build fetches SHA-256-pinned FidelityFX SDK files explicitly via larp/tools/fetch-ffx.ps1 and validates BLAKE3 before compiling. No SDK files or compiled binaries are committed.

The fixes are enabled only for matching FSR 3.1 passes, independently of GPU vendor; unrecognized passes use the original runtime. The existing three upstream diagnostic switches can disable each fix. Do not merge to main until Windows build/regression and a low-native-FPS vehicle A/B test pass.

Test with the same save, profile, output resolution and FSR scale, first FG off, then FSR FG 2x, then FG off. Check the bottom edge, vehicle shadow, bumper and road textures. Compare GPU times and RAM/VRAM. Keep saves and use matching cache.

Phone: persistent dark screen even with FSR off is a separate problem. Check the host view heap lines in the regular log; the new capacity warning distinguishes a descriptor-capacity failure from NVIDIA's shader heap memory. When the title slots fit, compare the existing opt-in exact barycentric path (LARP_EMULATE_BARYCENTRICS=1) against defaults; this is not yet a validated phone fix. Do not raise global exposure or force exact barycentrics by default on RDNA1.

Shadow: full shadow meshes are the default. Launch with -ShadowMode 0 to override an existing saved far/keep mode. If shadows still disappear with mode 0, investigate the title's shadow quality, cascade handling and non-RT lighting separately.
