from pathlib import Path
import re
import struct
import unittest


ROOT = Path(__file__).resolve().parents[2]
REPLACE = ROOT / "larp/shaders/replace"


class IrradianceMiss(unittest.TestCase):
    def test_query_contract_and_shadow_encoding(self):
        helper = (REPLACE / "no_ray_query.hlsli").read_text()
        for code in ("tmax = ray.TMax", "bool Proceed() { return false; }",
                     "uint CommittedStatus() { return 0u; }", "float CommittedRayT() { return tmax; }"):
            self.assertIn(code, helper)
        shadow = (REPLACE / "f607780aa8e502d0.compute.hlsl").read_text()
        self.assertEqual(shadow.count(".CommittedStatus()"), 2)
        self.assertIn("_626 = _624 == 1u;", shadow)
        self.assertIn("_722 = _720 == 1u;", shadow)
        self.assertIn("_724 = _628;", shadow)
        self.assertIn("_724 = uint(_722);", shadow)
        match = re.search(r"asfloat\(\(0u == _724\) \? (\d+)u : 0u\)\.xxxx", shadow)
        self.assertIsNotNone(match)
        self.assertEqual(struct.unpack("<f", struct.pack("<I", int(match.group(1))))[0], .5)

    def test_probe_encodings_and_active_lanes(self):
        regular = list(range(35))
        alternate = [0, 17, 34]
        for items, encoded in ((regular, False), (alternate, True)):
            result = [-7.] * 64
            for packed in items:
                volume, cell = divmod(packed, 16) if encoded else (packed >> 29, packed & 0xfffffff)
                result[16 * volume + cell] = .5
            self.assertEqual([i for i, v in enumerate(result) if v == .5], items)

    def test_regression_scope_is_three_passes_not_every_ray_shader(self):
        sources = {"f22a76fcb967ee59": 5, "b58eb3ca6ee46427": 8, "f607780aa8e502d0": 2}
        for name, count in sources.items():
            source = (REPLACE / f"{name}.compute.hlsl").read_text()
            self.assertEqual(source.count(".CommittedStatus()"), count)
            self.assertIn('#include "no_ray_query.hlsli"', source)
        old = (REPLACE / "f22a76fcb967ee59.compute.hlsl").read_text()
        self.assertIn("_3494 = 65535u;", old)
        self.assertIn("bool _3653 = 65535u != _3652;", old)
        gather = (REPLACE / "b58eb3ca6ee46427.compute.hlsl").read_text()
        self.assertIn("rwtex_5_480[uint2(_7039 + _513, _7043 + _525)]", gather)


if __name__ == "__main__":
    unittest.main()
