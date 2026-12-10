import argparse
import math
import struct
from pathlib import Path

W, H = 256, 192
FRAMES = 16

def quad(a, b, c, d, material):
    return [(a, b, c, material), (a, c, d, material)]

def geometry():
    out = []
    out += quad((-4,-1.6,2.8),(4,-1.6,2.8),(4,-1.6,12),(-4,-1.6,12),1)
    out += quad((-4,-1.6,12),(4,-1.6,12),(4,3,12),(-4,3,12),2)
    out += quad((-4,-1.6,2.8),(-4,-1.6,12),(-4,3,12),(-4,3,2.8),3)
    out += quad((4,-1.6,12),(4,-1.6,2.8),(4,3,2.8),(4,3,12),4)
    out += quad((-4,3,2.8),(-4,3,12),(4,3,12),(4,3,2.8),5)
    a,b,c,d = -1.25,0.65,5.9,7.8
    lo,hi = -1.6,0.35
    out += quad((a,lo,c),(b,lo,c),(b,hi,c),(a,hi,c),6)
    out += quad((a,hi,c),(b,hi,c),(b,hi,d),(a,hi,d),7)
    out += quad((a,lo,d),(a,lo,c),(a,hi,c),(a,hi,d),8)
    out += quad((b,lo,c),(b,lo,d),(b,hi,d),(b,hi,c),9)
    out += quad((0.8,0.3,11.98),(2.85,0.3,11.98),(2.85,1.75,11.98),(0.8,1.75,11.98),10)
    return out

def project(p, frame):
    cx = 0.85 * math.sin(frame * 0.38)
    cy = 0.25 + 0.12 * math.cos(frame * 0.44)
    yaw = -0.10 * math.sin(frame * 0.38)
    xx, yy, zz = p[0]-cx, p[1]-cy, p[2]
    x = math.cos(yaw)*xx - math.sin(yaw)*zz
    z = math.sin(yaw)*xx + math.cos(yaw)*zz
    return (x * 1.25, yy * (1.25*W/H), (z-0.2)*30/29.8, z)

def fixture(frame):
    packed, ref = bytearray(), bytearray()
    for a,b,c,mat in geometry():
        packed += struct.pack("<II", (1<<10)|(2<<20), 0x80000000)
        for i,p in enumerate((a,b,c)):
            v = (*project(p,frame), *p, i * 0.5)
            packed += struct.pack("<8f", *v)
            ref += struct.pack("<8fI", *v, mat)
        packed += struct.pack("<II", mat, 0)
        ref += struct.pack("<8fI", -2,-2,-2,1,0,0,0,0,0)*3
    return packed, ref

def texture():
    data = bytearray()
    for y in range(16):
        for x in range(16):
            value = 91 if x == 0 or y == 0 else 176 + ((x*11+y*7)%32)
            if ((x//4)^(y//4))&1:
                value = value*4//5
            data += struct.pack("<BBBB", value, min(255,value+10), min(255,value+18),255)
    return data

def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)
    (args.out/"texture.bin").write_bytes(texture())
    for frame in range(FRAMES):
        packed, ref = fixture(frame)
        (args.out/f"packed-{frame:02}.bin").write_bytes(packed)
        (args.out/f"ref-{frame:02}.bin").write_bytes(ref)
    print(f"{FRAMES} frames, {len(geometry())} triangles, {W}x{H}, packed/ref streams generated")

if __name__ == "__main__":
    main()
