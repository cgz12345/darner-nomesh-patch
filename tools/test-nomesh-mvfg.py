import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1] / "larp/crates/larp-gpu/src"


class MotionGridTests(unittest.TestCase):
    def test_shader_constant_abi(self):
        rust = (ROOT / "mvfg.rs").read_text()
        hlsl = (ROOT / "mvfg.hlsl").read_text()
        rs = re.search(r"struct Constants \{(.*?)\n\}", rust, re.S)[1]
        hs = re.search(r"cbuffer Constants[^\{]*\{(.*?)\};", hlsl, re.S)[1]
        hs = re.sub(r"//[^\n]*", "", hs)
        rust_fields = re.findall(r"(\w+):\s*(\[?(?:u32|f32)(?:;\s*2\])?),", rs)
        shader_fields = re.findall(r"(uint2?|float2?)\s+(\w+)\s*;", hs)
        def norm(name):
            return {"nearp": "near", "farp": "far", "pad0": "pad"}.get(name, name.replace("_", "").lower())
        rust_layout = [(norm(name), "float" if "f32" in typ else "uint", 2 if "[" in typ else 1)
                       for name, typ in rust_fields]
        shader_layout = [(norm(name), typ.rstrip("2"), 2 if typ.endswith("2") else 1)
                         for typ, name in shader_fields]
        self.assertEqual(rust_layout, shader_layout)
        n = int(re.search(r"const CONSTANTS: u32 = (\d+);", rust)[1])
        self.assertEqual(sum(width for _, _, width in rust_layout), n)
        offset = 0
        for _, _, width in shader_layout:
            self.assertLessEqual(offset % 4 + width, 4)
            offset += width

    def test_invalid_warp_uses_native_pixel(self):
        source = (ROOT / "mvfg.hlsl").read_text()
        self.assertIn("if (shA + shB <= 0.0)", source)
        self.assertIn("outImg[p] = frameB.Load(int3(p, 0));", source)
        self.assertNotIn("wNone =", source)
        self.assertIn("abs(zB - zP)", source)
        self.assertIn("length(mB(rb) - v.xy)", source)

    def test_reference_grid_coordinates(self):
        def coord(q, r, v):
            p = min(max(q, 0), r - 1)
            return min(max(int((p + 0.5) * v / r), 0), v - 1)
        for r, v in [(960, 1920), (540, 1080), (1920, 960), (1279, 1920), (1080, 1080), (1, 1)]:
            c = [coord(q, r, v) for q in range(-1, r + 1)]
            self.assertEqual(c, sorted(c))
            self.assertGreaterEqual(min(c), 0)
            self.assertLess(max(c), v)
            self.assertEqual(c[0], c[1])
            self.assertEqual(c[-1], c[-2])
            for q in range(r):
                self.assertLessEqual(abs((coord(q, r, v) + 0.5) / v - (q + 0.5) / r), 0.5 / v + 1e-12)

    def test_reference_motion_scale(self):
        for r, v in [(960, 1920), (540, 1080), (1920, 960), (1279, 1920)]:
            for mv in [-0.2, 0.0, 0.2]:
                for scale in [v, -v, 1, -1]:
                    self.assertAlmostEqual(mv * scale * r / v / r, mv * scale / v)


if __name__ == "__main__":
    unittest.main()
