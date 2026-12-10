# Experimental mesh vertex fast path

Based on Carl Llewellyn's GPL-3.0 LARP fork: [compiler prototype](https://github.com/Carl-Llewellyn/larp/commit/78956db), [indexed variant](https://github.com/Carl-Llewellyn/larp/commit/1d60aae). The original NoMesh compute/unpack path remains the default.

- The compute shader writes packed primitive records and native index triples; vertex exports are recomputed in a vertex shader instead of written to the intermediate UAV.
- Indexed draws reuse vertices when the pixel signature permits. Per-primitive/corner weights require the corner-based variant; cross-corner attributes use the existing fallback.
- Shared memory, wave communication not proven local, side effects, resource interface changes, unavailable DXIL validation, and rejected root signatures or PSOs prevent selection. AMD, Wine, debug record clearing or enabled whole-triangle position guards, counted indirect draws, multi-record indirect draws and insufficient index capacity retain the baseline path.
- Uses output and compact buffers, bounds dispatches against both allocations, and transitions both resources explicitly. Single-record indirect preparation writes both compatible draw-argument layouts with a zero final word; fast selection cannot shrink the baseline group capacity.
- The experimental path also does not perform the baseline whole-triangle nonfinite-position guard; AMD remains excluded. The experimental paths are not batched. Recomputed vertex work and additional synchronization may offset bandwidth savings.

## Local validation

The shader unit suite passed on Linux; Windows-target Rust type checking is possible with the D3D12MA C++ build temporarily omitted and BLAKE3's pure feature. Neither verifies Windows linking, DXIL signing on a real driver, GPU output, nor performance.

## Windows A/B test

Use identical game scene, stream budget and settings, the D3D12 debug layer, GPU-based validation, and DRED; measure frame times, GPU time, selected pipeline count, and visual differences.

```powershell
$env:LARP_MESH_FAST = '0'
# Run the existing launcher and record baseline.
$env:LARP_MESH_FAST = '1'
# Repeat; search the log for "mesh fast pipeline accepted" and "mesh fast direct executed" or "mesh fast indirect executed".
Remove-Item Env:LARP_MESH_FAST
```

Keep the opt-in until GPU validation, image comparison and measured performance show the selected path is safe and beneficial. Promote automatic selection only after those gates; otherwise remove the experiment.

See [cross-project audit and switch regression matrix](nomesh-cross-project-audit.md) for the complete source audit, measured CPU microbenchmark, scratch-pool sizing, and Windows release gates.
