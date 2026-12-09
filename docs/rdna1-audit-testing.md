# RDNA1 stability audit — experimental branch

Base: repository commit `9d3f5f4dd7e2a6c2440b1ee9f533a2bf6ddbaf83`, upstream LARP `038c34ec15f6b2d7be508ca55ac2107bce38ffdd`. This is an experimental source branch, not a release. The underlying RDNA1 hang is not yet proven fixed.

## Default correctness changes

- Parse PSV0 using its runtime-info input count and actual signature-record stride/field offsets. Resolve the semantic across both vertex and primitive output namespaces before falling back to an unambiguous packed row. Reject absent or incomplete SV_Position instead of writing a fake zero position.
- Load packed indices and integer attributes as integer DXIL raw loads; reject an entire primitive when any of its three indices is outside the vertex record range.
- Bound group counts by the actual slot allocation (including zero capacity), avoid narrowing before checking indirect arguments, reject misaligned argument/count addresses, and exclude image-writing/root-UAV stages from reordered batching.
- Order the compact PREP phase before indirect-source reads, and saturate the compact index count as well as its writes to avoid out-of-bounds indexed draws.
- Add DRED PREP/CS/draw markers for the immediate path.

## Optional isolation switches (all off unless set)

| Variable | Meaning |
|---|---|
| `LARP_MESH_EMU_VALIDATE_VS=1` | Run the installed dxil.dll validator on a copy of each generated unpack VS before PSO creation; log exceptions and periodic counts; do not change the shader used by the game. |
| `LARP_MESH_EMU_CLEAR=1` | Initialize each vertex/primitive attribute record in the mesh CS, including a finite off-screen default position; may reduce performance. |
| `LARP_MESH_EMU_GUARD_POS=1` | Reject a whole triangle when any corner position contains a NaN or infinity; may reduce performance. |
| `LARP_MESH_EMU_HEAP_FIRST_LANE=1` | Extend first-lane scalarization of uniform dynamic heap handles to emulated mesh CS only. |
| `LARP_HEAP_NONUNIFORM=3e28ebd6128bd351,3e7c51f5a390d0f0` | Explicitly mark dynamic heap handles nonuniform in the listed compute/mesh shaders; diagnostic only. `1` selects only 3e28ebd6128bd351. |
| `LARP_MESH_EMU_COHERENT_VIEWS=1` | Apply existing barrier-based globally coherent UAV policy to emulated mesh CS as well (requires coherence enabled via AMD detection or `LARP_COHERENT_VIEWS=1`). |
| `LARP_MESH_EMU_GROUP_CAP=256` | Limit groups per output slot; direct dispatches split, indirect dispatches can be truncated, so this is diagnostic, not a correctness/performance recommendation. |
| `LARP_MESH_EMU_SKIP_DRAW=1` | Execute emulated mesh compute work but skip the corresponding graphics draws on both paths. Image will be incomplete and later title workloads may differ. |

Shader translation switches are included in the shader-cache fingerprint. Do not combine the first-lane and nonuniform tests initially. Close/restart the title between runs.

## Local Windows regression plan

```powershell
git fetch origin rdna1-mesh-stability-audit
git worktree add --detach ../larp-rdna1-audit origin/rdna1-mesh-stability-audit
cd ../larp-rdna1-audit/larp
cargo test -p larp-shader --lib
$env:LARP_D3D12_DEBUG = '1'
$env:LARP_D3D12_GBV = '1'
cargo test --release -p larp-gpu --lib v100_mesh_emu_full_e2e_test -- --nocapture
cargo test --release -p larp-gpu --lib mesh_group_cap_never_exceeds_allocation
cargo test --release -p larp-gpu --lib ambient::tests
cargo test --release -p larp-gpu --lib sparse_tile_mappings
cargo build --release -p larp
```

On V100, compare with the base in a distinct shader/pipeline cache; run in-world with default options, then batch=0 and compact=1 separately (GBV for targeted regressions, not normal FPS measurements). Enable `LARP_MESH_EMU_VALIDATE_VS=1` with a valid SDK dxil.dll and collect any generated VS errors with shader pair names. Repeat offline corpus translation/validation under the existing AMD-forced settings. Record compiler/validator failures, image correctness, FPS, and DRED/debug errors. Do not publish a binary just because compilation succeeds.

On physical RX 5600 XT/5700 XT (gfx1010), reproduce the same scene/driver/settings on base and branch, then test one variable at a time: VS validation, clear, position guard, mesh first-lane, hash-specific nonuniform, coherent views, batch=0, compact=1, group cap 256, skip draw. Use DRED/debug layer and compare hang time, last completed breadcrumb, shader pair, and page-fault VA. A skip-draw run is a coarse CS-vs-raster discriminator, not a fix. On 6 GB use stream budget 3000, not oversized mesh-slot allocations.

The existing corpus results do not validate generated unpack VS or gfx1010 driver codegen; ring reuse across queues and indirect-source state remain suspects. Wave-size/rounding and broad discard edits were not changed without evidence. Do not change TDR or suppress shader hashes to claim the root cause has been solved. Keep game binaries and shader dumps local.

## Verification performed in the cloud

Source diff review and patch round-trip against a clean checkout of upstream `038c34ec15f6b2d7be508ca55ac2107bce38ffdd`. This environment lacks the Rust/MSVC toolchain and a D3D12 GPU; Rust compilation and GPU execution are pending local verification.
