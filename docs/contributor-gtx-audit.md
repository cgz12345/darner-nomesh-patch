# Pascal contribution integration and phone rendering

Credit: [itszzshotz](https://github.com/itszzshotz), who provided six patch sets for LARP 1.3.0 in [issue #25](https://github.com/cgz12345/larp-nomesh-patch/issues/25) (earlier versions were also supplied).

| Candidate | Integration |
|---|---|
| Control-flow facts and dead PHI incoming edges (patch 05) | Adapted to our optimizer. Explicit `LARP_SHADER_OPT=255` only; default 127 unchanged, separate shader/pipeline cache keys. Added edge and deterministic translation tests, and bounded the reachability cache. |
| Batch direct/indirect mesh dispatches | Already present in our implementation. |
| Index-only CS and recomputed VS | Existing opt-in fast mesh path; not enabled by default. |
| Independent compute-side descriptor caches | Our compute and graphics halves run on the same host list; separate copies of a standing descriptor table would defeat the existing reuse. The first safe adaptation caches the null-only scratch list by host-list ID and heap, clearing it when dynamic slots are released or the title list is reset. The populated-table caching layout remains unchanged. |
| Barycentric interpolation | Exact emulation already exists as an opt-in; the contributor's geometry-shader and corner-output approach is useful for comparison, not a verified fix for all GPUs. |
| Hot-path diagnostics | RT diagnostic counter guard and bounded thread-local once logging are present. The pipeline first-bind flag now checks with a relaxed load before doing a shared atomic swap. |
| Ray-query clean miss | Already supported; retain the optional non-RT lighting approximation rather than changing all users' lighting. |

The contributor's GTX 1080 Ti Series S comparison shows the phone UI functioning, and a higher reported FPS in parts of the route. Our older build also displays phone app content in its video. These are not matched photometric captures, and the contributor did not yet confirm a comparison against v0.6.1. No universal phone brightness fix or quantified frame-rate gain is established.

## Phone verification

- [#14](https://github.com/cgz12345/larp-nomesh-patch/issues/14): outdoor phone visibility reported normal on RX 5700 XT v0.6.0 with default settings.
- [#18](https://github.com/cgz12345/larp-nomesh-patch/issues/18): GTX 1070 v0.6.0 reported phone difficult to read in some lighting, including indoors during daytime; v0.6.1 retest pending in that report.
- Compare the same save, position, weather/time, home screen, contact list and rideshare app, indoors and outdoors, at native rendering with frame generation off. Keep display/HDR settings fixed.
- Capture defaults first, then change only `LARP_EMULATE_BARYCENTRICS=1` on a separate run, verifying cache rebuild and startup logs. This tests interpolation independently of global exposure.
- Only after that, compare non-RT lighting settings against a matched native-DXR capture on a capable GPU. Record phone luminance and text/icon contrast separately from the surrounding scene; do not globally increase exposure to hide a phone-specific error.
- The optimizer experiment is independent of these visual comparisons.

## Follow-up development

The non-RT slow room mean now drops stale light and invalidates old directional probes after a validated camera displacement of at least 15 metres or a non-consecutive frame, preserving continuous-frame smoothing. This targets a possible cause of lighting transients, not the phone shader itself. The production WARP fixture checks continuous smoothing, a camera cut, and a skipped frame. The FSR/DittoSR temporal history resets after skipped or reversed known frame tokens, and the mip budget refreshes after 50 ms without a new frame (GPU retirement rules are unchanged). All are changes to development defaults; physical-GPU comparisons remain necessary.

The unpack vertex shader now coalesces adjacent or overlapping same-type fields in the same vertex, primitive, or explicit corner record into a single 1–4 dword raw-buffer load. It preserves output channels, interpolation, zero-fill, integer/float separation, and the original culling/position guards. The synthetic production-shader fixture reduces the ordinary live vertex from five raw loads to four (eight to seven with the AMD position guard); CI checks exact shader outputs, load addresses/counts, and rasterized images. These are instruction counts, not a physical GPU FPS measurement.

The contributor’s independent disk cache for fast mesh translator forms is now adapted to our existing content-addressed shader cache, with four separate namespaces (indexed/corner VS and indexed/corner CS). Vertex entries include the mesh layout and complete pixel DXIL digest, deliberately more conservative than signature-only reuse. Hardware mode, optimizer flags and translator source digests remain part of the key. Cache hits still go through the existing DXIL validation and interface/PSO compatibility checks; unsupported cases still fall back. This primarily reduces repeat translation on warm launches of the existing optional fast path, not steady-state FPS.

The shared-vertex indexing idea is also adapted as an independent experiment (`LARP_MESH_EMU_INDEXED=1`, default off). Full mesh compute output is retained, then an ordered index pass emits original local vertex IDs plus a reserved zero sentinel for invalid or culled triangles. The hardware vertex cache can reuse shared vertices without recomputing title shader work. Unlike the optional unordered stream compaction, primitive slots and order are retained. Validated vertex-only raster signatures on Windows with batching are eligible on AMD and NVIDIA; per-primitive and emulated barycentric inputs and insufficient scratch capacity use the original path. On guarded hosts the ordered index compute stage checks all three source vertex positions before emitting indices. A missing or invalid position layout falls back. The D3D12 test checks exact index order, repeated vertices, culling, edge flags, malformed indices, and direct/indirect commands. The `indexed_unpack` per-frame counter distinguishes actual experimental draws from fallback. Extra compute/barrier and index-buffer bandwidth may outweigh vertex reuse; no physical GPU FPS improvement is claimed.

The indexed and legacy compact compute programs now have independent PSOs, since the legacy FXC compiler rejects potentially varying early exits combined with group synchronization. The full compute/unpack path remains the default. The separate recomputed fast path also accepts Windows AMD when its optional guard geometry stage validates; float lowering is available as an explicit vendor-independent opt-in.
