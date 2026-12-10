import pathlib
import struct
import subprocess
import sys
import tempfile

hashes = ("07c93bfb77fecebb", "002e93a6cc2aa355", "0e64f14fae060d04", "96ccb14ef981fd85", "dbdbf36298727135", "f22a76fcb967ee59", "b58eb3ca6ee46427", "f607780aa8e502d0")
sources = pathlib.Path(__file__).resolve().parents[2] / "larp" / "shaders" / "replace"
dxc = sys.argv[1]

def features(data):
    count = struct.unpack_from("<I", data, 28)[0]
    for offset in struct.unpack_from(f"<{count}I", data, 32):
        if data[offset:offset + 4] == b"SFI0":
            return struct.unpack_from("<Q", data, offset + 8)[0]
    raise AssertionError("missing SFI0")

def compile_shader(shader, output, flags):
    subprocess.run([dxc, "-nologo", "-T", "cs_6_6", "-E", "main", "-HV", "2021", "-O3",
                    "-Qstrip_reflect", "-Qstrip_debug", *flags, str(shader), "-Fo", str(output)], check=True)
    return features(output.read_bytes()), subprocess.check_output([dxc, "-dumpbin", str(output)], text=True)

with tempfile.TemporaryDirectory() as directory:
    for shader_hash in hashes:
        shader = sources / f"{shader_hash}.compute.hlsl"
        for heap in (1000000, 2097152):
            flags = [f"-DLARP_VIEW_HEAP_SIZE={heap}u"]
            normal, normal_ir = compile_shader(shader, pathlib.Path(directory) / "normal.dxil", flags)
            fallback, fallback_ir = compile_shader(shader, pathlib.Path(directory) / "fallback.dxil", flags + ["-DLARP_NO_RAY_TRACING=1"])
            assert normal & 0x100000 and "dx.op.rayQuery" in normal_ir
            assert not fallback & 0x100000 and "dx.op.rayQuery" not in fallback_ir
            ops = ("dx.op.textureStore", "dx.op.rawBufferStore", "dx.op.bufferStore")
            assert sum(fallback_ir.count(op) for op in ops) > 0
            for op in ops:
                assert normal_ir.count(op) == fallback_ir.count(op), (shader_hash, heap, op)
            print(f"{shader_hash} heap={heap}: no DXR, output writes preserved")
