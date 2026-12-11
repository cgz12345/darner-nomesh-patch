import argparse
import json
from pathlib import Path

import numpy as np
from PIL import Image, ImageDraw

LUMA = np.array([.2126, .7152, .0722])


def linear(rgb):
    return np.where(rgb <= .04045, rgb / 12.92, ((rgb+.055)/1.055)**2.4)


def sample(image, polygon):
    if len(polygon)<3 or any(len(p)!=2 or not all(isinstance(v,int) for v in p) for p in polygon):
        raise ValueError("ROI must contain at least three integer pixel coordinates")
    w,h=image.size
    if any(not (0<=x<w and 0<=y<h) for x,y in polygon):
        raise ValueError("ROI outside image")
    mask=Image.new("1",image.size)
    ImageDraw.Draw(mask).polygon([tuple(p) for p in polygon],fill=1)
    rgb=np.asarray(image.convert("RGB"),dtype=np.float64)[np.asarray(mask)]/255
    if len(rgb)<16:
        raise ValueError("ROI has fewer than 16 pixels")
    lin=linear(rgb)
    lum=lin@LUMA
    return {"count":len(rgb),"rgb":lin.mean(axis=0).tolist(),"luma":float(lum.mean()),
            "p95_luma":float(np.quantile(lum,.95)),
            "clipped_fraction":float(np.mean(np.max(rgb,axis=1)>=.99)),
            "blue_white_fraction":float(np.mean((rgb[:,2]>.8)&(rgb[:,0]>.7)&(rgb[:,1]>.7)))}


def report(manifest, root):
    if manifest.get("frame_generation")!="off":
        raise ValueError("capture must have frame generation disabled")
    signal=manifest.get("signal")
    axes={"red":np.array([1.,-.5,-.5]),"green":np.array([-.5,1.,-.5]),"blue":np.array([-.5,-.5,1.])}
    if signal not in axes:
        raise ValueError("signal must be red, green or blue")
    frames=[]
    prior=-1
    for f in manifest["frames"]:
        t=f["time_s"]
        if not isinstance(t,(int,float)) or not np.isfinite(t) or t<=prior:
            raise ValueError("nonmonotonic capture time")
        prior=t
        if f["visibility"] not in ("on","off","return"):
            raise ValueError("unknown visibility state")
        with Image.open(root/f["image"]) as image:
            target=sample(image,f["target_polygon"])
            control=sample(image,f["control_polygon"])
        if control["luma"]<=1e-4:
            raise ValueError("exposure control ROI is black")
        contrast=float((np.array(target["rgb"])-np.array(control["rgb"]))@axes[signal])
        frames.append({"time_s":t,"visibility":f["visibility"],"target":target,"control":control,
                       "normalized_signal":contrast/control["luma"],
                       "normalized_luma":target["luma"]/control["luma"]})
    groups={key:[r for r in frames if r["visibility"]==key] for key in ("on","off","return")}
    if any(len(g)<2 for g in groups.values()):
        raise ValueError("at least two samples per on/off/return phase required")
    mean=lambda rows,key:float(np.mean([r[key] for r in rows]))
    ref=mean(groups["on"],"normalized_signal")
    if ref<=.02:
        raise ValueError("visible signal too weak or ROI mismatch")
    values={key:{"signal_retention":mean(rows,"normalized_signal")/ref,
                 "normalized_luma":mean(rows,"normalized_luma"),
                 "clipped_fraction":float(np.mean([r["target"]["clipped_fraction"] for r in rows])),
                 "blue_white_fraction":float(np.mean([r["target"]["blue_white_fraction"] for r in rows]))}
            for key,rows in groups.items()}
    return {"scene":manifest["scene"],"signal":signal,"phases":values,"frames":frames}


def main():
    p=argparse.ArgumentParser()
    p.add_argument("manifest",type=Path)
    p.add_argument("--out",type=Path,required=True)
    args=p.parse_args()
    data=report(json.loads(args.manifest.read_text(encoding="utf-8-sig")),args.manifest.parent)
    args.out.write_text(json.dumps(data,indent=2)+"\n",encoding="utf-8")
    print(json.dumps(data["phases"],indent=2))


if __name__=="__main__":
    main()
