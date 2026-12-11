import importlib.util
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("lifecycle", Path(__file__).with_name("memory-lifecycle.py"))
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)


class LifecycleTest(unittest.TestCase):
    def test_wrapped_utf16_samples(self):
        log = ("2026-12-11T01:00:00Z INFO session watch (on): minute 1: in the world 21.5 fps; "
               "the card's own in\n use 5500, its budget 7000, alias memory out\nside current layouts 50, "
               "retirement queue objects 12\n").encode("utf-16")
        point = mod.samples(log)[0]
        self.assertEqual(point["fps"], 21.5)
        self.assertEqual(point["local_mib"], 5500)
        self.assertEqual(point["alias_retired_mib"], 50)
        self.assertEqual(point["retire_objects"], 12)

    def test_long_session_plateau_and_retained_memory(self):
        points = [{"minute": i, "fps": 20, "local_mib": 6000,
                   "alias_retired_mib": i * 10, "retire_objects": 4}
                  for i in range(1, 121)]
        result = mod.report(points, warmup=10, window=10)
        self.assertEqual(result["status"], "compared")
        self.assertEqual(result["metrics"]["local_mib"]["delta"], 0)
        self.assertEqual(result["metrics"]["alias_retired_mib"]["delta"], 1000)
        self.assertEqual(result["metrics"]["retire_objects"]["delta"], 0)

    def test_short_or_menu_only_not_comparable(self):
        self.assertEqual(mod.report([{"minute": 1}])["status"], "no_gameplay_samples")
        self.assertEqual(mod.report([{"minute": 1, "fps": 10}])["status"], "insufficient_post_warmup_samples")


if __name__ == "__main__":
    unittest.main()
