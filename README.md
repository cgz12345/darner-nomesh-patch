# darner-nomesh-patch

Compatibility and performance patch for **[LARP](https://git.gtahub.st/gamingwithhomie69/larp)** (and legacy **[TrustNo1/Darner](https://git.gtahub.st/TrustNo1/Darner)**) enabling D3D12 SM 6.6 GPUs **without hardware Mesh Shaders, `SV_Barycentrics`, hardware Ray Tracing (DXR Tier 1.1), or full typed UAV store format support** to run cleanly and smoothly.

### Target GPUs

- **NVIDIA Volta** — Tesla V100 / Titan V (`sm_70`) *(primary tested & tuned target)*
- **NVIDIA Pascal** — GTX 10xx series (`sm_61`)
- **AMD RDNA 1** — RX 5000 series

---

## Upstream Bases

| Patch File | Upstream Repository | Base Commit | Status |
| --- | --- | --- | --- |
| `patches/larp-nomesh-compat.patch` | `https://git.gtahub.st/gamingwithhomie69/larp.git` | `06c7b8573e2062678a3f8ee3e463ee9abffc2d48` | **Active (recommended)** |
| `patches/darner-nomesh-compat.patch` | `https://git.gtahub.st/TrustNo1/Darner.git` | `c8258f95569c10fe75b5bfb785d3865b5deeefd9` | Legacy |

---

## Key Features & Fixes (`larp-nomesh-compat.patch`)

### 1. Compute-Based Mesh Shader Emulation (`cs_6_6` + Unpack `vs_6_6`)
- **Full `HwStage::Ms` -> `cs_6_6` translation**: Preserves console wave64 lane indexing (`console_lane`), wave-aligned threadgroups, `find_exit_caps`, `hoist_lds_inits`, and `lds_bounds`.
- **Synthesized Unpack `vs_6_6`**: Generated automatically at PSO creation time to read packed vertex (`OSG1`) and primitive (`PSG1`) attributes from a raw SRV/UAV buffer (`u0`/`t0, space 3`), matching the pixel shader's exact input signature.
- **Primitive & Out-of-Bounds Culling**: Properly culls both bit-31 culled primitives and out-of-bounds vertex indices (`>= max_vertices`) in `emit_indices_emu` via quiet `NaN` on `SV_Position`, fixing shadow-map occlusion artifacts.
- **High-Throughput 3-Phase Zero-Alloc Batching**:
  - **64-slot HBM2/VRAM ring buffer** (512 MiB default, `u64` slot tracking) with overlapped `PREP_FAST` barrier scheduling.
  - Zero-allocation `InlineList` / `GfxBindings` and `'static` barrier transitions (eliminates ~70k heap allocations and ~50k COM `AddRef`/`Release` per frame).
  - **Deferred OM/RS state batching** (`Viewports`, `Scissors`, `BlendFactor`, `StencilRef`, `DepthBounds`) and avoidance of spurious flushes on CPU-only `defer_write`/`write_value`/`resolve_queries` and no-op barriers — reducing per-frame WFI flushes from **~1,600 -> ~95–280** (`avg_batch` 8.2 -> 25+).
  - Optional GPU 128-thread `groupshared` primitive stream compaction (`LARP_MESH_EMU_COMPACT=1`, off by default).

### 2. No-Barycentrics Fallback & Perspective UV Fix
- Automatically detects `D3D12_FEATURE_D3D12_OPTIONS3::BarycentricsSupported == FALSE` (or forced via `LARP_NO_BARYCENTRICS=1`) and avoids emitting `SV_Barycentrics` / `attributeAtVertex` DXIL ops.
- Fixes `Eval::Weights` fallback in `larp-shader/src/emit/lower.rs` to use **perspective interpolation (`mode = 2`)** for float inputs instead of flat provoking-vertex `mode = 1`, restoring proper UV interpolation on in-game UI surfaces (such as the in-game phone screen).

### 3. Non-RT Indirect GI & Water Reflection Fallback (`ambient.rs`)
- **Optimized Compute Passes**: Upgraded `gather` to 128-thread (`16x8`, 4 full warps) `groupshared`-tiled reduction with `rcp`/`rsqrt`, and `mean` to 64-thread parallel reduction.
- **Water Reflection Tile Fix (`Role::Miss`)**: Hooks `CS_RayMiss` after both direct `Dispatch` and `ExecuteIndirect`, replacing stale unbuilt-BVH reflection blocks on water with smooth directional specular fallback (`LARP_AMBIENT_SPECULAR`).
- **Stock-Faithful Scene-Adaptive GI Floor**: Scales the non-RT dark-cutscene safety floor proportionally with scene luminance (`room_luma * 0.25`, capped at `LARP_AMBIENT_FLOOR`, default `0.15`, minimum `0.02`), and disables itself (`0.0`) on RT-capable GPUs — preventing pitch-black non-RT interior collapse without overpowering auto-exposure on night skies, night oceans, or emissive phone screens.

### 4. Cascade-Selective Shadow Mesh Skipping
- `LARP_SKIP_SHADOW_MESH=far` (or `keep=N`) inspects the cached depth target dimensions / `Texture2DArray` slice / 2D atlas viewport tile in O(1) time.
- On GTA VI's `1280x5120` 4-cascade vertical sun shadow atlas, `far` (`keep=2`) keeps **Cascades 0 & 1** (characters, vehicles, nearby streets) at 100% quality with zero flicker while skipping **Cascades 2 & 3** (distant shadows), cutting **~41%** of shadow mesh draws (`keep=1` cuts **~65%** while still keeping Cascade 0).

### 5. Typed UAV Store Guard & Shader Cache
- Caches `D3D12_FORMAT_SUPPORT2_UAV_TYPED_STORE` per format before `CreateUnorderedAccessView` to prevent device removal on older architectures.
- Bumps shader cache format (`FORMAT = 2`, `MAGIC = "VSH2"`) to serialize `MeshEmu` metadata and includes emulation flags in `translation_fingerprint()`.

---

## Environment Variables (`LARP`)

| Variable | Default | Description |
| --- | --- | --- |
| `LARP_MESH_EMULATION` | Auto | Force compute-based mesh shader emulation (`1`) |
| `LARP_NO_BARYCENTRICS` | Auto | Disable `SV_Barycentrics` / `attributeAtVertex` emission (`1`) |
| `LARP_ALLOW_NO_RT` | `0` | Allow running without hardware DXR Tier 1.1 (`1`) |
| `LARP_MESH_EMU_BATCH` | `1` | Enable 3-phase batched mesh emulation (`1` / `0`) |
| `LARP_MESH_EMU_COMPACT` | `0` | Opt-in GPU stream compaction -> `DrawIndexedInstanced` (`1`) |
| `LARP_MESH_EMU_MB` | `128` | Intermediate buffer size in MiB (`8`–`1024`) |
| `LARP_SKIP_SHADOW_MESH` | `0` | `0`: full shadows; `far` / `keep=2`: keep near cascades 0–1, skip far 2+; `keep=1`: keep cascade 0 only; `1` / `all`: skip all square shadow mesh passes |
| `LARP_AMBIENT_SPECULAR` | Unset | Smooth non-RT reflection fallback after `CS_RayMiss`, e.g. `0.75,0.12` (clear stale blocks + subtle sky sparkle) |
| `LARP_AMBIENT_FLOOR` | `0.15` (non-RT) / `0` (RT) | Upper cap for scene-adaptive non-RT GI floor (`0` disables completely) |
| `LARP_PROMPTS` | `auto` | Force controller/keyboard prompts (`xbox`, `ps`, `keys`, `auto`) |
| `LARP_DSP_REVERB` | `1` | Set `0` to bypass heavy CPU audio reverb |

*(For the legacy `darner-nomesh-compat.patch`, use the `DARNER_*` equivalents: `DARNER_MESH_EMULATION`, `DARNER_NO_BARYCENTRICS`, `DARNER_SKIP_SHADOW_MESH`, `DARNER_MESH_EMU_MB`.)*

---

## Quick Start

### 1. Clone Upstream LARP & Apply Patch

```powershell
git clone https://git.gtahub.st/gamingwithhomie69/larp.git larp-src
Set-Location larp-src
git checkout 06c7b8573e2062678a3f8ee3e463ee9abffc2d48

# Apply the patch (run from this repo's directory)
.\apply.ps1 -RepoDir "D:\path\to\larp-src" -Target larp

# Build release binary
Set-Location "D:\path\to\larp-src"
cargo build --release -p larp
```

### 2. Recommended Tesla V100 Launch Setup

```powershell
# Optional (run once as Administrator): raise NVIDIA shader heap to 2048 MiB
.\target\release\larp.exe nv-profile --mb 2048

# Recommended V100 environment variables
$env:LARP_ADAPTER = 'V100'
$env:LARP_MESH_EMULATION = '1'
$env:LARP_NO_BARYCENTRICS = '1'
$env:LARP_ALLOW_NO_RT = '1'
$env:LARP_MESH_EMU_BATCH = '1'
$env:LARP_AMBIENT_SPECULAR = '0.75,0.12'
$env:LARP_SKIP_SHADOW_MESH = 'far'
$env:LARP_DSP_REVERB = '0'

.\target\release\larp.exe run --execute --console series-s --card-budget 14848 "path\to\game_scarlett_master.exe"
```

### 3. Recommended In-Game / `settings.ini` Balance for V100
- **Output Resolution**: `1920x1080` (keeps HUD/text/phone sharp)
- **Upscaler**: `fsr` (`balanced` 58% or `performance` 50%, sharpening `0.6`)
- **Frame Generation**: `fsr` (`2x`, cleanest image) or `mvfg` (`3x`, smoothest 60 FPS motion via native motion vectors)
- **NVIDIA Reflex**: `boost`
- **Textures**: Keep `default` / `full` (16 GB HBM2 handles full textures with zero FPS penalty)
- **Heavy Non-RT / Volta Shaders**: Lower `volumetrics_*`, `tessellation`, `tree_tessellation_enabled`, `water_tessellation_quality`, `pom_quality`, `bvh_quality`, and `rt_*` shadow knobs.

---

## Verification (Tesla V100-SXM2-16GB)

- `LARP_D3D12_DEBUG=1 cargo test -p larp-gpu mesh_emu` — **PASSED** (128 mixed direct/indirect draws + unpack VS PSO, zero D3D12 debug errors)
- `LARP_D3D12_DEBUG=1 cargo test -p larp-gpu ambient::tests` — **4/4 PASSED**
- `cargo test -p larp-shader` — **PASSED**
- Live `LARP_CARD_TIMES=1` profiling on V100 (1530 MHz P0, PCIe Gen3 x16):
  - `LARP_SKIP_SHADOW_MESH=far` skips 16,284 / 40,000 (~40.7%) shadow mesh draws while keeping Cascades 0 & 1 intact.
  - Typical Series S 1080p performance: ~18–25 native FPS (**36–50 FPS** with FSR 2x FG, **54–75 FPS** with MVFG 3x FG).

---

## License

GPL-3.0-or-later (matching upstream LARP / Darner).
