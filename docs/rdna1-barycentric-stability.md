# RDNA1 barycentric stability follow-up (local experiment)

This is not a published build. Based on the preceding fast/performance experiment at b37b977.

## Issue #13 evidence

- [Failing DRED run](https://github.com/cgz12345/larp-nomesh-patch/issues/13#issuecomment-7582039237): exact barycentrics enabled, WC-heap mirror mode 1 enabled, device hung (0x887A0006). The unfinished command list stopped at ExecuteIndirect (op 5), 57/363 breadcrumbs. No nonzero page-fault address was reported. The original report did not identify its command list or shader.
- [Successful run](https://github.com/cgz12345/larp-nomesh-patch/issues/13#issuecomment-7582973462): exact barycentrics disabled, WC-heap mirror disabled. The tester reported a stable 20 FPS in prison with no crashes. Representative frames in that scene took 46–50 ms with approximately 0.1 ms of copying back per frame and 99% estimated GPU utilization.

Two variables changed. It is not established that barycentric emulation alone caused the hang, nor that mode 0 fixes all earlier RDNA1 ownership and stability errors. Mode 1 was introduced as a conservative workaround that removed some ownership warnings but had not solved the hang. The local candidate returns to mode 0 by default, retaining mode 1 and all as explicit diagnostics. The selected policy is logged once.

## Source changes

- Reuse the original constant pixel attribute for provoking vertex zero, consistent with Carl's barycentric fallback, instead of duplicating it in a fourth signature row. Extra corner attributes are keyed by semantic, index, component type, column and width; repeat loads reuse the same entry.
- Correct GS semantic linking when producer and consumer pack a matching attribute at different columns. Preserve rasterizer system outputs (including complete position and unread clip/cull distance). Reject overlaps or register overflow rather than submitting malformed exact-emulation stages.
- Apply the same register layout checks to the exact mesh unpack path.
- On device removal, include queued in-flight command lists as well as the caller's lists when matching DRED command-list identities. Snapshot metadata under nonblocking locks, and do not pair marker texts if counts disagree. Include indirect operation type and split-part information. This only improves diagnostics; it does not itself repair the GPU hang.

No new runtime flag. The original approximate path remains available. Exact emulation remains opt-in.

## Controlled retest

Use the same GPU, driver, save, scene, resolution, stream budget, frame-generation state (off initially) and matching cache state. Start a new process for each case; do not change resource ownership while running.

| Case | LARP_WCHEAP_MIRROR | LARP_EMULATE_BARYCENTRICS |
|---|---|---|
| Baseline | 0 | unset |
| Primary test | 0 | 1 |
| Mirror-only comparison | 1 | unset |
| Combined, only if needed | 1 | 1 |

For the primary test use `Launch-LARP-NoMesh.ps1 -DebugDred` (or set LARP_D3D12_DRED=1 and LARP_D3D12_DEBUG=1). If the hang returns, the new diagnostics should identify the command-list metadata and, when available, the matching program. Compare skin, hair, UI/phone, shadows, clipping, and missing geometry. For FPS/VRAM comparison rerun without the debug layer or DRED. Keep the mirror enabled as an explicit option for users who find it necessary for stability.

A successful CPU test or Windows-target Rust type check does not establish that the RX 5700 XT runs the new generated shaders. Require actual DXIL validation and physical game A/B runs before calling this fixed or publishing stable.

## Patch sequence

Apply the base compatibility patch, the barycentrics experimental patch, the fast/performance experimental patch, and finally `patches/larp-nomesh-barycentrics-stability-experimental.patch` from the pinned upstream repository. Every patch is incremental.

## Local verification

Shader tests: 86 passed (4 ignored benchmarks); core: 33 passed; game: 53 passed; extracted production CPU regression harness: 16 passed, including marker mismatch and explicit mirror policy. Total: 188 passed. Windows-target Rust type checks of GPU tests (default and diagnostics) passed with the D3D12MA native C++ build temporarily omitted and BLAKE3 pure enabled, then the original build script restored. Windows-target shader tests also type checked. The generated GS and unpack VS tests now use DXIL validation on Windows when the validator is available. Actual native linking, DXIL validation, D3D12 GPU execution and game A/B remain unverified here.

The four patches applied sequentially to pinned upstream f2d29fea48a920b608c2e750d25ebfe06e0288c2; all 19 files touched by the experimental patches matched the vendored source byte-for-byte. CI and package staging now include the complete patch sequence.
