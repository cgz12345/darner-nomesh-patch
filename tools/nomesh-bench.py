import argparse
import csv
import json
import hashlib
import shutil
import math
import os
import re
import statistics
import subprocess
import sys
from collections import Counter
from pathlib import Path


def read_json(path):
    return json.loads(Path(path).read_text(encoding="utf-8-sig"))


def write_json(path, value):
    path = Path(path)
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def percentile(values, fraction):
    if not values:
        raise ValueError("empty time sample")
    ordered = sorted(values)
    index = (len(ordered) - 1) * fraction
    lower = int(index)
    upper = min(lower + 1, len(ordered) - 1)
    return ordered[lower] + (ordered[upper] - ordered[lower]) * (index - lower)


def frame_metrics(frame_us):
    if not frame_us or any(x <= 0 for x in frame_us):
        raise ValueError("invalid frame durations")
    slow = sorted(frame_us, reverse=True)[:max(1, math.ceil(len(frame_us) * 0.01))]
    return {
        "frames": len(frame_us),
        "fps": 1_000_000 * len(frame_us) / sum(frame_us),
        "mean_ms": statistics.mean(frame_us) / 1000,
        "one_percent_low_fps": 1_000_000 / statistics.mean(slow),
        "median_ms": percentile(frame_us, .5) / 1000,
        "p95_ms": percentile(frame_us, .95) / 1000,
        "p99_ms": percentile(frame_us, .99) / 1000,
        "worst_ms": max(frame_us) / 1000,
        "stutters_over_50ms": sum(x > 50_000 for x in frame_us),
        "stutters_over_100ms": sum(x > 100_000 for x in frame_us),
    }


def rows(path):
    result = []
    with Path(path).open(encoding="utf-8-sig", newline="") as file:
        reader = csv.DictReader(file)
        expected = {"elapsed_us", "window", "frame_us", "local_used_bytes", "local_budget_bytes", "shared_used_bytes", "fast_draws_total", "dropped_draws_total"}
        optional = {"mesh_scoped_barriers_total", "mesh_pruned_draws_total", "mesh_indexed_draws_total", "mesh_fused_draws_total", "native_present_ok_total", "generated_present_ok_total", "present_nonzero_total"}
        fields = set(reader.fieldnames or [])
        if not expected <= fields <= expected | optional:
            raise ValueError(f"{path}: wrong frame CSV schema")
        for row in reader:
            if None in row or any(v is None for v in row.values()):
                raise ValueError(f"{path}: incomplete CSV row")
            result.append({k: int(v) if v else None for k, v in row.items()})
    return result


def summarize_frames(path, start_s, duration_s, window=None):
    data = rows(path)
    start, end = round(start_s * 1e6), round((start_s + duration_s) * 1e6)
    if duration_s < 10 or not data or max(r["elapsed_us"] for r in data) < end:
        raise ValueError(f"{path}: incomplete measurement window (minimum 10 seconds)")
    in_range = [r for r in data if start < r["elapsed_us"] <= end]
    counts = Counter(r["window"] for r in in_range)
    if not counts:
        raise ValueError(f"{path}: no frames in measurement window")
    if window is not None:
        selected = int(window)
    elif len(counts) != 1:
        raise ValueError(f"{path}: multiple swap chains; set manifest window explicitly: {dict(counts)}")
    else:
        selected = next(iter(counts))
    samples = [r for r in in_range if r["window"] == selected]
    if len(samples) < 60:
        raise ValueError(f"{path}: fewer than 60 frames")
    times = [r["elapsed_us"] for r in samples]
    if times != sorted(set(times)):
        raise ValueError(f"{path}: nonmonotonic or duplicate frame timestamps")
    if times[0] - start > 1_000_000 or end - times[-1] > 1_000_000:
        raise ValueError(f"{path}: incomplete selected swap-chain coverage")
    intervals = [r["frame_us"] for r in samples[1:]]
    for a, b, delta in zip(times, times[1:], intervals):
        if delta is None or abs((b - a) - delta) > 2:
            raise ValueError(f"{path}: interrupted frame sequence or incomplete CSV")
    metrics = frame_metrics(intervals)
    for key in ("fast_draws_total", "dropped_draws_total", "mesh_scoped_barriers_total", "mesh_pruned_draws_total", "mesh_indexed_draws_total", "mesh_fused_draws_total", "native_present_ok_total", "generated_present_ok_total", "present_nonzero_total"):
        if key not in samples[0]:
            continue
        series = [r[key] for r in samples]
        if None in series or series != sorted(series):
            raise ValueError(f"{path}: nonmonotonic {key}")
        metrics[key.removesuffix("_total")] = series[-1] - series[0]
    if "native_present_ok" in metrics and "generated_present_ok" in metrics:
        seconds = (times[-1] - times[0]) / 1e6
        metrics["application_present_ok_fps"] = (metrics["native_present_ok"] + metrics["generated_present_ok"]) / seconds
        metrics["explicit_generated_present_ok_fps"] = metrics["generated_present_ok"] / seconds
    metrics["dropped_per_frame"] = metrics["dropped_draws"] / len(intervals)
    mem = [r for r in in_range if r["local_used_bytes"] is not None and r["local_budget_bytes"] is not None and r["shared_used_bytes"] is not None]
    if len(mem) < max(2, math.floor(duration_s / 3)):
        raise ValueError(f"{path}: insufficient GPU memory samples")
    return {
        **metrics,
        "window": selected,
        "memory_samples": len(mem),
        "peak_local_mib": max(r["local_used_bytes"] for r in mem) / 2**20,
        "peak_shared_mib": max(r["shared_used_bytes"] for r in mem) / 2**20,
        "peak_budget_ratio": max(r["local_used_bytes"] / r["local_budget_bytes"] for r in mem if r["local_budget_bytes"] > 0),
    }


def image_metrics(reference, candidate, roi=None):
    from PIL import Image
    with Image.open(reference) as a, Image.open(candidate) as b:
        if a.size != b.size:
            raise ValueError(f"image dimensions differ: {reference} and {candidate}")
        a, b = a.convert("RGB"), b.convert("RGB")
        if roi:
            x, y, w, h = roi
            if min(x, y) < 0 or min(w, h) <= 0 or x + w > a.width or y + h > a.height:
                raise ValueError("ROI outside image")
            a, b = a.crop((x, y, x + w, y + h)), b.crop((x, y, x + w, y + h))
        total = a.width * a.height
        if not total:
            raise ValueError("empty image")
        absolute = squared = changed = exact = max_error = reference_visible = candidate_visible = 0
        av, bv = a.tobytes(), b.tobytes()
        for i in range(0, len(av), 3):
            reference_visible += max(av[i:i+3]) > 8
            candidate_visible += max(bv[i:i+3]) > 8
            delta = [abs(av[i + c] - bv[i + c]) for c in range(3)]
            worst = max(delta)
            absolute += sum(delta)
            squared += sum(d * d for d in delta)
            max_error = max(max_error, worst)
            exact += worst != 0
            changed += worst > 8
        mse = squared / (total * 3)
        return {
            "pixels": total,
            "reference_nonblack_fraction": reference_visible / total,
            "candidate_nonblack_fraction": candidate_visible / total,
            "mae_8bit": absolute / (total * 3),
            "rmse_8bit": math.sqrt(mse),
            "psnr_db": 10 * math.log10(255**2 / mse) if mse else None,
            "max_channel_error": max_error,
            "different_pixel_fraction": exact / total,
            "pixels_over_8_fraction": changed / total,
        }


def log_metrics(path):
    text = Path(path).read_text(encoding="utf-8-sig", errors="replace")
    if "\x00" in text:
        text = Path(path).read_text(encoding="utf-16", errors="replace")
    fast = [(float(a), float(b)) for a, b in re.findall(r"fast_direct=([\d.]+), fast_indirect=([\d.]+)", text)]
    phases = {}
    for name, value in re.findall(r"(mesh (?:fast |emulation )?(?:direct |indirect )?(?:prepare|compute|raster|compact(?:ion)?))\s+([\d.]+)\s+\(", text):
        phases.setdefault(name, []).append(float(value))
    dropped = [int(x) for x in re.findall(r"dropped per frame:\s*(\d+) without a host pipeline", text)]
    failures = re.findall(r"DEVICE_HUNG|DEVICE_REMOVED|DXGI_ERROR_DEVICE_RESET|0xc0000005|benchmark capture failed|mesh E2E D3D12 debug error", text, re.I)
    return {
        "fast_activity_observed": any(a > 0 or b > 0 for a, b in fast),
        "mesh_reports": len(fast),
        "fast_direct_max_per_frame": max((a for a, _ in fast), default=0),
        "fast_indirect_max_per_frame": max((b for _, b in fast), default=0),
        "max_dropped_draws_per_frame": max(dropped, default=None),
        "gpu_phase_ms_median": {name: statistics.median(values) for name, values in phases.items()},
        "failure_markers": sorted(set(failures)),
    }


def validate_scenario(scenario):
    required = {"gpu", "driver", "scene", "resolution", "settings", "cache", "frame_generation", "quality"}
    if not isinstance(scenario, dict) or not required <= scenario.keys():
        raise ValueError(f"scenario requires {sorted(required)}")
    if scenario["frame_generation"] != "off":
        raise ValueError("native performance comparison requires frame generation off")
    if not isinstance(scenario["settings"], dict) or not isinstance(scenario["quality"], dict):
        raise ValueError("settings and quality must be objects")
    if not scenario["quality"]:
        raise ValueError("at least one named quality screenshot is required")
    for name, criteria in scenario["quality"].items():
        if not re.fullmatch(r"[A-Za-z0-9_-]+", name) or not isinstance(criteria, dict):
            raise ValueError("invalid screenshot label or criteria")
        if not {"max_mae_8bit", "max_pixels_over_8_fraction", "max_different_pixel_fraction"} <= criteria.keys():
            raise ValueError(f"{name}: explicit quality thresholds required")
        for k in ("max_mae_8bit", "max_pixels_over_8_fraction", "max_different_pixel_fraction"):
            if not isinstance(criteria[k], (int, float)) or not math.isfinite(criteria[k]) or criteria[k] < 0:
                raise ValueError(f"{name}: invalid threshold {k}")
        for k in ("max_pixels_over_8_fraction", "max_different_pixel_fraction", "min_nonblack_fraction"):
            value = criteria.get(k, 0)
            if not isinstance(value, (int, float)) or not 0 <= value <= 1:
                raise ValueError(f"{name}: {k} outside [0,1]")
        if "golden_sha256" in criteria and not re.fullmatch(r"[0-9a-f]{64}", criteria["golden_sha256"]):
            raise ValueError(f"{name}: invalid golden reference hash")


def quality_ok(result, criteria):
    visible = criteria.get("min_nonblack_fraction", 0)
    return all(result[k] <= criteria["max_" + k] for k in ("mae_8bit", "pixels_over_8_fraction", "different_pixel_fraction")) and min(result["reference_nonblack_fraction"], result["candidate_nonblack_fraction"]) >= visible


def render_environment(env):
    exact = {"LARP_AMBIENT", "LARP_FRAME_GENERATION", "LARP_UPSCALER", "LARP_RT", "LARP_RT_MISS",
             "LARP_MESH_EMULATION", "LARP_SKIP_SHADOW_MESH", "LARP_SHADER_OPT", "LARP_HOST_FLOAT",
             "LARP_MESH_FAST", "LARP_MESH_SCOPED_BARRIERS", "LARP_MESH_PRUNE_OUTPUTS", "LARP_MESH_INDIRECT_SPLIT", "LARP_KEPT_BY_HEAP", "LARP_KEPT_MIPS_MB",
             "LARP_NO_BARYCENTRICS", "LARP_NO_LIVE_QUADS", "LARP_HEAP_FIRST_LANE", "LARP_ONE_QUEUE",
             "LARP_D3D12_DEBUG", "LARP_D3D12_GBV", "LARP_D3D12_DRED"}
    return {key: env[key] for key in sorted(env) if key in exact or key.startswith(("LARP_AMBIENT_", "LARP_MESH_EMU_"))}


def record(args):
    scenario = read_json(args.scenario)
    validate_scenario(scenario)
    command = args.command[1:] if args.command and args.command[0] == "--" else args.command
    if args.duration < 10:
        raise ValueError("measurement must last at least 10 seconds")
    if args.profile_mesh_pipelines and not args.profile:
        raise ValueError("mesh pipeline profiling requires --profile")
    if not command:
        raise ValueError("missing launch command after --")
    directory = Path(args.run).resolve()
    directory.mkdir(parents=True, exist_ok=False)
    (directory / "quality").mkdir()
    golden_folder = directory / "golden"
    for name, criteria in scenario["quality"].items():
        if "golden_sha256" in criteria:
            golden = Path(args.scenario).resolve().parent / "golden" / (name + ".png")
            if hashlib.sha256(golden.read_bytes()).hexdigest() != criteria["golden_sha256"]:
                raise ValueError(f"{name}: golden image hash mismatch")
            golden_folder.mkdir(exist_ok=True)
            shutil.copyfile(golden, golden_folder / (name + ".png"))
    manifest = {"scenario": scenario, "build": args.build, "mode": args.mode, "fast": args.fast, "mesh_scoped": args.mesh_scoped, "mesh_prune": args.mesh_prune, "mesh_indexed": args.mesh_indexed, "shader_opt": args.shader_opt, "host_float": args.host_float, "profile": args.profile, "profile_mesh_pipelines": args.profile_mesh_pipelines, "duration_s": args.duration, "command": command}
    env = os.environ.copy()
    env.update({"LARP_BENCH_CSV": str(directory / "frames.csv"), "LARP_MESH_FAST": str(args.fast), "LARP_MESH_SCOPED_BARRIERS": str(args.mesh_scoped), "LARP_MESH_PRUNE_OUTPUTS": str(args.mesh_prune), "LARP_MESH_EMU_INDEXED": str(args.mesh_indexed), "LARP_SHADER_OPT": str(args.shader_opt), "LARP_HOST_FLOAT": str(args.host_float), "LARP_SKIP_SHADOW_MESH": "0", "LARP_FRAME_GENERATION": "off", "LARP_CARD_TIMES": "1" if args.profile else "0", "LARP_CARD_MESH_PIPELINES": "1" if args.profile_mesh_pipelines else "0", "LARP_BENCH_CPU": "1" if args.profile else "0"})
    for key in ("LARP_CAPTURE", "LARP_CAPTURE_FRAMES", "LARP_CAPTURE_WORLD", "LARP_DUMP_TARGETS"):
        env.pop(key, None)
    manifest["render_env"] = render_environment(env)
    if not args.profile and any(env.get(k) == "1" for k in ("LARP_D3D12_DEBUG", "LARP_D3D12_GBV", "LARP_D3D12_DRED")):
        raise ValueError("debug layer, GPU validation and DRED must be disabled for headline frame timing")
    write_json(directory / "manifest.json", manifest)
    print(f"Recording {directory}. When in the warmed-up scene, run mark from another terminal. Exit the game normally after the measurement.", flush=True)
    with (directory / "game.log").open("wb") as log:
        result = subprocess.run(command, env=env, stdout=log, stderr=subprocess.STDOUT)
    manifest = read_json(directory / "manifest.json")
    manifest["exit_code"] = result.returncode
    write_json(directory / "manifest.json", manifest)
    return result.returncode


def mark(args):
    if args.delay < 2:
        raise ValueError("mark delay must be at least 2 seconds")
    directory = Path(args.run)
    manifest = read_json(directory / "manifest.json")
    if "start_s" in manifest:
        raise ValueError("run is already marked; use a fresh run")
    data = rows(directory / "frames.csv")
    if not data:
        raise ValueError("no captured frames yet")
    manifest["start_s"] = math.ceil(max(r["elapsed_us"] for r in data) / 1e6) + args.delay
    if args.window is not None:
        manifest["window"] = args.window
    write_json(directory / "manifest.json", manifest)
    print(f"Measurement starts at {manifest['start_s']} s, lasts {manifest['duration_s']} s. Keep scene and settings unchanged.")


def session(path, expected_mode):
    directory = Path(path)
    manifest = read_json(directory / "manifest.json")
    validate_scenario(manifest["scenario"])
    if manifest["mode"] != expected_mode:
        raise ValueError(f"{directory}: wrong mode")
    if manifest.get("exit_code") != 0:
        raise ValueError(f"{directory}: run did not exit successfully")
    if "start_s" not in manifest:
        raise ValueError(f"{directory}: no measurement mark")
    frame = summarize_frames(directory / "frames.csv", manifest["start_s"], manifest["duration_s"], manifest.get("window"))
    log = log_metrics(directory / "game.log")
    return directory, manifest, frame, log


def build_profile(manifest):
    return {"build": manifest["build"], "fast": manifest["fast"],
            "mesh_scoped": manifest.get("mesh_scoped", 0),
            "mesh_prune": manifest.get("mesh_prune", 0),
            "mesh_indexed": manifest.get("mesh_indexed", 0),
            "shader_opt": manifest.get("shader_opt", 127),
            "host_float": manifest.get("host_float", 0),
            "render_env": manifest.get("render_env", {})}


def compare(args):
    if len(args.baseline) != len(args.candidate) or len(args.baseline) < 2:
        raise ValueError("at least two paired runs per mode are required; use ABBA order")
    reference = [session(p, "baseline") for p in args.baseline]
    candidate = [session(p, "candidate") for p in args.candidate]
    scenario = reference[0][1]["scenario"]
    manifest_list = [x[1] for x in reference + candidate]
    if any(m["scenario"] != scenario or m["duration_s"] != manifest_list[0]["duration_s"] for m in manifest_list):
        raise ValueError("scenario or measurement window differs")
    if any(m["profile"] for m in manifest_list):
        raise ValueError("profiling runs cannot be used for headline FPS comparison")
    for group in (reference, candidate):
        if any(build_profile(r[1]) != build_profile(group[0][1]) for r in group):
            raise ValueError("build or switch changed within a mode")
    failures, image_results, paired = [], [], []
    for i, (a, b) in enumerate(zip(reference, candidate), 1):
        if a[3]["failure_markers"] or b[3]["failure_markers"]:
            failures.append(f"pair {i}: error markers in game log")
        for r in (a, b):
            if r[1]["fast"] and not r[2]["fast_draws"]:
                failures.append(f"pair {i}: {r[1]['mode']} fast path not observed in measurement window")
            if not r[1]["fast"] and r[2]["fast_draws"]:
                failures.append(f"pair {i}: unexpected fast path in {r[1]['mode']}")
            if r[1].get("mesh_scoped", 0) and not r[2].get("mesh_scoped_barriers", 0):
                failures.append(f"pair {i}: {r[1]['mode']} scoped barriers not observed in measurement window")
            if not r[1].get("mesh_scoped", 0) and r[2].get("mesh_scoped_barriers", 0):
                failures.append(f"pair {i}: unexpected scoped barriers in {r[1]['mode']}")
            for switch, counter in (("mesh_prune", "mesh_pruned_draws"), ("mesh_indexed", "mesh_indexed_draws")):
                enabled, active = r[1].get(switch, 0), r[2].get(counter, 0)
                if enabled and not active:
                    failures.append(f"pair {i}: {r[1]['mode']} {switch} not observed in measurement window")
                if not enabled and active:
                    failures.append(f"pair {i}: unexpected {switch} in {r[1]['mode']}")
            fused = r[2].get("mesh_fused_draws", 0)
            if r[1].get("mesh_indexed", 0) == 2 and not fused:
                failures.append(f"pair {i}: {r[1]['mode']} fused mesh indexing not observed in measurement window")
            if r[1].get("mesh_indexed", 0) != 2 and fused:
                failures.append(f"pair {i}: unexpected fused mesh indexing in {r[1]['mode']}")
        if b[2]["dropped_per_frame"] > a[2]["dropped_per_frame"] + args.max_dropped_regression:
            failures.append(f"pair {i}: more dropped draws")
        paired.append({
            "pair": i, "baseline": a[2], "candidate": b[2], "baseline_log": a[3], "candidate_log": b[3],
            "fps_change_pct": 100 * (b[2]["fps"] / a[2]["fps"] - 1),
            "mean_frame_ms_saved": a[2]["mean_ms"] - b[2]["mean_ms"],
            "median_frame_ms_saved": a[2]["median_ms"] - b[2]["median_ms"],
            "p99_frame_ms_saved": a[2]["p99_ms"] - b[2]["p99_ms"],
            "one_percent_low_change_pct": 100 * (b[2]["one_percent_low_fps"] / a[2]["one_percent_low_fps"] - 1),
            "local_peak_delta_mib": b[2]["peak_local_mib"] - a[2]["peak_local_mib"],
            "shared_peak_delta_mib": b[2]["peak_shared_mib"] - a[2]["peak_shared_mib"],
        })
        for name, criteria in scenario["quality"].items():
            ap, bp = a[0] / "quality" / (name + ".png"), b[0] / "quality" / (name + ".png")
            if not ap.is_file() or not bp.is_file():
                failures.append(f"pair {i}: missing screenshot {name}")
                continue
            result = image_metrics(ap, bp, criteria.get("roi"))
            quality_pass = quality_ok(result, criteria)
            if "golden_sha256" in criteria:
                for run, shot, mode in ((a, ap, "baseline"), (b, bp, "candidate")):
                    golden = run[0] / "golden" / (name + ".png")
                    if not golden.is_file() or hashlib.sha256(golden.read_bytes()).hexdigest() != criteria["golden_sha256"]:
                        failures.append(f"pair {i}: missing or changed golden reference {name}")
                        continue
                    match = image_metrics(golden, shot, criteria.get("roi"))
                    golden_pass = quality_ok(match, criteria)
                    image_results.append({"pair": i, "name": name, "against": "golden", "mode": mode, **match, "pass": golden_pass})
                    if not golden_pass:
                        failures.append(f"pair {i}: {mode} differs from golden reference: {name}")
            image_results.append({"pair": i, "name": name, **result, "pass": quality_pass})
            if not quality_pass:
                failures.append(f"pair {i}: screenshot quality exceeded threshold: {name}")
    headline = {k: statistics.median(r[k] for r in paired) for k in ("fps_change_pct", "mean_frame_ms_saved", "median_frame_ms_saved", "p99_frame_ms_saved", "one_percent_low_change_pct", "local_peak_delta_mib", "shared_peak_delta_mib")}
    if min(r["fps_change_pct"] for r in paired) < args.min_fps_improvement:
        failures.append("FPS improvement is not repeatable at the requested threshold")
    if min(r["one_percent_low_change_pct"] for r in paired) < -args.max_low_regression:
        failures.append("1% low regression")
    if max(max(r["local_peak_delta_mib"], r["shared_peak_delta_mib"]) for r in paired) > args.max_memory_regression:
        failures.append("sampled peak VRAM/shared memory regression")
    report = {"scenario": scenario, "baseline_profile": build_profile(reference[0][1]),
              "candidate_profile": build_profile(candidate[0][1]), "headline": headline,
              "paired_runs": paired, "quality": image_results, "failures": failures, "pass": not failures}
    write_json(args.out, report)
    print(json.dumps({"headline": headline, "failures": failures, "pass": not failures}, indent=2))
    return 0 if not failures else 1


def suite(args):
    if len(args.report) < 2:
        raise ValueError("at least two independent scene reports required")
    reports = [read_json(path) for path in args.report]
    baseline, candidate = reports[0]["baseline_profile"], reports[0]["candidate_profile"]
    gpu, driver = reports[0]["scenario"]["gpu"], reports[0]["scenario"]["driver"]
    seen, scenes, failures = set(), [], []
    for path, report in zip(args.report, reports):
        scenario = report["scenario"]
        name = scenario["scene"]
        if name in seen:
            raise ValueError(f"duplicate scene: {name}")
        seen.add(name)
        if (report["baseline_profile"], report["candidate_profile"]) != (baseline, candidate):
            raise ValueError("suite builds or switches differ between scenes")
        if (scenario["gpu"], scenario["driver"]) != (gpu, driver):
            raise ValueError("suite hardware or driver differs between scenes")
        pairs = report["paired_runs"]
        if len(pairs) < 2:
            raise ValueError(f"{name}: insufficient paired runs")
        saved = [p["mean_frame_ms_saved"] for p in pairs]
        speed = [p["fps_change_pct"] for p in pairs]
        if not all(math.isfinite(v) for v in saved + speed):
            raise ValueError(f"{name}: invalid measurement")
        scenes.append({"scene": name, "settings": scenario["settings"], "resolution": scenario["resolution"],
                       "median_mean_frame_ms_saved": statistics.median(saved),
                       "worst_pair_mean_frame_ms_saved": min(saved),
                       "median_fps_change_pct": statistics.median(speed),
                       "worst_pair_fps_change_pct": min(speed),
                       "baseline_mean_ms": statistics.median(p["baseline"]["mean_ms"] for p in pairs),
                       "candidate_mean_ms": statistics.median(p["candidate"]["mean_ms"] for p in pairs),
                       "report": str(path), "pass": report["pass"] and min(saved) > 0})
        if not scenes[-1]["pass"]:
            failures.append(f"{name}: scene failed quality/performance gate or regressed in at least one paired run")
    result = {"gpu": gpu, "driver": driver, "baseline_profile": baseline, "candidate_profile": candidate,
              "scene_count": len(scenes), "scenes": scenes,
              "median_scene_ms_saved": statistics.median(s["median_mean_frame_ms_saved"] for s in scenes),
              "worst_scene_pair_ms_saved": min(s["worst_pair_mean_frame_ms_saved"] for s in scenes),
              "failures": failures, "pass": not failures}
    write_json(args.out, result)
    print(json.dumps(result, indent=2))
    return 0 if not failures else 1


def summarize_phases(path, start_s, duration_s):
    start = start_s * 1e6
    end = (start_s + duration_s) * 1e6
    reports = {}
    with Path(path).open(encoding="utf-8-sig", newline="") as file:
        reader = csv.DictReader(file)
        for row in reader:
            stamp = int(row["elapsed_us"])
            frames = int(row["frames"])
            phase = row["phase"]
            ms = float(row["ms_per_frame"])
            if frames <= 0 or not math.isfinite(ms) or ms < 0:
                raise ValueError("invalid GPU phase sample")
            group = reports.setdefault(stamp, (frames, {}))
            if group[0] != frames or phase in group[1]:
                raise ValueError("duplicate or inconsistent GPU phase report")
            group[1][phase] = ms
    total, samples, weighted = 0, 0, {}
    previous = None
    for stamp, (frames, phases) in sorted(reports.items()):
        if previous is not None and start <= previous < stamp <= end:
            for name, ms in phases.items():
                weighted[name] = weighted.get(name, 0) + ms * frames
            total += frames
            samples += 1
        previous = stamp
    if samples < 2:
        raise ValueError("at least two complete GPU phase reports inside measurement required")
    return {"reported_frames": total, "report_intervals": samples, "ms_per_frame": {name: value / total for name, value in sorted(weighted.items())}}


def summarize_cpu(path, start_s, duration_s):
    start, end = start_s * 1e6, (start_s + duration_s) * 1e6
    reports = {}
    with Path(path).open(encoding="utf-8-sig", newline="") as file:
        for row in csv.DictReader(file):
            stamp, ns, calls = int(row["elapsed_us"]), int(row["total_ns"]), int(row["total_calls"])
            group = reports.setdefault(stamp, {})
            if min(stamp, ns, calls) < 0 or row["phase"] in group:
                raise ValueError("invalid CPU phase sample")
            group[row["phase"]] = (ns, calls)
    chosen = [(t, g) for t, g in sorted(reports.items()) if start <= t <= end]
    if len(chosen) < 3:
        raise ValueError("at least three complete CPU samples inside measurement required")
    first_t, first = chosen[0]
    last_t, last = chosen[-1]
    for (_, a), (_, b) in zip(chosen, chosen[1:]):
        if a.keys() != b.keys() or any(b[k][i] < a[k][i] for k in a for i in (0, 1)):
            raise ValueError("CPU counters reset or phase samples incomplete")
    seconds = (last_t - first_t) / 1e6
    return {"sample_seconds": seconds, "phases": {
        k: {"inclusive_ms_per_second": (last[k][0] - first[k][0]) / 1e6 / seconds,
            "calls_per_second": (last[k][1] - first[k][1]) / seconds,
            "mean_ms_per_call": (last[k][0] - first[k][0]) / 1e6 / (last[k][1] - first[k][1]) if last[k][1] > first[k][1] else None}
        for k in sorted(first)}}


def profile(args):
    results = []
    for path in args.run:
        directory, manifest, frame, log = session(path, read_json(Path(path) / "manifest.json")["mode"])
        if not manifest["profile"]:
            raise ValueError(f"{path}: run must be recorded with --profile")
        metric = summarize_phases(directory / "frames.phases.csv", manifest["start_s"], manifest["duration_s"])
        metric["ranked_gpu_phases"] = [{"phase": name, "ms_per_frame": ms} for name, ms in sorted(metric["ms_per_frame"].items(), key=lambda item: -item[1])]
        if (directory / "frames.cpu.csv").is_file():
            metric["cpu"] = summarize_cpu(directory / "frames.cpu.csv", manifest["start_s"], manifest["duration_s"])
        if manifest["fast"] and not frame["fast_draws"]:
            raise ValueError(f"{path}: no fast-path execution in measured interval")
        if log["failure_markers"]:
            raise ValueError(f"{path}: failure markers found")
        results.append({"path": str(directory), "mode": manifest["mode"], "scenario": manifest["scenario"], "build": manifest["build"], **metric})
    if any(r["scenario"] != results[0]["scenario"] for r in results):
        raise ValueError("profiling scenarios differ")
    write_json(args.out, results)
    print(json.dumps(results, indent=2))
    return 0


def main():
    parser = argparse.ArgumentParser()
    commands = parser.add_subparsers(dest="action", required=True)
    r = commands.add_parser("record")
    r.add_argument("--run", required=True)
    r.add_argument("--scenario", required=True)
    r.add_argument("--build", required=True)
    r.add_argument("--mode", choices=["baseline", "candidate"], required=True)
    r.add_argument("--fast", type=int, choices=[0, 1], required=True)
    r.add_argument("--mesh-scoped", type=int, choices=[0, 1], default=0)
    r.add_argument("--mesh-prune", type=int, choices=[0, 1, 2], default=0)
    r.add_argument("--mesh-indexed", type=int, choices=[0, 1, 2], default=0)
    r.add_argument("--shader-opt", type=int, choices=range(512), default=127)
    r.add_argument("--host-float", type=int, choices=range(8), default=0)
    r.add_argument("--duration", type=int, default=60)
    r.add_argument("--profile", action="store_true")
    r.add_argument("--profile-mesh-pipelines", action="store_true")
    r.add_argument("command", nargs=argparse.REMAINDER)
    m = commands.add_parser("mark")
    m.add_argument("--run", required=True)
    m.add_argument("--delay", type=int, default=5)
    m.add_argument("--window", type=int)
    c = commands.add_parser("compare")
    c.add_argument("--baseline", nargs="+", required=True)
    c.add_argument("--candidate", nargs="+", required=True)
    c.add_argument("--out", required=True)
    c.add_argument("--min-fps-improvement", type=float, default=3)
    c.add_argument("--max-low-regression", type=float, default=3)
    c.add_argument("--max-memory-regression", type=float, default=128)
    c.add_argument("--max-dropped-regression", type=float, default=0)
    q = commands.add_parser("suite")
    q.add_argument("--report", nargs="+", required=True)
    q.add_argument("--out", required=True)
    p = commands.add_parser("profile")
    p.add_argument("--run", nargs="+", required=True)
    p.add_argument("--out", required=True)
    args = parser.parse_args()
    try:
        return {"record": record, "mark": mark, "compare": compare, "suite": suite, "profile": profile}[args.action](args) or 0
    except (ValueError, OSError, KeyError, TypeError) as error:
        parser.exit(2, f"Benchmark invalid: {error}\n")


if __name__ == "__main__":
    sys.exit(main())
