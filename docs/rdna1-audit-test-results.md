# RDNA1 Mesh Stability Audit (`fe96bba`) — Local V100 Test Report

- **Branch / Commit**: `rdna1-mesh-stability-audit` @ `fe96bba`
- **Baseline Compared Against**: `main` / `v0.3.3` (`b00c99b` / `655488e`)
- **Test Host**: Windows 11, **NVIDIA Tesla V100 16 GB** (Volta, no native mesh shaders, no `SV_Barycentrics`, DXR 1.0), Windows SDK `10.0.26100.0` (`dxil.dll`)
- **Code Modified Locally**: None (strict test-only pass)

---

## 1. Build & Compilation Status

| Target | Result | Duration | Notes |
|---|---|---|---|
| `cargo build --release -p larp` | ✅ **PASS** | 1m 18s | 0 errors; 2 minor `dead_code` warnings in `crates/larp-gpu/src/host.rs` (`WINE_SHADER_CAPS`, `shader_caps_refusal`) |

---

## 2. Unit Tests & D3D12 Debug + GBV E2E Suite

All tests from `docs/rdna1-audit-testing.md` were executed in `--release` mode. All GPU tests ran with **`LARP_D3D12_DEBUG=1` + `LARP_D3D12_GBV=1`**.

| Test Command | Config | Result | Details |
|---|---|---|---|
| `cargo test --release -p larp-shader --lib` | default | ✅ **PASS** | **86 passed, 0 failed, 3 ignored** (microbenchmarks); includes `ps_color_scale_requires_exact_hash_and_finite_value`, PSV0/interpolation, and `unpack_vs` tests |
| `cargo test --release -p larp-gpu --lib v100_mesh_emu_full_e2e_test` | `DEBUG=1`, `GBV=1`, default | ✅ **PASS** | 128 mixed draws + `unpack_vs` PSO, 0 D3D12/GBV errors (3.51 s) |
| `cargo test --release -p larp-gpu --lib v100_mesh_emu_full_e2e_test` | `DEBUG=1`, `GBV=1`, **`LARP_MESH_EMU_COMPACT=1`** | ✅ **PASS** | 128 mixed draws + `COMPACT` path, 0 D3D12/GBV errors (0.63 s) |
| `cargo test --release -p larp-gpu --lib mesh_group_cap_never_exceeds_allocation` | `DEBUG=1`, `GBV=1` | ✅ **PASS** | 1 passed, 0 failed |
| `cargo test --release -p larp-gpu --lib mesh_indirect_count_and_compact_capacity_are_bounded` | `DEBUG=1`, `GBV=1` | ✅ **PASS** | 1 passed, 0 failed |
| `cargo test --release -p larp-gpu --lib ambient::tests` | `DEBUG=1`, `GBV=1` | ✅ **PASS** | 4 passed, 0 failed (incl. `v100_ambient_pipeline_test`) |
| `cargo test --release -p larp-gpu --lib sparse_tile_mappings` | `DEBUG=1`, `GBV=1` | ✅ **PASS** | 1 passed, 0 failed |
| `cargo test --release -p larp-gpu --lib naming_an_idle_copy_reopens_the_refresh_epoch_once` | `DEBUG=1`, `GBV=1` | ✅ **PASS** | 1 passed, 0 failed |
| `cargo test --release -p larp-gpu --lib write_combined_heap_mirror_modes_are_explicit` | `DEBUG=1`, `GBV=1` | ✅ **PASS** | 1 passed, 0 failed |
| `cargo test --release -p larp-gpu --lib mesh_root_binding_comparison_requires_exact_match` | `DEBUG=1`, `GBV=1` | ✅ **PASS** | 1 passed, 0 failed |

---

## 3. Full Offline Corpus DXIL Validation (`created-shaders.bin`, 19,099 Shaders)

Validated with Windows SDK `10.0.26100.0\x64\dxil.dll`:

### 3.1 AMD Wave64 Forced (`HOST_MAX_WAVE=64`, `LARP_MESH_EMULATION=1`, `LARP_NO_BARYCENTRICS=1`, `LARP_RT_MISS=1`, `LARP_HEAP_FIRST_LANE=1`, `LARP_NO_LIVE_QUADS=all`, `LARP_COHERENT_VIEWS=1`)
- **Containers**: `19,099` (`19,070` translated, `29` SM5/non-DXIL)
- **Emulated Mesh Shaders (`cs_6_6`)**: **6,687 / 6,687 (100%) PASSED** `dxil.dll` validation
- **Compute Shaders**: **2,675 / 2,675 (100%) PASSED** (`2,675` emitted of `2,682`)
- **Vertex & Pixel Shaders**: **9,647 / 9,701 PASSED** (`54` failures = `31 Ps` + `23 Vs` pre-existing upstream signature errors; **0 new interpolation/barycentric/translation errors** compared to `main`!)
- **Replacements**: `20` replaced, `0` refused

### 3.2 NVIDIA V100 Wave32 Default (`HOST_MAX_WAVE=32`, `LARP_MESH_EMULATION=1`, `LARP_NO_BARYCENTRICS=1`, `LARP_RT_MISS=1`)
- **Emulated Mesh Shaders (`cs_6_6`)**: **6,687 / 6,687 (100%) PASSED** `dxil.dll` validation
- **Compute Shaders**: **2,677 / 2,677 (100%) PASSED** (`2,677` emitted of `2,682`)
- **Vertex & Pixel Shaders**: **9,647 / 9,701 PASSED** (identical 54 pre-existing upstream signature errors; **0 regressions**)
- **LDS meetings**: `204` compute programs (`3,617` meetings made, `1,911` left out)
- **Replacements**: `22` replaced, `0` refused

---

## 4. Isolated-Cache Startup & `LARP_MESH_EMU_VALIDATE_VS=1` Smoke Check

- Launched `fe96bba` with a completely isolated shader/pipeline cache (`cache_audit` & `cache_audit_val`) and default parameters (`LARP_UPSCALER=off`, `LARP_FRAME_GENERATION=off`, `LARP_D3D12_DEBUG=1`, `LARP_D3D12_DRED=1`, `LARP_MESH_EMU_VALIDATE_VS=1`).
- **Startup D3D12 Debug Layer errors (`severity=0` / `severity=1`)**: **0**
- **`LARP_MESH_EMU_VALIDATE_VS=1`**: Confirmed active via `dxil.dll` (`mesh emulation: unpack VS DXIL validation passed=1 failed=0` on startup mesh pipeline).

---

## 5. Interactive In-World V100 Playtest (`fe96bba`, Default Parameters, Isolated Cache)

- **Log**: `manual_audit_fe96bba_20261210-005253.log` (total runtime **7m 34s**, clean user exit)
- **Settings**: Series S, native **1920×1080 TAA** (`LARP_UPSCALER=off`, `LARP_FRAME_GENERATION=off`), `LARP_SKIP_SHADOW_MESH=far`, all audit diagnostic switches **OFF** (default config)
- **Mesh Emu Buffer Allocation**: `output_mb=8 compact_kb=64 ring=64 max_group_cap=4096 compact=false` (confirms the ~124 MiB compact buffer reduction when `COMPACT` is off)

| Metric | Observed Value (`fe96bba` Default on V100) |
|---|---|
| **GPU Stability / Crashes** | ✅ **0 crashes / 0 `0x887A0006` device removals** over 7m 34s session |
| **Heavy 3D Scene (~5,900 draws/frame)** | **18.9–19.0 FPS** (`52.5–53.0 ms/frame`, CPU prep `3.3–4.1 ms`, GPU `96–98%` busy) |
| **Sustained 3D World (~2,150 draws/frame)** | **26.2–27.1 FPS** (`36.8–38.1 ms/frame`, CPU prep `2.1–2.9 ms`, GPU `93–96%` busy) |
| **Peak Dedicated VRAM** | **6,847 MB** / 15,376 MB budget (shared: `920 MB`) |
| **Dropped Draws (missing pipeline)** | `0` per frame (steady state) |
| **Memory / Aliasing Warnings** | `shadow.rs:3093` = `17` (rate-limited at world load), `memory.rs:316` = `0`, `unmapped` = `0` |

---

## 6. Follow-up Verification on Commit `e8b11c9` (Real Non-Empty & Compact Indirect Draw GPU Readback E2E)

- **Commit**: `e8b11c9` (`test(mesh): exercise real nonempty and compact indirect draws`)
- **Environment**: Windows 11, **NVIDIA Tesla V100 16 GB**, `LARP_D3D12_DEBUG=1`, `LARP_D3D12_GBV=1`
- **Code Modified Locally**: None

| Test Command | Config | Result | Output / Duration |
|---|---|---|---|
| `cargo test --release -p larp-gpu --lib mesh_emu::tests -- --nocapture` | `DEBUG=1`, `GBV=1`, **`COMPACT=OFF`** (default) | ✅ **PASS** | `4 passed, 0 failed` (`3.29s`) — `mesh E2E: 128 nonempty draws, indirect argument/readback assertions, compact=false: PASSED!` |
| `cargo test --release -p larp-gpu --lib v100_mesh_emu_full_e2e_test -- --nocapture` | `DEBUG=1`, `GBV=1`, **`LARP_MESH_EMU_COMPACT=1`** | ✅ **PASS** | `1 passed, 0 failed` (`0.65s`) — `mesh E2E: 128 nonempty draws, indirect argument/readback assertions, compact=true: PASSED!` |

---

## 7. Not Covered in This Pass (No Interactive In-Game Run Requested)

- **Same-scene `v0.3.3` vs `e8b11c9` A/B FPS / 1% Low / VRAM / GPU time**: skipped in this pass (user opted not to run interactive gameplay; automated headless launch cannot advance past GTA VI's "Press A / Enter" screen without modifying `gameinput.rs`).
- **In-game phone display (day/night/indoors)** & **visual regression checks**: skipped in this pass.
- **`LARP_WCHEAP_MIRROR=1` in-world A/B test** (`shadow.rs:3093` 17-warning count & perf delta): skipped in this pass (requires entering the 3D world).
- **Physical AMD RDNA 1 (`RX 5600 XT` / `RX 5700 XT`, `gfx1010`)**: requires physical RDNA 1 hardware / community testing (not available on this V100 host).
