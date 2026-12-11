# v0.6.1 stability follow-up (development branch)

## Findings and changes

- #31 (GTX 1070): the attached log records a first-chance NVIDIA driver compiler exception several minutes before DEVICE_HUNG. VRAM was not exhausted at the last sample. This does not establish that the compiler exception caused the final crash. Fatal cached PSO creation failures (device removal, hang, reset, internal driver failure, out-of-memory or cancellation) now return the original error rather than retrying a full compile and treating the entry as damaged. On NVIDIA mesh-emulated hosts, automatic in-play compilation is limited to eight workers; menu warmup and explicit thread overrides retain their existing policy.
- #18/#12: the depthless reflection and air-light fallback previously selected one nearest probe per texel; four clamped bilinear samples replace that selection, reject non-finite probe values and preserve the room fallback. Invalid depth is treated as distant depth. This removes a source of grid discontinuities, not a guarantee that all phone, shadow or reflection artifacts are fixed.
- #18: invalid FSR/DittoSR dispatch dimensions and non-finite jitter/motion scales are intercepted before entering the runtime. The existing temporal history is invalidated and the frame-generation input is marked missing; missing contexts/runtime APIs also invalidate pending FG input. A legacy zero output-size pair is still passed through. Previous changes already suspend interpolation at low base FPS and reset history across transitions.
- #34/#35: the bounded prestream reserve, memory-pressure maintenance and cache reclamation are retained; the logs show pressure but cannot establish a leak or prove that it is resolved.
- #36: fixed-Wave64 GPU compatibility is implemented in the preceding commit. Radeon VII/Vega gameplay still needs independent confirmation.

## Validation

The CPU lighting fixture exercises interpolation continuity, edge clamping and invalid probes. Windows regression additionally runs the cached pipeline fatal-error test, FSR history tests, shader tests, ambient HLSL compilation, and existing D3D12 debug-layer tests. Thread limits and runtime guards are conservative defaults; no experimental user-facing option has been enabled.

Required real-game comparisons: GTX 1070/1080 long sessions, RX 5600/5700 XT mission prestream, Radeon VII loading screen, phone indoors/outdoors, collision scenes, and FSR/DittoSR with frame generation off/on. Compare base FPS, 1% lows, frame time, VRAM/system commit, and device-removal diagnostics against v0.6.1.
