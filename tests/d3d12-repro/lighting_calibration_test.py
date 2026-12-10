import importlib.util
from pathlib import Path
import tempfile
import unittest

import numpy as np

spec = importlib.util.spec_from_file_location("calibration", Path(__file__).resolve().parents[2] / "tools/calibrate-lighting.py")
cal = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cal)
physics_spec = importlib.util.spec_from_file_location("physics", Path(__file__).resolve().parents[2] / "tools/lighting-physics-fixture.py")
physics = importlib.util.module_from_spec(physics_spec)
physics_spec.loader.exec_module(physics)


class Calibration(unittest.TestCase):
    def fixture(self, root, fail_holdout=False):
        profiles = {"baseline": dict(cal.DEFAULT), "correct": dict(cal.DEFAULT, LARP_AMBIENT="0.85"), "bad": dict(cal.DEFAULT, LARP_AMBIENT="0.45")}
        cases = []
        random = np.random.default_rng(22)
        for i in range(4):
            name = f"scene{i}"
            ref = random.uniform(0.005, 1.5, (24, 32, 3)).astype(np.float32) * (i + 1) / 4
            reference = []
            candidates = {p: [] for p in profiles}
            for j in range(2):
                r = ref * (1 + 0.1 * j)
                target = f"{name}-ref-{j}.npy"
                np.save(root / target, r)
                reference.append(target)
                for p, factor in (("baseline", 0.72 / 0.85), ("correct", 1.4 if fail_holdout and i >= 2 else 1.0), ("bad", 0.45 / 0.85)):
                    path = f"{name}-{p}-{j}.npy"
                    np.save(root / path, r * factor)
                    candidates[p].append(path)
            cases.append({"name": name, "split": "train" if i < 2 else "validation", "reference": reference, "candidates": candidates, "mask": None})
        return {"profiles": profiles, "cases": cases}

    def test_known_optimum(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            result = cal.fit(self.fixture(root), root)
            self.assertTrue(result["accepted"])
            self.assertEqual(result["recommended_environment"]["LARP_AMBIENT"], "0.85")
            self.assertEqual(result["ranking"][0]["train"], 0)
            self.assertEqual(result["ranking"][0]["validation"], 0)

    def test_holdout_regression(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            result = cal.fit(self.fixture(root, True), root)
            self.assertEqual(result["training_winner"], "correct")
            self.assertFalse(result["accepted"])
            self.assertEqual(result["recommended_profile"], "baseline")
            self.assertEqual(len(result["regressed_scenes"]), 2)

    def test_missing_and_resolution(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            manifest = self.fixture(root)
            path = root / manifest["cases"][0]["candidates"]["bad"][0]
            np.save(path, np.zeros((12, 32, 3), dtype=np.float32))
            with self.assertRaisesRegex(ValueError, "resolution mismatch"):
                cal.fit(manifest, root)
            path.unlink()
            with self.assertRaises(FileNotFoundError):
                cal.fit(manifest, root)

    def test_reference_reuse(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            manifest = self.fixture(root)
            manifest["cases"][0]["candidates"]["bad"] = manifest["cases"][0]["reference"]
            with self.assertRaisesRegex(ValueError, "reused reference"):
                cal.fit(manifest, root)

    def test_temporal(self):
        r = np.ones((8, 8, 3), dtype=np.float32) * 0.3
        m = np.ones((8, 8), dtype=bool)
        good = cal.evaluate_sequence([r, r], [r, r], m)
        bad = cal.evaluate_sequence([r, r], [r, r * 2], m)
        self.assertEqual(good["temporal"], 0)
        self.assertGreater(bad["temporal"], 0)

    def test_plan(self):
        p = cal.plan()
        self.assertEqual(len(p["profiles"]), 20)
        self.assertEqual(len(p["cases"]), 7)
        cal.validate_profiles(p["profiles"])
        self.assertEqual(len(cal.plan(quick=True)["profiles"]), 7)


    def test_minimum_floor_change_is_dark_scene_only(self):
        local = np.zeros((8, 8, 3), np.float32)
        openness = np.ones((8, 8), np.float32)
        sky = np.zeros_like(local)
        for value in (0.08, 0.1, 0.5, 2.0):
            room = np.full(3, value, np.float32)
            before = physics.predict(local, room, openness, sky, 0.72, 0.45, 0.15, 0.02)
            after = physics.predict(local, room, openness, sky, 0.72, 0.45, 0.15, 0.01)
            np.testing.assert_allclose(before, after, atol=1e-7, rtol=0)
        room = np.zeros(3, np.float32)
        before = physics.predict(local, room, openness, sky, 0.72, 0.45, 0.15, 0.02)
        after = physics.predict(local, room, openness, sky, 0.72, 0.45, 0.15, 0.01)
        np.testing.assert_allclose(after, before * 0.5, atol=1e-7, rtol=0)
        np.testing.assert_allclose(physics.predict(local, room, openness, sky, 0.72, 0.45, 0, 0.01), 0)
        source = (Path(__file__).resolve().parents[2] / "larp/crates/larp-gpu/src/ambient.rs").read_text(encoding="utf-8")
        self.assertIn("min(FLOOR, max(min(FLOOR, 0.01), room_luma * 0.25))", source)


if __name__ == "__main__":
    unittest.main()
