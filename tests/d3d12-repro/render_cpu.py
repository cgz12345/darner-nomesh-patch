import math
import re
import struct
import sys
from pathlib import Path


def f32(x):
    return struct.unpack("<f", struct.pack("<f", x))[0]


def execute(ir, buffer, vertex_id, reads=None):
    blocks = {"0": []}
    current = blocks["0"]
    for raw in ir.splitlines():
        label = re.match(r"; <label>:(\d+)", raw)
        if label:
            current = blocks.setdefault(label[1], [])
        elif raw.startswith("  "):
            current.append(raw.strip().split("  ;", 1)[0])
    values, output = {}, {}
    def val(s):
        s = s.strip().split()[-1]
        if s.startswith("%"):
            return values[s]
        if s == "undef":
            return None
        return float(s) if "." in s else int(s)
    block = "0"
    for _ in range(16):
        for line in blocks[block]:
            if line == "ret void":
                return output
            if line.startswith("br i1 "):
                m = re.fullmatch(r"br i1 (%\d+), label %(\d+), label %(\d+)", line)
                block = m[2] if val(m[1]) else m[3]
                break
            dest, expr = line.split(" = ", 1) if " = " in line else (None, line)
            if "@dx.op." in expr:
                op, args = re.search(r"@dx\.op\.([^\(]+)\((.*)\)", expr).groups()
                if op in ("createHandleFromBinding", "annotateHandle"):
                    result = 0
                else:
                    args = [val(a) for a in args.split(", ")]
                    if op == "loadInput.i32":
                        result = vertex_id
                    elif op == "binary.i32" and args[0] == 40:
                        result = min(args[1], args[2])
                    elif op.startswith("rawBufferLoad."):
                        _, _, offset, _, mask, alignment = args
                        assert offset % alignment == 0
                        if reads is not None:
                            reads.append((offset, mask))
                        fmt = "<f" if op.endswith("f32") else "<I"
                        result = [struct.unpack_from(fmt, buffer, offset + i * 4)[0] if mask & (1 << i) else None for i in range(4)]
                    elif op.startswith("storeOutput."):
                        _, sig, row, col, value = args
                        assert row == 0
                        output[sig, col] = value
                        continue
                    else:
                        raise ValueError(op)
            elif expr.startswith("select "):
                match = re.fullmatch(r"select i1 (.+), i32 (.+), i32 (.+)", expr)
                if not match:
                    raise ValueError(expr)
                result = val(match[2]) if val(match[1]) else val(match[3])
            elif expr.startswith("extractvalue"):
                aggregate, index = re.search(r"(%\d+), (\d+)$", expr).groups()
                result = val(aggregate)[int(index)]
            else:
                m = re.fullmatch(r"(icmp \w+|\w+) i(?:32|1) (.+), (.+)", expr)
                if not m:
                    raise ValueError(expr)
                op, a, b = m.groups()
                a, b = val(a), val(b)
                if op == "icmp slt":
                    result = (a if a < 2**31 else a - 2**32) < b
                elif op == "icmp uge":
                    result = a >= b
                elif op == "icmp eq":
                    result = a == b
                else:
                    result = {"udiv": lambda: a // b, "urem": lambda: a % b, "mul": lambda: a * b, "shl": lambda: a << b, "lshr": lambda: a >> b, "add": lambda: a + b, "and": lambda: a & b, "or": lambda: a | b}[op]() & 0xffffffff
            values[dest] = result
        else:
            raise ValueError("unterminated block")
    raise ValueError("too many branches")


def fixture(frame):
    packed = bytearray()
    reference = []
    for group in range(2):
        packed += struct.pack("<II", (1 << 10) | (2 << 20), 0x80000000 if group == 0 else 511)
        for corner in range(3):
            w = (1.0, 2.0, 0.5)[corner]
            x = f32(f32(f32((-0.8, -0.1, -0.45)[corner]) + f32(group * f32(0.8))) + frame * 0.125)
            y = f32((-0.7, -0.6, 0.7)[corner])
            z = f32(f32(0.2) + f32(group * f32(0.4)))
            p = (f32(x*w), f32(y*w), f32(z*w), w)
            c = tuple(float(corner == i) for i in range(3))
            uv = corner * 0.25
            packed += struct.pack("<8f", *p, *c, uv)
            reference.append((p, c, uv, group+1))
        packed += struct.pack("<II", group+1, 99)
        reference.extend([((-2., -2., -2., 1.), (0., 0., 0.), 0., 0)] * 3)
    return packed, reference


def decode(output):
    return (tuple(output[0, i] for i in range(4)), tuple(output[1, i] for i in range(3)), output[2, 0], output[3, 0])


def raster(vertices):
    pixels = [(0., 0., 0., 0.)] * 4096
    for start in range(0, len(vertices), 3):
        tri = vertices[start:start+3]
        pos = [v[0] for v in tri]
        xy = [(p[0]/p[3], p[1]/p[3]) for p in pos]
        (x0,y0), (x1,y1), (x2,y2) = xy
        denom = (y1-y2)*(x0-x2)+(x2-x1)*(y0-y2)
        if abs(denom) < 1e-12:
            continue
        for row in range(64):
            py = 1-(row+0.5)/32
            for col in range(64):
                px = (col+0.5)/32-1
                a = ((y1-y2)*(px-x2)+(x2-x1)*(py-y2))/denom
                b = ((y2-y0)*(px-x2)+(x0-x2)*(py-y2))/denom
                weights = (a,b,1-a-b)
                if min(weights) < 0:
                    continue
                perspective = [weights[i]/pos[i][3] for i in range(3)]
                normal = sum(perspective)
                color = [sum(perspective[i]*tri[i][1][c] for i in range(3))/normal for c in range(2)]
                uv = sum(weights[i]*tri[i][2] for i in range(3))
                z = sum(weights[i]*pos[i][2]/pos[i][3] for i in range(3))
                pixels[row*64+col] = (*color, uv, tri[0][3]*0.25+z*0.25)
    return pixels


def main():
    dump = Path(sys.argv[1]).read_text()
    ir = re.search(r"define void @main\(\) \{(.*?)\n\}", dump, re.S)[1]
    for semantic, mode in [("SV_Position", "noperspective"), ("COLOR", "linear"), ("TEXCOORD", "noperspective"), ("MATERIAL", "nointerpolation")]:
        assert re.search(r"^; " + semantic + r"\s+0\s+" + mode + r"\s*$", dump, re.M), semantic
    guarded = "--amd" in sys.argv[2:]
    for frame in range(3 + int(guarded)):
        packed, reference = fixture(frame)
        if frame == 3:
            struct.pack_into("<I", packed, 8 + 32, 0x7fc00000)
            struct.pack_into("<I", packed, 112 + 8 + 64 + 12, 0x7f800000)
            bad_vertex = ((-2., -2., -2., 1.), (0., 0., 0.), 0., 0)
            reference = [bad_vertex] * 12
        reads = [[] for _ in range(12)]
        actual = [decode(execute(ir, packed, i, reads[i])) for i in range(12)]
        if guarded:
            for i in (3, 4, 5, 9, 10, 11):
                assert len(reads[i]) == 1, (i, reads[i])
        assert actual == reference, (frame, actual, reference)
        if frame < 3:
            for i in (0, 1, 2, 6, 7, 8):
                group, corner = i // 6, i % 3
                offset = group * 112 + 8 + corner * 32 + 16
                assert (offset, 15) in reads[i], (i, reads[i])
                assert len(reads[i]) == (7 if guarded else 4), (i, reads[i])
        a, b = raster(actual), raster(reference)
        lit = sum(p[3] > 0 for p in b)
        bad = sum(any(not math.isfinite(v) or abs(v-w)>0.0002 for v,w in zip(p,q)) for p,q in zip(a,b))
        print(f"CPU DXIL frame {frame}: {lit} covered, {bad} mismatches / 4096")
        assert (lit == 0 if frame == 3 else lit >= 100) and bad == 0


if __name__ == "__main__":
    main()
