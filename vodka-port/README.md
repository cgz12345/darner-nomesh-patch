# Vodka-based NoMesh integration (work in progress)

This is a source migration checkpoint, not a runnable release or a claim of higher gameplay FPS. The old LARP-based development branch is retained separately. The target is a complete Vodka 0.5.5-based runtime with NoMesh compatibility, rather than transplanting isolated Vodka optimizations into the old runtime.

The pinned base is skuza-oss/vodka commit `8c65543e1b02bdb7c3c84e28a6f285f5685c7121` (GPL-3.0-or-later). The materializer checks the pinned revision, reverses the NoMesh patch series to reconstruct the common base, applies clean source merges and retains Vodka in unresolved overlapping hunks. It writes a file-by-file ledger. `adapt-source.patch` then adapts the backing-list bridge, native Close lifecycle, shader registration, direct and indirect Mesh emulation dispatch, alternate PSO/root bindings, and frame-generation fence protection. The ledger intentionally remains unresolved for files with only partial manual fixes.

```powershell
git clone https://github.com/skuza-oss/vodka.git vodka-base
git -C vodka-base checkout --detach 8c65543e1b02bdb7c3c84e28a6f285f5685c7121
python tools/prepare-vodka-port.py --vodka vodka-base --out vodka-integration --ledger migration.json
```

No new generated title shader replacements, runtimes, game files or game caches are distributed by the migration overlay. The legacy `larp/` and `patches/` remain the source of the compatibility changes; the generated `vodka-integration/` is the target. Neither the old package builder nor a release workflow may build or advertise the unresolved target.

## Second integration checkpoint

- Reattached direct and indirect Mesh emulation to Vodka's GPU work/indirect epoch tracking. Reconciled alternate compute/graphics root and pipeline state lifetimes without replacing Vodka's native binding path.
- XeSS-FG now rejects invalid depth/vector extents, nonfinite jitter or velocity scaling, and missing/invalid camera matrices instead of generating with synthetic identity transforms. It pauses interpolation until valid input returns, with history reset.
- Restored capability query helpers and cached AMD vendor identification; legacy barrier recording and device selection are still unresolved.
- The diagnostics workflow preserves checked-in line endings on Windows. It reports unresolved compiler errors and does not produce a release.

## Third integration checkpoint

- Restored shader emission metadata for emulated Mesh, fixed logical wave32-on-wave64 dispatch, and retained Vodka native exact mesh only on the native path. Regenerated cache identity for capability flags and translator switches.
- Reconciled shader optimisation conflicts using Vodka's pass numbering and alias-aware merge. Restored safe trailing raw-load narrowing after DCE, then reused reads only through the existing memory-aware optimiser. The legacy opt-in PHI_FACTS and LOCAL_REUSE implementations are deferred, not silently mapped to Vodka's colliding switch bits. Their tests remain in the legacy source tree.
- Normalised SDK source and patch line endings before strict patch matching (no fuzz). Compiled all four FSR3 pass shaders using Linux DXC with pinned, hash-checked SDK files.
- Windows-target shader crate type checked with Rust 1.98.1 and pure BLAKE3. CPU-side shader suite: 203 passed, 0 failed, 7 ignored; Windows DXIL validation and D3D12 execution not performed.
- The GPU Rust crate still has many unresolved API/ownership conflicts; native C++ build/link and gameplay remain unverified. Do not publish this checkpoint as a release.

## Fourth integration checkpoint

- Reconciled the GPU crate with Vodka's descriptor generation/retirement tracking, pooled buffer heap allocation and copy-span planner. Preserved staged/direct alias-copy plan validation, mesh PSO cache scope, legacy buffer state finish/reset, and root signature flags.
- Restored streaming pressure snapshots and telemetry, allocator reclamation, HDR tuning, resolution validation for FSR and DLSS, and DLSS-FG reset handling. FSR-FG uses the pinned Vodka implementation while the incomplete legacy car/edge mask integration is deferred.
- The Windows-target GPU Rust crate and its test code now type-check (135 initial errors to zero). This is a Rust-only cross-check: the native C++ shim compilation was bypassed locally, and no Windows GPU test was executed. The committed build script remains intact.
- Remaining legacy features and conflict ledger still need semantic review and real-game validation; this is not a release.

## Fifth integration checkpoint

- The GPU crate and test source also type-check with diagnostics enabled on the Windows target. Adapted the readback diagnostic regression to Vodka's shared submission-tail lifecycle and fixed a diagnostic-only borrow conflict.
- Windows CI now fetches the hash-checked FidelityFX source prerequisites before the application check, and separately checks GPU diagnostic tests. Full local workspace check could not start because the offline Cargo cache lacks dependencies and crates.io is not reachable. Await native Windows CI results; no graphics hardware test ran.

## Sixth integration checkpoint

- Fixed materialization inside another Git worktree: Git had silently ignored manual patches in a nested untracked directory. Apply in an isolated temporary Git context, verify reverse application, then remove the temporary repository. Nested reproduction now matches standalone materialization.
- Reconciled the game/HLE Rust frontend settings, preserving Vodka's screen-effects and weather implementation and the NoMesh FOV and HDR controls. Unconnected legacy film grain, lens flares, weather setting and first-run recommendation prompt remain deferred.
- Game and HLE Windows-target Rust checks passed with native C builds bypassed only for local type-checking. Eight CPU resource-management regressions passed (copy spans, write-range indexing and descriptor generation/reuse; extracted standalone harness).
- The next migration incorporates the independent 0.7.1 crash-fixes branch, pinned at `7fd98478ad1c2320ee404cd5dcad9539c7fb68c4`.

## Work remaining

- Complete semantic integration of Mesh emulation into Vodka's translated graphics/compute recording, preserving thin-list replay, ordered submission, coalesced sends and native close parking.
- Reconcile shader ABI, shader flags and cache identity; do not reuse legacy cache without verifying translation identity.
- Reconcile resource ownership, descriptor snapshots, legacy barriers, window presentation and input lifetime. GPU capability fallback must not accidentally skip required transitions.
- Retain Vodka's XeSS-SR and XeSS-FG/XeLL paths with the existing NoMesh options mapped separately; validate against Intel XeSS SDK 3.0.2 and its runtime capability requirements.
- NoMesh #44: bound internal FG allocator backlog and reject device-removal fence sentinel; diagnose actual DEVICE_HUNG using breadcrumbs on physical GTX 1080. This safety change is not proof of the root cause.
- Build and run native Windows shader and D3D12 regressions, then real-game ABBA against 0.7.0 on V100 and Pascal/RDNA1. Keep the complete optimized path separate until it passes.

Source reference: https://github.com/skuza-oss/vodka/tree/8c65543e1b02bdb7c3c84e28a6f285f5685c7121
