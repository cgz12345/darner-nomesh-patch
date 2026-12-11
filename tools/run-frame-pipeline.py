import argparse
import hashlib
import importlib.util
import json
import os
import statistics
import subprocess
from pathlib import Path

spec=importlib.util.spec_from_file_location("frame_report",Path(__file__).with_name("frame-pipeline-report.py"))
report=importlib.util.module_from_spec(spec)
spec.loader.exec_module(report)


def main():
    p=argparse.ArgumentParser()
    p.add_argument("--exe",type=Path,required=True)
    p.add_argument("--baseline",type=Path,required=True)
    p.add_argument("--candidate",type=Path,required=True)
    p.add_argument("--out",type=Path,required=True)
    p.add_argument("--adapter",default="warp")
    p.add_argument("--width",type=int,default=256)
    p.add_argument("--height",type=int,default=144)
    p.add_argument("--pairs",type=int,default=3)
    p.add_argument("--coherent",action="store_true")
    p.add_argument("--world",action="store_true")
    p.add_argument("--probes",type=int,choices=(80,64,48),default=80)
    p.add_argument("--fast-resolve",action="store_true")
    p.add_argument("--ao-taps",type=int,choices=(12,8,6),default=12)
    p.add_argument("--complex",action="store_true")
    args=p.parse_args()
    if args.pairs<2 or args.width<64 or args.height<36 or args.width%2 or args.height%2:
        p.error("at least two pairs and even resolution required")
    if args.adapter!="warp" and not (args.adapter.startswith("hardware:") and args.adapter[9:].isdigit()):
        p.error("adapter must be warp or hardware:<DXGI adapter index>")
    out=args.out.resolve()
    out.mkdir(parents=True,exist_ok=False)
    runs=[]
    env=os.environ.copy()
    for key in ("LARP_FIXTURE_WORLD","LARP_FIXTURE_COHERENT","LARP_FIXTURE_PROBES","LARP_FIXTURE_FAST_RESOLVE","LARP_FIXTURE_COMPLEX","LARP_FIXTURE_AO_TAPS"):
        env.pop(key,None)
    env["LARP_FIXTURE_METRICS_ONLY"]="1"
    if args.complex:env["LARP_FIXTURE_COMPLEX"]="1"
    for i in range(args.pairs):
        order=("A","B") if i%2==0 else ("B","A")
        pair={}
        for variant in order:
            use=env.copy()
            if variant=="B":
                if args.world:use["LARP_FIXTURE_WORLD"]="1"
                if args.coherent:use["LARP_FIXTURE_COHERENT"]="1"
                if args.probes!=80:use["LARP_FIXTURE_PROBES"]=str(args.probes)
                if args.ao_taps!=12:use["LARP_FIXTURE_AO_TAPS"]=str(args.ao_taps)
                if args.fast_resolve:use["LARP_FIXTURE_FAST_RESOLVE"]="1"
            source=(args.baseline if variant=="A" else args.candidate).resolve()
            prefix=out/f"{variant}{i+1}"
            subprocess.run([str(args.exe.resolve()),"--frame",str(source),str(prefix),str(args.width),str(args.height),args.adapter],env=use,check=True)
            pair[variant]=report.summarize(report.read(prefix.with_suffix(".csv")))
        pair["gpu_change_pct"]=100*(pair["B"]["gpu_ms"]["mean"]/pair["A"]["gpu_ms"]["mean"]-1)
        pair["offscreen_retention_delta"]=pair["B"]["offscreen_retention"]-pair["A"]["offscreen_retention"]
        runs.append(pair)
    result={"adapter":args.adapter,"resolution":[args.width,args.height],"pairs":runs,"candidate_probes":args.probes,"ao_taps":args.ao_taps,"fast_resolve":args.fast_resolve,"complex":args.complex,
            "sha256":{k:hashlib.sha256(v.read_bytes()).hexdigest() for k,v in (("exe",args.exe),("baseline",args.baseline),("candidate",args.candidate))},
            "median_gpu_change_pct":statistics.median(r["gpu_change_pct"] for r in runs),
            "median_offscreen_retention_delta":statistics.median(r["offscreen_retention_delta"] for r in runs)}
    (out/"suite.json").write_text(json.dumps(result,indent=2)+"\n",encoding="utf-8")
    print(json.dumps({k:v for k,v in result.items() if k!="pairs"},indent=2))


if __name__=="__main__":
    main()
