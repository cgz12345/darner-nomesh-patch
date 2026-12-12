# larp-nomesh-patch

> **Formerly `darner-nomesh-patch`** — renamed to reflect our active upstream target **[LARP](https://git.gtahub.st/gamingwithhomie69/larp)**. Old links redirect here automatically.

Runs **[LARP](https://git.gtahub.st/gamingwithhomie69/larp)** on older D3D12 SM 6.6 GPUs that lack **hardware Mesh Shaders**, **`SV_Barycentrics`**, or **hardware Ray Tracing (DXR Tier 1.1)** — such as **NVIDIA Volta (Tesla V100 / Titan V)**, **NVIDIA Pascal (GTX 10xx)**, and *(experimentally)* **AMD RDNA 1 (RX 5000)**.

---

The current release, **v0.7.1**, remains LARP-based and incorporates selected CPU, resource and shader optimizations from [Vodka](https://github.com/skuza-oss/vodka). The separate Vodka integration is still under development. See [third-party notices](THIRD-PARTY-NOTICES.md).

## AI-Built Project Notice & Recommended Setup Workflow

> **100% AI-Built Declaration**: Our project-specific work — including the compute Mesh Shader emulation, shader/D3D12 patches, debugging, scripts, documentation, and release packaging — was **developed entirely by AI** (human-directed, AI-implemented).

**We strongly recommend using an AI assistant** (e.g. Antigravity, Claude Code, Codex, Cursor, ChatGPT) to help you **install, configure, tune settings, or adapt/debug crashes for your specific GPU** — especially if you are unfamiliar with PowerShell, environment variables, or building Rust from source, or if you are testing an AMD RDNA 1 / Pascal GPU that we do not own locally.

<details>
<summary><b>Click to copy a ready-to-use prompt for your AI assistant</b></summary>

```text
Please help me set up https://github.com/cgz12345/larp-nomesh-patch on my Windows PC.
My GPU is: <YOUR GPU MODEL, e.g. GTX 1080 Ti / Tesla V100 / RX 5700 XT>
My game executable path is: <PATH TO game_scarlett_master.exe>
Please download the latest release ZIP from GitHub Releases, verify its SHA-256, extract it into a new folder, back up my saves, settings and shader/pipeline caches, preserve compatible caches without mixing executable/runtime/shader-replacement files from different builds, verify the Visual C++ Redistributable is installed, and help me launch it with Launch-LARP-NoMesh.ps1. Keep experimental switches and frame generation off initially. If it crashes, help me capture the relevant logs and diagnose it.
```

</details>

---

## Latest Release — v0.7.1 (LARP)

[**Download Windows x64 ZIP**](https://github.com/cgz12345/larp-nomesh-patch/releases/download/v0.7.1/larp-nomesh-v0.7.1-win64.zip) · [Release notes](https://github.com/cgz12345/larp-nomesh-patch/releases/tag/v0.7.1) · [SHA-256 checksums](https://github.com/cgz12345/larp-nomesh-patch/releases/download/v0.7.1/SHA256SUMS.txt)

- Released December 12, 2026. This is the **current official LARP-based release**, not the Vodka test build.
- Includes legacy D3D12 barrier compatibility, cross-queue synchronization and indirect mesh handling fixes; shader/pipeline cache, memory-pressure and residency improvements; lighting and temporal-input corrections.
- Retains FSR, DLSS, XeSS and DittoSR super-resolution options and FSR, MVFG, DittoSR and XeSS frame-generation integrations, where supported by the hardware and runtime. Intel XeSS SDK is pinned to 3.0.2. Integration does not guarantee every backend produces valid generated frames on every GPU.
- Windows x64 build, D3D12 regression, benchmark tests and package-integrity checks passed. Physical GPU coverage is limited; the latest fixes still require community retesting. [Validated build](https://github.com/cgz12345/larp-nomesh-patch/actions/runs/48959369189) · [Publication verification](https://github.com/cgz12345/larp-nomesh-patch/actions/runs/48965115347).
- Keep a known-working older installation and your saves/settings/cache as a fallback. Earlier releases remain available in [Releases](https://github.com/cgz12345/larp-nomesh-patch/releases).

> **What's next:** The next version may be based on Vodka rather than LARP. The separate migration needs further stability, rendering and performance work, so the next release may take some time. Thank you for your patience and detailed testing.

## Current Limitations & Realistic Expectations

This project is experimental. Reaching gameplay does not mean that a GPU is fully compatible or that a complete playthrough is stable.

- **Rendering:** Indoor phone brightness, harsh light when moving indoors/outdoors, view-dependent lights and shadows, white flashes, reflections, texture flickering, low-detail streaming, and hair/beard coverage issues remain reported ([#12](https://github.com/cgz12345/larp-nomesh-patch/issues/12), [#18](https://github.com/cgz12345/larp-nomesh-patch/issues/18), [#19](https://github.com/cgz12345/larp-nomesh-patch/issues/19), [#45](https://github.com/cgz12345/larp-nomesh-patch/issues/45), [#48](https://github.com/cgz12345/larp-nomesh-patch/issues/48), [#53](https://github.com/cgz12345/larp-nomesh-patch/issues/53)). Some of these artifacts persist even with upscaling disabled, so they cannot all be attributed to FSR or frame generation. A user confirmed the green concentration overlay was fixed on v0.6.2 ([#13](https://github.com/cgz12345/larp-nomesh-patch/issues/13)).
- **Upscaling and frame generation:** Ghosting, broken interpolation, absent generated frames and invalid temporal inputs remain under investigation. Low base FPS amplifies these problems. Start with FG off and compare the same scene using native TAA or one upscaler at a time; displayed FPS does not establish lower input latency or prove that generated frames are being presented.
- **Streaming and memory:** Missing phone/map/pause overlays, slow textures, cutscene prestream assertions and long-session degradation remain possible ([#11](https://github.com/cgz12345/larp-nomesh-patch/issues/11), [#34](https://github.com/cgz12345/larp-nomesh-patch/issues/34), [#35](https://github.com/cgz12345/larp-nomesh-patch/issues/35), [#49](https://github.com/cgz12345/larp-nomesh-patch/issues/49), [#51](https://github.com/cgz12345/larp-nomesh-patch/issues/51)). A stream-pool budget is not a total VRAM cap. Memory exhaustion, command-list errors and GPU hangs are distinct failure modes.
- **Stability:** RDNA1 early crashes have improved substantially in community testing, but Pascal device removal, whole-system freezes and rare late crashes remain reported. Do not deliberately reproduce a hard freeze or increase TDR as a substitute for a fix. See [#48](https://github.com/cgz12345/larp-nomesh-patch/issues/48) and [Discussion #41](https://github.com/cgz12345/larp-nomesh-patch/discussions/41).
- **Performance:** In-play PSO creation and asset loading still cause stutters. Preserve compatible persistent caches, and distinguish cold-start from warm-cache performance. Older GPUs pay significant mesh-emulation and shader-translation costs. Report base FPS and frame pacing separately from generated FPS.
- **Audio:** Quiet phone-call voices and intermittent crackling have been reported ([#13](https://github.com/cgz12345/larp-nomesh-patch/issues/13), [#42](https://github.com/cgz12345/larp-nomesh-patch/issues/42), [#48](https://github.com/cgz12345/larp-nomesh-patch/issues/48)).

v0.7.1 contains targeted fixes for several of these paths; none of the remaining symptoms should be considered universally resolved without matching physical-GPU retests. Normal players should use defaults; see [the stability audit testing guide](docs/rdna1-audit-testing.md) for developer diagnostics.

---

## Quick Start (For Players — No Compiling Required)

You do **not** need Rust or Git to play. Just download the self-contained Windows release package:

### Step 1: Download & Extract
1. Go to [**GitHub Releases (Latest)**](https://github.com/cgz12345/larp-nomesh-patch/releases/latest) and download **[`larp-nomesh-v0.7.1-win64.zip`](https://github.com/cgz12345/larp-nomesh-patch/releases/download/v0.7.1/larp-nomesh-v0.7.1-win64.zip)**. Experimental prereleases are listed separately on the [Releases page](https://github.com/cgz12345/larp-nomesh-patch/releases).
2. Extract the entire zip into any folder, e.g. `D:\larp-nomesh\`. **Keep all subfolders intact beside `larp.exe`:**
   ```text
   D:\larp-nomesh\
     ├── Play-LARP-NoMesh.cmd         (double-click to play — drag & drop setup!)
     ├── Launch-LARP-NoMesh.ps1       (auto-configured launcher)
     ├── larp.exe                     (patched LARP binary)
     ├── D3D12\
     │     ├── D3D12Core.dll          (DirectX 12 Agility SDK)
     │     └── d3d12SDKLayers.dll     (D3D12 debug layer)
     ├── shader-replace\              (pre-compiled replacement shaders)
     ├── fidelityfx\                  (AMD FSR 3.1.6 upscaler & frame gen)
     ├── dittosr\                    (DittoSR upscaler & optional 2x frame gen)
     └── xess\                       (Intel XeSS SR, FG and XeLL runtimes)
   ```
3. Make sure the [**Microsoft Visual C++ 2015–2022 Redistributable (x64)**](https://aka.ms/vs/17/release/vc_redist.x64.exe) is installed (otherwise `larp.exe` will report missing `VCRUNTIME140.dll` / `MSVCP140.dll`).

### Step 2: Launch the Game (Just Double-Click!)
1. Double-click **`Play-LARP-NoMesh.cmd`** inside `D:\larp-nomesh\`.
2. On first run, **drag and drop your game folder** (or `game_scarlett_master.exe`) into the terminal window and press **Enter**, and the launcher starts with full shadows and an automatically chosen streaming budget. AMD/NVIDIA compatibility is detected from the selected D3D12 device; no GPU-specific configuration is needed. Use `-Reconfigure` for optional tuning.
   - Your settings are saved in `larp-nomesh-config.json` — next time, just double-click `Play-LARP-NoMesh.cmd` to launch directly! (Delete `larp-nomesh-config.json` to run setup again.)
   - For a source build or updated executable, copy the entire matching `target/shader-replace/` tree, including `no-ray/`, `heap-2097152/` and other sidecars.
   - Persistent `data\`, `cache\`, and `logs\` folders are created automatically beside `larp.exe`.

### Intel XeSS SR and FG (v0.7.1)

The Windows package includes the pinned Intel XeSS 3.0.2 runtime in `xess/` (`libxess.dll`, `libxess_fg.dll` and `libxell.dll`). Select **Upscaler: XeSS** in F10 (or set `upscaler=xess`); the frame generator is selected separately. A restart may be required when changing the generator. Custom SR installations may set `LARP_XESS_PATH`.

XeSS FG is integrated but experimental. A status of "waiting for valid frame inputs" is not evidence of active frame generation. Unsupported hardware, missing runtime files or invalid render inputs can prevent it from running; check the overlay and logs rather than assuming generated FPS. Keep FG off for baseline testing.

### DittoSR (v0.6.1 and later full packages)

The full package contains the dedicated `dittosr/` runtime, separate from AMD's `fidelityfx/` folder. Press F10 and choose **Upscaler: dittosr**; if desired choose **Frame generator: ditto** and **Frame generation: 2x**. Frame generation remains off by default. Restart if you changed `dittosr/dittosr.ini`. Do not replace the AMD runtime or put an `.orig.dll` in the DittoSR folder. The bundled configuration enables DittoSR's own frame generator and disables its competing hotkeys/overlay. If a custom runtime is used, set `LARP_DITTOSR_PATH` to its folder (containing the DLL and INI). For diagnostics, check `play.log` and `dittosr/dittosr.log`. GPU compatibility and image quality remain experimental.

<details>
<summary><b>Command-line / Diagnostic Launch Options (Optional)</b></summary>

```powershell
# Launch directly via PowerShell
.\Launch-LARP-NoMesh.ps1 -GameExe "D:\path\to\game_scarlett_master.exe"

# Capture a DRED + D3D12 Debug log (saved automatically to logs\dred-*.log)
.\Launch-LARP-NoMesh.ps1 -DebugDred

# Borderless fullscreen (Alt+Enter toggles in-game)
.\Launch-LARP-NoMesh.ps1 -DisplayMode borderless

# Re-run first-time setup wizard
.\Launch-LARP-NoMesh.ps1 -Reconfigure
```

</details>
- *(Optional, NVIDIA GPUs only — run once in an **Administrator** PowerShell)*:
  ```powershell
  .\larp.exe nv-profile --mb 2048
  ```
  Sets the NVIDIA shader-visible heap profile to 2048 MB; it is not a disk shader-cache size setting and does not guarantee elimination of stutter.

### Step 3: Useful In-Game Shortcuts & Recommended `F10` Settings
- **`F10` / `F1` / `Insert`**: Open LARP settings overlay
- **`F9`**: Toggle FPS / performance overlay
- **`F7`**: Toggle first-person view
- **Recommended `F10` Balance**:
  - **Resolution**: `1920x1080` (keeps UI/text/phone sharp)
  - **Upscaler**: retain the default first; if changing it, try `fsr` Balanced/Quality or native TAA. Performance mode may flicker on some GTX 1070 setups ([#18](https://github.com/cgz12345/larp-nomesh-patch/issues/18)).
  - **Frame Generation**: leave off for initial stability and native FPS tests; try `fsr`, `mvfg`, `ditto` or `xess` where supported only after the game is stable. If ghosting appears, turn it off again.
  - **Texture Detail**: `default` (keep full textures if you have 12–16 GB VRAM)
- **6 GB VRAM GPUs (e.g. GTX 1060 6 GB, RX 5600 XT)**: The streaming budget and mesh scratch pool are automatically reduced for small cards. Leave `LARP_MESH_EMU_MB` unset unless diagnosing a specific issue.

### Upgrading, Troubleshooting and Optional Experiments

- Extract each version into a new folder. Back up your own `data/` (including saves) and launcher configuration before migrating; never overwrite the only copy. Keep the new build's shader replacements/runtime together. Keep a backup of the existing shader/pipeline cache and reuse compatible entries; allow the new build to generate or invalidate incompatible entries. Do not delete a working cache as a routine upgrade step or mix shader replacement trees from different builds.
- For an identical build moved to another drive, move the entire standalone folder, including `data/`, `cache/` and the launcher JSON; check the saved game path. The usual first-launch shader compilation is distinct from a crash.
- Keep full shadows, automatic streaming/memory selection, approximate barycentrics, the write-combined mirror disabled, and frame generation off initially. If a 6 GB card stalls on loading, try `-StreamBudget 2400` first, with reduced texture detail if needed. A streaming budget is not a total VRAM cap.
- If repeated F10 changes cause lower FPS or higher latency, restart with the chosen settings. Test only one change per run. For a crash, attach the log from `-DebugDred`, the release version, driver, settings and exact location/action. See [Discussions](https://github.com/cgz12345/larp-nomesh-patch/discussions) and [Issues](https://github.com/cgz12345/larp-nomesh-patch/issues); there is no official chat group.

**Preview-only experiments (all off by default):**

| Switch | Purpose |
| --- | --- |
| `LARP_MESH_EMU_INDEXED=1` | Experimental ordered shared-vertex hardware indexing (Windows AMD/NVIDIA, compatible batched shaders; preserves the AMD position guard). |
| `LARP_MESH_EMU_INDEXED=2` | Experimental direct Mesh inline index export (native Windows, unguarded non-AMD pipelines); other draws retain the ordered or baseline path. |
| `LARP_MESH_SCOPED_BARRIERS=1` | Experimental resource-scoped UAV synchronization for batched mesh preparation and index generation; keep disabled for normal play until hardware A/B validation. Logs scoped/global barrier batches and skipped preparation. |
| `LARP_MESH_PRUNE_OUTPUTS=1` | Experimental PS-specific mesh compute output pruning, preserving system and corner attributes, full shadow coverage, original layout, root bindings and fallback PSO. |
| `LARP_MESH_FAST=1` | Experimental index-only/recomputed-vertex path for validated compatible Windows AMD/NVIDIA shaders. AMD uses a guarded geometry stage. |
| `LARP_HOST_FLOAT=1` | Experimental host DXIL float forms on either vendor, including FMax/FMin, legacy multiply, and constant-bound median. |
| `LARP_MESH_ROOT_DELTA=1` | Optional per-root argument update optimization. |
| `LARP_FOCUS_MASK_CLEAR=1` | Diagnostic for the green focus overlay, not a full rendering fix. |
| DittoSR SR / 2x FG (F10) | Optional isolated runtime; do not enable frame generation before establishing the baseline. |

Set only one environment switch in PowerShell before launch; remove it with `Remove-Item Env:VARIABLE -ErrorAction SilentlyContinue` and restart to restore defaults. See [benchmark instructions](docs/nomesh-benchmark.md).

### Alternative: Using Inside an Existing Official LARP Folder
Extract the full matching release package into a clean folder and use its launcher. If using your own launch command, the executable automatically selects the native or fallback mesh, barycentric and ray tracing paths. Do not force simulation on a GPU with native support. Do not mix older replacement shaders or runtime files with a new executable.

---

## GPU Compatibility Status

The following are community observations from the stated versions, not blanket certification of v0.7.1.

| Architecture | Example GPUs | Community/maintainer evidence |
| --- | --- | --- |
| NVIDIA Volta | Tesla V100, Titan V | V100 is the maintainer's local test card; historical gameplay and D3D12 tests. Latest release still needs endurance testing. |
| NVIDIA Pascal | GTX 1060 / 1070 / 1070 Ti / 1080 / 1080 Ti | GTX 1060 reached ~9.8 median FPS in a warm v0.7 test (with a local precompile patch); GTX 1080/1070 users report playable scenes, but rendering and GPU-hang issues persist ([Discussion #9](https://github.com/cgz12345/larp-nomesh-patch/discussions/9), [#44](https://github.com/cgz12345/larp-nomesh-patch/issues/44), [#48](https://github.com/cgz12345/larp-nomesh-patch/issues/48)). |
| NVIDIA Turing (GTX) | GTX 1660 6 GB | v0.7.0 reported working with pleasing visuals, but slow shader/asset loading ([#51](https://github.com/cgz12345/larp-nomesh-patch/issues/51)). |
| AMD RDNA 1 | RX 5600 XT / 5700 / 5700 XT | Multiple v0.6–0.7 reports of 40–66 minutes without crashes; RX 5700 reported an hour at ~20 native FPS in heavy city scenes. RX 5600 XT controlled v0.7.0 runs had no crashes or TDRs. Streaming, shader/lighting artifacts and rare long-session crashes remain ([#6](https://github.com/cgz12345/larp-nomesh-patch/issues/6), [#14](https://github.com/cgz12345/larp-nomesh-patch/issues/14), [#19](https://github.com/cgz12345/larp-nomesh-patch/issues/19), [#34](https://github.com/cgz12345/larp-nomesh-patch/issues/34), [#52](https://github.com/cgz12345/larp-nomesh-patch/issues/52)). |
| NVIDIA Maxwell | GTX 960 / 970 4 GB | GTX 960 v0.6.1 reported 9–14 FPS; GTX 970 v0.7.0 reports slow textures and prison-cutscene crashes ([#30](https://github.com/cgz12345/larp-nomesh-patch/issues/30), [#46](https://github.com/cgz12345/larp-nomesh-patch/issues/46), [#49](https://github.com/cgz12345/larp-nomesh-patch/issues/49)). |
| AMD Polaris | RX 580 / 590 | Unverified gameplay; RX 590 reported missing Enhanced Barriers in v0.6.1. v0.7.1 has a legacy-barrier fallback but needs retesting ([#24](https://github.com/cgz12345/larp-nomesh-patch/issues/24), [#37](https://github.com/cgz12345/larp-nomesh-patch/issues/37)). |
| AMD Vega / GCN 5 | Radeon VII, Vega 56/64 | Radeon VII reported world-load crashes in v0.6.0 and v0.6.2, despite Wave64 compatibility work ([#36](https://github.com/cgz12345/larp-nomesh-patch/issues/36)). v0.7.1 gameplay remains unverified. |

### Community benchmarks (historical, not v0.7.1 measurements)

| GPU and test | Result |
| --- | --- |
| RX 5700 XT, v0.6.0 vs v0.7.0, same save/settings, FG 2x configured ([#19](https://github.com/cgz12345/larp-nomesh-patch/issues/19)) | Median reported FPS 14.9 → 21.0 (+41%); different sample durations, no isolation of FG; 1% low 9 FPS. |
| RX 5600 XT, v0.7.0 controlled 4-run suite ([#6](https://github.com/cgz12345/larp-nomesh-patch/issues/6)) | 720p FSR Balanced / FG off 17.2 median base FPS, repeat 17.1; 1080p 14.0; MVFG 2x 16.6 base FPS. Mesh compute/raster/prepare 21.61 ms of 56.16 ms; a separate compute pass `39f0e9aeb156a61c` costs 7.69 ms. |
| GTX 1060 6 GB, warm 2100/3600 MB stream/card budgets ([Discussion #9](https://github.com/cgz12345/larp-nomesh-patch/discussions/9)) | Median FPS 5.1 → 9.8 in v0.7; dedicated memory 5159 → 4593 MB. Local precompile bypass used, not stock-package verification. |
| RX 5600 XT 6 GB, v0.6.2 ([#11](https://github.com/cgz12345/larp-nomesh-patch/issues/11)) | Auto stream budget ~1778 MB caused overlays to fail; 2400 MB restored overlays in a matched test, at a memory/performance cost. |

Thanks to everyone submitting successful runs, comparative benchmarks and crash logs.

### AMD RDNA 1 (and Other Untested GPUs): Fix Locally & PRs Welcome

I only have an NVIDIA Tesla V100 locally and do not own an AMD GPU. Community successes are encouraging, but do not establish broad compatibility or v0.7.1 gameplay stability. Earlier releases hit `0x887A0006` (`DXGI_ERROR_DEVICE_HUNG`) view-heap page faults on Windows AMD RDNA 1 (RX 5600 XT / RX 5700 XT — [#2](https://github.com/cgz12345/larp-nomesh-patch/issues/2), [#3](https://github.com/cgz12345/larp-nomesh-patch/issues/3), [#6](https://github.com/cgz12345/larp-nomesh-patch/issues/6)).

- **`v0.3.1+` includes two Windows-AMD pixel-shader crash fixes** ported from upstream `v1.3.0-amd-rc.2` (active by default on Windows AMD only; zero effect on NVIDIA):
  1. **`LARP_HEAP_FIRST_LANE=1`**: scalarizes uniform pixel-shader descriptor heap indices via `WaveReadLaneFirst` before view/sampler heap clamping (`amdxc64.dll` view-heap page fault fix).
  2. **`LARP_NO_LIVE_QUADS`**: defaults to the five reported failing shader hashes on Windows AMD (#6; use `all` for the full workaround); exits discarded pixels at the `discard` instead of keeping dead lanes live across 2×2 quads (`amdxc64.dll` pixel shader hang fix).
- Because remote blind-debugging without the hardware is slow, **if you own an RDNA 1 (or Pascal) GPU, please test the current **v0.7.1** release and report back (or debug locally with AI and open a Pull Request)!**

- **If you want to debug & contribute a fix**: Clone upstream LARP `f2d29fe`, apply `patches/larp-nomesh-compat.patch`, reproduce with `LARP_D3D12_DEBUG=1` + `LARP_D3D12_DRED=1`, iterate locally (with AI if helpful), export the updated patch (`git diff --binary f2d29fe..HEAD`), and open a **PR**.
- **If you just want to share a test result** (both working runs and crashes help!): Reply to the matching issue or open a new one with your GPU model, driver version, Windows version, release tag, how far you got, and a DRED + Debug Layer log (with personal paths removed):
  ```powershell
  $env:LARP_D3D12_DEBUG = '1'
  $env:LARP_D3D12_DRED = '1'
  .\larp.exe run --execute --console series-s "D:\path\to\game_scarlett_master.exe"
  ```

---

## Repository Structure

```text
larp-nomesh-patch/
  ├── README.md                              # This guide
  ├── AGENTS.md                              # AI assistant guide (Antigravity / Claude Code / Codex / Cursor)
  ├── larp/                                  # Full patched LARP source tree (based on f2d29fe, ready to cargo build!)
  ├── apply.ps1                              # Optional: applies patch to a separate upstream LARP clone
  ├── examples/
  │     ├── Play-LARP-NoMesh.cmd           # Double-click launcher (drag & drop first-time setup)
  │     └── Launch-LARP-NoMesh.ps1         # Auto-configured PowerShell launcher (+ -DebugDred)
  └── patches/
        ├── larp-nomesh-compat.patch         # Unified diff against upstream LARP f2d29fe
        └── legacy/
              └── darner-nomesh-compat.patch # Archived legacy Darner patch (c8258f9)
```

---

## Build From Source (For Developers / AI Agents)

The default branch contains the LARP-based v0.7.1 release and subsequent documentation changes. For the exact released source, check out tag `v0.7.1`. The Vodka implementation is maintained separately; do not mix its source or runtime files with this package. See [development patch sequence](docs/rdna1-test.md). See [NoMesh performance and correctness benchmark](docs/nomesh-benchmark.md) for repeatable A/B testing before performance changes.

This repository now includes the **full patched LARP source tree** under [`larp/`](larp/) (based on upstream `f2d29fea48a920b608c2e750d25ebfe06e0288c2`), so you can clone, edit, build, and open PRs directly without fetching from a separate remote:

```powershell
# 1. Clone this repository
git clone https://github.com/cgz12345/larp-nomesh-patch.git
cd larp-nomesh-patch\larp

# 2. Fetch pinned FidelityFX sources and build
.\tools\fetch-ffx.ps1
cargo build --locked --release -p larp
```

<details>
<summary><b>Alternative: Apply unified `.patch` to an existing upstream LARP checkout</b></summary>

| Patch File | Upstream Repository | Exact Base Commit | Status |
| --- | --- | --- | --- |
| `patches/larp-nomesh-compat.patch` | `https://git.gtahub.st/gamingwithhomie69/larp.git` | `f2d29fea48a920b608c2e750d25ebfe06e0288c2` | **Active** |
| `patches/legacy/darner-nomesh-compat.patch` | `https://git.gtahub.st/TrustNo1/Darner.git` | `c8258f95569c10fe75b5bfb785d3865b5deeefd9` | Legacy |

```powershell
git clone https://git.gtahub.st/gamingwithhomie69/larp.git larp-src
Set-Location larp-src
git checkout f2d29fea48a920b608c2e750d25ebfe06e0288c2
..\larp-nomesh-patch\apply.ps1 -RepoDir . -Target larp -CheckOnly
..\larp-nomesh-patch\apply.ps1 -RepoDir . -Target larp
.\tools\fetch-ffx.ps1
cargo build --locked --release -p larp
```

</details>

---

### Historical stability follow-up (v0.6.2 development)

Long-session memory maintenance:
- Retire obsolete alias-layout ownership immediately when a new placement replaces it, and after the last registered resource of a layout is gone. Actual D3D12 resources still hold the heap until their GPU-safe lifetime ends.
- Every five seconds, under known local VRAM pressure or system commit pressure, release entirely free buffer heaps that have been idle for at least ten seconds. When system commit headroom falls below 6 GiB, also remove at most 256 cache-only pipeline entries and 256 shader entries per pass. Live title objects, pending worker references and command-list GPU object holds remain valid.
- Session logs distinguish current alias-layout bytes from older still-live heap bytes, cache-only pipelines, shader cache bytes, pending retirement counts and available system commit. Existing disk shader/pipeline caches are preserved.
- Replay comparable gameplay for at least 60 minutes and revisit the initial scene or alternate the same resolution/upscaler settings. Run `python tools/memory-lifecycle.py <log>` to compare post-warmup early and late ten-minute median memory and FPS. A growing metric is diagnostic evidence, not proof of an unreleased resource. The Python test covers a synthetic 120-minute session; real GPU endurance remains required.


- Prestream: preserve a bounded, commit-aware reserve within the configured stream budget even if reported local VRAM headroom reaches zero (#34). This is not an increase of the configured budget.
- Adaptive streamed detail: sample at 250 ms intervals; sustained pool pressure alone cannot reach the two most aggressive levels. Recover those levels when actual card pressure clears (#6).
- Frame generation: retire completed resources even on skipped frames; release the old feature and pictures after the fence before changing resolution/backend. FSR and Ditto fall back to actual title frames when base frame intervals exceed 45 ms, with history reset when generation resumes (#6, #18).
- GTX 1080 device removal (#35), phone brightness and coloured lighting artefacts (#18) still require game captures/DRED evidence; the above guards are not a confirmed fix for those symptoms.

## Environment Variables

| Variable | Default | Description |
| --- | --- | --- |
| `LARP_MESH_EMULATION` | Auto | Force compute-based mesh shader emulation (`1`) |
| `LARP_NO_BARYCENTRICS` | Auto | Disable `SV_Barycentrics` / `attributeAtVertex` emission (`1`) |
| `LARP_ALLOW_NO_RT` | `0` | Allow running without hardware DXR Tier 1.1 (`1`) |
| `LARP_RT_MISS` | Auto (`1` on non-DXR-1.1 GPUs) | Lower ray-query sites as clean misses without DXR Tier 1.1 (`0` to disable). Explicit `1` also disables the host RT builder on capable GPUs for same-GPU A/B testing. Eliminates 61 `0x80070057` pipeline refusals and uninitialized VRAM blue/white/rainbow specks (credited to [`cicicitroen/pascal-gtx10`](https://github.com/cicicitroen/pascal-gtx10), GPL-3.0) |
| `LARP_MESH_EMU_BATCH` | `1` | Enable 3-phase batched mesh emulation (`1` / `0`) |
| `LARP_STREAM_PAUSE_RESERVE` | `1` | Bounded prestream reserve: at most 256 MiB within the configured pool budget, once per pause, only while system commit headroom permits leaving 768 MiB. May use shared memory; set `0` for the strict VRAM-only policy. |
| `LARP_STREAM_PAUSE_RECOVER` | `0` | Development-only experiment: recover a paused streaming budget from new VRAM headroom with unchanged pool use. No overcommit; does not help when headroom remains zero. |
| `LARP_CLOSE_TRACE` | `0` | Development-only bounded CPU trace (last 32 events per list); printed on command-list Close failure. Also enabled by DRED, works without the debug layer. |
| `LARP_MESH_EMU_INDEXED` | `0` | Experimental ordered shared-vertex index stream; keeps the full mesh compute shader, preserves triangle order, and falls back for incompatible shaders or insufficient scratch capacity. Windows AMD/NVIDIA; batching required; AMD finite-position checking is performed before writing indices. |
| `LARP_MESH_EMU_COMPACT` | `0` | Opt-in GPU stream compaction → `DrawIndexedInstanced` (`1`); eligible single draws also work when batching is off |
| `LARP_MESH_ROOT_DELTA` | `0` | Experimental per-root argument updates for batched meshes. Enable for controlled A/B testing; off preserves all-or-nothing rebinding. |
| `LARP_FOCUS_MASK_CLEAR` | `0` | Experimental focus corruption diagnostic: zeroes discarded 1920x1080 RGBA8/RG8 masks before shader reads. It does not reconstruct focus highlights. |
| `LARP_SHADER_OPT` | `127` | Development-only: `255` additionally enables experimental control-flow fact propagation and PHI-edge pruning contributed by itszzshotz; uses independent shader and pipeline cache keys. |
| `LARP_MESH_FAST` | `0` | Experimental direct and eligible counted or multi-record indirect mesh dispatch: index-only CS and recomputed vertex shader (Windows AMD/NVIDIA; requires DXIL validation; AMD uses a finite-position geometry stage, incompatible pipelines retain the original path). |
| `LARP_HOST_FLOAT` | `0` | Experimental DXIL floating-point lowering for AMD and NVIDIA. `1` enables all forms; otherwise bitmask values 2–7 select forms (bit 0 FMax/FMin, bit 1 legacy multiply, bit 2 constant-bound median). Signed-zero/NaN edge cases and real GPU performance require A/B testing. |
| `LARP_MESH_EMU_MB` | `8` (per slot) | Intermediate buffer size per slot (2–1024 MiB). 32 slots on small budgets, up to 64 otherwise. Excessive settings are rejected before allocation; logs report the selected pool and any capacity reduction. |
| `LARP_HEAP_FIRST_LANE` | `1` (Win AMD) / `0` (NVIDIA) | Scalarize uniform pixel-shader heap indices via `WaveReadLaneFirst` (fixes Windows `amdxc64.dll` view-heap page faults) |
| `LARP_NO_LIVE_QUADS` | Five reported hashes (Win AMD) / `0` (other hosts) | Exit killed pixel-shader lanes at discard instead of keeping 2×2 quads live (`0`, `all`, or comma-separated 16-hex hashes) |
| `LARP_LOOP_EXIT` / `LARP_JOIN_EDGES` | `1` (Windows) / `0` (Wine) | Loop exit & empty-edge merging for AMD register pressure (cuts VGPR spills from 256 → 72) |
| `LARP_COHERENT_VIEWS` | `1` (AMD) / `0` (NVIDIA) | Globally coherent UAV handles across `s_barrier` on AMD RDNA WGP |
| `LARP_SKIP_SHADOW_MESH` | `0` | `0`: full shadows; `far` / `keep=2`: keep near cascades 0–1, skip far 2+; `keep=1`: keep cascade 0 only; `1`: skip all square shadow mesh passes |
| `LARP_AMBIENT_SPECULAR` | `0.75,0.12` (non-RT) / off (RT) | Screen-space reflection fallback after `CS_RayMiss`; explicit settings are respected by the launcher |
| `LARP_AMBIENT_FLOOR` | `0.15` (non-RT) / `0` (RT) | Upper cap for scene-adaptive non-RT GI floor (`0` disables completely) |
| `LARP_PROMPTS` | `auto` | Force controller/keyboard prompts (`xbox`, `ps`, `keys`, `auto`) |
| `LARP_DSP_REVERB` | `1` | Set `0` to bypass heavy CPU audio reverb |

---

## Historical Benchmarks & Technical Details (Tesla V100-SXM2-16GB)

These earlier measurements are retained for reference, not as v0.7.1 performance or frame-generation validation.

<details>
<summary><b>Click to expand V100 benchmarks, shadow cascade data & architecture details</b></summary>

Measured on **NVIDIA Tesla V100-SXM2-16GB** (PCIe Gen3 x16, 1530 MHz P0 boost, 16 GB HBM2, Windows 11, Series S mode, `1920x1080`, FSR 3.1.6):

### 1. Frame Rate Comparison (1080p, Series S)

| Shadow Mode (`LARP_SKIP_SHADOW_MESH`) | Native FPS | Frame Time | FSR 3.1 FG (`2x`) | LARP MVFG (`3x`) | Visual Trade-off |
| --- | :---: | :---: | :---: | :---: | --- |
| `0` (Full Shadows) | **16 – 20 FPS** | 50 – 62 ms | 32 – 40 FPS | 48 – 60 FPS | 100% stock shadows |
| `far` (`keep=2`, **Recommended**) | **19 – 25 FPS** | 40 – 52 ms | **38 – 50 FPS** | **57 – 75 FPS** | Keeps near Cascades 0–1 (characters, vehicles, streets); zero flicker |
| `1` (Skip All Shadow Meshes) | **21 – 30 FPS** | 33 – 47 ms | 42 – 60 FPS | 63 – 90 FPS | Fastest, but removes mesh cast shadows |

### 2. Cascade-Selective Shadow Reduction (`LARP_SKIP_SHADOW_MESH=far`)

Measured across the first **40,000** square depth-only shadow mesh draws in-world (`1280×5120` 4-cascade vertical sun atlas):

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

### 5. Technical Architecture & Key Fixes
1. **Compute-Based Mesh Shader Emulation (`cs_6_6` + Unpack `vs_6_6`)**: Translates `HwStage::Ms` -> `cs_6_6` with explicit DXIL `WaveSize`, synthesized unpack `vs_6_6`, finite off-screen degenerate culling `(-2, -2, -2, 1)`, adaptive 32–64-slot ring buffer, deferred OM/RS state batching, `PREP_FAST` UAV barrier, `LARP_SKIP_PIPELINES` support, and DRED command markers.
2. **No-Barycentrics Fallback & Perspective UV Fix**: Auto-disables `SV_Barycentrics` / `attributeAtVertex` and uses perspective interpolation (`mode = 2`) for `Eval::Weights` float inputs (addresses one cause of black phone UI; does not guarantee correct screen brightness under all lighting).
3. **Non-RT Indirect GI & Water Reflection Fallback (`ambient.rs`)**: 128-thread `groupshared` `gather` + 64-thread `mean`, `ExecuteIndirect` `Role::Miss` water reflection fix, and heuristic scene-adaptive floor (`room_luma * 0.25`, capped `<= 0.15`, min `0.01`; `0.0` on RT GPUs).
4. **Cross-Queue Sparse Tile Sync (`host.rs`, `sparse.rs`)**: Waits for copy & compute queues before all `UpdateTileMappings` calls (maps + unmaps) and signals `tiles_fence` on geometry unmaps (fixes D3D12 debug error `1047`).
5. **Typed UAV Store Guard & Shader Cache (`VSH2`)**: Per-format cached `UAV_TYPED_STORE` guard and emulation-aware `translation_fingerprint()`.

### 6. Verification Tests (Tesla V100-SXM2-16GB)
- `cargo test -p larp-shader mesh_emu` — **4/4 PASSED**
- `LARP_D3D12_DEBUG=1 cargo test -p larp-gpu mesh_emu` — **PASSED** (zero D3D12 debug errors)
- `LARP_D3D12_DEBUG=1 cargo test -p larp-gpu ambient::tests` — **4/4 PASSED**
- `cargo test -p larp-gpu sparse_tile_mappings` — **PASSED**

</details>

---

## License & Credits

GPL-3.0-or-later (matching upstream LARP / Darner).

**Community code contributors:** [itszzshotz](https://github.com/itszzshotz) and [cicicitroen](https://github.com/cicicitroen). See the [original patch material and contribution provenance](docs/contributions.md) for the exact contributions and historical author attribution.

- **[@itszzshotz](https://github.com/itszzshotz)**: GTX/Pascal compatibility patches, shader optimizer and hot-path ideas, and same-GPU gameplay comparisons ([integration notes](docs/contributor-gtx-audit.md), [#25](https://github.com/cgz12345/larp-nomesh-patch/issues/25)).
- **Upstream**: [LARP](https://git.gtahub.st/gamingwithhomie69/larp) / Darner contributors.
- **Windows AMD pixel-shader fixes (`LARP_HEAP_FIRST_LANE`, `LARP_NO_LIVE_QUADS`)**: ported from upstream `v1.3.0-amd-rc.2` (with RX 5600 XT root-cause isolation by `@1titcharito-ops` in [#6](https://github.com/cgz12345/larp-nomesh-patch/issues/6)).
- **Non-DXR-1.1 clean ray-query miss lowering (`LARP_RT_MISS`) & unbuilt-BVH indoor skip list**: credited to [`cicicitroen/pascal-gtx10`](https://github.com/cicicitroen/pascal-gtx10) (GPL-3.0-or-later).


### Slow cold-start and indirect recording diagnostics

On a slow CPU, the optional pipeline wait budget can make the title responsive while background graphics pipelines are prepared, but it may also trigger missing work or invalid commands on Pascal ([Discussion #41](https://github.com/cgz12345/larp-nomesh-patch/discussions/41)). Keep the default blocking wait for normal use. The following is a historical diagnostic configuration, not a recommended launch command:

```powershell
.\Launch-LARP-NoMesh.ps1 -PipelineWaitMs 5000 -StreamBudget 3000 -CardBudget 4500
```

The numbers above are the GTX 1070 test configuration in Discussion #28, not universal defaults. Omit both memory overrides for automatic budgeting. `-PipelineWaitMs 0` restores the default blocking path; omission preserves any existing environment setting.

- `LARP_KEEP_GRAPHICS_PIPELINES=1` retains graphics pipelines through first use at a possible memory cost.
- `LARP_KEEP_DRAWN_PIPELINES=0` disables retention of pipelines drawn in previous runs.
- `LARP_WARM_MANIFEST` is enabled by default; `verify` checks warm-cache entries, and `0` disables it.
- The debug layer can fail to initialize with `0x887A002D` if the Windows Graphics Tools optional feature is unavailable. DRED cannot provide GPU-removal breadcrumbs for every command-list-recording error. A log saying the debug layer could not load is not a clean validation pass.
- SDL3 is needed for SDL-backed controller support; without it, LARP falls back to XInput. If using a separately installed matching SDL3 library, set `LARP_SDL_PATH` to its directory.
