import argparse
import json
import math
import sys
from pathlib import Path

import numpy as np
from PIL import Image

DEFAULT = {
    "LARP_AMBIENT": "0.72",
    "LARP_AMBIENT_HOLD": "0.45",
    "LARP_AMBIENT_FLOOR": "0.15",
    "LARP_AMBIENT_ALPHA": "0.5",
    "LARP_AMBIENT_AIR": "1.0",
    "LARP_AMBIENT_SPECULAR": "0.75,0.0",
}

SWEEP = {
    "LARP_AMBIENT": ("0.45", "0.60", "0.85", "1.0"),
    "LARP_AMBIENT_HOLD": ("0", "0.25", "0.65"),
    "LARP_AMBIENT_FLOOR": ("0", "0.05", "0.10"),
    "LARP_AMBIENT_ALPHA": ("0.25", "0.75", "1.0"),
    "LARP_AMBIENT_AIR": ("0.5", "0.75", "1.25"),
    "LARP_AMBIENT_SPECULAR": ("0.5,0.0", "1.0,0.0", "0.75,0.12"),
}

SCENES = (
    ("dark-room", "train"),
    ("daylight", "train"),
    ("water", "train"),
    ("foliage", "train"),
    ("door-transition", "train"),
    ("night-street", "validation"),
    ("interior-light", "validation"),
)


def read_json(path):
    return json.loads(Path(path).read_text(encoding="utf-8"))


def write_json(path, obj):
    Path(path).write_text(json.dumps(obj, indent=2, ensure_ascii=False, allow_nan=False) + "\n", encoding="utf-8")


def plan(center=None, quick=False):
    center = DEFAULT if center is None else center
    profiles = {"baseline": dict(DEFAULT)}
    if center != DEFAULT:
        profiles["center"] = dict(center)
    for key, values in SWEEP.items():
        if quick and key not in ("LARP_AMBIENT", "LARP_AMBIENT_HOLD", "LARP_AMBIENT_FLOOR"):
            continue
        if quick:
            values = {"LARP_AMBIENT": ("0.60", "0.85"), "LARP_AMBIENT_HOLD": ("0.25", "0.65"), "LARP_AMBIENT_FLOOR": ("0", "0.05")}[key]
        for i, value in enumerate(values):
            if center[key] != value:
                profiles[f"{key.removeprefix('LARP_AMBIENT').strip('_').lower() or 'diffuse'}-{i + 1}"] = dict(center, **{key: value})
    cases = []
    for name, split in SCENES:
        count = 3 if name == "door-transition" else 1
        reference = [f"reference/{name}/{i:02d}.png" for i in range(count)]
        cases.append({
            "name": name,
            "split": split,
            "reference": reference,
            "mask": None,
            "candidates": {key: [f"{key}/{name}/{i:02d}.png" for i in range(count)] for key in profiles},
        })
    return {"profiles": profiles, "cases": cases}


def srgb_linear(x):
    return np.where(x <= 0.04045, x / 12.92, ((x + 0.055) / 1.055) ** 2.4)


def load_image(path):
    if path.suffix.lower() == ".npy":
        rgb = np.load(path, allow_pickle=False).astype(np.float32)
    else:
        with Image.open(path) as img:
            if img.mode not in ("RGB", "RGBA"):
                raise ValueError(f"{path}: expected RGB/RGBA screenshot or linear RGB NPY")
            rgb = srgb_linear(np.asarray(img.convert("RGB"), dtype=np.float32) / 255)
    if rgb.ndim != 3 or rgb.shape[-1] != 3 or not np.isfinite(rgb).all() or (rgb < 0).any():
        raise ValueError(f"{path}: invalid RGB data")
    return rgb


def load_mask(path, shape):
    if path is None:
        return np.ones(shape[:2], dtype=bool)
    with Image.open(path) as img:
        m = np.asarray(img.convert("L")) > 127
    if m.shape != shape[:2] or m.sum() < 64:
        raise ValueError(f"{path}: mask mismatch or too few pixels")
    return m


def features(rgb):
    y = rgb @ np.array([0.2126, 0.7152, 0.0722], dtype=np.float32)
    log_y = np.log2(y + 0.005)
    chroma = rgb / (rgb.sum(axis=-1, keepdims=True) + 0.015)
    return log_y, chroma, y


def frame_error(reference, candidate, mask):
    if candidate.shape != reference.shape:
        raise ValueError(f"resolution mismatch: {candidate.shape} versus {reference.shape}")
    ref_y, ref_c, linear_ref = features(reference)
    can_y, can_c, _ = features(candidate)
    dy = np.abs(can_y - ref_y)
    dc = np.abs(can_c - ref_c).mean(axis=-1)
    chroma_weight = linear_ref / (linear_ref + 0.02)
    luma = float(0.7 * np.mean(dy[mask]) + 0.3 * np.quantile(dy[mask], 0.90))
    color = float(np.mean((dc * chroma_weight)[mask]))
    dx_mask = mask[:, 1:] & mask[:, :-1]
    dy_mask = mask[1:] & mask[:-1]
    grad = []
    if dx_mask.any():
        grad.append(np.mean(np.abs(np.diff(can_y, axis=1) - np.diff(ref_y, axis=1))[dx_mask]))
    if dy_mask.any():
        grad.append(np.mean(np.abs(np.diff(can_y, axis=0) - np.diff(ref_y, axis=0))[dy_mask]))
    structure = float(np.mean(grad)) if grad else 0.0
    score = luma + 2.0 * color + 0.25 * structure
    return {"score": score, "luma": luma, "color": color, "structure": structure}, ref_y, can_y


def evaluate_sequence(refs, cans, mask):
    metrics = []
    previous = None
    temporal = []
    for ref, can in zip(refs, cans, strict=True):
        score, ry, cy = frame_error(ref, can, mask)
        metrics.append(score)
        if previous is not None:
            pr, pc = previous
            temporal.append(float(np.mean(np.abs((cy - pc) - (ry - pr))[mask])))
        previous = ry, cy
    out = {key: float(np.mean([m[key] for m in metrics])) for key in metrics[0]}
    out["temporal"] = float(np.mean(temporal)) if temporal else 0.0
    out["score"] += 0.5 * out["temporal"]
    return out


def validate_profiles(profiles):
    if profiles.get("baseline") != DEFAULT:
        raise ValueError("baseline profile must match the current defaults")
    for name, values in profiles.items():
        if set(values) != set(DEFAULT):
            raise ValueError(f"{name}: missing or unexpected parameters")
        for key, raw in values.items():
            parts = str(raw).split(",")
            expected = 2 if key == "LARP_AMBIENT_SPECULAR" else 1
            numbers = [float(x) for x in parts]
            if len(numbers) != expected or not all(math.isfinite(x) and x >= 0 for x in numbers):
                raise ValueError(f"{name}: invalid {key}")
            if key == "LARP_AMBIENT_HOLD" and numbers[0] > 0.9:
                raise ValueError(f"{name}: hold must be <= 0.9")
            if key == "LARP_AMBIENT_SPECULAR" and numbers[1] > 1:
                raise ValueError(f"{name}: sky fraction must be <= 1")


def fit(manifest, root):
    profiles, cases = manifest["profiles"], manifest["cases"]
    validate_profiles(profiles)
    names = [c["name"] for c in cases]
    if len(set(names)) != len(names):
        raise ValueError("duplicate case names")
    if any(c["split"] not in ("train", "validation") for c in cases):
        raise ValueError("unknown case split")
    if sum(c["split"] == "train" for c in cases) < 2 or sum(c["split"] == "validation" for c in cases) < 2:
        raise ValueError("at least two training and two independent validation scenes required")
    scores = {p: {} for p in profiles}
    for case in cases:
        name = case["name"]
        ref_paths = [root / x for x in case["reference"]]
        if not ref_paths or set(case["candidates"]) != set(profiles):
            raise ValueError(f"{name}: every profile needs a paired reference")
        refs = [load_image(p) for p in ref_paths]
        mask = load_mask(root / case["mask"] if case.get("mask") else None, refs[0].shape)
        if mask.sum() < 64 or any(x.shape != refs[0].shape for x in refs):
            raise ValueError(f"{name}: inconsistent reference dimensions or insufficient pixels")
        for p in profiles:
            paths = [root / x for x in case["candidates"][p]]
            if len(paths) != len(ref_paths) or set(paths) & set(ref_paths):
                raise ValueError(f"{name}/{p}: candidate count mismatch or reused reference file")
            if any((x.suffix.lower() == ".npy") != (y.suffix.lower() == ".npy") for x, y in zip(paths, ref_paths)):
                raise ValueError(f"{name}/{p}: do not mix display screenshots and linear captures")
            scores[p][name] = evaluate_sequence(refs, [load_image(x) for x in paths], mask)
    rows = []
    for p, by_scene in scores.items():
        means = {split: float(np.mean([by_scene[c["name"]]["score"] for c in cases if c["split"] == split])) for split in ("train", "validation")}
        rows.append({"profile": p, **means, "scenes": by_scene})
    rows.sort(key=lambda r: r["train"])
    winner = rows[0]
    baseline = next(x for x in rows if x["profile"] == "baseline")
    improved = winner["profile"] != "baseline" and winner["validation"] < baseline["validation"]
    failures = [c["name"] for c in cases if winner["scenes"][c["name"]]["score"] > baseline["scenes"][c["name"]]["score"] * 1.10 + 0.01]
    accepted = improved and not failures
    return {"ranking": rows, "training_winner": winner["profile"], "validation_improved": improved,
            "regressed_scenes": failures, "recommended_profile": winner["profile"] if accepted else "baseline",
            "recommended_environment": profiles[winner["profile"]] if accepted else profiles["baseline"],
            "accepted": accepted, "metric": "equal-scene log-luminance + chromaticity + gradient + temporal error; lower is better",
            "qualification": "Measured against the provided paired captures only; no claim of global optimum."}


def main():
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("plan")
    p.add_argument("manifest", type=Path)
    p.add_argument("--center", type=Path)
    p.add_argument("--quick", action="store_true")
    e = sub.add_parser("environment")
    e.add_argument("manifest", type=Path)
    e.add_argument("profile")
    f = sub.add_parser("fit")
    f.add_argument("manifest", type=Path)
    f.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.command == "plan":
        center = None if args.center is None else read_json(args.center)["recommended_environment"]
        write_json(args.manifest, plan(center, args.quick))
        print(f"Capture plan: {args.manifest}")
    elif args.command == "environment":
        profiles = read_json(args.manifest)["profiles"]
        validate_profiles(profiles)
        print("$env:LARP_RT_MISS = '" + ("0" if args.profile == "reference" else "1") + "'")
        print("Remove-Item Env:LARP_AMBIENT_RT -ErrorAction SilentlyContinue")
        if args.profile == "reference":
            for key in DEFAULT:
                print(f"Remove-Item Env:{key} -ErrorAction SilentlyContinue")
        else:
            for key, value in profiles[args.profile].items():
                print(f"$env:{key} = '{value}'")
    else:
        result = fit(read_json(args.manifest), args.manifest.resolve().parent)
        write_json(args.output, result)
        for row in result["ranking"]:
            print(f"{row['profile']:16s} train={row['train']:.5f} validation={row['validation']:.5f}")
        print(f"Recommended profile: {result['recommended_profile']} (accepted={result['accepted']})")
        print("PowerShell:")
        for key, value in result["recommended_environment"].items():
            print(f"$env:{key} = '{value}'")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, KeyError) as error:
        sys.exit(f"Calibration failed: {error}")
