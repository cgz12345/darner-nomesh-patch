import argparse
import hashlib
import json
from pathlib import Path
import tempfile
import urllib.request
import zipfile
import shutil

BASE = "https://github.com/NVIDIA/DLSS/raw/9981c6350dc58c0ce21f024fd65e31e851c31689"
ARCHIVE = "https://github.com/NVIDIA-RTX/Streamline/releases/download/v2.14.16/streamline-sdk-v2.14.16.zip"
ARCHIVE_SHA = "32041e51db0cab709a271b72a352281b690c2abbd669a827809401a5dd23956b"
DIRECT = {
    "nvngx_dlss.dll": ("lib/Windows_x86_64/rel/nvngx_dlss.dll", "d00b5b0ab29c3ca101b70c3a5ecb3a01b7ef33766a3383a28a18623083e6123e"),
    "LICENSE.txt": ("LICENSE.txt", "d4216e39ebef5f9b50a6712ebb36b7eeb5379862a67733a9999c651f21592aaf0"),
}
MEMBERS = {
    "nvngx_dlssg.dll": ("bin/x64/nvngx_dlssg.dll", "8d59d49b36410dd6b62fef2503a5871d347415bd85d943fa0848563a95dd50c7"),
    "streamline-license.txt": ("license.txt", "7b6f23e7d6f3ad6292f9308d2b42cdc3d82ae4e9b2abb55f230279d83bedd43d"),
    "streamline-third-party-licenses.md": ("3rd-party-licenses.md", "cb251639994465f31d2178c16acedf1ff4f9cef1c370a09782ed36d4c86c1dca"),
    "nvngx_dlss.license.txt": ("bin/x64/nvngx_dlss.license.txt", "3027f23ca5a46dd9cb8183fbd522983a86f64d7daac5982912bf9f214671f294"),
}


def verify(path, expected):
    with path.open("rb") as f:
        actual = hashlib.file_digest(f, "sha256").hexdigest()
    if actual != expected:
        raise ValueError(f"SHA256 mismatch: {path.name}: {actual}")


def download(url, path, expected):
    with urllib.request.urlopen(url, timeout=120) as response, path.open("wb") as out:
        shutil.copyfileobj(response, out)
    verify(path, expected)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--destination", type=Path, required=True)
    dest = parser.parse_args().destination
    if dest.exists():
        raise FileExistsError(dest)
    dest.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=dest.parent) as tmp:
        temp = Path(tmp)
        stage = temp / "dlss"
        stage.mkdir()
        for name, (member, sha) in DIRECT.items():
            download(f"{BASE}/{member}", stage / name, sha)
        archive = temp / "streamline.zip"
        download(ARCHIVE, archive, ARCHIVE_SHA)
        with zipfile.ZipFile(archive) as z:
            for name, (member, sha) in MEMBERS.items():
                if z.namelist().count(member) != 1:
                    raise ValueError(member)
                with z.open(member) as incoming, (stage / name).open("wb") as out:
                    shutil.copyfileobj(incoming, out)
                verify(stage / name, sha)
        (stage / "SOURCE.json").write_text(json.dumps({"dlss": BASE, "streamline": ARCHIVE, "archive_sha256": ARCHIVE_SHA, "files": {n: v[1] for n, v in (DIRECT | MEMBERS).items()}}, indent=2) + "\n", encoding="utf-8")
        stage.rename(dest)


if __name__ == "__main__":
    main()
