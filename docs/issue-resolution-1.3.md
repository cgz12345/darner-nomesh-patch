# LARP 1.3.0 compatibility branch: issue verification

Upstream stable: `f2d29fea48a920b608c2e750d25ebfe06e0288c2`. Selected compatibility changes from the upstream AMD build `5abf5e339654a07935ed4b27d3a696c1d3f61f0c` are integrated alongside NoMesh rather than replacing the stable baseline. This is a development branch, not a release.

| Open issue | Report | Changes and remaining verification |
|---|---|---|
| [#3](https://github.com/cgz12345/larp-nomesh-patch/issues/3) | RDNA1 mesh draw device hang | Enhanced-barrier access/sync fix, AMD shader compiler and finite vertex guards; physical RDNA1 gameplay needed. |
| [#4](https://github.com/cgz12345/larp-nomesh-patch/issues/4), [#7](https://github.com/cgz12345/larp-nomesh-patch/issues/7) | Launch/setup | Existing standalone setup documented; copy the full matching replacement tree, not just the executable. |
| [#5](https://github.com/cgz12345/larp-nomesh-patch/issues/5) | Saves/settings/cache | Launcher retains persistent data/cache/log directories and saved configuration; awaiting reporter confirmation. |
| [#6](https://github.com/cgz12345/larp-nomesh-patch/issues/6), [#13](https://github.com/cgz12345/larp-nomesh-patch/issues/13), [#14](https://github.com/cgz12345/larp-nomesh-patch/issues/14), [#15](https://github.com/cgz12345/larp-nomesh-patch/issues/15) | First world/cinematic AMD crashes | Same AMD/device-hang changes as #3; no claim that every crash has the same root cause. |
| [#8](https://github.com/cgz12345/larp-nomesh-patch/issues/8), [#10](https://github.com/cgz12345/larp-nomesh-patch/issues/10) | Pascal lighting, errors, ghosting, low FPS | Eight no-DXR clean-miss replacement passes, full shadow preset, FSR history resets and independent in-flight FG inputs; input puzzle speed and real game FPS remain unverified. |
| [#11](https://github.com/cgz12345/larp-nomesh-patch/issues/11) | RX 5600 XT / memory and crashes | AMD low-budget shadow copy packing, bounded compilation concurrency; 3 GB streaming guidance; actual 6 GB game memory peak and stability unverified. |
| [#12](https://github.com/cgz12345/larp-nomesh-patch/issues/12) | Camera-dependent light and shadow pop | No-DXR shadow and irradiance replacements; new installations default to full shadow meshes, existing user preferences retained. Game scene comparison needed. |
| [#16](https://github.com/cgz12345/larp-nomesh-patch/issues/16) | Long-session artifacts | FSR history discontinuity recovery; bounded frame input copy pool and missing-input invalidation; 30+ minute gameplay required. |
| [#17](https://github.com/cgz12345/larp-nomesh-patch/issues/17) | Fullscreen | Borderless startup switch `-DisplayMode borderless` and Alt+Enter runtime toggle. |
| [#18](https://github.com/cgz12345/larp-nomesh-patch/issues/18) | GTX 1070 FSR Performance flicker and native lighting | Actual native log shows five rejected shadow compute replacements with failed translation. Variants now retain all non-RT processing and run their clean-miss paths. FSR/FG history fixes independently target temporal artifacts. Full game comparison required. |
| [#19](https://github.com/cgz12345/larp-nomesh-patch/issues/19) | RX 5700 XT first world, D3D12 enhanced barriers | Reproduced invalid synchronization/access on WARP and verified corrected production barrier scope; physical RDNA1 still required. |

## No-DXR rendering regression

The five shadow trace passes from #18 are `07c93bfb77fecebb`, `002e93a6cc2aa355`, `0e64f14fae060d04`, `96ccb14ef981fd85`, `dbdbf36298727135`. Three irradiance/screen-probe passes previously forced off by the launcher (`f22a76fcb967ee59`, `b58eb3ca6ee46427`, `f607780aa8e502d0`) also have clean-miss variants. DXR-capable hosts retain their original code. The runtime rejects fallback files that still advertise raytracing or bind a structure view, selects the active heap width and includes these sidecars in the replacement folder identity.

Local DXC/DXV validation: all eight original, eight standard-heap no-DXR and eight wide-heap no-DXR containers passed. The original small-heap DXR blobs are byte-identical to the originals before these edits. The disassembly shows zero RayQuery operations in each fallback and matching texture/raw-buffer/buffer-store instruction counts. These are compile and structural tests, not a guarantee of correct in-game pixels. The WARP workflow also checks emitted mesh-unpack vertex shaders against an independently compiled reference and contains a CPU-only SSA interpreter/raster comparison.

Local tests: shader library 74 passed (4 ignored benchmarks), source completeness 2 passed, FSR temporal-history test passed, Windows-target GPU library/test Rust type-check passed (native C++ build script omitted because this Linux host has no Windows C++ compiler). The prior barrier regression on WARP passed. Offscreen mesh fixture: normal triangles match the reference pixel-for-pixel in three frames; AMD invalid-position test culls both malformed triangles without coverage. No physical AMD or complete game execution was performed on this host.

Do not mark issues resolved solely on the basis of these tests.

## Textured moving-room regression

The synthetic room test adds 20 triangles, depth occlusion, a sampled 16x16 texture stored in a raw buffer, an emissive panel, a moving point light and analytic box shadows. It renders 16 camera/light frames at 256x192. An independent flat vertex stream is compared against the production NoMesh unpack VS fed packed primitive data. The CPU interpreter executes the emitted DXIL vertex SSA and a software depth/lighting rasterizer; the Windows WARP test uses real D3D12 depth buffers and HLSL pixel shaders. Both ordinary and AMD guarded variants are tested. Local CPU comparison: 786,432 pixels per variant with zero mismatches; moving shadows and visible coverage are asserted. The WARP job exports rendered frame images. This is a controlled fixture, not an actual game, a test of the real game's shadow compute shader math, or a full FSR reconstruction test.
