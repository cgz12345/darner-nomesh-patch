import hashlib
import importlib.util
import tempfile
import unittest
import zipfile
from pathlib import Path

spec = importlib.util.spec_from_file_location("verify", Path(__file__).with_name("verify-v070-package.py"))
verify = importlib.util.module_from_spec(spec)
spec.loader.exec_module(verify)
COMMIT = "a" * 40


class ReleaseVerifier(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.directory = Path(self.temp.name)
        self.shared = {name: b"same" for name in verify.SHARED}
        self.shared["patches/series.txt"] = b"test.patch\n"
        self.shared["patches/test.patch"] = b"patch"
        self.binary = {**self.shared, "BUILD-COMMIT.txt": COMMIT.encode(), "VERSION.txt": b"v0.7.0",
                       **dict.fromkeys(("larp.exe", "LICENSE", "Play-LARP-NoMesh.cmd", "Launch-LARP-NoMesh.ps1", "D3D12/D3D12Core.dll", "fidelityfx/amd_fidelityfx_framegeneration_dx12.dll", "dittosr/amd_fidelityfx_dx12.dll", "dittosr/THIRD-PARTY-NOTICES.md"), b"data")}
        self.source = {**self.shared, **dict.fromkeys(("larp/Cargo.lock", "larp/Cargo.toml", "larp/LICENSE", "larp/tools/fetch-ffx.ps1", "larp/crates/larp-gpu/src/host.rs", "tools/verify-v070-package.py"), b"data")}

    def tearDown(self):
        self.temp.cleanup()

    def write(self, comment=COMMIT):
        for name, data in [(verify.BINARY, self.binary), (verify.SOURCE, self.source)]:
            with zipfile.ZipFile(self.directory / name, "w") as z:
                for file, content in data.items():
                    z.writestr(file, content)
                if name == verify.SOURCE:
                    z.comment = comment.encode()
        (self.directory / "SHA256SUMS.txt").write_text("".join(f"{hashlib.sha256((self.directory / name).read_bytes()).hexdigest()}  {name}\n" for name in sorted(verify.EXPECTED)))

    def test_valid(self):
        self.write()
        verify.verify(self.directory, COMMIT)

    def test_changed_archive(self):
        self.write()
        with (self.directory / verify.BINARY).open("ab") as f:
            f.write(b"changed")
        with self.assertRaisesRegex(ValueError, "SHA-256 mismatch"):
            verify.verify(self.directory, COMMIT)

    def test_wrong_source_revision(self):
        self.write("b" * 40)
        with self.assertRaisesRegex(ValueError, "Source archive commit"):
            verify.verify(self.directory, COMMIT)

    def test_wrong_binary_revision(self):
        self.binary["BUILD-COMMIT.txt"] = b"b" * 40
        self.write()
        with self.assertRaisesRegex(ValueError, "Binary build revision"):
            verify.verify(self.directory, COMMIT)

    def test_patch_mismatch(self):
        self.binary["patches/test.patch"] = b"modified"
        self.write()
        with self.assertRaisesRegex(ValueError, "Source/binary content differs"):
            verify.verify(self.directory, COMMIT)

    def test_unsafe_member(self):
        self.binary["../escape"] = b"bad"
        self.write()
        with self.assertRaisesRegex(ValueError, "Unsafe archive path"):
            verify.verify(self.directory, COMMIT)


if __name__ == "__main__":
    unittest.main()
