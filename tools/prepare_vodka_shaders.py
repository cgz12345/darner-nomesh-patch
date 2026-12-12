from pathlib import Path
import re
import shutil

NO_RAY = {
    "07c93bfb77fecebb", "002e93a6cc2aa355", "0e64f14fae060d04",
    "96ccb14ef981fd85", "dbdbf36298727135", "f22a76fcb967ee59",
    "b58eb3ca6ee46427", "f607780aa8e502d0",
}
SHADOW_TRACE = NO_RAY - {"f22a76fcb967ee59", "b58eb3ca6ee46427", "f607780aa8e502d0"}


def prepare(destination, reference):
    source = destination / "shaders" / "replace"
    variants = destination / "shaders" / "nomesh-variants"
    layout = {999999: 2097151, 606782: 1703934, 606783: 1703935}
    literal = re.compile(r"\b(999999|606782|606783)(u?)\b")
    files = sorted(source.glob("*"))
    includes = {p.name: p.read_text(encoding="utf-8") for p in files if p.suffix in (".hlsli", ".h")}
    shader = {p.name: p.read_text(encoding="utf-8") for p in files if p.suffix == ".hlsl"}
    missing = NO_RAY - {n.split(".")[0] for n in shader}
    if missing:
        raise ValueError(f"Missing no-ray sources: {missing}")
    def wide(text):
        text = literal.sub(lambda m: str(layout[int(m[1])]) + m[2], text)
        return re.sub(r"(#define LARP_VIEW_HEAP_SIZE\s+)1000000u", r"\g<1>2097152u", text)
    def clean_trace(text):
        marker = "ShadowRaysHit shadow_rays_trace_at("
        assert text.count(marker) == 1
        return text.replace(marker, "#ifdef LARP_NO_RAY_TRACING\n#define shadow_rays_trace(scene, origin, tmin, direction, tmax, p, s0) shadow_rays_miss(tmax)\n#define shadow_rays_trace_at(scene, origin, tmin, direction, tmax, p, s0, kind, bound) shadow_rays_miss(tmax)\n#else\n" + marker) + "\n#endif\n"
    def clean_shader(name, text):
        key = name.split(".")[0]
        if key in SHADOW_TRACE:
            text, n = re.subn(r"(?m)^(\s*)RaytracingAccelerationStructure ([^;]+;[^\n]*)$", r"\g<1>#ifndef LARP_NO_RAY_TRACING\n\g<1>RaytracingAccelerationStructure \2\n\g<1>#endif", text)
            if n < 1:
                raise ValueError(name)
        else:
            text, n = re.subn(r"uniform RaytracingAccelerationStructure (\w+)\s*:\s*register\((t\d+),\s*space1\);", r"LARP_RAY_SCENE(\1, \2);", text)
            if n < 1:
                raise ValueError(name)
            text = re.sub(r"RayQuery<([^>]+)>", r"LARP_RAY_QUERY(\1)", text)
            text = '#include "no_ray_query.hlsli"\n' + text
        return text
    for label, is_wide, is_no_ray in [("heap-2097152", True, False), ("no-ray", False, True), ("no-ray/heap-2097152", True, True)]:
        out = variants / label
        out.mkdir(parents=True, exist_ok=True)
        for name, text in includes.items():
            if is_no_ray and name == "trace_shadow_rays.hlsli":
                text = clean_trace(text)
            (out / name).write_text(wide(text) if is_wide else text, encoding="utf-8")
        if is_no_ray:
            shutil.copy2(reference / "no_ray_query.hlsli", out / "no_ray_query.hlsli")
        for name, text in shader.items():
            if is_no_ray and name.split(".")[0] not in NO_RAY:
                continue
            if is_no_ray:
                text = clean_shader(name, text)
            (out / name).write_text(wide(text) if is_wide else text, encoding="utf-8")
    print(f"Prepared {len(shader)} wide and {len(NO_RAY)} no-ray shaders for each heap layout")
