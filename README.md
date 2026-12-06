# darner-nomesh-patch

Clean compatibility patch for [TrustNo1/Darner](https://git.gtahub.st/TrustNo1/Darner) targeting SM 6.6 GPUs **without hardware Mesh Shaders, SV_Barycentrics, or full typed UAV store format support**:

- **NVIDIA Volta** (Tesla V100 / Titan V, `sm_70`)
- **NVIDIA Pascal** (GTX 10xx, `sm_61`)
- **AMD RDNA 1** (RX 5000 series)

## Upstream Bases

| Patch File | Upstream Repository | Base Commit |
| --- | --- | --- |
| `patches/darner-nomesh-compat.patch` | `https://git.gtahub.st/TrustNo1/Darner.git` | `c8258f95569c10fe75b5bfb785d3865b5deeefd9` (2026-12-05) |
| `patches/larp-nomesh-compat.patch` | `https://git.gtahub.st/gamingwithhomie69/larp.git` | `e56227812e98f73aa9b3ebd82571d88b85e88971` (2026-12-06) |

## What This Patch Does

1. **Compute-Based Mesh Shader Emulation (`cs_6_6` + Generated Unpack `vs_6_6`)**
   - Translates console `HwStage::Ms` shaders into SM 6.6 compute shaders (`cs_6_6`) with wave-aligned threadgroups (`ms.threads.next_multiple_of(wave)`), preserving full wave64 lane indexing (`console_lane`), `find_exit_caps`, `hoist_lds_inits`, and `lds_bounds`.
   - Packs primitive indices, per-vertex attributes (`OSG1`), and per-primitive attributes (`PSG1`) into a fixed-stride per-group slice of a raw UAV buffer (`u0, space 3`).
   - Synthesizes a matching unpack vertex shader (`vs_6_6`) at pipeline creation time that reads the buffer via `t0, space 3`, culls bit-31 primitives via quiet `NaN` on `SV_Position`, and matches the pixel shader's exact input signature.
   - Supports both direct `DispatchMesh` (chunked to fit intermediate buffer) and indirect `ExecuteIndirect` mesh draws via a GPU-side `PREP_SOURCE` compute pass + `slot_map` (`t0, space 3`).
   - Preserves all upstream root signature slots (`SLOT_FAULTS`, `SLOT_SAMPLED`, `SLOT_MEET`, `SLOT_PAIR_MISSES`, `SLOT_STRIDES`, `SLOT_TABLE_STRIDES`, `SLOT_VIEW_ADDRESSES`, `SLOT_MEMORY`, `SLOT_TLAS_BASE..=SLOT_TLAS_MAX`), `DARNER_ROOT_ARG_SKIP` tracking, render-target/depth state sync, and `finish_depth_writes`.
   - Auto-enables whenever the host GPU lacks `D3D12_MESH_SHADER_TIER` or SM 6.6 (or when `DARNER_MESH_EMULATION=1` is set).

2. **No-Barycentrics Fallback**
   - Queries `D3D12_FEATURE_D3D12_OPTIONS3::BarycentricsSupported` at host startup.
   - Automatically enables `DARNER_NO_BARYCENTRICS=1` on unsupported GPUs so translated pixel shaders never emit `SV_Barycentrics` / `attributeAtVertex` DXIL ops.

3. **Typed UAV Store Format Guard**
   - Queries `D3D12_FEATURE_FORMAT_SUPPORT` (`D3D12_FORMAT_SUPPORT2_UAV_TYPED_STORE`) with an atomic per-format cache before calling `CreateUnorderedAccessView` on textures, preventing device removal on older GPUs.

4. **Shader Cache & CLI Integration**
   - Bumps shader cache format (`FORMAT = 2`, `MAGIC = "VSH2"`) to serialize `MeshEmu` metadata and includes emulation flags in `translation_fingerprint()`.
   - Adds `DARNER_MESH_EMULATION`, `DARNER_NO_BARYCENTRICS`, `DARNER_SKIP_SHADOW_MESH`, and `DARNER_MESH_EMU_MB` to `play.rs`'s `KEPT` whitelist.

## Environment Variables

| Variable | Default | Description |
| --- | --- | --- |
| `DARNER_MESH_EMULATION` | Auto | Force compute-based mesh shader emulation (`1`) even on mesh-capable GPUs |
| `DARNER_NO_BARYCENTRICS` | Auto | Force disabling `SV_Barycentrics` / `attributeAtVertex` emission (`1`) |
| `DARNER_SKIP_SHADOW_MESH` | `0` | Optional perf toggle (`1`): skip emulated mesh passes into square depth-only shadow cascades |
| `DARNER_MESH_EMU_MB` | `128` | Intermediate vertex/primitive buffer size in MiB (`8`–`1024`, falls back 128 → 64 → 32 MiB) |

## Quick Start

```powershell
# Clone upstream Darner and apply this patch
.\apply.ps1 -DarnerDir "D:\path\to\darner"

# Build release binary
Set-Location "D:\path\to\darner"
cargo build --release -p darner
```

## License

GPL-3.0-or-later (matching upstream Darner).
