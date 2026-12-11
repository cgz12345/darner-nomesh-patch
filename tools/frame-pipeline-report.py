import argparse
import csv
import json
import math
import statistics
from pathlib import Path

import numpy as np

PHASES = ("scene_ms", "keep_ms", "gather_ms", "raise_ms", "miss_ms", "composite_ms")


def geometry(width=256, height=144):
    x, y = np.meshgrid((np.arange(width)+.5)/width*2-1, (np.arange(height)+.5)/height*2-1)
    camera = np.array([0., 1.5, 0.])
    lamp = np.array([3., .8, 5.])
    yaw = np.radians(20)
    right = np.array([np.cos(yaw), 0, -np.sin(yaw)])
    for i in range(32):
        angle = -10 if i < 8 else -10-(i-7)*2.8 if i < 20 else -43.6+(i-19)*2.8
        pitch = np.radians(angle)
        forward = np.array([np.sin(yaw)*np.cos(pitch), np.sin(pitch), np.cos(yaw)*np.cos(pitch)])
        up = np.array([-np.sin(yaw)*np.sin(pitch), np.cos(pitch), -np.cos(yaw)*np.sin(pitch)])
        ray = forward + x[...,None]*.45*width/height*right - y[...,None]*.45*up
        floor_t = np.where(ray[...,1]<-.001, -camera[1]/np.minimum(ray[...,1],-.001), 1000)
        wall_t = np.where(ray[...,2]>.001, 8/np.maximum(ray[...,2],.001), 1000)
        lamp_t = np.where(ray[...,2]>.001, 5/np.maximum(ray[...,2],.001), 1000)
        lamp_p = camera+ray*lamp_t[...,None]
        source = (np.linalg.norm(lamp_p[...,:2]-lamp[:2],axis=-1)<.32)&(lamp_t<np.minimum(floor_t,wall_t))
        on_floor = (floor_t<wall_t)&~source
        z = np.where(source,lamp_t,np.minimum(floor_t,wall_t))
        p = camera+ray*z[...,None]
        view = ray/np.linalg.norm(ray,axis=-1,keepdims=True)
        reflected = view*np.array([1,-1,1])
        delta = lamp-p
        direction = delta/np.maximum(np.linalg.norm(delta,axis=-1,keepdims=True),1e-8)
        strength = np.clip(np.sum(direction*reflected,axis=-1),0,1)**80*.4*on_floor
        ideal = strength*(3-.08)
        region = ideal>.03
        delta = lamp-camera
        zc = delta@forward
        visible = zc>0 and max(abs(delta@right/(zc*.45*width/height)),abs(delta@up/(zc*.45)))<1
        if not region.any():
            raise ValueError(f"frame {i}: reference reflection absent")
        yield i, angle, bool(visible), ideal, region


def cpu_reference():
    result = []
    for i, angle, visible, ideal, region in geometry():
        actual = ideal if visible else np.zeros_like(ideal)
        result.append({"frame": i, "pitch": angle, "source_visible": int(visible),
                       "ideal_red": float(ideal[region].mean()), "actual_red": float(actual[region].mean()),
                       "red_rmse": float(np.sqrt(np.mean((actual[region]-ideal[region])**2)))})
    return result


def summarize(rows, timed=True):
    if len(rows)!=32 or [int(r["frame"]) for r in rows]!=list(range(32)):
        raise ValueError("incomplete deterministic frame sequence")
    if any(not math.isfinite(float(v)) for r in rows for v in r.values()):
        raise ValueError("nonfinite fixture values")
    on = [r for r in rows if int(r["source_visible"])]
    off = [r for r in rows if not int(r["source_visible"])]
    if len(on)<4 or len(off)<4 or not all(r["ideal_red"]>.03 for r in rows):
        raise ValueError("fixture did not exercise both source visibility states")
    ratio = lambda group: float(sum(r["actual_red"] for r in group)/sum(r["ideal_red"] for r in group))
    out = {"visible_frames":len(on), "offscreen_frames":len(off), "visible_retention":ratio(on),
           "offscreen_retention":ratio(off), "offscreen_red_rmse":statistics.mean(r["red_rmse"] for r in off)}
    if timed:
        for r in rows:
            if min(r["wall_ms"],r["gpu_ms"])<=0 or any(r[p]<0 for p in PHASES):
                raise ValueError("invalid frame times")
            if abs(sum(r[p] for p in PHASES)-r["gpu_ms"])>max(.05,.002*r["gpu_ms"]):
                raise ValueError("inconsistent GPU phase durations")
        measured=rows[4:]
        for key in ("wall_ms","gpu_ms"):
            values=[r[key] for r in measured]
            out[key]={"mean":statistics.mean(values),"p99":float(np.quantile(values,.99)),"fps_equivalent":1000/statistics.mean(values)}
        out["median_phase_ms"]={p:statistics.median(r[p] for r in measured) for p in PHASES}
        out["mean_rgb_rmse"]=statistics.mean(r["rgb_rmse"] for r in rows)
    return out


def read(path):
    with open(path,newline="",encoding="utf-8-sig") as f:
        return [{k:float(v) for k,v in r.items()} for r in csv.DictReader(f)]


def main():
    p=argparse.ArgumentParser()
    p.add_argument("--baseline")
    p.add_argument("--candidate")
    p.add_argument("--assert-reproduction",action="store_true")
    p.add_argument("--output",type=Path)
    args=p.parse_args()
    baseline=summarize(read(args.baseline)) if args.baseline else summarize(cpu_reference(),False)
    result={"baseline":baseline,"kind":"D3D12 fixture" if args.baseline else "CPU geometry/reference model (no FPS)"}
    if args.assert_reproduction and not (baseline["visible_retention"]>.95 and baseline["offscreen_retention"]<.2):
        raise SystemExit("baseline did not reproduce screen-dependent reflection loss")
    if args.candidate:
        cand=summarize(read(args.candidate))
        result["candidate"]=cand
        result["delta"]={"offscreen_retention":cand["offscreen_retention"]-baseline["offscreen_retention"],
                         "offscreen_red_rmse":cand["offscreen_red_rmse"]-baseline["offscreen_red_rmse"],
                         "gpu_ms_percent":100*(cand["gpu_ms"]["mean"]/baseline["gpu_ms"]["mean"]-1)}
    data=json.dumps(result,indent=2)
    print(data)
    if args.output:
        args.output.write_text(data+"\n",encoding="utf-8")


if __name__=="__main__":
    main()
