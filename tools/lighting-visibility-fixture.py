import argparse
import importlib.util
import json
import time
from pathlib import Path

import numpy as np
from PIL import Image, ImageDraw

spec = importlib.util.spec_from_file_location("physics", Path(__file__).with_name("lighting-physics-fixture.py"))
physics = importlib.util.module_from_spec(spec)
spec.loader.exec_module(physics)

LUMA = physics.LUMA
BASE = (0.72, 0.45, 0.15, 0.01)


def visibility(view, start, end, steps, strength):
    h, w = view.shape[:2]
    zbuf = view[..., 2]
    blocked = np.zeros((len(start), len(end)), np.float32)
    for t in np.linspace(0, 1, steps + 2, dtype=np.float32)[1:-1]:
        p = start[:, None, :] * (1 - t) + end[None, :, :] * t
        z = np.maximum(p[..., 2], 1e-4)
        x = np.clip(((p[..., 0] / z / (physics.TAN * w / h) + 1) * w * 0.5).astype(int), 0, w - 1)
        y = np.clip(((1 - p[..., 1] / z / physics.TAN) * h * 0.5).astype(int), 0, h - 1)
        gap = z - zbuf[y, x]
        bias = 0.035 + 0.015 * z
        blocked = np.maximum(blocked, np.clip((gap - bias) / np.maximum(bias * 2, 1e-4), 0, 1))
    return 1 - strength * blocked


def gather(view, direct, grids, steps, strength, source_view=None, delta=0):
    cx, cy, px, py = grids
    rgb = np.maximum(direct, 0)
    rgb = rgb / np.maximum(1, (rgb @ LUMA)[..., None] / 20)
    cells = physics.sample_grid(rgb, cx * 5, cy * 5).reshape(cy, 5, cx, 5, 3).mean(axis=(1, 3)).reshape(-1, 3)
    cpos = physics.sample_grid(view if source_view is None else source_view, cx, cy).reshape(-1, 3)
    area = cpos[:,2]**2
    if source_view is not None:
        a = np.deg2rad(delta)
        x,z = cpos[:,0].copy(),cpos[:,2].copy()
        cpos[:,0] = x*np.cos(a)-z*np.sin(a)
        cpos[:,2] = x*np.sin(a)+z*np.cos(a)
    points = physics.sample_grid(view, px, py).reshape(-1, 3)
    out = np.empty((len(points), 3, 4), np.float32)
    for i in range(0, len(points), 128):
        p = points[i:i + 128]
        r2 = 0.25 + 0.0025 * p[:, 2:3] ** 2
        d = cpos[None, :, :] - p[:, None, :]
        dd = np.sum(d * d, axis=2)
        w = area[None,:] / (dd + r2)
        direction = d / np.sqrt(dd + 0.25 * r2)[..., None]
        whole = np.maximum(w.sum(axis=1), 1e-6)
        toward = np.sum(w[..., None] * direction, axis=1) / whole[:, None]
        weights = w * visibility(view, p, cpos, steps, strength) if steps else w
        light = (weights @ cells) / whole[:, None]
        channel = np.einsum("ij,ijk,jl->ilk", weights, direction, cells, optimize=True) / whole[:, None, None]
        out[i:i + 128, :, :3] = channel - light[..., None] * toward[:, None, :]
        out[i:i + 128, :, 3] = light
    return cells.mean(axis=0), out.reshape(py, px, 3, 4)


def cached_radiance(direct):
    rgb = np.maximum(direct, 0)
    rgb = rgb / np.maximum(1, (rgb @ LUMA)[..., None] / 20)
    cells = physics.sample_grid(rgb, 64*5, 36*5).reshape(36,5,64,5,3).mean(axis=(1,3))
    h,w = direct.shape[:2]
    return physics.sample_grid(cells, w, h)


def trace_screen(view, direct, px=80, py=45, rays=24, steps=20, history=None):
    h, w = view.shape[:2]
    c = view
    l = np.roll(c, 1, axis=1)
    r = np.roll(c, -1, axis=1)
    u = np.roll(c, 1, axis=0)
    d = np.roll(c, -1, axis=0)
    l[:, 0], r[:, -1], u[0], d[-1] = c[:, 0], c[:, -1], c[0], c[-1]
    dx = np.where((np.abs(l[..., 2] - c[..., 2]) < np.abs(r[..., 2] - c[..., 2]))[..., None], c-l, r-c)
    dy = np.where((np.abs(u[..., 2] - c[..., 2]) < np.abs(d[..., 2] - c[..., 2]))[..., None], c-u, d-c)
    n = physics.norm(np.cross(dy, dx) + np.array([0, 0, -1e-9], np.float32))
    n = np.where((np.sum(n*c, axis=-1) > 0)[..., None], -n, n)
    p = physics.sample_grid(c, px, py).reshape(-1, 3)
    normal = physics.sample_grid(n, px, py).reshape(-1, 3)
    axis = np.broadcast_to(np.array([0,1,0], np.float32), normal.shape).copy()
    axis[np.abs(normal[:,1]) > .9] = (1,0,0)
    tangent = physics.norm(np.cross(axis, normal))
    bitangent = np.cross(normal, tangent)
    angle = np.arange(rays, dtype=np.float32) * 2.399963
    rr = (np.arange(rays, dtype=np.float32) + .5) / rays
    ray = (np.sqrt(rr)*np.cos(angle))[None,:,None]*tangent[:,None,:] + (np.sqrt(rr)*np.sin(angle))[None,:,None]*bitangent[:,None,:] + np.sqrt(1-rr)[None,:,None]*normal[:,None,:]
    origin = p[:,None,:] + normal[:,None,:] * np.maximum(.025, .006*p[:,None,2:3])
    resolved = np.zeros((len(p),rays), bool)
    viable = np.broadcast_to((p[:,2] < 400)[:,None], resolved.shape).copy()
    previous_gap = np.full(resolved.shape, -1e4, np.float32)
    radiance = np.zeros((len(p),rays,3), np.float32)
    near = np.maximum(.05, .015*p[:,2:3])
    for k in range(steps):
        t = near * (1.35**k)
        q = origin + ray*t[...,None]
        z = np.maximum(q[...,2], .0001)
        x = (q[...,0] / z / (physics.TAN*w/h)+1)*w*.5
        y = (1-q[...,1]/z/physics.TAN)*h*.5
        inside = (x >= 0) & (x < w) & (y >= 0) & (y < h) & (q[...,2] > .01)
        viable &= inside & (t < 20)
        ix, iy = np.clip(x.astype(int),0,w-1), np.clip(y.astype(int),0,h-1)
        depth = view[iy,ix,2]
        gap = z-depth
        bias = .025 + .008*z
        thickness = .10 + .025*z
        hit = (k > 0) & viable & ~resolved & (depth < 400) & (previous_gap < -bias) & (gap >= -bias) & (gap < thickness)
        if history is None:
            radiance[hit] = direct[iy[hit],ix[hit]]
            resolved |= hit
        elif hit.any():
            old_view, old_rgb, delta = history
            a = np.deg2rad(delta)
            observed = view[iy[hit],ix[hit]]
            ox = observed[:,0]*np.cos(a)+observed[:,2]*np.sin(a)
            oz = -observed[:,0]*np.sin(a)+observed[:,2]*np.cos(a)
            safe_z = np.maximum(oz, .0001)
            ex = (ox/safe_z/(physics.TAN*w/h)+1)*w*.5
            ey = (1-observed[:,1]/safe_z/physics.TAN)*h*.5
            exi,eyi = np.clip(ex.astype(int),0,w-1),np.clip(ey.astype(int),0,h-1)
            valid = (oz>.01)&(ex>=0)&(ex<w)&(ey>=0)&(ey<h)&(np.abs(old_view[eyi,exi,2]-oz)<.05+.035*oz)
            yhit,xhit = np.where(hit)
            radiance[yhit[valid],xhit[valid]] = old_rgb[eyi[valid],exi[valid]]
            resolved[yhit[valid],xhit[valid]] = True
            viable[hit] = False
        viable &= ~(gap > thickness)
        previous_gap = gap
    confidence = resolved.mean(axis=1).astype(np.float32).reshape(py,px)
    light = radiance.mean(axis=1).reshape(py,px,3)
    yy,xx = np.mgrid[:h,:w]
    noise = np.mod(52.9829189 * np.mod(xx * 0.06711056 + yy * 0.00583715, 1), 1)
    jitter = (noise - .5)*.5
    gx,gy = (xx+.5)*px/w-.5+jitter,(yy+.5)*py/h-.5+jitter
    x0,y0 = np.floor(gx).astype(int),np.floor(gy).astype(int)
    fx,fy = gx-x0,gy-y0
    result = np.zeros((h,w,3),np.float32)
    conf = np.zeros((h,w),np.float32)
    total = np.zeros((h,w),np.float32)
    zprobe = p[:,2].reshape(py,px)
    for k in range(4):
        qx,qy = np.clip(x0+(k&1),0,px-1),np.clip(y0+(k>>1),0,py-1)
        b = (fx if k&1 else 1-fx)*(fy if k>>1 else 1-fy)
        weight = (b+1e-3)/(.02+np.abs(zprobe[qy,qx]-c[...,2])/np.maximum(c[...,2],.001))
        result += weight[...,None]*light[qy,qx]
        conf += weight*confidence[qy,qx]
        total += weight
    return result/total[...,None],np.clip(conf/total,0,1)


def render_image(data):
    mapped = np.maximum(data, 0) / (1 + np.maximum(data, 0))
    srgb = np.where(mapped < 0.0031308, mapped * 12.92, 1.055 * mapped ** (1 / 2.4) - 0.055)
    return Image.fromarray(np.uint8(np.clip(srgb * 255, 0, 255)))


def blend_trace(found, trace, confidence, scale, share=.5):
    valid = np.isfinite(trace).all(axis=-1) & np.isfinite(confidence) & (confidence > 0)
    c = np.where(valid, np.clip(confidence, 0, 1), 0)
    rgb = np.where(valid[...,None], np.maximum(trace, 0), 0)
    contribution = np.minimum(rgb*np.asarray(scale)[...,None], np.maximum(found,0)*c[...,None])
    return found*(1-share*c[...,None]) + share*contribution


def production_hybrid(local, mean, openness, sky, trace, confidence, share=.5):
    level,hold,cap,minimum = BASE
    found = ((1-hold)*local+hold*mean)*level*openness[...,None]
    found = blend_trace(found, trace, confidence, level*openness, share)
    floor = physics.predict(np.zeros_like(local),mean,openness,sky*0,0,hold,cap,minimum)
    found = np.maximum(found,floor)
    top = np.maximum((found @ LUMA)*4,1e-6)
    was = sky * np.minimum(1,top/np.maximum(sky @ LUMA,1e-6))[...,None]
    return np.maximum(was,found)


def motion_fixture(args, out):
    results = []
    for i,(name,old,new) in enumerate((("warm",-5,0),("hidden",35,50),("day",-15,0),("alley",-48,-38),("violet",0,35))):
        prior = physics.primary(name,old,(args.width,args.height))
        data = physics.primary(name,new,(args.width,args.height))
        ref,sky = physics.ray_reference(data,args.samples,8301+i)
        view,_ = data[-2:]
        rgb = prior[-1]
        mask = data[5].reshape(args.height,args.width)>=0
        basegrid = (64,36,160,90)
        grid = (64,36,80,45)
        mean,points = gather(view,rgb,basegrid,0,0)
        local,op = physics.raise_inputs(view,points,basegrid)
        baseline = physics.predict(local,mean,op,sky,*BASE)
        mean,points = gather(view,rgb,grid,0,0)
        local,op = physics.raise_inputs(view,points,grid)
        pred = physics.predict(local,mean,op,sky,*BASE)
        light,confidence = trace_screen(view,cached_radiance(rgb))
        floor = physics.predict(np.zeros_like(local),mean,op,sky*0,0,BASE[1],BASE[2],BASE[3])
        hybrid = production_hybrid(local,mean,op,sky,light,confidence)
        reprojected, valid = trace_screen(view,cached_radiance(rgb),history=(prior[-2],cached_radiance(rgb),new-old))
        reproj = production_hybrid(local,mean,op,sky,reprojected,valid)
        mean, aligned_points = gather(view,rgb,grid,0,0,source_view=prior[-2],delta=new-old)
        aligned_local, aligned_open = physics.raise_inputs(view,aligned_points,grid)
        aligned = physics.predict(aligned_local,mean,aligned_open,sky,*BASE)
        aligned_hybrid = production_hybrid(aligned_local,mean,aligned_open,sky,reprojected,valid)
        result = {"scene":name,"from_yaw":old,"to_yaw":new,"current":physics.error(ref,baseline,mask),"half_probes":physics.error(ref,pred,mask),"ray_cached50":physics.error(ref,hybrid,mask),"ray_reprojected50":physics.error(ref,reproj,mask),"aligned_gather":physics.error(ref,aligned,mask),"aligned_hybrid50":physics.error(ref,aligned_hybrid,mask)}
        results.append(result)
        print(result,flush=True)
    (out/"motion.json").write_text(json.dumps({"cases":results,"note":"previous view's radiance, current depth; single frame, not temporal filtering"},indent=2)+"\n")


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--output", required=True)
    p.add_argument("--samples", type=int, default=128)
    p.add_argument("--width", type=int, default=96)
    p.add_argument("--height", type=int, default=54)
    p.add_argument("--quick", action="store_true")
    p.add_argument("--high-resolution", action="store_true")
    p.add_argument("--motion", action="store_true")
    args = p.parse_args()
    out = Path(args.output)
    out.mkdir(parents=True, exist_ok=True)
    if args.motion:
        motion_fixture(args,out)
        return
    cases = [("warm", 0), ("hidden", 0), ("hidden", 50), ("day", 0), ("cool", -30), ("night", 0), ("black", 0), ("alley", 10), ("alley", -48), ("violet", 35)]
    if args.quick:
        cases = cases[:4]
    profiles = {"current": ((64, 36, 160, 90), 0, 0), "half_probes": ((64, 36, 80, 45), 0, 0), "coarse": ((32, 18, 80, 45), 0, 0), "visibility25": ((16, 9, 80, 45), 4, 0.25), "visibility50": ((16, 9, 80, 45), 4, 0.5), "visibility75": ((16, 9, 80, 45), 4, 0.75), "coarse144": ((16, 9, 80, 45), 0, 0)}
    if args.high_resolution:
        cases = [("warm", 65), ("hidden", -30), ("cool", 55), ("day", -38), ("alley", -48), ("violet", 35)]
        profiles = {k: profiles[k] for k in ("current", "half_probes", "coarse", "visibility25", "visibility50", "coarse144")}
    profiles["ray_hybrid25"] = ((64, 36, 80, 45), 0, 0)
    profiles["ray_hybrid50"] = ((64, 36, 80, 45), 0, 0)
    profiles["ray_hybrid100"] = ((64, 36, 80, 45), 0, 0)
    profiles["ray_cached50"] = ((64, 36, 80, 45), 0, 0)
    profiles["ray_cached100"] = ((64, 36, 80, 45), 0, 0)
    reports = []
    panel = Image.new("RGB", (args.width * (len(profiles) + 1), (args.height + 16) * len(cases)))
    draw = ImageDraw.Draw(panel)
    for i, (scene, yaw) in enumerate(cases):
        data = physics.primary(scene, yaw, (args.width, args.height))
        ref, sky = physics.ray_reference(data, args.samples, 6123 + i)
        view, direct = data[-2:]
        mask = data[5].reshape(args.height, args.width) >= 0
        row = {"scene": scene, "yaw": yaw, "scores": {}}
        panel.paste(render_image(ref), (0, i * (args.height + 16) + 16))
        draw.text((1, i * (args.height + 16)), f"{scene} {yaw} RT", fill="white")
        screen_cache = {}
        for j, (name, (grid, steps, strength)) in enumerate(profiles.items(), 1):
            t = time.perf_counter()
            mean, points = gather(view, direct, grid, steps, strength)
            local, openness = physics.raise_inputs(view, points, grid)
            pred = physics.predict(local, mean, openness, sky, *BASE)
            if name.startswith("ray_"):
                key = name.startswith("ray_cached")
                fresh = key not in screen_cache
                if fresh:
                    trace_start = time.perf_counter()
                    screen, confidence = trace_screen(view, cached_radiance(direct) if key else direct)
                    screen_cache[key] = (screen, confidence, time.perf_counter() - trace_start)
                screen, confidence, trace_seconds = screen_cache[key]
                share = int(name.removeprefix("ray_cached" if key else "ray_hybrid")) / 100
                pred = production_hybrid(local,mean,openness,sky,screen,confidence,share)
            elapsed = time.perf_counter() - t
            if name.startswith("ray_") and not fresh:
                elapsed += trace_seconds
            error = physics.error(ref, pred, mask)
            row["scores"][name] = {"error": error, "seconds_cpu": elapsed, "luma": float(np.mean((pred @ LUMA)[mask]))}
            panel.paste(render_image(pred), (j * args.width, i * (args.height + 16) + 16))
            draw.text((j * args.width + 1, i * (args.height + 16)), name, fill="white")
        reports.append(row)
        print(scene, yaw, {k: round(v["error"], 4) for k,v in row["scores"].items()}, flush=True)
    summary = {name: {"train": float(np.mean([r["scores"][name]["error"] for r in reports[:6]])), "holdout": float(np.mean([r["scores"][name]["error"] for r in reports[6:]])) if len(reports)>6 else None, "pair_count": int(np.prod(grid)), "depth_reads_upper": int(np.prod(grid))*steps + (80*45*24*20 if name.startswith("ray_") else 0)} for name,(grid,steps,_) in profiles.items()}
    print(json.dumps(summary, indent=2), flush=True)
    (out/"report.json").write_text(json.dumps({"resolution": [args.width,args.height], "samples_per_reference_pixel": args.samples, "suite": "high_resolution" if args.high_resolution else "quick" if args.quick else "standard", "profiles":summary,"cases":reports},indent=2)+"\n")
    panel.save(out/"comparison.png")


if __name__ == "__main__":
    main()
