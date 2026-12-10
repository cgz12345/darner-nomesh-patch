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
    pattern = r"(?m)^([ \t]*(?:#\[[^\n]+\]\n[ \t]*)*)(?:pub\(crate\) )?(?:unsafe )?" + kind + r" " + name + r"\b"
    match = re.search(pattern, code)
    if not match:
        raise ValueError(name)
    start = match.start()
    if kind == "const":
        return code[start:code.index(";", match.end()) + 1]
    pos = code.index("{", match.end()) + 1
    level = 1
    while level:
        level += (code[pos] == "{") - (code[pos] == "}")
        pos += 1
    return code[start:pos]

parts = ["#![allow(dead_code)]", "use std::{collections::BTreeMap, time::Duration};"]
for name in ["RING", "MAX_GROUP_CAP", "COMPACT_IB_OFFSET"]:
    parts.append(extract("mesh_emu.rs", name, "const"))
parts.extend([extract("pager.rs", "REFUSALS_EVERY", "const"), extract("pager.rs", "Refused", "struct")])
files = {
    "shadow.rs": [
        "changed_runs_scalar", "for_each_changed_run_scalar", "for_each_changed_run_avx2",
        "for_each_changed_run", "changed_runs", "merge_piece",
        "changed_runs_matches_scalar_across_edge_cases_and_fuzz",
        "changed_runs_exhaustive_masks_crossing_vector_boundary",
        "merge_preserves_concurrent_title_bytes_outside_changed_runs",
    ],
    "host.rs": ["join_ranges", "join_copy_ranges", "joining_ranges_compacts_in_place_without_changing_coverage", "automatic_shader_modes", "automatic_shader_modes_respect_hardware_and_explicit_forcing"],
    "mesh_emu.rs": [
        "batch_enabled_for", "compact_enabled_for", "queue_enabled_for", "batch_limit_for",
        "fast_enabled_for", "mesh_output_size_for", "safe_indirect_count", "fast_index_capacity",
        "compact_fits", "mesh_memory_limit", "mesh_ring_size", "mesh_pool_bytes",
        "mesh_pool_allowed", "bounded_group_cap", "mesh_switch_matrix",
        "mesh_indirect_count_and_compact_capacity_are_bounded", "mesh_pool_scales_slots_not_geometry_capacity",
        "fast_indirect_never_reduces_original_group_capacity", "mesh_group_cap_never_exceeds_allocation",
    ],
    "wcdemand.rs": ["live_covers", "in_place_write_requires_one_whole_live_allocation"],
    "pager.rs": ["stream_budget_starved", "refused", "starvation_requires_a_full_period_and_budget_refusals",
                 "auto_stream_budget", "auto_stream_budget_only_lowers_small_cards_without_an_asked_budget"],
    "wcheap.rs": ["mirror_mode_for", "write_combined_heap_mirror_modes_are_explicit"],
    "perf_flags.rs": ["flag_on", "unset_or_other_values_leave_the_optimization_on",
                       "zero_or_off_turn_it_off_even_with_spaces"],
}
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
for file, names in files.items():
    parts.extend(extract(file, name) for name in names)
with tempfile.TemporaryDirectory(prefix="nomesh-cpu-") as tmp:
    harness = Path(tmp) / "tests.rs"
    binary = Path(tmp) / ("tests.exe" if os.name == "nt" else "tests")
    harness.write_text("\n\n".join(parts), encoding="utf-8")
    rustc = os.environ.get("RUSTC", "rustc")
    subprocess.run([rustc, "--test", "-O", "--edition=2024", str(harness), "-o", str(binary)], check=True)
    subprocess.run([str(binary)], check=True)
