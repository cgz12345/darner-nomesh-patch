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

## Work remaining

- Complete semantic integration of Mesh emulation into Vodka's translated graphics/compute recording, preserving thin-list replay, ordered submission, coalesced sends and native close parking.
- Reconcile shader ABI, shader flags and cache identity; do not reuse legacy cache without verifying translation identity.
- Reconcile resource ownership, descriptor snapshots, legacy barriers, window presentation and input lifetime. GPU capability fallback must not accidentally skip required transitions.
- Retain Vodka's XeSS-SR and XeSS-FG/XeLL paths with the existing NoMesh options mapped separately; validate against Intel XeSS SDK 3.0.2 and its runtime capability requirements.
- NoMesh #44: bound internal FG allocator backlog and reject device-removal fence sentinel; diagnose actual DEVICE_HUNG using breadcrumbs on physical GTX 1080. This safety change is not proof of the root cause.
- Build and run native Windows shader and D3D12 regressions, then real-game ABBA against 0.7.0 on V100 and Pascal/RDNA1. Keep the complete optimized path separate until it passes.

Source reference: https://github.com/skuza-oss/vodka/tree/8c65543e1b02bdb7c3c84e28a6f285f5685c7121
