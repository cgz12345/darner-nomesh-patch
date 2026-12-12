import argparse
import re
import subprocess
import tempfile
from pathlib import Path

parser = argparse.ArgumentParser()
parser.add_argument("source", type=Path)
root = parser.parse_args().source.resolve() / "crates/larp-gpu/src"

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


parts = ["#![allow(dead_code)]", "use std::sync::Mutex;"]
parts.extend(extract("pipeline/make.rs", name) for name in ["in_world_caps", "worker_lanes", "in_world_pipeline_lanes_preserve_requested_jobs_under_pressure"])
parts.extend([extract("pager.rs", "auto_category_target"), extract("pager.rs", "auto_category_target_only_lowers_small_cards_without_an_asked_budget")])
barrier_names = ("ACCESS_COPY_SOURCE", "ACCESS_COPY_DEST", "ACCESS_SHADER_RESOURCE", "LAYOUT_COMMON", "LAYOUT_COPY_SOURCE", "LAYOUT_COPY_DEST", "LAYOUT_UNORDERED_ACCESS", "ALL_SUBRESOURCES", "WHOLE")
parts.extend(["mod barriers {", *(extract("barriers.rs", name, "const") for name in barrier_names), *(extract("barriers.rs", name) for name in ["holds", "subresource_in_range", "resolve_subresource_layout"]), "}"])
parts.extend([extract("resource.rs", "Layouts", "struct"), extract("resource.rs", "Layouts", "impl"), extract("resource.rs", "layout_tests", "mod")])
parts.extend([extract("host.rs", "twin_copy_indices"), extract("host.rs", "twin_copy_indices_tests", "mod")])
parts.extend([extract("descriptor/host.rs", "word_mask"), extract("descriptor/host.rs", "DynamicSlots", "struct"), extract("descriptor/host.rs", "DynamicSlots", "impl"), extract("descriptor/host.rs", "free_run_tests", "mod")])
parts.extend(["type This = *const std::ffi::c_void;", extract("list.rs", "Barrier", "struct"), extract("list.rs", "LegacyBarrierHost", "enum"), extract("list.rs", "resolve_legacy_barrier"), extract("list.rs", "legacy_barrier_tests", "mod"), extract("list.rs", "CopyBracket", "enum"), extract("list.rs", "copy_bracket"), extract("list.rs", "copy_bracket_tests", "mod")])
parts.extend(["mod xess_policy {", source("xess/policy.rs"), "}"])
parts.extend([extract("host.rs", "automatic_shader_modes"), extract("host.rs", "automatic_shader_modes_respect_hardware_and_explicit_forcing")])
parts.extend([extract("shadow.rs", name) for name in ["for_each_changed_run_scalar", "for_each_changed_run_avx2", "for_each_changed_run", "changed_runs", "changed_runs_matches_scalar"]])
parts.extend([extract("mesh_emu.rs", "RING", "const"), extract("mesh_emu.rs", "mesh_ring_candidates"), "#[test] fn ring_retries() { assert_eq!(mesh_ring_candidates(64).collect::<Vec<_>>(), [64,32,16,8]); assert_eq!(mesh_ring_candidates(32).collect::<Vec<_>>(), [32,16,8]); }"])
parts.extend([extract("mesh_emu.rs", name) for name in ["indirect_chunk_bases", "indirect_chunks_preserve_group_ids"]])
parts.extend([extract("fence.rs", name) for name in ["completed_fence", "device_removal_is_not_fence_completion"]])
parts.extend([extract("xess.rs", name, "const") for name in ["HIGH_RES_MV", "INVERTED_DEPTH", "EXPOSURE_SCALE_TEXTURE", "LDR_INPUT_COLOR", "JITTERED_MV", "ENABLE_AUTOEXPOSURE", "FFX_HDR", "FFX_DISPLAY_RESOLUTION_MV", "FFX_MV_JITTERED", "FFX_DEPTH_INVERTED", "FFX_AUTO_EXPOSURE"]])
parts.extend([extract("xess.rs", name) for name in ["init_flags", "prebuild_flags", "prebuild_requires_identical_flags_for_either_exposure_input"]])
parts.extend(["use std::sync::atomic::{AtomicU64, Ordering::Relaxed};", *(extract("benchmark.rs", n, "static") for n in ["NATIVE_PRESENT", "GENERATED_PRESENT", "FAILED_PRESENT"]), extract("benchmark.rs", "present_result"), extract("benchmark.rs", "successful_present_counts_exclude_nonzero_status")])
if "fn heap_plan(" in source("mips.rs"):
    parts.extend(extract("mips.rs", n) for n in ["heap_plan", "heap_eviction_prefers_releasable_heaps"])
else:
    parts.extend([extract("texheap.rs", "COMPACT_SLACK_BLOCKS", "const"), extract("texheap.rs", "compaction_wanted")])
    parts.extend(extract("texheap.rs", n).replace("super::", "") for n in ["compaction_waits_for_stranded_space", "past_the_cards_target_the_slack_alone_decides"])
    parts.extend([extract("pager.rs", "ELASTIC_STEP", "const"), extract("pager.rs", "ELASTIC_CALM", "const"), extract("pager.rs", "elastic_next"), extract("pager.rs", "the_elastic_budget_rises_for_a_scene_while_the_card_has_room_and_never_drops_under_the_use")])
with tempfile.TemporaryDirectory(prefix="vodka-crash-") as tmp:
    harness = Path(tmp) / "tests.rs"
    binary = Path(tmp) / "tests"
    harness.write_text("\n".join(parts), encoding="utf-8")
    subprocess.run(["rustc", "--edition=2024", "--test", str(harness), "-o", str(binary)], check=True)
    subprocess.run([str(binary)], check=True)
