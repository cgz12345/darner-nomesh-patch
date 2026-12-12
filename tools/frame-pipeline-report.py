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
        if "gather_cells" in rows[0]:
            out["median_gather_cells"]=statistics.median(r["gather_cells"] for r in measured)
        if "probe_count" in rows[0]:
            out["probe_count"]=int(rows[0]["probe_count"])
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
    p.add_argument("--width",type=int,default=256)
    p.add_argument("--height",type=int,default=144)
    p.add_argument("--require-improvement",action="store_true")
    p.add_argument("--preserve-quality",action="store_true")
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
        def load_raw(csv_path, suffix):
            path=Path(csv_path).with_suffix(suffix)
            a=np.fromfile(path,dtype="<f4")
            if a.size!=32*args.width*args.height*4 or not np.isfinite(a).all():
                raise ValueError(f"{path}: invalid raw frame sequence")
            return a.reshape(32,args.height,args.width,4)
        baseline_truth=load_raw(args.baseline,".truth.bin")
        candidate_truth=load_raw(args.candidate,".truth.bin")
        candidate_actual=load_raw(args.candidate,".actual.bin")
        diffuse_error=np.abs(candidate_truth[...,:3]-baseline_truth[...,:3])
        outside=baseline_truth[...,3]<.015
        spill=np.maximum(candidate_actual[...,3],0)[outside]
        result["quality"]={"diffuse_mae":float(diffuse_error.mean()),
                           "diffuse_p99_abs_error":float(np.quantile(diffuse_error,.99)),
                           "diffuse_p999_abs_error":float(np.quantile(diffuse_error,.999)),
                           "outside_highlight_red_p99":float(np.quantile(spill,.99))}
        if args.require_improvement and not (
            cand["offscreen_retention"]>.10 and cand["offscreen_red_rmse"]<baseline["offscreen_red_rmse"]
            and cand["visible_retention"]>.95 and result["quality"]["diffuse_p99_abs_error"]<.04
            and result["quality"]["outside_highlight_red_p99"]<.06):
            raise SystemExit("candidate failed lighting acceptance gate: "+json.dumps(result))
        if args.preserve_quality:
            quality=result["quality"]
            result["quality_pass"]=bool(quality["diffuse_p99_abs_error"]<.005 and quality["diffuse_p999_abs_error"]<.015
                and abs(cand["offscreen_retention"]-baseline["offscreen_retention"])<.015
                and cand["visible_retention"]>.95 and quality["outside_highlight_red_p99"]<.06)
    data=json.dumps(result,indent=2)
    print(data)
    if args.output:
        args.output.write_text(data+"\n",encoding="utf-8")


if __name__=="__main__":
    main()
