# AMD RDNA 1 (`RX 5600 XT` / `RX 5700 XT`, `gfx1010`) `0x887A0006` Hang — Investigation & Local Test Results

> **Purpose of this document**: Consolidate all community DRED logs (`#6`, `#11`, `#13`) and local offline/validation test results from `v0.3.1`–`v0.3.3` so external AI assistants and community developers with physical AMD RDNA 1 hardware can pick up the root-cause analysis without repeating ruled-out hypotheses.

---

## 1. Current Hardware Status Matrix (`v0.3.3`)

| GPU | Architecture | Host Wave Size | Mesh Emulation Status |
|---|---|---|---|
| **NVIDIA Tesla V100 16 GB** | Volta (SM 7.0) | Wave32 | ✅ Stable in-world (0 hangs, 0 D3D12 errors) |
| **NVIDIA GTX 1070 8 GB** | Pascal (SM 6.1) | Wave32 | ✅ Stable in-world (`#8`, `#10`, `#12`) |
| **AMD RX 5700 XT 8 GB** | RDNA 1 (`gfx1010`) | Dual Wave32/Wave64 (`max=64`) | ❌ Reaches world/cutscene (21–29 FPS), then hangs with `0x887A0006` (`DXGI_ERROR_DEVICE_HUNG`) |
| **AMD RX 5600 XT 6 GB** | RDNA 1 (`gfx1010`) | Dual Wave32/Wave64 (`max=64`) | ❌ Same `0x887A0006` hang inside `mesh_emu` |

---

## 2. Exact Failure Data from Community Logs (`#6`, `#13`)

### Key Pattern
Every AMD RDNA 1 GPU hang shares the **exact same signature**:
- **`0x887A0006` (`DXGI_ERROR_DEVICE_HUNG`)** with **NO page fault address** (`VA = none`).
- **ZERO D3D12 Debug Layer errors** (verified on real RX 5700 XT with `LARP_D3D12_DEBUG=1` active).
- Occurs **even with `TdrDelay=60`** (true GPU hang / lockup, not a 2-second Windows TDR timeout).
- Occurs **even with `LARP_ONE_QUEUE=1` and `LARP_WINE_NO_SPARSE=1`**.
- Occurs on **different `mesh_emu` shaders every run** (skipping the first crashing shaders just moves the hang to a later `mesh_emu` draw).
- **Critical anomaly**: Setting **`LARP_MESH_EMU_BATCH=0` makes the hang happen ~3× FASTER** (`~8s` instead of `~25s`).

### Summary of Individual Logs

| Reporter | GPU & Config | Build | Time to Crash | DRED Partial Breadcrumb | Failing Context |
|---|---|---|---|---|---|
| `qazwsxedc55` (`#6`) | RX 5700 XT 8 GB, `TdrDelay=60`, `LARP_D3D12_DEBUG=1` (0 errors) | `v0.3.1` | **302 s (5 min in-world, 21.8–28.8 FPS)** | `1920/1934 Some(5)` / `list 268 of 270` | `mesh_emu draw indirect slot=6` (`[mesh 9aff566ca0fa7c98, pixel ade80bd3184e52df]`), all `out` VAs strictly inside `out_va_range` |
| `alishvi` (`#13`) | RX 5700 XT 8 GB, `TdrDelay=default` | `v0.3.3` | ~90 s | **`2520/2598 Some(11)`** (`list 11 of 278`, 1,255 items) | `mesh_emu draw indirect` (`[mesh 0a2ea81ca59d6510, pixel 19acd330dacc8f32]`) |
| `megagheims` Run 1 (`#6`) | RX 5700 XT 8 GB, `LARP_ONE_QUEUE=1`, `LARP_WINE_NO_SPARSE=1`, 720p, shadows `far` | `v0.3.3` | ~25 s | **`1582/1908 Some(5)`** (`list 5 of 271`, 923 items) | `mesh_emu draw indirect` (`[mesh e4f180d70ad84a74, pixel a686a374bbf863c1]` / `[mesh 0a2ea81ca59d6510, pixel 19acd330dacc8f32]`) |
| `megagheims` Run 2 (`#6`) | Same + skipped `0a2ea81ca59d6510,29f7805ffefc2e63,19acd330dacc8f32` | `v0.3.3` | ~90 s | **`513/594 Some(25)`** (`list 25 of 271`, 283 items) | `mesh_emu draw direct` / `indirect` (`[mesh dbbc6ccc56963935, pixel 74d016634e50b80e]`) |
| `megagheims` Run 3 (`#6`) | Same + **`LARP_MESH_EMU_BATCH=0`** | `v0.3.3` | **~8 s (3× faster!)** | **`192/301 Some(11)`** (`list 11 of 266`) | Immediate `mesh_emu` path (unmarked draws inside `list 11`) |
| `evertwoud` (`#13`) | RX 5700 XT 8 GB, **16 GB RAM** | `v0.3.3` | During first 3D entry | *(Not a GPU hang)* | 20 s pipeline-compile stall followed by CPU `0xc0000005` null write at `+0x23cf683` |

*(Note: `megagheims` also noted `title memory read inside a buffer the GPU owns` at `shadow.rs:3093` ~1 s before 3D starts on every run.)*

---

## 3. Local Verification & Ruled-Out Hypotheses

All tests below were run locally on Windows 11 with **Windows SDK `10.0.26100.0` (`dxil.dll`, `dxc.exe`)**, **AMD Radeon GPU Analyzer `2.15` (`rga.exe` with bundled `amdxc64.dll`)**, and **NVIDIA Tesla V100**.

### 3.1 Official `dxil.dll` Full Corpus Validation (19,099 Real GTA 6 Shaders)
Ran `larp.exe translate --validate --list` against the full `created-shaders.bin` corpus (197 MB) with AMD RDNA 1 settings forced:
```text
LARP_MESH_EMULATION=1
LARP_NO_BARYCENTRICS=1
LARP_RT_MISS=1
LARP_HEAP_FIRST_LANE=1
LARP_NO_LIVE_QUADS=all
LARP_COHERENT_VIEWS=1
LARP_HOST_MAX_WAVE=64
```
- **Emulated Mesh Shaders (`cs_6_6`)**: **6,687 / 6,687 (100%) PASSED** official `dxil.dll` validation.
- **Compute Shaders**: **2,675 / 2,675 (100%) PASSED** official `dxil.dll` validation.
- **All crashing AMD shaders** (`0a2ea81ca59d6510`, `9aff566ca0fa7c98`, `c0f0db84d228f441`, `dbbc6ccc56963935`, `ade80bd3184e52df`, `19acd330dacc8f32`, `74d016634e50b80e`) **PASSED** `dxil.dll` validation.
- **54 VS/PS signature errors** (`31 Ps` + `23 Vs`: `Container part 'Program Input/Output Signature' does not match expected for module`) were tested with vanilla upstream flags (`LARP_MESH_EMULATION=0`, `LARP_NO_BARYCENTRICS=0`, `LARP_RT_MISS=0`) and reproduced identically — they are pre-existing upstream LARP issues unrelated to mesh emulation.

### 3.2 Wave32 vs Wave64 DXIL Diff on Crashing Mesh Shaders
Dumped and disassembled (`dxc.exe -dumpbin`) both `HOST_MAX_WAVE=32` (NVIDIA) and `HOST_MAX_WAVE=64` (AMD) DXIL for `0a2ea81ca59d6510`, `9aff566ca0fa7c98`, `c0f0db84d228f441`, `dbbc6ccc56963935`, and `ade80bd3184e52df`:
- All 4 crashing emulated Mesh Shaders have:
  - **0 `dx.op.barrier`** calls (rules out divergent `s_barrier` deadlock).
  - **0 loops / back-edges** (rules out infinite shader loops).
  - **0 Wave64-dependent intrinsics** (no `WaveActiveBallot`, `WaveGetLaneIndex`, or `WaveReadLaneAt`; only `WaveReadLaneFirst`).
- The **only** DXIL difference between Wave32 and Wave64 on all 4 mesh shaders is the metadata tag `; WaveSize=64` (`!{i32 64}`).
- `ade80bd3184e52df` (`Ps`) has **0 diff lines** between Wave32 and Wave64.

### 3.3 AMD Offline Compiler (`rga.exe` 2.15 / real `amdxc64.dll`) ISA Analysis
Compiled `0a2ea81ca59d6510` (both Wave32 and Wave64 blobs) through AMD's bundled `amdxc64.dll` (`rga.exe -s dx12 --offline -c gfx1100`):
- **Compilation**: Succeeded cleanly on both Wave32 and Wave64.
- **Resource stats**:
  - `USED_VGPRs=120`, `VGPR_SPILLS=0`
  - `USED_SGPRs=96`, `SGPR_SPILLS=0`
  - `SCRATCH_MEM=0`, `USED_LDS_BYTES=0`, `ISA_SIZE=23768`
- **ISA diff**: Wave32 and Wave64 produced **byte-identical** RDNA ISA (`406,682` bytes disassembly).
- Note: RGA 2.15 offline mode supports `gfx1100+` (RDNA 3/4), not `gfx1010` (RDNA 1), so `gfx1010`-specific `amdxc64.dll` codegen differences cannot be ruled out by RGA 2.15 alone.

### 3.4 D3D12 Debug Layer + GPU-Based Validation (`LARP_D3D12_GBV=1`)
- `cargo test --release -p larp-gpu v100_mesh_emu_full_e2e_test` with `LARP_D3D12_DEBUG=1`, `LARP_D3D12_GBV=1`, `LARP_HEAP_FIRST_LANE=1`, `LARP_NO_LIVE_QUADS=all`, `LARP_COHERENT_VIEWS=1`, `LARP_HOST_MAX_WAVE=64`: **PASSED (0 errors)**.

---

## 4. Remaining Suspects & Code Pointers for Next Investigation

Since DXIL validity, shader barriers/loops, and D3D12 API validation are all clean, the remaining suspects center on **`mesh_emu` runtime synchronization / AMD RDNA 1 (`gfx1010`) driver behavior**, especially anything that gets **worse when `LARP_MESH_EMU_BATCH=0` (8 s vs 25 s)**:

1. **Compute ↔ Graphics transition frequency & barriers on `gfx1010`**:
   - With `LARP_MESH_EMU_BATCH=0`, every single mesh draw executes `PREP_FAST (CS)` → barrier → `mesh_emu (CS)` → barrier → `unpack_vs + PS (Graphics)` individually (10–30× more Compute↔Graphics transitions and `uav_barrier_all` calls per frame than `BATCH=1`).
   - Code: `larp/crates/larp-gpu/src/mesh_emu.rs` (`flush_batch`, lines 351–760), `larp/crates/larp-gpu/src/draw.rs` (`dispatch_mesh_emulated`, lines 5648–6050).
2. **Global `RING = 64` slot allocation across command lists**:
   - `Buffers::next_slot()` (`larp/crates/larp-gpu/src/mesh_emu.rs:144`) hands out slots from a single global `RING = 64` pool via `AtomicUsize`, while resource states (`mesh_emu_take_output`, `mesh_emu_take_indirect`, `mesh_emu_common`) are tracked per `HostList` (`larp/crates/larp-gpu/src/host.rs:12153-12230`).
   - Worth auditing whether two parallel command lists or rapid wraparound in `BATCH=0` can alias a slot or leave an implicit promotion/decay mismatch on AMD's CP/ME.
3. **Title's indirect arguments buffer (`args_base`) state before `PREP_FAST` reads it via root SRV**:
   - In `mesh_emu.rs:468` and `draw.rs:5924`, we emit `uav_barrier_all(l)` before `PREP_FAST` reads `item.args_base` as a root SRV (`SetComputeRootShaderResourceView(1, item.args_base)`). If the title's buffer is in `INDIRECT_ARGUMENT` or `UNORDERED_ACCESS` on another queue or needs an explicit resource transition / cache flush on RDNA 1, `PREP_FAST` could read stale/garbage group counts.
4. **`LARP_HEAP_FIRST_LANE` currently limited to Pixel Shaders (`self.pixel`)**:
   - `larp/crates/larp-shader/src/emit/shader.rs:816-826` only emits `dx.op.waveReadLaneFirst.i32` before `createHandleFromHeap(..., nonuniform=false)` when `self.pixel == true`.
   - Emulated Mesh Shaders (`cs_6_6`) still pass VGPRs from `rawBufferLoad` into `createHandleFromHeap(..., i1 false, i1 false)`. While `gfx1100` `amdxc64.dll` automatically inserted `v_readfirstlane_b32`, older **`gfx1010` (RDNA 1)** `amdxc64.dll` may not — worth testing `self.pixel || self.mesh_emu` on real RDNA 1 hardware.
5. **Unvalidated `unpack_vs` (`vs_6_6`) on `gfx1010`**:
   - `larp/crates/larp-shader/src/emit/mesh_emu.rs:111` (`unpack_vertex_shader`) is synthesized dynamically per pipeline and is not part of `larp.exe translate --validate`. Although simple and branchless-except-cull (outputting finite `(-2, -2, -2, 1)` for culled triangles), testing its DXIL through `dxil.dll` and real `gfx1010` driver on complex 6-MRT G-buffer signatures (e.g. `19acd330dacc8f32`) is worthwhile.
6. **Direct vs Indirect `mesh_emu` & `LARP_MESH_EMU_COMPACT=1`**:
   - On `RX 5700 XT`, testing `LARP_MESH_EMU_COMPACT=1` (switches Phase 3 from `DrawInstanced`/`ExecuteIndirect(Draw)` with 60–80% culled triangles to `ExecuteIndirect(DrawIndexed)` with compacted indices) is an untested diagnostic variable.
