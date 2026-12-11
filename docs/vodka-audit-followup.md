# Vodka 0.7.1 comparison candidate

The original LARP 0.7.1 remains on v071-crash-fixes; Vodka is built from a separately materialized, pinned upstream tree. Neither candidate is a stable release.

## Integration decisions

- Restore the tested original LARP host adapter selection and automatic Mesh/barycentrics/no-DXR shader policy. Preserve the native path on capable hardware; explicit adapter name/index selection cannot silently fall back.
- Reconnect legacy barrier selection and central recording. The legacy route excludes true compute-typed queues, coalesced upload batches and folded barrier batches; modern enhanced barriers retain the Vodka fast path. Legacy clamp scratch resources now transition through the existing per-list buffer tracker.
- Publish shared Mesh/Ambient fences under the existing submission lock; reset list reuse flags. Restore Vodka's side-effect-free list lookup. Actual commands and writes retain their original work and indirect-epoch annotations.
- Restore the exact previous AVX2 changed-run scanner, with scalar fallback and differential tests. Share the effective translation-policy hash between shader cache and warm manifest, including Wave64 and compatibility decisions.
- Import original 0.7.1's optional compact PSO fallback, ring-slot-first memory reduction and XeSS consecutive-frame failure recovery. Keep Vodka's own async convolution backend, with the same narrowly scoped dry fallback for unsupported mono block sizes or explicit opt-out.
- Restore byte-verified record-set guard metadata and its original opt-in gate; remove incomplete, unused recommendation CLI from this pinned frontend rather than add fake definitions. Preserve native launch settings.
- Numeric 3 is ambiguous with original LARP's DittoSR/MVFG selections; reject it for backend choices and use named settings (xess, fsr, dlss). Legacy SR number 4 maps to xess. Use separate data/cache/config folders with each test executable.
- Native Windows workflow creates a non-published test artifact with pinned publisher runtime downloads and verifies the executable/ZIP integrity. SDK support on actual GPUs still requires testing.

## Verification

- 22 portable tests pass on the exact rematerialized tree, including 5720 AVX2 differential inputs, automatic capability modes, ring retry order, XeSS recovery policy and prior copy/layout/descriptor regressions.
- Windows target GPU/HLE and diagnostics test code checked locally; this is Rust type checking with local native C/C++ shims bypassed, not a Windows executable or GPU test. Native CI compiles the complete app and runs a targeted WARP barrier regression before building the candidate.
- Re-materialization of the pinned upstream plus all manual patches was byte-identical to the working source tree.
- A geometry-preserving solution for indirect Mesh counts exceeding allocation capacity remains open. Do not score missing geometry as a performance gain. The optional record guard is not automatically enabled. Long-session game, device removal and physical GPU correctness remain to be validated.

## Comparison

Use two freshly extracted package folders. Copy a known-good save into each data directory independently. Use the same console model, resolution, graphics settings, streaming budget, GPU clocks, and upscaler name. Start with frame generation off and shadow skipping off. Compare warm-cache runs, base FPS, 1% low, P95/P99 frame time, VRAM pressure and crashes; test FG separately. Do not reuse shader or PSO caches between builds. For the two variants' shared baseline use FSR or off; XeSS FG is not supplied by the original branch.
