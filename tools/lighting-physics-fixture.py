import argparse
import json
from pathlib import Path

import numpy as np
from PIL import Image

LUMA = np.array([0.2126, 0.7152, 0.0722], dtype=np.float32)
TAN = 0.45
EPS = 0.0005
BASE = (0.72, 0.45, 0.15)


def norm(x):
    return x / np.maximum(np.linalg.norm(x, axis=-1, keepdims=True), 1e-8)


def box(lo, hi, color):
    return np.array(lo, np.float32), np.array(hi, np.float32), np.array(color, np.float32)


def room(color=(0.65, 0.65, 0.65), partition=False):
    b = [
        box((-5, -0.1, -5), (5, 0, 7), (0.48, 0.43, 0.38)),
        box((-5, 3.3, -5), (5, 3.4, 7), (0.72, 0.72, 0.72)),
        box((-5.1, 0, -5), (-5, 3.3, 7), color),
        box((5, 0, -5), (5.1, 3.3, 7), (0.66, 0.55, 0.48)),
        box((-5, 0, 7), (5, 3.3, 7.1), (0.68, 0.65, 0.58)),
        box((-5, 0, -5.1), (5, 3.3, -5), (0.52, 0.62, 0.72)),
        box((-1.2, 0, 3.3), (0.5, 1.3, 4.6), (0.24, 0.42, 0.62)),
        box((2, 0, 1), (3.2, 1.9, 2.3), (0.64, 0.22, 0.16)),
    ]
    if partition:
        b.append(box((-0.2, 0, -4), (0.2, 2.9, 2.5), (0.48, 0.49, 0.53)))
    return b


def scene(name):
    if name == "warm":
        return room((0.75, 0.26, 0.16)), [((-3.3, 2.6, 3.9), (32, 20, 11)), ((2.9, 2.8, 5.5), (9, 12, 20))], (0, 0, 0)
    if name == "hidden":
        return room(partition=True), [((-3.0, 2.5, -0.8), (32, 28, 22))], (0, 0, 0)
    if name == "dark":
        return room(), [((-2.0, 2.6, 5), (0.025, 0.02, 0.015))], (0, 0, 0)
    if name == "day":
        return [box((-30, -0.1, -30), (30, 0, 30), (0.44, 0.5, 0.26)), box((-1.3, 0, 3.0), (1, 2.2, 5), (0.7, 0.22, 0.12)), box((-4, 0, 7), (3, 3.5, 8), (0.7, 0.72, 0.75))], [((-20, 25, 10), (14000, 12500, 10000))], (0.16, 0.24, 0.4)
    if name == "cool":
        return room((0.15, 0.42, 0.7)), [((3.5, 2.8, 5.8), (12, 22, 38)), ((-2.5, 2.5, -2), (14, 12, 10))], (0, 0, 0)
    if name == "night":
        return [box((-30, -0.1, -30), (30, 0, 30), (0.18, 0.2, 0.25)), box((-3, 0, 4), (-1, 3.0, 5), (0.28, 0.34, 0.45)), box((1.4, 0, 3), (4, 2.8, 5), (0.62, 0.55, 0.41))], [((0.4, 3.7, 6.5), (4, 2.1, 1.1))], (0.003, 0.006, 0.013)
    if name == "black":
        return room(), [], (0, 0, 0)
    if name == "alley":
        b = [box((-25, -0.1, -25), (25, 0, 25), (0.3, 0.34, 0.4)),
             box((-5, 0, -1), (-1.8, 7, 15), (0.6, 0.58, 0.53)),
             box((2.5, 0, 0), (6, 8, 20), (0.24, 0.31, 0.4)),
             box((-3, 3.5, 2.5), (5, 4.0, 7.0), (0.48, 0.45, 0.42)),
             box((-1, 0, 8), (0.5, 1.6, 10.5), (0.55, 0.21, 0.12))]
        return b, [((-10, 22, 8), (11500, 10500, 8500))], (0.1, 0.17, 0.25)
    if name == "violet":
        return room((0.62, 0.12, 0.53), partition=True), [((4.5, 2.8, 3), (8, 2.1, 7.1)), ((-2.5, 2.6, 6), (2.5, 3, 1))], (0, 0, 0)
    raise ValueError(name)


def intersect(o, d, boxes):
    n = len(d)
    t = np.full(n, np.inf, dtype=np.float32)
    mid = np.full(n, -1, np.int16)
    normals = np.zeros((n, 3), np.float32)
    den = np.where(np.abs(d) < 1e-8, np.where(d < 0, -1e-8, 1e-8), d)
    rows = np.arange(n)
    for i, (lo, hi, _) in enumerate(boxes):
        a = (lo - o) / den
        b = (hi - o) / den
        low = np.minimum(a, b)
        high = np.maximum(a, b)
        entry = low.max(axis=1)
        exit = high.min(axis=1)
        distance = np.where(entry > EPS, entry, exit)
        valid = (exit >= np.maximum(entry, EPS)) & (distance > EPS) & (distance < t)
        k = np.where(entry > EPS, low.argmax(axis=1), high.argmin(axis=1))
        t[valid] = distance[valid]
        mid[valid] = i
        normals[valid] = 0
        normals[rows[valid], k[valid]] = np.where(entry[valid] > EPS, -1, 1) * np.sign(den[rows[valid], k[valid]])
    return t, mid, normals


def radiance(pos, normal, mid, boxes, lights, sky):
    result = np.broadcast_to(sky, pos.shape).copy().astype(np.float32)
    hit = mid >= 0
    if not hit.any():
        return result
    p, n = pos[hit], normal[hit]
    albedo = np.array([b[2] for b in boxes], np.float32)[mid[hit]]
    direct = np.zeros_like(p)
    for at, intensity in lights:
        to = np.asarray(at, np.float32) - p
        rr = np.sum(to * to, axis=1)
        ray = norm(to)
        cosine = np.maximum(np.sum(ray * n, axis=1), 0)
        active = cosine > 0
        visible = np.zeros_like(active)
        if active.any():
            t, _, _ = intersect(p[active] + n[active] * EPS * 2, ray[active], boxes)
            visible[active] = t >= np.sqrt(rr[active]) - EPS * 4
        direct += (cosine * visible / np.maximum(rr, 0.04))[:, None] * np.asarray(intensity, np.float32)
    if np.any(sky):
        direct += (np.maximum(n[:, 1], 0)[:, None] * np.asarray(sky, np.float32)) * np.pi
    result[hit] = direct * albedo / np.pi
    return result


def primary(name, yaw, size):
    w, h = size
    boxes, lights, sky = scene(name)
    sky = np.array(sky, np.float32)
    ori = np.array([0.7, 1.55, -3.0], np.float32)
    if name == "hidden":
        ori[0] = 1.4
    angle = np.deg2rad(yaw)
    front = np.array([np.sin(angle), 0, np.cos(angle)], np.float32)
    right = np.array([np.cos(angle), 0, -np.sin(angle)], np.float32)
    up = np.array([0, 1, 0], np.float32)
    basis = np.stack([right, up, front], axis=0)
    yy, xx = np.mgrid[:h, :w]
    local = np.stack([(2 * (xx + 0.5) / w - 1) * TAN * w / h, -(2 * (yy + 0.5) / h - 1) * TAN, np.ones_like(xx)], -1).astype(np.float32)
    rays = norm(local.reshape(-1, 3) @ basis)
    t, mid, normals = intersect(ori, rays, boxes)
    t = np.where(mid >= 0, t, 1000 / (rays @ front))
    pos = ori + rays * t[:, None]
    view = (pos - ori) @ basis.T
    direct = radiance(pos, normals, mid, boxes, lights, sky)
    return (boxes, lights, sky, pos, normals, mid, view.reshape(h, w, 3), direct.reshape(h, w, 3))


def ray_reference(data, samples, seed):
    boxes, lights, sky, pos, normal, mid, _, direct = data
    rng = np.random.default_rng(seed)
    ids = np.flatnonzero(mid >= 0)
    reference = np.zeros((len(mid), 3), np.float32)
    sky_only = np.zeros_like(reference)
    for offset in range(0, len(ids), 192):
        idx = ids[offset:offset + 192]
        n = normal[idx]
        axis = np.broadcast_to((0, 1, 0), n.shape).copy()
        axis[np.abs(n[:, 1]) > 0.9] = (1, 0, 0)
        x = norm(np.cross(axis, n))
        z = np.cross(n, x)
        a = rng.random((len(idx), samples), dtype=np.float32)
        b = rng.random((len(idx), samples), dtype=np.float32)
        r = np.sqrt(a)
        rays = (r * np.cos(2 * np.pi * b))[:, :, None] * x[:, None, :] + (r * np.sin(2 * np.pi * b))[:, :, None] * z[:, None, :] + np.sqrt(1 - a)[:, :, None] * n[:, None, :]
        o = np.repeat(pos[idx] + n * EPS * 2, samples, axis=0)
        d = rays.reshape(-1, 3).astype(np.float32)
        t, m, hit_n = intersect(o, d, boxes)
        p = o + d * np.where(m >= 0, t, 1)[:, None]
        li = radiance(p, hit_n, m, boxes, lights, sky)
        reference[idx] = li.reshape(len(idx), samples, 3).mean(axis=1)
        sky_only[idx] = (m.reshape(len(idx), samples) < 0).mean(axis=1)[:, None] * sky
    return reference.reshape(direct.shape), sky_only.reshape(direct.shape)


def sample_grid(image, nx, ny):
    h, w = image.shape[:2]
    x = np.minimum(((np.arange(nx) + 0.5) * w / nx).astype(int), w - 1)
    y = np.minimum(((np.arange(ny) + 0.5) * h / ny).astype(int), h - 1)
    return image[y[:, None], x[None, :]]


def gather(view, direct, grids):
    cx, cy, px, py = grids
    rgb = np.maximum(direct, 0)
    rgb = rgb / np.maximum(1, (rgb @ LUMA)[:, :, None] / 20)
    cells = sample_grid(rgb, cx * 5, cy * 5).reshape(cy, 5, cx, 5, 3).mean(axis=(1, 3)).reshape(-1, 3)
    cpos = sample_grid(view, cx, cy).reshape(-1, 3)
    points = sample_grid(view, px, py).reshape(-1, 3)
    out = np.empty((len(points), 3, 4), np.float32)
    for i in range(0, len(points), 128):
        p = points[i:i + 128]
        r2 = 0.25 + 0.0025 * p[:, 2:3] ** 2
        d = cpos[None, :, :] - p[:, None, :]
        dd = np.sum(d * d, axis=2)
        w = cpos[None, :, 2] ** 2 / (dd + r2)
        direction = d / np.sqrt(dd + 0.25 * r2)[:, :, None]
        whole = np.maximum(w.sum(axis=1), 1e-6)
        light = (w @ cells) / whole[:, None]
        toward = np.sum(w[:, :, None] * direction, axis=1) / whole[:, None]
        channel = np.einsum("ij,ijk,jl->ilk", w, direction, cells, optimize=True) / whole[:, None, None]
        out[i:i + 128, :, :3] = channel - light[:, :, None] * toward[:, None, :]
        out[i:i + 128, :, 3] = light
    return cells.mean(axis=0), out.reshape(py, px, 3, 4)


def raise_inputs(view, points, grids):
    h, w = view.shape[:2]
    _, _, px, py = grids
    yy, xx = np.mgrid[:h, :w]
    def at(x, y):
        return view[np.clip(y, 0, h - 1), np.clip(x, 0, w - 1)]
    c = view
    l, r, u, d = at(xx - 1, yy), at(xx + 1, yy), at(xx, yy - 1), at(xx, yy + 1)
    dx = np.where((np.abs(l[..., 2] - c[..., 2]) < np.abs(r[..., 2] - c[..., 2]))[..., None], c - l, r - c)
    dy = np.where((np.abs(u[..., 2] - c[..., 2]) < np.abs(d[..., 2] - c[..., 2]))[..., None], c - u, d - c)
    n = norm(np.cross(dy, dx) + np.array([0, 0, -1e-9], np.float32))
    n = np.where((np.sum(n * c, axis=2) > 0)[..., None], -n, n)
    noise = np.mod(52.9829189 * np.mod(xx * 0.06711056 + yy * 0.00583715, 1), 1)
    radius = 0.6
    rad = np.minimum(radius * h / (2 * TAN * c[..., 2]), 128)
    ao = np.zeros((h, w), np.float32)
    for k in range(12):
        a = k * 2.399963 + noise * 6.2831853
        dist = np.sqrt((k + 0.5) / 12) * rad
        v = at(xx + np.rint(np.cos(a) * dist).astype(int), yy + np.rint(np.sin(a) * dist).astype(int)) - c
        vv = np.sum(v * v, axis=2)
        over = np.sum(v * n, axis=2) - 0.004 * c[..., 2] - 0.005
        ao += np.maximum(over, 0) / np.sqrt(vv + 1e-6) * np.clip(1 - vv / radius ** 2, 0, 1)
    openness = np.where((rad >= 1.5) & (c[..., 2] < 400), np.maximum(np.clip(1 - 2 * ao / 12, 0, 1), 0.55), 1)
    gx = (xx + 0.5) / w * px - 0.5 + (noise - 0.5) * 0.5
    gy = (yy + 0.5) / h * py - 0.5 + (noise - 0.5) * 0.5
    gx0, gy0 = np.floor(gx).astype(int), np.floor(gy).astype(int)
    fx, fy = gx - gx0, gy - gy0
    s = np.zeros((h, w, 3, 4), np.float32)
    total = np.zeros((h, w), np.float32)
    for k in range(4):
        qx, qy = np.clip(gx0 + (k & 1), 0, px - 1), np.clip(gy0 + (k >> 1), 0, py - 1)
        z = at(((qx + 0.5) * w / px).astype(int), ((qy + 0.5) * h / py).astype(int))[..., 2]
        b = (fx if k & 1 else 1 - fx) * (fy if k >> 1 else 1 - fy)
        weight = (b + 1e-3) / (0.02 + np.abs(z - c[..., 2]) / c[..., 2])
        s += points[qy, qx] * weight[..., None, None]
        total += weight
    s /= total[..., None, None]
    all_light = s[..., 3]
    local = np.clip(all_light + 1.2 * np.einsum("...ck,...k->...c", s[..., :3], n), 0.2 * all_light, 2.5 * all_light)
    return local, openness


def predict(local, room_mean, openness, sky, level, hold, floor, minimum=0.02):
    mean_share = hold if hold > 0 else 0.2
    found = ((1 - mean_share) * local + mean_share * room_mean) * level * openness[..., None]
    lum = float(room_mean @ LUMA)
    tint = np.array([1, 0.96, 0.92])
    if lum > 1e-4:
        tint = tint * 0.65 + np.clip(room_mean / lum, 0.65, 1.45) * 0.35
    f = min(floor, max(min(floor, minimum), lum * 0.25)) if floor > 0 else 0
    found = np.maximum(found, tint * f * openness[..., None])
    top = np.maximum((found @ LUMA) * 4, 1e-6)
    was = sky * np.minimum(1, top / np.maximum(sky @ LUMA, 1e-6))[..., None]
    return np.maximum(was, found)


def error(ref, pred, mask):
    r, p = ref[mask], pred[mask]
    dy = np.abs(np.log2(p @ LUMA + 0.005) - np.log2(r @ LUMA + 0.005))
    rc = r / (r.sum(axis=1, keepdims=True) + 0.015)
    pc = p / (p.sum(axis=1, keepdims=True) + 0.015)
    color = np.mean(np.abs(rc - pc), axis=1) * ((r @ LUMA) / (r @ LUMA + 0.02))
    return float(np.mean(dy) * 0.7 + np.quantile(dy, 0.9) * 0.3 + 2 * np.mean(color))


def run(args):
    output = Path(args.output)
    output.mkdir(parents=True, exist_ok=True)
    cases = [("warm", 0), ("warm", 65), ("hidden", 0), ("hidden", 50), ("dark", 0), ("day", 0), ("cool", -30), ("night", 0)]
    cases += [("cool", 55), ("day", -38)]
    prepared = []
    grids = (64, 36, 160, 90) if args.full_grid else (32, 18, 80, 45)
    for i, (name, angle) in enumerate(cases):
        d = primary(name, angle, (args.width, args.height))
        ref, sky = ray_reference(d, args.samples, 134 + i)
        mean, points = gather(d[-2], d[-1], grids)
        local, openness = raise_inputs(d[-2], points, grids)
        mask = d[5].reshape(args.height, args.width) >= 0
        if not mask.any():
            raise ValueError(name)
        prepared.append((name, angle, ref, sky, mean, local, openness, mask))
        pred = predict(local, mean, openness, sky, *BASE)
        print(f"{name}/{angle}: base error={error(ref,pred,mask):.5f}, reference mean={float(np.mean((ref @ LUMA)[mask])):.5f}", flush=True)
    levels = np.unique(np.r_[np.arange(0.2, 1.201, 0.05), BASE[0]])
    holds = np.unique(np.r_[np.arange(0.0, 0.801, 0.1), BASE[1]])
    floors = np.unique(np.r_[[0, 0.005, 0.015, 0.025, 0.05, 0.075, 0.10, 0.15], BASE[2]])
    def transition(start, stop, p):
        _, _, ref, sky, mean, local, op, mask = prepared[stop]
        old = prepared[start][4]
        rate = (0.01 if float(mean @ LUMA) < float(old @ LUMA) else 0.04) if p[1] > 0 else 0.04
        times = (1, 4, 15, 30, 60)
        scores = [error(ref, predict(local, mean + (old - mean) * (1 - rate)**t, op, sky, *p), mask) for t in times]
        return float(np.mean(scores))
    def row(p):
        scores = [error(ref, predict(local, mean, op, sky, *p), mask) for _, _, ref, sky, mean, local, op, mask in prepared]
        train_temporal = [transition(0, 1, p), transition(1, 0, p), transition(2, 3, p)]
        valid_temporal = [transition(6, 8, p), transition(8, 6, p), transition(5, 9, p)]
        return {"parameters": [float(x) for x in p], "train": float(np.mean(scores[:6])), "validation": float(np.mean(scores[6:])), "cases": scores, "train_temporal": train_temporal, "validation_temporal": valid_temporal}
    baseline = row(BASE + (0.02,))
    if args.focused:
        candidates = [BASE + (m,) for m in (0, 0.005, 0.01, 0.0125, 0.015, 0.0175, 0.02)]
        candidates += [(0.9, 0.1, 0.005, 0.02), (0.75, 0.3, 0.015, 0.02)]
    else:
        candidates = [(l, h, f, 0.02) for l in levels for h in holds for f in floors]
        candidates += [BASE + (m,) for m in (0, 0.005, 0.01, 0.0125, 0.015, 0.0175)]
    ranked = sorted([row(p) for p in candidates], key=lambda x:0.75*x["train"] + 0.25*np.mean(x["train_temporal"]))
    best = ranked[0]
    def acceptable(r, validation=False, tol=0.10):
        cut = slice(6,None) if validation else slice(0,6)
        t = "validation_temporal" if validation else "train_temporal"
        return all(x <= y*(1+tol)+0.01 for x,y in zip(r["cases"][cut],baseline["cases"][cut])) and all(x <= y*(1+tol)+0.01 for x,y in zip(r[t],baseline[t]))
    robust = next(r for r in ranked if acceptable(r))
    accepted = bool(acceptable(robust,True) and robust["validation"] < baseline["validation"] and np.mean(robust["validation_temporal"]) <= np.mean(baseline["validation_temporal"]))
    selection = robust if accepted else baseline
    single_floor = sorted([r for r in ranked if r["parameters"][:2] == list(BASE[:2])], key=lambda x:x["train"])
    print("robust", robust, "accepted", accepted, flush=True)
    minimum_only = sorted([r for r in ranked if r["parameters"][:3] == list(BASE)], key=lambda x:0.75*x["train"] + 0.25*np.mean(x["train_temporal"]))
    floor_choice = next(r for r in minimum_only if acceptable(r,tol=0.01))
    floor_accepted = bool(acceptable(floor_choice,True,tol=0.01) and floor_choice["validation"] < baseline["validation"] and np.mean(floor_choice["validation_temporal"]) <= np.mean(baseline["validation_temporal"])+1e-7)
    print("minimum-only choice", floor_choice, "accepted", floor_accepted, flush=True)
    print("minimum-only profiles", [(r["parameters"],r["train"],r["validation"]) for r in minimum_only], flush=True)
    if not accepted and floor_accepted:
        selection = floor_choice
    print("baseline", baseline, flush=True)
    print("best", best, flush=True)
    report = {"fixture": "one-bounce cosine ray trace of independent synthetic scenes; no game/console assets", "grid": grids, "samples_per_pixel": args.samples, "resolution": [args.width, args.height], "cases": [{"scene": name, "yaw": yaw, "split": "train" if i < 6 else "validation"} for i, (name, yaw) in enumerate(cases)], "baseline": baseline, "best": best, "robust_training_choice": robust, "robust_validated": accepted, "selection": selection, "minimum_only_choice": floor_choice, "minimum_only_validated": floor_accepted, "minimum_only": minimum_only, "floor_only": single_floor, "top20": ranked[:20], "profiles": len(ranked)}
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    def image(x):
        mapped = np.maximum(x, 0) / (1 + np.maximum(x, 0))
        srgb = np.where(mapped < 0.0031308, mapped * 12.92, 1.055 * mapped ** (1 / 2.4) - 0.055)
        return np.uint8(np.clip(srgb * 255, 0, 255))
    from PIL import ImageDraw
    panel = Image.new("RGB", (args.width * 3, (args.height + 18) * len(prepared)), "black")
    draw = ImageDraw.Draw(panel)
    for i, (name, angle, ref, sky, mean, local, op, mask) in enumerate(prepared):
        for j, (title, a) in enumerate([("Ray reference",ref), ("Current",predict(local,mean,op,sky,*BASE)), ("Guarded fit",predict(local,mean,op,sky,*selection["parameters"]))]):
            a = a.copy()
            a[~mask] = 0
            panel.paste(Image.fromarray(image(a)), (j*args.width, i*(args.height+18)+18))
            draw.text((j*args.width+1,i*(args.height+18)), f"{name}/{angle} {title}", fill="white")
    panel.save(output / "comparison.png")


def holdout(args):
    output = Path(args.output)
    output.mkdir(parents=True, exist_ok=True)
    candidate = tuple(args.candidate)
    results = []
    grid = (64, 36, 160, 90) if args.full_grid else (32, 18, 80, 45)
    for i, (name, yaw) in enumerate((("black", 0), ("alley", 10), ("alley", -48), ("violet", 35))):
        d = primary(name, yaw, (args.width, args.height))
        ref, sky = ray_reference(d, args.samples, 9609 + i)
        mean, points = gather(d[-2], d[-1], grid)
        local, openness = raise_inputs(d[-2], points, grid)
        mask = d[5].reshape(args.height, args.width) >= 0
        base = predict(local, mean, openness, sky, *BASE)
        new = predict(local, mean, openness, sky, *candidate)
        result = {"case": name, "yaw": yaw, "baseline": error(ref, base, mask), "candidate": error(ref, new, mask),
                  "reference_luma": float(np.mean((ref @ LUMA)[mask])),
                  "baseline_luma": float(np.mean((base @ LUMA)[mask])),
                  "candidate_luma": float(np.mean((new @ LUMA)[mask]))}
        results.append(result)
        print(result, flush=True)
    accepted = all(r["candidate"] <= r["baseline"]*1.01+0.01 for r in results) and sum(r["candidate"] for r in results)<sum(r["baseline"] for r in results)
    report = {"candidate": candidate, "cases": results, "accepted": accepted}
    (output / "holdout.json").write_text(json.dumps(report, indent=2)+"\n")
    print("independent holdout passed:", accepted, flush=True)


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("--output", required=True)
    p.add_argument("--width", type=int, default=96)
    p.add_argument("--height", type=int, default=54)
    p.add_argument("--samples", type=int, default=128)
    p.add_argument("--full-grid", action="store_true")
    p.add_argument("--focused", action="store_true")
    p.add_argument("--candidate", type=float, nargs=4)
    args = p.parse_args()
    if args.candidate:
        holdout(args)
    else:
        run(args)
