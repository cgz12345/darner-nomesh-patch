import argparse
import importlib.util
import json
from pathlib import Path

import numpy as np

spec = importlib.util.spec_from_file_location("physics", Path(__file__).with_name("lighting-physics-fixture.py"))
physics = importlib.util.module_from_spec(spec)
spec.loader.exec_module(physics)

SCENES = ("warm", "hidden", "dark", "day", "cool", "night", "alley", "violet", "black")


def evaluate(name, yaw=0):
    w, h = 160, 90
    boxes, lights, sky, pos, normal, mid, view, direct = physics.primary(name, yaw, (w, h))
    ids = np.flatnonzero(mid >= 0)
    origin = np.array([1.4 if name == "hidden" else .7, 1.55, -3.0], np.float32)
    angle = np.deg2rad(yaw)
    basis = np.array([[np.cos(angle), 0, -np.sin(angle)], [0, 1, 0], [np.sin(angle), 0, np.cos(angle)]], np.float32)
    incoming = physics.norm(pos[ids] - origin)
    n = normal[ids]
    ray = incoming - 2 * np.sum(incoming * n, axis=1)[:, None] * n
    start = pos[ids] + physics.EPS * 2 * n
    t, material, hit_normal = physics.intersect(start, ray, boxes)
    hit = start + ray * np.where(material >= 0, t, 1)[:, None]
    reference = physics.radiance(hit, hit_normal, material, boxes, lights, sky)
    local_hit = (hit - origin) @ basis.T
    z = np.maximum(local_hit[:, 2], 1e-6)
    x = (local_hit[:, 0] / z / (physics.TAN * w / h) + 1) * w * .5
    y = (1 - local_hit[:, 1] / z / physics.TAN) * h * .5
    inside = (x >= 0) & (x < w) & (y >= 0) & (y < h) & (local_hit[:, 2] > 0) & (material >= 0)
    ix, iy = np.clip(x.astype(int), 0, w - 1), np.clip(y.astype(int), 0, h - 1)
    visible = inside & (np.abs(view[iy, ix, 2] - z) < .035 + .015 * z)
    miss = ~visible
    yy, xx = np.mgrid[:h, :w]
    l, r = view[yy, np.maximum(xx - 1, 0)], view[yy, np.minimum(xx + 1, w - 1)]
    u, d = view[np.maximum(yy - 1, 0), xx], view[np.minimum(yy + 1, h - 1), xx]
    dx = np.where((np.abs(l[..., 2] - view[..., 2]) < np.abs(r[..., 2] - view[..., 2]))[..., None], view - l, r - view)
    dy = np.where((np.abs(u[..., 2] - view[..., 2]) < np.abs(d[..., 2] - view[..., 2]))[..., None], view - u, d - view)
    n = physics.norm(np.cross(dy, dx) + np.array([0, 0, -1e-9], np.float32))
    n = np.where((np.sum(n * view, axis=-1) > 0)[..., None], -n, n)
    incident = physics.norm(view)
    estimated_ray = (incident - 2 * np.sum(incident * n, axis=-1)[..., None] * n).reshape(-1, 3)[ids]
    room, points = physics.gather(view, direct, (64, 36, 160, 90))
    s = points.reshape(-1, 3, 4)[ids]
    light = s[:, :, 3]
    directional = np.clip(light + 2 * np.einsum("ijk,ik->ij", s[:, :, :3], estimated_ray), .1 * light, 3 * light)
    estimated = .75 * (.55 * directional + .45 * room)
    uniform = np.broadcast_to(.75 * room, estimated.shape)
    zero = np.zeros_like(estimated)
    assert np.isfinite(estimated).all() and np.min(estimated) >= 0
    assert miss.any()
    def rmse(value):
        return float(np.sqrt(np.mean((value[miss] - reference[miss]) ** 2)))
    return {"scene": name, "yaw": yaw, "visible_fraction": float(visible.mean()), "misses": int(miss.sum()),
            "directional_rmse": rmse(estimated), "uniform_rmse": rmse(uniform), "zero_rmse": rmse(zero)}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--scenes", nargs="+", choices=SCENES, default=SCENES)
    parser.add_argument("--yaw", nargs="+", type=float, default=[0])
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    results = [evaluate(name, yaw) for yaw in args.yaw for name in args.scenes]
    for row in results:
        if row["scene"] == "black":
            assert row["directional_rmse"] == row["uniform_rmse"] == row["zero_rmse"] == 0
    result = json.dumps(results, indent=2, allow_nan=False)
    if args.output:
        args.output.write_text(result + "\n", encoding="utf-8")
    print(result)


if __name__ == "__main__":
    main()
