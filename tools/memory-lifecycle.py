import argparse
import json
import re
from pathlib import Path
from statistics import median

FIELDS = {
    "local_mib": "the card's own in use",
    "budget_mib": "its budget",
    "shared_mib": "the PC's shared with the card in use",
    "process_commit_mib": "the process's commit",
    "system_commit_mib": "the system's commit",
    "system_headroom_mib": "system commit headroom",
    "alias_total_mib": "alias pool, shared",
    "alias_current_mib": "alias current layout memory",
    "alias_retired_mib": "alias memory outside current layouts",
    "pipeline_entries": "pipeline cache entries",
    "pipeline_cache_only": "cache-only pipelines",
    "shader_entries": "shader cache entries",
    "shader_container_mib": "shader cache containers",
    "shader_translation_mib": "shader cache translations",
    "retire_objects": "retirement queue objects",
    "heap_free_mib": "free in the layer's heaps on the card",
    "texture_heap_free_mib": "free in the streamed textures' heaps",
}


def decode(data):
    if data.startswith((b"\xff\xfe", b"\xfe\xff")) or b"\x00" in data[:64]:
        return data.decode("utf-16", errors="replace")
    return data.decode("utf-8-sig", errors="replace")


def samples(data):
    text = re.sub(r"\x1b\[\s*[\d;\s]*m", "", decode(data))
    result = {}
    for block in re.split(r"(?=^\d{4}-\d{2}-\d{2}T)", text, flags=re.M):
        block = re.sub(r"\s+", " ", block)
        match = re.search(r"session watch .*?minute (\d+):", block)
        if not match:
            continue
        minute = int(match[1])
        point = {"minute": minute}
        fps = re.search(r"in the world ([\d.]+) fps", block)
        if fps:
            point["fps"] = float(fps[1])
        for key, label in FIELDS.items():
            pattern = r"\s*".join(re.escape(c) for c in label)
            found = re.search(pattern + r"\s+(-?\d+)", block)
            if found:
                point[key] = int(found[1])
        result[minute] = point
    return list(sorted(result.values(), key=lambda point: point["minute"]))


def report(points, warmup=10, window=10):
    world = [p for p in points if "fps" in p]
    if not world:
        return {"status": "no_gameplay_samples", "samples": len(points)}
    start = world[0]["minute"] + warmup
    eligible = [p for p in world if p["minute"] >= start]
    if len(eligible) < 2 * window:
        return {"status": "insufficient_post_warmup_samples", "samples": len(eligible)}
    first, last = eligible[:window], eligible[-window:]
    metrics = {}
    for key in ["fps", *FIELDS]:
        a = [p[key] for p in first if key in p]
        b = [p[key] for p in last if key in p]
        if len(a) < window // 2 or len(b) < window // 2:
            continue
        base, end = median(a), median(b)
        metrics[key] = {"early_median": base, "late_median": end, "delta": end - base}
    return {
        "status": "compared",
        "early_minutes": [first[0]["minute"], first[-1]["minute"]],
        "late_minutes": [last[0]["minute"], last[-1]["minute"]],
        "metrics": metrics,
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("log", type=Path)
    parser.add_argument("--warmup", type=int, default=10)
    parser.add_argument("--window", type=int, default=10)
    args = parser.parse_args()
    if args.warmup < 0 or args.window < 2:
        parser.error("warmup must be nonnegative and window must be at least two")
    points = samples(args.log.read_bytes())
    print(json.dumps(report(points, args.warmup, args.window), indent=2))


if __name__ == "__main__":
    main()
