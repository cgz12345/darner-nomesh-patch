import configparser
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import zipfile

spec = importlib.util.spec_from_file_location("package_dittosr", Path(__file__).with_name("package-dittosr.py"))
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


class PackageDittoTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.base = Path(self.tmp.name)
        self.archive = self.base / "release.zip"
        self.dest = self.base / "dist" / "dittosr"

    def archive_fixture(self, missing=None):
        with zipfile.ZipFile(self.archive, "w") as z:
            for name in module.FILES:
                if name != missing:
                    z.writestr("DittoSR/" + name, name.encode())
            z.writestr("DittoSR/build/amd_fidelityfx_loader_dx12.dll", b"not copied")
            z.writestr("DittoSR/build/nvngx.dll", b"not copied")
            z.writestr("DittoSR/../escape.txt", b"not copied")
        return module.digest(self.archive)

    def test_isolated_install(self):
        with patch.object(module, "SHA256", self.archive_fixture()):
            module.install(self.archive, self.dest)
        cfg = configparser.ConfigParser()
        cfg.read(self.dest / "dittosr.ini")
        for key in ["enabled", "frame_gen"]:
            self.assertEqual(cfg["dittosr"][key], "1")
        for key in ["frame_gen_amd", "menu_key", "reload_key", "toggle_key"]:
            self.assertEqual(cfg["dittosr"][key], "0")
        self.assertEqual(cfg["debug"]["enabled"], "0")
        expected = set(module.FILES.values()) | {"dittosr.ini", "SOURCE.json"}
        actual = {p.relative_to(self.dest).as_posix() for p in self.dest.rglob("*") if p.is_file()}
        self.assertEqual(actual, expected)
        metadata = json.loads((self.dest / "SOURCE.json").read_text())
        self.assertEqual(metadata["dll_sha256"], module.digest(self.dest / "amd_fidelityfx_dx12.dll"))
        self.assertFalse((self.dest.parent / "escape.txt").exists())

    def test_invalid_archive_is_rejected(self):
        self.archive_fixture()
        with self.assertRaisesRegex(ValueError, "SHA256"):
            module.install(self.archive, self.dest)
        self.assertFalse(self.dest.exists())

    def test_missing_license_rejected(self):
        with patch.object(module, "SHA256", self.archive_fixture(missing="LICENSE")):
            with self.assertRaises(ValueError):
                module.install(self.archive, self.dest)
        self.assertFalse(self.dest.exists())

    def test_existing_folder_is_not_overwritten(self):
        self.dest.mkdir(parents=True)
        token = self.dest / "custom.ini"
        token.write_text("preserve")
        with patch.object(module, "SHA256", self.archive_fixture()):
            with self.assertRaises(FileExistsError):
                module.install(self.archive, self.dest)
        self.assertEqual(token.read_text(), "preserve")


if __name__ == "__main__":
    unittest.main()
