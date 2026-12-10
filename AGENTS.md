# AGENTS.md — AI Assistant & Contributor Guide

This repository (`cgz12345/larp-nomesh-patch`) is **100% AI-built** and designed so any player or contributor can use an AI coding assistant (Antigravity, Claude Code, Codex, Cursor, etc.) to install, tune, debug GPU crashes, or submit PRs.

## 1. Repository Layout & Upstream Base

- **Full patched source**: `larp/` (ready to edit, test, and `cargo build --release -p larp` directly!)
- **Unified patch (optional)**: `patches/larp-nomesh-compat.patch` (diff against upstream LARP `f2d29fea48a920b608c2e750d25ebfe06e0288c2`)
- **Apply helper**: `.\apply.ps1 -RepoDir "<path-to-larp-src>" -Target larp`
- **Player launchers**: `examples/Play-LARP-NoMesh.cmd` + `examples/Launch-LARP-NoMesh.ps1`

## 2. Key Patched Subsystems

| File (inside upstream LARP) | Role |
| :--- | :--- |
| `crates/larp-shader/src/emit/mesh_emu.rs` | Translates console `HwStage::Ms` to `cs_6_6` (explicit DXIL `WaveSize`, finite off-screen culling `(-2,-2,-2,1)`) + synthesized `unpack_vertex_shader` (`vs_6_6`). |
| `crates/larp-gpu/src/mesh_emu.rs` | 32–64-slot HBM2/VRAM ring buffer, 3-phase batched compute dispatch, `PREP_FAST` UAV barrier, DRED command markers, `v100_mesh_emu_full_e2e_test`. |
| `crates/larp-gpu/src/draw.rs` | Emulated mesh dispatch, `LARP_SKIP_SHADOW_MESH=far\|keep=N\|1` cascade filtering, `LARP_SKIP_PIPELINES`. |
| `crates/larp-gpu/src/ambient.rs` | Non-RT diffuse GI uses 80x45 probes plus depth-validated reprojected screen rays; legacy fallback and 160x90 reflection misses remain. Adaptive floor max 0.15, min 0.01; off on RT GPUs. |
| `crates/larp-gpu/src/host.rs` & `sparse.rs` | Cross-queue `UpdateTileMappings` sync (D3D12 error `1047`), Windows AMD detection (`set_host_amd`). |
| `crates/larp-shader/src/emit/lower.rs`, `shader.rs`, `mod.rs` | Windows AMD pixel-shader fixes (`LARP_HEAP_FIRST_LANE`, `LARP_NO_LIVE_QUADS`), no-barycentrics fallback, perspective UV fix (`mode = 2`). |
| `crates/larp-gpu/src/shader_cache.rs` | `VSH2` cache fingerprint including `mesh_emulation`, `no_barycentrics`, `heap_first_lane`, and `no_live_quads`. |

## 3. Critical Rules & Common Pitfalls

1. **NEVER set `LARP_MESH_EMU_MB=128` on 6–8 GB GPUs**:
   - `LARP_MESH_EMU_MB` is **per ring slot** (32 on small budgets, up to 64). Unset = 256 or 512 MiB output. Runtime bounds the scratch pool against a quarter of the memory budget; use the default on 6–8 GB cards.
2. **6 GB VRAM GPUs (RX 5600 XT, GTX 1060 6 GB)**:
   - Always pass `--stream-budget 3000` (e.g. via `Play-LARP-NoMesh.cmd` setup wizard or `-StreamBudget 3000`) to avoid infinite loading screens.
3. **Never share game binaries or compiled pipeline caches**:
   - Only commit/PR source patches, scripts, and documentation.
4. **Always verify D3D12 changes with Debug Layer**:
   - Run `LARP_D3D12_DEBUG=1 cargo test -p larp-gpu --lib v100_mesh_emu_full_e2e_test` (and `ambient::tests`, `sparse_tile_mappings`, `cargo test -p larp-shader --lib`).
5. **Preserve line endings when exporting `.patch` files**:
   - Always export with `git diff --binary --output=patches/larp-nomesh-compat.patch f2d29fea48a920b608c2e750d25ebfe06e0288c2..HEAD` and verify with `git apply --check` on a clean `f2d29fe` worktree.

## 4. Debugging a GPU Crash (`0x887A0006` / `DEVICE_HUNG`)

1. Capture a DRED + Debug Layer log using:
   ```powershell
   .\Launch-LARP-NoMesh.ps1 -DebugDred
   ```
   (Log is saved automatically under `logs\dred-<timestamp>.log`.)
2. Check startup lines:
   - Confirm `LARP_MESH_EMULATION` active, and on Windows AMD confirm `heap_first_lane=true` and `LARP_NO_LIVE_QUADS` active.
3. Isolate with single-variable toggles (change only ONE variable per run!):
   - `LARP_ONE_QUEUE=1` (rules out cross-queue sync)
   - `LARP_WINE_NO_SPARSE=1` (rules out sparse tile mappings)
   - `LARP_MESH_EMU_BATCH=0` (rules out 3-phase batching)
   - `LARP_HEAP_FIRST_LANE=0` / `LARP_NO_LIVE_QUADS=0` (Windows AMD A/B)
   - `LARP_SKIP_PIPELINES=<hash>` (bisect a single crashing shader hash)
4. When your fix works locally, export `patches/larp-nomesh-compat.patch`, verify `git apply --check`, and open a Pull Request!
