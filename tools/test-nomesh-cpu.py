import os
import re
import subprocess
import tempfile
from pathlib import Path

root = Path(__file__).resolve().parents[1] / "larp/crates/larp-gpu/src"

def source(file):
    return (root / file).read_text(encoding="utf-8-sig")

def extract(file, name, kind="fn"):
    code = source(file)
    pattern = r"(?m)^([ \t]*(?:#\[[^\n]+\]\n[ \t]*)*)(?:pub(?:\(crate\))? )?(?:unsafe )?" + kind + r" " + name + r"\b"
    match = re.search(pattern, code)
    if not match:
        raise ValueError(name)
    start = match.start()
    if kind in ("const", "static"):
        level = 0
        for token in re.finditer(r'"(?:\\.|[^"\\])*"|[(){}\[\];]', code[match.end():]):
            value = token.group()
            if value in ("(", "{", "["):
                level += 1
            elif value in (")", "}", "]"):
                level -= 1
            elif value == ";" and level == 0:
                return code[start:match.end() + token.end()]
        raise ValueError(f"unterminated {kind} {name}")
    pos = code.index("{", match.end()) + 1
    level = 1
    while level:
        level += (code[pos] == "{") - (code[pos] == "}")
        pos += 1
    return code[start:pos]

parts = ["#![allow(dead_code)]", "use std::{collections::{BTreeMap, HashMap}, sync::Arc, time::Duration};"]
for name in ["RING", "MAX_GROUP_CAP", "COMPACT_IB_OFFSET"]:
    parts.append(extract("mesh_emu.rs", name, "const"))
parts.extend(extract("pipeline/make.rs", name) for name in ["in_world_caps", "worker_lanes", "in_world_pipeline_lanes_preserve_requested_jobs_under_pressure"])
parts.extend([extract("pager.rs", "REFUSALS_EVERY", "const"), extract("pager.rs", "Refused", "struct")])
parts.extend([extract("pager.rs", "ELASTIC_STEP", "const"), extract("pager.rs", "ELASTIC_CALM", "const"), extract("pager.rs", "elastic_next"), extract("pager.rs", "the_elastic_budget_rises_for_a_scene_while_the_card_has_room_and_never_drops_under_the_use")]);
parts.extend([extract("pager.rs", "LOAN_STEP", "const"), "const MIB: u64 = 1 << 20;"])
parts.extend([extract("texheap.rs", "BLOCK", "const"), extract("heaps.rs", "HEAP", "const"), extract("heaps.rs", "Kind", "enum")])
parts.extend([extract("cardmem.rs", "ROOM_UNIT", "const"), extract("cardmem.rs", "NO_FIGURES", "const")])
parts.append("use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};")
files = {
    "shadow.rs": [
        "changed_runs_scalar", "for_each_changed_run_scalar", "for_each_changed_run_avx2",
        "for_each_changed_run", "changed_runs", "merge_piece",
        "changed_runs_matches_scalar_across_edge_cases_and_fuzz",
        "changed_runs_exhaustive_masks_crossing_vector_boundary",
        "merge_preserves_concurrent_title_bytes_outside_changed_runs", "clip_window_to_gap", "clip_window_to_gap_keeps_the_ask_covered_or_refuses_it",
    ],
    "host.rs": ["join_ranges", "join_copy_ranges", "joining_ranges_compacts_in_place_without_changing_coverage", "automatic_shader_modes", "automatic_shader_modes_respect_hardware_and_explicit_forcing"],
    "mesh_emu.rs": [
        "batch_enabled_for", "compact_enabled_for", "root_delta_enabled_for", "queue_enabled_for", "batch_limit_for",
        "fast_enabled_for", "indexed_unpack_enabled_for", "fused_index_enabled_for", "mesh_output_size_for", "changed_view", "delta_view_bindings_match_exact_replay", "safe_indirect_count", "fast_index_capacity",
        "compact_fits", "mesh_memory_limit", "mesh_ring_size", "mesh_ring_candidates", "mesh_pool_bytes",
        "mesh_pool_allowed", "bounded_group_cap", "mesh_switch_matrix",
        "mesh_indirect_count_and_compact_capacity_are_bounded", "mesh_pool_scales_slots_not_geometry_capacity",
        "fast_indirect_never_reduces_original_group_capacity", "indirect_fast_cap", "indirect_fast_cap_preserves_coverage", "mesh_group_cap_never_exceeds_allocation",
    ],
    "wcdemand.rs": ["live_covers", "in_place_write_requires_one_whole_live_allocation"],
    "pager.rs": ["stream_budget_starved", "refused", "starvation_requires_a_full_period_and_budget_refusals",
                 "auto_stream_budget", "auto_stream_budget_only_lowers_small_cards_without_an_asked_budget",
                 "category_budget", "category_budgets_keep_the_titles_by_default",
                 "loan", "loan_ceiling", "repaid", "pause_reserve_ceiling", "pause_reserve_is_bounded_by_commit_and_configured_budget", "a_loan_fits_the_hand_out_and_a_step_up_to_the_ceiling",
                 "the_ceiling_is_the_use_and_the_cards_room_never_the_budget",
                 "a_budget_lent_steps_back_with_the_use_and_never_under_it"],
    "cardmem.rs": ["publish_room", "read_room", "a_look_is_read_with_its_own_room", "room_of",
                   "a_reader_never_pairs_one_looks_count_with_anothers_room"],
    "heaps.rs": ["heap_size_for", "small_card_heap_sizes_keep_system_memory_pools_unchanged", "reclaim_idle_heap", "empty_spares_are_reclaimed_only_after_idle_time_and_pressure"],
    "poolheap.rs": ["layout_live", "obsolete_alias_layouts_are_not_kept_by_an_address_reused_at_reset"],
    "pipeline.rs": ["take_cache_only", "cache_reclaim_is_bounded_and_preserves_live_references"],
    "sessionwatch.rs": ["maintenance_pressure", "memory_maintenance_uses_independent_known_pressure"],
    "texheap.rs": ["block_size_for", "small_cards_use_smaller_texture_blocks"],
    "wcheap.rs": ["mirror_mode_for", "write_combined_heap_mirror_modes_are_explicit"],
    "perf_flags.rs": ["flag_on", "unset_or_other_values_leave_the_optimization_on",
                       "zero_or_off_turn_it_off_even_with_spaces"],
}
for name in ["MOST_TEXTURE_DROP", "MOST_PRESSURE", "CARD_OVER_MOST", "RAISE_FRAMES", "LOWER_FRAMES", "BOUNCE_FRAMES", "MOST_BOUNCES", "PRESSED", "CALM"]:
    parts.append(extract("cardmem.rs", name, "const"))
for name in ["Pressure", "Sample"]:
    parts.append(extract("cardmem.rs", name, "struct"))
for name in ["Default", "Pressure"]:
    parts.append(extract("cardmem.rs", name, "impl"))
parts.extend(extract("cardmem.rs", name) for name in [
    "small_streaming_card", "pressure_only_default_on_for_known_small_cards",
    "adaptive_drop", "run", "far_bands_are_thinned_first_and_the_nearest_last",
    "a_card_with_room_is_never_thinned", "refusals_raise_fast_and_calm_lowers_slowly",
    "the_card_past_its_target_thins_far_bands_only_and_holds",
    "a_lowering_undone_soon_after_asks_for_a_longer_calm",
])
parts.append(extract("sparse.rs", "IDLE_US", "const"))
parts.extend(extract("sparse.rs", name) for name in ["idle_us", "sparse_idle_reclaim_shortens_only_under_known_pressure"])
parts.extend(extract("texevents.rs", name) for name in ["reshow", "a_slot_made_again_at_its_address_changes_only_its_own_note"])
parts.append("use std::ffi::OsStr;")
parts.append("""#[allow(non_camel_case_types)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct D3D12_AUTO_BREADCRUMB_OP(i32);
const D3D12_AUTO_BREADCRUMB_OP_SETMARKER: D3D12_AUTO_BREADCRUMB_OP = D3D12_AUTO_BREADCRUMB_OP(0);
const D3D12_AUTO_BREADCRUMB_OP_EXECUTEINDIRECT: D3D12_AUTO_BREADCRUMB_OP = D3D12_AUTO_BREADCRUMB_OP(5);
const D3D12_AUTO_BREADCRUMB_OP_DISPATCH: D3D12_AUTO_BREADCRUMB_OP = D3D12_AUTO_BREADCRUMB_OP(6);
const D3D12_AUTO_BREADCRUMB_OP_RESOURCEBARRIER: D3D12_AUTO_BREADCRUMB_OP = D3D12_AUTO_BREADCRUMB_OP(15);
type Note = (String, Option<(u64, u64)>);""")
parts.extend(extract("host.rs", name) for name in [
    "pair_dred_markers", "fault_in", "in_flight",
    "dred_markers_never_attribute_a_truncated_history_to_another_shader",
])
parts.append(extract("draw.rs", "IndexView", "struct"))
parts.extend(extract("draw.rs", name) for name in ["valid_index_view", "index_view_uses_legal_format_and_alignment"])
parts.extend(extract("list.rs", name) for name in ["indirect_address", "indirect_address_rejects_invalid_ranges"])
parts.append(extract("barriers/scope.rs", "LAYOUT_UNDEFINED", "const"))
for name in ["LAYOUT_GENERIC_READ", "LAYOUT_SHADER_RESOURCE", "LAYOUT_DIRECT_GENERIC_READ", "LAYOUT_RENDER_TARGET", "ALL_SUBRESOURCES", "WHOLE"]:
    parts.append(extract("barriers.rs", name, "const"))
parts.extend(extract("barriers.rs", name) for name in ["focus_mask_candidate", "focus_mask_clear_is_narrow"])
parts.extend(extract("mvfg.rs", name) for name in ["render_motion_scale", "motion_scale_is_in_depth_grid_pixels", "motion_jitter_cancel", "jitter_cancellation_uses_previous_minus_current_in_depth_pixels"])
parts.append(extract("shadow.rs", "DIFF_CHUNK", "const"))
parts.extend(extract("shadow.rs", name) for name in ["first_difference_scalar", "last_difference_scalar", "first_difference_avx2", "last_difference_avx2", "first_difference", "last_difference", "difference_bounds_match_scalar"])
for file, names in files.items():
    parts.extend(extract(file, name) for name in names)
save = "../../larp-hle/src/modules/xgamesave.rs"
parts.append("""use std::{io::Write as _, path::{Path, PathBuf}, sync::Mutex};
type HRESULT = i32;
mod tracing {
    macro_rules! log_warn { (dir = %$dir:expr, %$e:ident, $message:literal) => { let _ = ($dir, $e, $message); } }
    pub(crate) use log_warn as warn;
}""")
for name in ["READABLE", "MANIFEST", "BLOB_COUNT", "NO_ACCESS", "OUT_OF_LOCAL_STORAGE", "BLOB_NOT_FOUND"]:
    parts.append(extract(save, name, "const"))
parts.extend([extract(save, "SAVES", "static"), extract(save, "Version", "struct"),
              extract(save, "Version", "impl"), extract(save, "Source", "enum"),
              extract(save, "Container", "struct")])
parts.extend(extract(save, name) for name in [
    "saves_lock", "file_name", "container_dir", "manifest", "parse_manifest", "version_number",
    "current", "current_named", "commit", "io_error", "read",
    "a_newer_version_with_a_torn_manifest_does_not_displace_the_last_complete_save",
    "the_blob_count_keeps_old_and_empty_saves_readable",
])
barrier_names = ("ACCESS_COPY_SOURCE", "ACCESS_COPY_DEST", "ACCESS_SHADER_RESOURCE", "LAYOUT_COMMON", "LAYOUT_COPY_SOURCE", "LAYOUT_COPY_DEST", "LAYOUT_UNORDERED_ACCESS", "ALL_SUBRESOURCES", "WHOLE")
parts.extend(["mod barriers {", *(extract("barriers.rs", name, "const") for name in barrier_names),
              *(extract("barriers.rs", name) for name in ["holds", "subresource_in_range", "resolve_subresource_layout"]), "}"])
parts.extend([extract("resource.rs", "Layouts", "struct"), extract("resource.rs", "Layouts", "impl"),
              extract("resource.rs", "layout_tests", "mod")])
parts.extend([extract("host.rs", "twin_copy_indices"), extract("host.rs", "twin_copy_indices_tests", "mod")])
parts.extend([extract("descriptor/host.rs", name) for name in ["search_order", "free_run"]])
parts.append(extract("descriptor/host.rs", "free_run_tests", "mod"))
parts.extend(["type This = *const std::ffi::c_void;", extract("list.rs", "Barrier", "struct"),
              extract("list.rs", "LegacyBarrierHost", "enum"), extract("list.rs", "resolve_legacy_barrier"),
              extract("list.rs", "legacy_barrier_tests", "mod"), extract("list.rs", "CopyBracket", "enum"),
              extract("list.rs", "copy_bracket"), extract("list.rs", "copy_bracket_tests", "mod")])
parts.extend([extract("mesh_emu.rs", name) for name in ["indirect_chunk_bases", "indirect_chunks_preserve_group_ids"]])
parts.extend([extract("fence.rs", name) for name in ["completed_fence", "device_removal_is_not_fence_completion"]])
parts.extend([extract("xess.rs", name, "const") for name in ["HIGH_RES_MV", "INVERTED_DEPTH", "EXPOSURE_SCALE_TEXTURE", "LDR_INPUT_COLOR", "JITTERED_MV", "ENABLE_AUTOEXPOSURE", "FFX_HDR", "FFX_DISPLAY_RESOLUTION_MV", "FFX_MV_JITTERED", "FFX_DEPTH_INVERTED", "FFX_AUTO_EXPOSURE"]])
parts.extend([extract("xess.rs", name) for name in ["init_flags", "prebuild_flags", "prebuild_requires_identical_flags_for_either_exposure_input"]])
parts.extend([*(extract("benchmark.rs", n, "static") for n in ["NATIVE_PRESENT", "GENERATED_PRESENT", "FAILED_PRESENT"]), extract("benchmark.rs", "present_result"), extract("benchmark.rs", "successful_present_counts_exclude_nonzero_status")])
parts.extend(extract("mips.rs", n) for n in ["heap_plan", "heap_eviction_prefers_releasable_heaps"])
with tempfile.TemporaryDirectory(prefix="nomesh-cpu-") as tmp:
    harness = Path(tmp) / "tests.rs"
    binary = Path(tmp) / ("tests.exe" if os.name == "nt" else "tests")
    harness.write_text("\n\n".join(parts), encoding="utf-8")
    rustc = os.environ.get("RUSTC", "rustc")
    subprocess.run([rustc, "--test", "-O", "--edition=2024", str(harness), "-o", str(binary)], check=True)
    subprocess.run([str(binary)], check=True)
