import hashlib
import importlib.util
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import zipfile

spec = importlib.util.spec_from_file_location("package_xess", Path(__file__).with_name("package-xess.py"))
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


class PackageTest(unittest.TestCase):
    def test_integrity_and_no_overwrite(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            archive = root / "test.zip"
            files = {"bin/libxess.dll": ("libxess.dll", b"runtime"), "LICENSE.txt": ("LICENSE.txt", b"license")}
            with zipfile.ZipFile(archive, "w") as z:
                for source, (_, data) in files.items():
                    z.writestr(source, data)
            expected = {source: (name, hashlib.sha256(data).hexdigest()) for source, (name, data) in files.items()}
            with patch.object(module, "SHA256", module.digest(archive)), patch.object(module, "FILES", expected):
                dest = root / "xess"
                module.install(archive, dest)
                self.assertEqual((dest / "libxess.dll").read_bytes(), b"runtime")
                self.assertTrue((dest / "SOURCE.json").is_file())
                with self.assertRaises(FileExistsError):
                    module.install(archive, dest)
                expected["bin/libxess.dll"] = ("libxess.dll", "0" * 64)
                with self.assertRaises(ValueError):
                    module.install(archive, root / "corrupt")
                self.assertFalse((root / "corrupt").exists())
            with self.assertRaises(ValueError):
                module.install(archive, root / "invalid_archive")
            self.assertFalse((root / "invalid_archive").exists())


if __name__ == "__main__":
    unittest.main()
