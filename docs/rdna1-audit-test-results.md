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
- **`LARP_MESH_EMU_VALIDATE_VS=1`**: Confirmed active via `dxil.dll` (`mesh emulation: unpack VS DXIL validation passed=1 failed=0` on startup mesh pipeline; remaining in-world mesh pipelines require advancing past the title screen).

---

## 5. Pending Interactive In-World Checks (Requires Manual Gameplay Input)

Because automated headless/background `keybd_event` cannot advance past the GTA VI "Press A / Enter" title screen without modifying `gameinput.rs`, the following interactive in-world checks on V100 are ready for a manual 2–5 minute playtest using the warmed isolated caches (`cache_base` vs `cache_audit`):

- [ ] **In-world FPS, GPU/CPU frame time, 1% lows, VRAM** (`v0.3.3` baseline vs `fe96bba` default, native 1080p TAA, FSR & FG off)
- [ ] **In-world `LARP_D3D12_DEBUG=1` + `LARP_MESH_EMU_VALIDATE_VS=1`** full `unpack_vs` validation tally across all in-world mesh pipelines & `shadow.rs:3093` stale-read count
- [ ] **Long-run GPU stability** (V100 extended session)
- [ ] **Phone display check**: bright daytime (noon), night/dusk, and indoors (evaluating native interpolation preservation)
- [ ] **Visual regression check**: texture flicker, character lighting, LOD lights disappearing, shadow anomalies
- [ ] **Physical AMD RDNA 1 (`RX 5600 XT` / `RX 5700 XT`) testing**: still requires community/physical `gfx1010` hardware (unavailable on this V100 host)
