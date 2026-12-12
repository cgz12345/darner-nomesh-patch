import importlib.util
import tempfile
import unittest
from pathlib import Path
from PIL import Image, ImageDraw

spec=importlib.util.spec_from_file_location("report",Path(__file__).with_name("temporal-light-report.py"))
m=importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)


class TemporalLight(unittest.TestCase):
    def test_known_loss_and_preserved_signal(self):
        with tempfile.TemporaryDirectory() as d:
            root=Path(d)
            for preserve in (False,True):
                frames=[]
                for i,state in enumerate(("on","on","off","off","return","return")):
                    image=Image.new("RGB",(64,32),(80,80,80))
                    ImageDraw.Draw(image).rectangle((8,8,23,23),fill=(160,80,80) if preserve or state!="off" else (80,80,80))
                    path=f"{i}.png"
                    image.save(root/path)
                    frames.append({"time_s":i,"visibility":state,"image":path,
                                   "target_polygon":[[8,8],[23,8],[23,23],[8,23]],"control_polygon":[[40,8],[55,8],[55,23],[40,23]]})
                r=m.report({"scene":"synthetic","frame_generation":"off","signal":"red","frames":frames},root)
                self.assertAlmostEqual(r["phases"]["off"]["signal_retention"], 1 if preserve else 0)
                self.assertAlmostEqual(r["phases"]["return"]["signal_retention"],1)
    def test_invalid_capture(self):
        with self.assertRaises(ValueError):
            m.report({"frame_generation":"on"},Path("."))
        with self.assertRaises(ValueError):
            m.sample(Image.new("RGB",(32,32)),[[0,0],[32,0],[0,32]])


if __name__=="__main__":
    unittest.main()
