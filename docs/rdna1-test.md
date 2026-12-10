# RDNA1 diagnostic build (test branch)

Baseline: v0.5.1. This is an experimental build, not a stable release or a confirmed GPU-hang fix.

The test build incorporates the Windows RDNA1 pixel-shader waterfall workaround from [upstream PR #5437](https://github.com/larpcity/larp/pull/5437), authored by Imontlaji. The upstream [DRED report](https://github.com/larpcity/larp/issues/417#issuecomment-7564033267) includes exactly the mesh/pixel pair `0a2ea81ca59d6510` / `19acd330dacc8f32` seen in our #23. Two upstream RX 5700 XT Windows systems reported 36 and 80 minutes without a hang with the workaround and their other patches. This build ports the core translator changes, not the other fork's renderer. It enables `LARP_PS_KEEP_WATERFALL` by default only for native Windows AMD adapters without hardware barycentrics. The startup log reports the default and effective policy. The shader and pipeline keys fingerprint it; allow the cache to rebuild. Residual non-uniform texture/sampler handles are scalarized as a safety net (raw buffers are unaffected); visual validation at material boundaries remains necessary.

The game runtime now accepts an explicit LARP_HOST_MAX_WAVE override when the selected D3D12 adapter reports support for the requested wave size. It selects the translator's host-wave policy; shaders that require wider logical waves may still need emulation or their own declared wave size. It does not globally force the driver's physical wave size. The startup log reports the adapter minimum, maximum, effective translator policy and requested value. The shader cache and pipeline manifest already fingerprint the effective Wave32 policy. The launcher now preserves LARP_MESH_EMU_BATCH, and the mesh runtime initialization log reports the effective batch flag and limit.

For RX 5700 XT reports #13, #19 and #21, use a clean copy of the test build and keep all settings unchanged between trials. Install Windows Graphics Tools if available. Keep frame generation off initially and do not change TDR settings.

Run these commands separately in PowerShell, starting with default settings:

```powershell
Remove-Item Env:LARP_HOST_MAX_WAVE,Env:LARP_MESH_EMU_BATCH,Env:LARP_MESH_EMU_BATCH_LIMIT,Env:LARP_ONE_QUEUE,Env:LARP_MAX_INFLIGHT_LISTS,Env:LARP_PS_KEEP_WATERFALL -ErrorAction SilentlyContinue
.\Launch-LARP-NoMesh.ps1 -DebugDred
```

The first test should use the new default waterfall policy. If it survives the previously failing scene for several minutes, repeat under the same conditions with the old policy for comparison:

```powershell
$env:LARP_PS_KEEP_WATERFALL = '0'
.\Launch-LARP-NoMesh.ps1 -DebugDred
Remove-Item Env:LARP_PS_KEEP_WATERFALL
```

If the default still hangs, continue the following independent tests with the default waterfall policy.

Then Wave32 translation only:

```powershell
$env:LARP_HOST_MAX_WAVE = '32'
.\Launch-LARP-NoMesh.ps1 -DebugDred
Remove-Item Env:LARP_HOST_MAX_WAVE
```

Then the existing non-batched path only:

```powershell
$env:LARP_MESH_EMU_BATCH = '0'
.\Launch-LARP-NoMesh.ps1 -DebugDred
Remove-Item Env:LARP_MESH_EMU_BATCH
```

Then a smaller batch only, if needed:

```powershell
$env:LARP_MESH_EMU_BATCH_LIMIT = '8'
.\Launch-LARP-NoMesh.ps1 -DebugDred
Remove-Item Env:LARP_MESH_EMU_BATCH_LIMIT
```

If still hanging, test the existing single-queue path alone:

```powershell
$env:LARP_ONE_QUEUE = '1'
.\Launch-LARP-NoMesh.ps1 -DebugDred
Remove-Item Env:LARP_ONE_QUEUE
```

Then test reduced in-flight command-list depth alone:

```powershell
$env:LARP_MAX_INFLIGHT_LISTS = '64'
.\Launch-LARP-NoMesh.ps1 -DebugDred
Remove-Item Env:LARP_MAX_INFLIGHT_LISTS
```

The default is 256; valid overrides are 1–256. The threshold triggers waiting after a submission, so a single large submission can exceed it. It does not split submissions or change shader output. If 64 still hangs, repeat with 32. A different stall or degraded throughput must also be reported; do not treat this experiment as a confirmed fix.

Report the effective wave, batch and in-flight limit lines, first-scene survival time, latest DRED breadcrumbs and debug-layer errors, frame rate and whether ownership warnings remain. Keep these switches diagnostic only until A/B results support a narrowly scoped default fix. Do not mix binaries or shader replacements from different builds.

## Experimental exact barycentrics

Set `$env:LARP_EMULATE_BARYCENTRICS='1'` before starting the launcher on a device reporting neither native mesh shaders nor barycentrics. The default remains the existing approximation; clear the switch for A/B testing. This experimental port follows the Carl-Llewellyn/Imontlaji barycentric approach (upstream PR #4740 and mesh unpack path), with existing finite-position and index guards retained. Ordinary triangles use an injected geometry shader; mesh triangles use unpack vertex output. Nontriangle draws requiring these special inputs are currently unsupported. Shader and pipeline cache keys separate the modes. Compare skin, hair, material boundaries, and crash logs. Shared output regions and index-only mesh paths remain separate research items.

The experimental change is maintained as a separate incremental patch (`patches/larp-nomesh-barycentrics-experimental.patch`). Apply `larp-nomesh-compat.patch` first to pinned upstream, then apply this incremental patch from the same repository root with `git apply --check` followed by `git apply`. The base patch is unchanged. The CI regression checks both patches in sequence and compares the affected files with the vendored source.

For the later local fast/performance experiment, apply `patches/larp-nomesh-fast-performance-experimental.patch` after these two patches. See [cross-project audit](nomesh-cross-project-audit.md). This third patch is not a validated release.

For the next local RDNA1 stability experiment apply `patches/larp-nomesh-barycentrics-stability-experimental.patch` after the preceding three patches. See [controlled barycentric and mirror retest](rdna1-barycentric-stability.md) for issue #13 findings and the revised experimental default.


## Streaming and save recovery development branch

After the preceding four patches and `patches/larp-nomesh-fsr-fg-experimental.patch`, apply
`patches/larp-nomesh-streaming-experimental.patch`. The vendored source already includes them.
This is an experimental development build, not a stable release.

- [Upstream #5264](https://github.com/larpcity/larp/pull/5264): a torn manifest cannot replace the last complete save; existing saves remain readable. Additional logs distinguish quota, disk, blob size, and submission errors. This does not establish the cause of the autosave popup in our #11.
- [Upstream #2689](https://github.com/larpcity/larp/pull/2689): keep the title's category budgets while lowering the overall streaming budget. `LARP_STREAM_CATEGORIES=scale` restores the old behavior for A/B tests.
- [Upstream #2203](https://github.com/larpcity/larp/pull/2203): while the title waits for regional streaming, loan budget only up to known available GPU memory and the original title limit; restore the reduced budget as the usage falls. No loan with unknown or zero headroom.
- [Upstream #4495](https://github.com/larpcity/larp/pull/4495) and [#2346](https://github.com/larpcity/larp/pull/2346): use 32 MiB streamed texture blocks and 64 MiB card-local placed-buffer heaps on adapters below 10 GiB. Other adapters and system memory pools are unchanged.

The next development iteration also adapts three changes from upstream #4495:
- Adaptive streaming pressure (17b287e): on known adapters below 10 GiB, sustained title-budget refusals can lower streamed mip detail, far bands first; card pressure alone never reduces the nearest band. Detail recovers slowly when there is headroom; explicit texture detail remains the minimum requested drop.
- Descriptor registry (8e8af78): unordered slot maps and in-place same-address updates remove redundant registry work; mip upload state lookups also use a per-submission index, preserving the original queue and transition order.
- Idle sparse reclaim (e685140): reclaim unused mapped chunks after 250 ms instead of 2 s while small-card headroom is exhausted, retaining the original mapping fence and retirement rules.

Set `LARP_STREAM_PRESSURE=0` to disable adaptive detail and accelerated idle reclamation together. No change on unknown or >=10 GiB adapters. Geometry relocation, cross-queue early copies and parallel command-list recording are deliberately not enabled until their synchronization and resource lifetime can be validated on NoMesh hardware.

All these changes avoid shader cache key changes. The existing NoMesh and FSR toggles are retained.
Do not assume that the menu, phone, autosave popup, or FPS improves until a same-save hardware test confirms it.
Compare the default configuration with the previous version on 6/8 GiB AMD and NVIDIA adapters;
check ESC, map, phone, region transitions, autosave/manual save and reload; collect the complete log
and memory/streaming refusal reports. Use `LARP_STREAM_CATEGORIES=scale` for an isolated category-budget comparison.

## Upstream 1.3.1-rc.3 development port

Apply `patches/larp-nomesh-upstream-1.3.1-rc3-experimental.patch` after the six preceding patches. Effective upstream source: [v1.3.1-rc.3](https://github.com/larpcity/larp/tree/e142346ef83965c3fccb651859a118b2a3f15e08), plus the phone-wheel Ctrl fix from test1 (ac9e081). The unrelated Radicle workflow deletion is excluded from the vendored source. The existing small-card heaps, streaming pressure, NoMesh shader cache and AMD defaults are retained.

- [#3367](https://github.com/larpcity/larp/pull/3367): opt-in `LARP_RECORD_SET_GUARD=1` installs the signature-checked record-set guard for testing long-session collision crashes. It can compact/remove old type-0x1a records; leave disabled unless testing. This is a hypothesis for our #12, not a confirmed repair.
- [#5071](https://github.com/larpcity/larp/pull/5071): defer stale placed buffer watches overlapping GPU-owned ranges, recheck on descriptor rewrite, registration or release.
- [#5461](https://github.com/larpcity/larp/pull/5461): retain DirectStorage file references until pending reads finish.

No new release or main merge. Windows GPU/game testing is required.

After the upstream RC3 patch, apply `patches/larp-nomesh-benchmark-experimental.patch` for the opt-in benchmark capture. See [benchmark instructions](nomesh-benchmark.md).
