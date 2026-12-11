import csv
import importlib.util
import json
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace

from PIL import Image

spec = importlib.util.spec_from_file_location("nomesh_bench", Path(__file__).with_name("nomesh-bench.py"))
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)


class BenchTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.scenario = {"gpu": "GPU", "driver": "driver", "scene": "fixed", "resolution": "16x16", "settings": {}, "cache": "warm", "frame_generation": "off", "quality": {"scene": {"max_mae_8bit": 0, "max_pixels_over_8_fraction": 0, "max_different_pixel_fraction": 0}}}

    def tearDown(self):
        self.temp.cleanup()

    def make_run(self, name, mode, delta=20_000, color=(5, 10, 15), fast=True, dropped=0, scoped=None):
        folder = self.root / name
        folder.mkdir()
        (folder / "quality").mkdir()
        manifest = {"scenario": self.scenario, "mode": mode, "build": mode, "fast": int(fast), "profile": False, "duration_s": 10, "start_s": 2, "exit_code": 0}
        if scoped is not None:
            manifest["mesh_scoped"] = int(scoped)
        bench.write_json(folder / "manifest.json", manifest)
        with (folder / "frames.csv").open("w", newline="") as file:
            writer = csv.writer(file)
            writer.writerow(["elapsed_us", "window", "frame_us", "local_used_bytes", "local_budget_bytes", "shared_used_bytes", "fast_draws_total", "dropped_draws_total"] + (["mesh_scoped_barriers_total"] if scoped is not None else []))
            for i, stamp in enumerate(range(0, 13_000_001, delta)):
                memory = [2**30, 2**31, 2**28] if i % max(1, 1_000_000 // delta) == 0 else ["", "", ""]
                writer.writerow([stamp, 100, delta, *memory, i if fast else 0, i * dropped] + ([i if scoped else 0] if scoped is not None else []))
        (folder / "game.log").write_text("mesh_emu/frame: fast_direct=1, fast_indirect=0" if fast else "mesh_emu/frame: fast_direct=0, fast_indirect=0")
        Image.new("RGB", (16, 16), color).save(folder / "quality" / "scene.png")
        return folder

    def test_render_environment_captures_lighting_and_excludes_paths(self):
        env = {"LARP_AMBIENT_WORLD_CACHE": "1", "LARP_MESH_EMU_INDEXED": "2", "LARP_FRAME_GENERATION": "off",
               "LARP_DATA_DIR": "private", "LARP_BENCH_CSV": "test.csv", "TOKEN": "private"}
        self.assertEqual(bench.render_environment(env), {"LARP_AMBIENT_WORLD_CACHE": "1", "LARP_MESH_EMU_INDEXED": "2", "LARP_FRAME_GENERATION": "off"})

    def test_frame_statistics(self):
        result = bench.frame_metrics([10_000] * 99 + [100_000])
        self.assertAlmostEqual(result["fps"], 100 / 1.09)
        self.assertEqual(result["one_percent_low_fps"], 10)
        self.assertEqual(result["worst_ms"], 100)
        self.assertEqual(result["mean_ms"], 10.9)

    def test_identical_and_roi(self):
        a, b = self.root / "a.png", self.root / "b.png"
        image = Image.new("RGB", (4, 4), (20, 20, 20))
        image.save(a)
        image.putpixel((2, 2), (40, 20, 20))
        image.save(b)
        self.assertEqual(bench.image_metrics(a, a)["different_pixel_fraction"], 0)
        self.assertEqual(bench.image_metrics(a, b)["pixels_over_8_fraction"], 1 / 16)
        self.assertEqual(bench.image_metrics(a, b, [0, 0, 2, 2])["mae_8bit"], 0)
        self.assertEqual(bench.image_metrics(a, b, [2, 2, 1, 1])["max_channel_error"], 20)

    def test_identical_black_images_do_not_pass_visible_roi(self):
        a = self.root / "black.png"
        Image.new("RGB", (4, 4), (0, 0, 0)).save(a)
        result = bench.image_metrics(a, a)
        self.assertEqual(result["different_pixel_fraction"], 0)
        criteria = {"max_mae_8bit": 0, "max_pixels_over_8_fraction": 0, "max_different_pixel_fraction": 0, "min_nonblack_fraction": 0.5}
        self.assertFalse(bench.quality_ok(result, criteria))

    def test_capture_reject_short_window(self):
        a = self.make_run("a", "baseline", fast=False)
        with self.assertRaises(ValueError):
            bench.summarize_frames(a / "frames.csv", 10, 10)

    def test_paired_comparison_pass_and_quality_fail(self):
        a1 = self.make_run("a1", "baseline", fast=False)
        a2 = self.make_run("a2", "baseline", fast=False)
        b1 = self.make_run("b1", "candidate", delta=18_000)
        b2 = self.make_run("b2", "candidate", delta=18_000)
        out = self.root / "report.json"
        args = SimpleNamespace(baseline=[a1, a2], candidate=[b1, b2], out=out, min_fps_improvement=3, max_low_regression=3, max_memory_regression=128, max_dropped_regression=0)
        self.assertEqual(bench.compare(args), 0)
        result = bench.read_json(out)
        self.assertTrue(result["pass"])
        self.assertEqual(result["headline"]["mean_frame_ms_saved"], 2)
        self.assertEqual(result["headline"]["p99_frame_ms_saved"], 2)
        Image.new("RGB", (16, 16), (0, 0, 0)).save(b2 / "quality" / "scene.png")
        self.assertEqual(bench.compare(args), 1)
        self.assertIn("screenshot quality", " ".join(bench.read_json(out)["failures"]))

    def test_suite_rejects_regression_in_any_scene_and_changed_build(self):
        reports = []
        for scene, delta in (("garage", 15_000), ("outdoor", 22_000)):
            self.scenario["scene"] = scene
            a1 = self.make_run(scene + "a1", "baseline", fast=False)
            a2 = self.make_run(scene + "a2", "baseline", fast=False)
            b1 = self.make_run(scene + "b1", "candidate", delta=delta, fast=False)
            b2 = self.make_run(scene + "b2", "candidate", delta=delta, fast=False)
            out = self.root / (scene + ".json")
            args = SimpleNamespace(baseline=[a1, a2], candidate=[b1, b2], out=out, min_fps_improvement=3, max_low_regression=3, max_memory_regression=128, max_dropped_regression=0)
            self.assertEqual(bench.compare(args), int(scene == "outdoor"))
            reports.append(out)
        args = SimpleNamespace(report=reports, out=self.root / "suite.json")
        self.assertEqual(bench.suite(args), 1)
        result = bench.read_json(args.out)
        self.assertEqual(result["worst_scene_pair_ms_saved"], -2)
        self.assertGreater(result["median_scene_ms_saved"], 0)
        self.assertEqual(result["scene_count"], 2)
        report = bench.read_json(reports[1])
        report["candidate_profile"]["build"] = "different"
        bench.write_json(reports[1], report)
        with self.assertRaisesRegex(ValueError, "builds or switches differ"):
            bench.suite(args)

    def test_fast_path_missing_and_dropped_draws_fail(self):
        a1 = self.make_run("a1", "baseline", fast=False)
        a2 = self.make_run("a2", "baseline", fast=False)
        b1 = self.make_run("b1", "candidate", delta=18_000, fast=False, dropped=1)
        b2 = self.make_run("b2", "candidate", delta=18_000, fast=False, dropped=1)
        for path in (b1, b2):
            manifest = bench.read_json(path / "manifest.json")
            manifest["fast"] = 1
            bench.write_json(path / "manifest.json", manifest)
        out = self.root / "report.json"
        args = SimpleNamespace(baseline=[a1, a2], candidate=[b1, b2], out=out, min_fps_improvement=3, max_low_regression=3, max_memory_regression=128, max_dropped_regression=0)
        self.assertEqual(bench.compare(args), 1)
        failures = " ".join(bench.read_json(out)["failures"])
        self.assertIn("fast path not observed", failures)
        self.assertIn("more dropped draws", failures)

    def test_scoped_barrier_activity_and_legacy_capture(self):
        a1 = self.make_run("a1", "baseline", fast=False, scoped=False)
        a2 = self.make_run("a2", "baseline", fast=False)
        b1 = self.make_run("b1", "candidate", delta=18_000, fast=False, scoped=True)
        b2 = self.make_run("b2", "candidate", delta=18_000, fast=False, scoped=True)
        out = self.root / "report.json"
        args = SimpleNamespace(baseline=[a1, a2], candidate=[b1, b2], out=out, min_fps_improvement=3, max_low_regression=3, max_memory_regression=128, max_dropped_regression=0)
        self.assertEqual(bench.compare(args), 0)
        path = b2 / "frames.csv"
        with path.open(newline="") as file:
            entries = list(csv.DictReader(file))
        for entry in entries:
            entry["mesh_scoped_barriers_total"] = "0"
        with path.open("w", newline="") as file:
            writer = csv.DictWriter(file, fieldnames=list(entries[0]))
            writer.writeheader()
            writer.writerows(entries)
        self.assertEqual(bench.compare(args), 1)
        self.assertIn("scoped barriers not observed", " ".join(bench.read_json(out)["failures"]))

    def test_extended_mesh_counters_require_candidate_activity(self):
        a1 = self.make_run("a1", "baseline", fast=False)
        a2 = self.make_run("a2", "baseline", fast=False)
        b1 = self.make_run("b1", "candidate", delta=18_000, fast=False)
        b2 = self.make_run("b2", "candidate", delta=18_000, fast=False)
        for folder in (b1, b2):
            path = folder / "frames.csv"
            manifest = bench.read_json(folder / "manifest.json")
            manifest.update(mesh_prune=1, mesh_indexed=1)
            bench.write_json(folder / "manifest.json", manifest)
            with path.open(newline="") as file:
                entries = list(csv.DictReader(file))
            for i, entry in enumerate(entries):
                entry.update(mesh_pruned_draws_total=str(i), mesh_indexed_draws_total=str(i if folder == b1 else 0))
            with path.open("w", newline="") as file:
                writer = csv.DictWriter(file, fieldnames=list(entries[0]))
                writer.writeheader()
                writer.writerows(entries)
        out = self.root / "report.json"
        args = SimpleNamespace(baseline=[a1, a2], candidate=[b1, b2], out=out, min_fps_improvement=3, max_low_regression=3, max_memory_regression=128, max_dropped_regression=0)
        self.assertEqual(bench.compare(args), 1)
        self.assertIn("mesh_indexed not observed", " ".join(bench.read_json(out)["failures"]))

    def test_fused_mesh_requires_direct_execution_not_ordered_fallback(self):
        a1 = self.make_run("a1", "baseline", fast=False)
        a2 = self.make_run("a2", "baseline", fast=False)
        b1 = self.make_run("b1", "candidate", delta=18_000, fast=False)
        b2 = self.make_run("b2", "candidate", delta=18_000, fast=False)
        for folder in (b1, b2):
            path = folder / "frames.csv"
            manifest = bench.read_json(folder / "manifest.json")
            manifest.update(mesh_indexed=2)
            bench.write_json(folder / "manifest.json", manifest)
            with path.open(newline="") as file:
                entries = list(csv.DictReader(file))
            for i, entry in enumerate(entries):
                entry.update(mesh_indexed_draws_total=str(i), mesh_fused_draws_total="0")
            with path.open("w", newline="") as file:
                writer = csv.DictWriter(file, fieldnames=list(entries[0]))
                writer.writeheader()
                writer.writerows(entries)
        out = self.root / "report.json"
        args = SimpleNamespace(baseline=[a1, a2], candidate=[b1, b2], out=out, min_fps_improvement=3, max_low_regression=3, max_memory_regression=128, max_dropped_regression=0)
        self.assertEqual(bench.compare(args), 1)
        self.assertIn("fused mesh indexing not observed", " ".join(bench.read_json(out)["failures"]))
        for folder in (b1, b2):
            path = folder / "frames.csv"
            with path.open(newline="") as file:
                entries = list(csv.DictReader(file))
            for i, entry in enumerate(entries):
                entry["mesh_fused_draws_total"] = str(i)
            with path.open("w", newline="") as file:
                writer = csv.DictWriter(file, fieldnames=list(entries[0]))
                writer.writeheader()
                writer.writerows(entries)
        self.assertEqual(bench.compare(args), 0)

    def test_profile_only_complete_intervals(self):
        path = self.root / "phases.csv"
        path.write_text("elapsed_us,frames,phase,ms_per_frame,stretches_per_frame,longest_ms\n1000000,10,phaseA,100,1,100\n5000000,40,phaseA,100,1,100\n10000000,50,phaseA,2,1,2\n15000000,100,phaseA,5,1,5\n20000000,50,phaseA,100,1,100\n")
        result = bench.summarize_phases(path, 2, 16)
        self.assertEqual(result["reported_frames"], 150)
        self.assertEqual(result["ms_per_frame"]["phaseA"], 4.0)

    def test_cpu_phase_profile(self):
        path = self.root / "cpu.csv"
        path.write_text("elapsed_us,phase,total_ns,total_calls\n1000000,plan,5,1\n3000000,plan,10000000,2\n5000000,plan,30000000,4\n7000000,plan,50000000,6\n")
        result = bench.summarize_cpu(path, 2, 6)
        self.assertEqual(result["sample_seconds"], 4)
        self.assertEqual(result["phases"]["plan"]["inclusive_ms_per_second"], 10)
        self.assertEqual(result["phases"]["plan"]["mean_ms_per_call"], 10)


if __name__ == "__main__":
    unittest.main()
