import argparse
import re
import struct
from pathlib import Path

import numpy as np
from PIL import Image
from render_cpu import execute, decode
from room_scene import W, H, FRAMES, fixture, texture

def reference(raw):
    out = []
    for i in range(0, len(raw), 36):
        v = struct.unpack_from("<8fI", raw, i)
        out.append((v[:4], v[4:7], v[7], v[8]))
    return out

def raster(vertices, frame):
    px, py = np.meshgrid((np.arange(W)+0.5)*2/W-1, 1-(np.arange(H)+0.5)*2/H)
    depth = np.ones((H,W))
    position = np.zeros((H,W,3))
    material = np.zeros((H,W), dtype=np.int32)
    uv = np.zeros((H,W))
    for i in range(0,len(vertices),3):
        tri = vertices[i:i+3]
        if tri[0][3] == 0 or all(v[0] == (-2,-2,-2,1) for v in tri):
            continue
        pos = np.array([v[0] for v in tri])
        ndc = pos[:,:3]/pos[:,3,None]
        x0,y0 = ndc[0,:2]
        x1,y1 = ndc[1,:2]
        x2,y2 = ndc[2,:2]
        denom = (y1-y2)*(x0-x2)+(x2-x1)*(y0-y2)
        if abs(denom) < 1e-12:
            continue
        a = ((y1-y2)*(px-x2)+(x2-x1)*(py-y2))/denom
        b = ((y2-y0)*(px-x2)+(x0-x2)*(py-y2))/denom
        weights = np.stack((a,b,1-a-b), axis=-1)
        z = weights@ndc[:,2]
        mask = (weights.min(axis=-1)>=-1e-10)&(z>=0)&(z<depth)
        persp = weights[mask]/pos[:,3]
        persp /= persp.sum(axis=-1,keepdims=True)
        position[mask] = persp@np.array([v[1] for v in tri])
        uv[mask] = weights[mask]@np.array([v[2] for v in tri])
        depth[mask], material[mask] = z[mask], tri[0][3]
    normal_table = np.array([(0,0,0),(0,1,0),(0,0,-1),(1,0,0),(-1,0,0),(0,-1,0),(0,0,-1),(0,1,0),(1,0,0),(-1,0,0),(0,0,-1)])
    normal = normal_table[material]
    p = position
    tex_uv = np.stack((p[...,0],p[...,1]),axis=-1)
    horiz = np.isin(material,[1,5,7])
    side = np.isin(material,[3,4,8,9])
    tex_uv[horiz] = p[horiz][:,[0,2]]
    tex_uv[side] = p[side][:,[2,1]]
    tex_idx = np.minimum((np.mod(tex_uv*.75,1)*16).astype(int),15)
    tex = np.frombuffer(texture(),dtype=np.uint8).reshape(16,16,4)
    base = tex[tex_idx[...,1],tex_idx[...,0],:3].astype(float)/255
    tint = np.ones_like(base)*[.74,.79,.85]
    tint[material==1] = [.95,.86,.72]
    tint[np.isin(material,[6,7,8,9])] = [.52,.78,.91]
    delta = np.array([2.4-(frame%5)*.95,2.5,5+(frame%3)*.85])-p
    ndotl = np.maximum((normal*delta).sum(axis=-1)/np.maximum(np.linalg.norm(delta,axis=-1),1e-9),0)
    safe = np.where(np.abs(delta)<1e-5,1e-5,delta)
    a = (np.array([-1.25,-1.6,5.9])-p-normal*.005)/safe
    b = (np.array([.65,.35,7.8])-p-normal*.005)/safe
    lo,hi = np.minimum(a,b),np.maximum(a,b)
    shadow = (lo.max(axis=-1)<np.minimum(hi.min(axis=-1),.999))&(hi.min(axis=-1)>.001)&(material<6)&(material>0)
    visible = np.where(shadow,.10,1)
    lighting = .13 + visible*ndotl*10/((delta*delta).sum(axis=-1)+5)
    rgb = np.clip(base*tint*lighting[...,None]*(.99+.01*uv[...,None]),0,1)
    screen = material==10
    grid = np.mod((p[screen][:,:2]-[.8,.3])*[4,6],1)
    bright = np.where((grid[:,0]>.13)&(grid[:,1]>.12),1,.2)
    rgb[screen]=bright[:,None]*[.08,.65,.89]
    rgb[material==0]=0
    return rgb,material,shadow

def main():
    parser=argparse.ArgumentParser()
    parser.add_argument("ir",type=Path)
    parser.add_argument("output",type=Path)
    args=parser.parse_args()
    args.output.mkdir(parents=True,exist_ok=True)
    ir=re.search(r"define void @main\(\) \{(.*?)\n\}",args.ir.read_text(),re.S)[1]
    previous=None
    changes=0
    for frame in range(FRAMES):
        packed, raw=fixture(frame)
        ref=reference(raw)
        actual=[decode(execute(ir,packed,i)) for i in range(len(ref))]
        assert all(a==b or (a[0]==b[0]==(-2,-2,-2,1)) for a,b in zip(actual,ref))
        a,mat,shadow=raster(actual,frame)
        b,_,_=raster(ref,frame)
        mismatch=np.count_nonzero(np.max(np.abs(a-b),axis=-1)>0.0002)
        coverage=np.count_nonzero(mat)
        changed=0 if previous is None else np.count_nonzero(np.max(np.abs(a-previous),axis=-1)>.01)
        changes+=changed>W*H/50
        print(f"frame {frame:02}: {coverage} visible, {shadow.sum()} shadowed, {changed} changed, {mismatch} mismatched / {W*H}")
        assert mismatch==0 and coverage>W*H/2 and np.count_nonzero(mat==10)>0
        previous=a
        Image.fromarray(np.round(np.power(a,1/2.2)*255).astype(np.uint8)).save(args.output/f"room-{frame:02}.png")
    assert changes>=12

if __name__=="__main__":
    main()
