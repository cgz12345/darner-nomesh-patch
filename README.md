# larp-nomesh-patch

> **Formerly `darner-nomesh-patch`** — renamed to reflect our active upstream target **[LARP](https://git.gtahub.st/gamingwithhomie69/larp)**. Old `darner-nomesh-patch` URLs redirect here automatically.

Compute-based **Mesh Shader emulation**, **No-Barycentrics fallback**, **Non-RT indirect GI & water reflection fixes**, and **performance optimizations** for **[LARP](https://git.gtahub.st/gamingwithhomie69/larp)** on D3D12 SM 6.6 GPUs that lack hardware Mesh Shaders, `SV_Barycentrics`, hardware Ray Tracing (DXR Tier 1.1), or full typed UAV store support.

### Target GPUs

| Architecture | Example GPUs | Status |
| --- | --- | --- |
| **NVIDIA Volta (`sm_70`)** | Tesla V100, Titan V | **Tested & Verified** (`LARP_D3D12_DEBUG=1` + live gameplay) |
| **NVIDIA Pascal (`sm_61`)** | GTX 1060 / 1070 / 1080 / 1080 Ti | Supported (compute mesh emu + no-barycentrics + UAV guard) |
| **AMD RDNA 1 (`gfx1010`)** | RX 5600 XT / 5700 / 5700 XT | **Experimental. Known crashes on RX 5700 XT; testers wanted.** |

### AMD RDNA 1: Community Testers Wanted

I don't have an AMD GPU to test locally. All GPU crash reports in this repository so far are from RX 5700 XT users: a black screen at startup ([#2](https://github.com/cgz12345/larp-nomesh-patch/issues/2)), a GPU hang after entering the world ([#3](https://github.com/cgz12345/larp-nomesh-patch/issues/3)), or a crash at the first cutscene ([#6](https://github.com/cgz12345/larp-nomesh-patch/issues/6)). Stable gameplay on RDNA 1 has not been verified. The reports don't establish whether the RX 5600 XT or RX 5700 are affected.

If you have an RX 5600 XT, RX 5700, or RX 5700 XT, please try the [latest release](https://github.com/cgz12345/larp-nomesh-patch/releases/latest). **Successful runs are just as useful as crash reports.** Reply to the matching issue, or open a new one if your results don't match. Include:

- Exact GPU model, AMD driver version, Windows version, and LARP NoMesh release tag.
- How far you got (menu, first cutscene, or in-game), how long it ran, and any graphics options or overrides you changed.
- If it crashed, the error code and `play.log` or console output. A DRED log (Direct3D's GPU crash diagnostics) is especially helpful; see the [capture instructions in #6](https://github.com/cgz12345/larp-nomesh-patch/issues/6#issuecomment-7536824851). Remove personal information from logs before posting.

---

## Project Positioning & Distribution Model

- **Why a clean `.patch` repository instead of a hard fork?**
  Upstream LARP evolves rapidly. Distributing an auditable, minimal unified patch (`patches/larp-nomesh-compat.patch`) alongside `apply.ps1` makes rebasing onto new upstream commits transparent, avoids full-repo mirror bloat, and lets developers inspect every change cleanly.
- **Don't want to build from source?**
  Check **[GitHub Releases](https://github.com/cgz12345/larp-nomesh-patch/releases)** for pre-built, D3D12-Debug-verified Windows `larp.exe` binaries bundled with the patch and a ready-to-use launcher script.
- **Goal: Stay faithful to the original game look.**
  All non-RT lighting fallbacks automatically disable themselves (`0.0`) on RT-capable GPUs, and scale proportionally with the scene's own luminance (`room_luma`) on non-RT GPUs so daytime, indoor, night sky/ocean, and emissive UI (such as the in-game phone) preserve stock auto-exposure.

---

## Upstream Bases

| Patch File | Upstream Repository | Base Commit | Status |
| --- | --- | --- | --- |
| `patches/larp-nomesh-compat.patch` | `https://git.gtahub.st/gamingwithhomie69/larp.git` | `06c7b8573e2062678a3f8ee3e463ee9abffc2d48` | **Active (recommended)** |
| `patches/darner-nomesh-compat.patch` | `https://git.gtahub.st/TrustNo1/Darner.git` | `c8258f95569c10fe75b5bfb785d3865b5deeefd9` | Legacy (archived) |

---

## Measured Benchmarks & Telemetry (NVIDIA Tesla V100-SXM2-16GB)

All numbers below were measured on a real **NVIDIA Tesla V100-SXM2-16GB** (PCIe Gen3 x16, 1530 MHz P0 boost, 16 GB HBM2, Windows 11, Series S mode, `1920x1080`, FSR 3.1.6):

### 1. Frame Rate Comparison (1080p, Series S)

| Shadow Mode (`LARP_SKIP_SHADOW_MESH`) | Native FPS | Frame Time | FSR 3.1 FG (`2x`) | LARP MVFG (`3x`) | Visual Trade-off |
| --- | :---: | :---: | :---: | :---: | --- |
| `0` (Full Shadows) | **16 – 20 FPS** | 50 – 62 ms | 32 – 40 FPS | 48 – 60 FPS | 100% stock shadows |
| `far` (`keep=2`, **Recommended**) | **19 – 25 FPS** | 40 – 52 ms | **38 – 50 FPS** | **57 – 75 FPS** | Keeps near Cascades 0–1 (characters, vehicles, streets); zero flicker |
| `1` (Skip All Shadow Meshes) | **21 – 30 FPS** | 33 – 47 ms | 42 – 60 FPS | 63 – 90 FPS | Fastest, but removes mesh cast shadows |

### 2. Cascade-Selective Shadow Reduction (`LARP_SKIP_SHADOW_MESH=far`)

Measured across the first **40,000** square depth-only shadow mesh draws in-world (GTA VI renders its sun CSM into a `1280×5120` 4-cascade vertical atlas):

| Shadow Target & Viewport | Role | Draws (per 40k) | Action (`far`) |
| --- | --- | :---: | :---: |
| `1280×5120` `vp=(0, 0, 1280×1280)` | Sun CSM Cascade 0 (character / vehicle / near) | 7,189 (18.0%) | **Kept** |
| `1280×5120` `vp=(0, 1280, 1280×1280)` | Sun CSM Cascade 1 (mid-near streets) | 9,553 (23.9%) | **Kept** |
| `1280×5120` `vp=(0, 2560, 1280×1280)` | Sun CSM Cascade 2 (mid-far city) | 14,695 (36.7%) | **Skipped** |
| `1280×5120` `vp=(0, 3840, 1280×1280)` | Sun CSM Cascade 3 (distant) | 1,589 (4.0%) | **Skipped** |
| `1536×1536` `vp=(0, 0, 1536×1536)` | Local / cached shadow target | 6,968 (17.4%) | **Kept** |
| **Total** | — | **40,000** | **-40.7% draws** (`keep=1`: **-64.6%**) |

### 3. Mesh Emulation Batching & CPU/GPU Efficiency

| Metric | Before Batching Opts | After Batching Opts | Improvement |
| --- | :---: | :---: | :---: |
| Compute↔Graphics WFI Flushes / Frame | ~1,598 | **94 – 284** | **-82% to -94%** |
| Average Draws per Batch | 8.2 | **20.6 – 25.5** | **~3.0× larger** |
| Ring Buffer Slots (512 MiB VRAM) | 32 | **64 (`u64` masks)** | 2× headroom |
| Per-Frame Heap Allocs / COM AddRef+Release | ~70k / ~50k | **0 (inline / `'static`)** | Eliminated |

### 4. Hardware Bottleneck Breakdown (`LARP_CARD_TIMES=1` & `nvidia-smi`)

- **GPU Utilization**: `98–99%` busy, HBM2 memory controller `8–9%`, Power `98–118 W / 250 W` (`51–52 °C`), CPU `3.3–4.3 / 20` cores (top thread `65–70%`).
- **Graphics Queue Breakdown (~45.4 – 48.2 ms with `shadow_skip=1`)**:
  - `~30–33 ms`: ~1,160 translated Xbox RDNA2 `wave64 -> wave32` pixel & compute shaders (Volta architectural floor).
  - `~12–15 ms`: Compute mesh emulation + unpack VS passes.
  - `~4.5–5.5 ms`: Command-list submission gaps across ~180 command lists/frame.
  - `~2.1 ms`: FSR 3.1 upscaling + frame generation.

---

## Technical Architecture & Fixes (`larp-nomesh-compat.patch`)

1. **Compute-Based Mesh Shader Emulation (`cs_6_6` + Unpack `vs_6_6`)**
   - Translates console `HwStage::Ms` shaders into SM 6.6 compute shaders (`cs_6_6`) with wave-aligned threadgroups, full wave64 lane indexing (`console_lane`), `find_exit_caps`, `hoist_lds_inits`, and `lds_bounds`.
   - Synthesizes a matching unpack vertex shader (`vs_6_6`) at PSO creation time reading packed `OSG1`/`PSG1` attributes from `t0, space 3`.
   - **Finite Off-Screen Degenerate Culling (v0.2.0 RDNA 1 fix)**: Culled primitives (both bit-31 culled and out-of-bounds vertex indices `>= max_vertices` in `emit_indices_emu`) emit finite off-screen `(-2.0, -2.0, -2.0, 1.0)` on `SV_Position` instead of quiet `NaN`, to avoid NaN-dependent rasterizer behavior. This change did not resolve the reported RX 5700 XT crashes.
   - **3-Phase Zero-Alloc Batching**: 64-slot ring buffer, deferred OM/RS state batching (`Viewports`, `Scissors`, `BlendFactor`, `StencilRef`, `DepthBounds`), explicit `uav_barrier_all` before `PREP_FAST` (for L2 coherence of indirect `args_base` on RDNA 1), `LARP_SKIP_PIPELINES` honored on both direct and indirect emulated mesh paths, and optional GPU stream compaction (`LARP_MESH_EMU_COMPACT=1`).

2. **No-Barycentrics Fallback & Perspective UV Fix**
   - Queries `D3D12_FEATURE_D3D12_OPTIONS3::BarycentricsSupported` automatically (or forced via `LARP_NO_BARYCENTRICS=1`).
   - Fixes `Eval::Weights` fallback in `larp-shader/src/emit/lower.rs` to use hardware perspective interpolation (`mode = 2`) for float inputs instead of flat provoking-vertex `mode = 1`, restoring proper UVs on the in-game phone screen.

3. **Non-RT Indirect GI & Water Reflection Fallback (`ambient.rs`)**
   - Upgraded `gather` to 128-thread (`16×8`, 4 full warps) `groupshared`-tiled reduction with `rcp`/`rsqrt`, and `mean` to 64-thread parallel reduction.
   - Hooks `Role::Miss` (`CS_RayMiss`) after both direct `Dispatch` and `ExecuteIndirect`, eliminating stationary colored reflection blocks on water (`LARP_AMBIENT_SPECULAR`).
   - Uses a stock-faithful scene-adaptive floor (`room_luma * 0.25`, capped at `LARP_AMBIENT_FLOOR`, default `0.15`, min `0.02`; `0.0` when RT is on) so night skies, night oceans, and emissive phone UI retain stock exposure.

4. **Cascade-Selective Shadow Mesh Skipping (`LARP_SKIP_SHADOW_MESH`)**
   - O(1) cached depth target dimensions / `Texture2DArray` slice / 2D atlas viewport tile inspection in `State::is_shadow_mesh_pass`.

5. **Typed UAV Store Guard & Shader Cache (`VSH2`)**
   - Per-format cached `D3D12_FORMAT_SUPPORT2_UAV_TYPED_STORE` guard before `CreateUnorderedAccessView`.
   - Emulation flags folded into `translation_fingerprint()`.

---

## Environment Variables

| Variable | Default | Description |
| --- | --- | --- |
| `LARP_MESH_EMULATION` | Auto | Force compute-based mesh shader emulation (`1`) |
| `LARP_NO_BARYCENTRICS` | Auto | Disable `SV_Barycentrics` / `attributeAtVertex` emission (`1`) |
| `LARP_ALLOW_NO_RT` | `0` | Allow running without hardware DXR Tier 1.1 (`1`) |
| `LARP_MESH_EMU_BATCH` | `1` | Enable 3-phase batched mesh emulation (`1` / `0`) |
| `LARP_MESH_EMU_COMPACT` | `0` | Opt-in GPU stream compaction -> `DrawIndexedInstanced` (`1`) |
| `LARP_MESH_EMU_MB` | `128` | Intermediate buffer size in MiB (`8`–`1024`) |
| `LARP_SKIP_SHADOW_MESH` | `0` | `0`: full shadows; `far` / `keep=2`: keep near cascades 0–1, skip far 2+; `keep=1`: keep cascade 0 only; `1` / `all`: skip all square shadow mesh passes |
| `LARP_AMBIENT_SPECULAR` | Unset | Smooth non-RT reflection fallback after `CS_RayMiss`, e.g. `0.75,0.12` |
| `LARP_AMBIENT_FLOOR` | `0.15` (non-RT) / `0` (RT) | Upper cap for scene-adaptive non-RT GI floor (`0` disables completely) |
| `LARP_PROMPTS` | `auto` | Force controller/keyboard prompts (`xbox`, `ps`, `keys`, `auto`) |
| `LARP_DSP_REVERB` | `1` | Set `0` to bypass heavy CPU audio reverb |

---

## Quick Start

### Option A: Pre-Built Binary (Easiest)
Download the latest release from **[GitHub Releases](https://github.com/cgz12345/larp-nomesh-patch/releases)**, place `larp.exe` alongside your runtime files, and launch with `examples/Launch-LARP-NoMesh.ps1`.

### Option B: Build From Source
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

### Launch Preset (Volta / Pascal; experimental on RDNA 1)
```powershell
# Optional (NVIDIA, run once as Administrator): raise shader heap to 2048 MiB
.\larp.exe nv-profile --mb 2048

$env:LARP_MESH_EMULATION = '1'
$env:LARP_NO_BARYCENTRICS = '1'
$env:LARP_ALLOW_NO_RT = '1'
$env:LARP_MESH_EMU_BATCH = '1'
$env:LARP_AMBIENT_SPECULAR = '0.75,0.12'
$env:LARP_SKIP_SHADOW_MESH = 'far'
$env:LARP_DSP_REVERB = '0'

.\larp.exe run --execute --console series-s "path\to\game_scarlett_master.exe"
```

---

## Verification Tests (Tesla V100-SXM2-16GB)

- `cargo test -p larp-shader mesh_emu` — **4/4 PASSED**
- `LARP_D3D12_DEBUG=1 cargo test -p larp-gpu mesh_emu` — **PASSED** (128 mixed direct/indirect draws + unpack VS PSO, zero D3D12 debug errors)
- `LARP_D3D12_DEBUG=1 cargo test -p larp-gpu ambient::tests` — **4/4 PASSED**

---

## License

GPL-3.0-or-later (matching upstream LARP / Darner).
