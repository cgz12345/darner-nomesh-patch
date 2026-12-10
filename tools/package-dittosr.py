import argparse
import hashlib
import json
from pathlib import Path
import shutil
import tempfile
import urllib.request
import zipfile

VERSION = "0.7.1"
URL = f"https://github.com/Vancete/DittoSR/releases/download/v{VERSION}/DittoSR.zip"
SHA256 = "bcae6a9dfb095b5c3a081d7eed49c80cc336a80bcab0cc16aa1fa32f28b3cee2"
FILES = {
    "build/amd_fidelityfx_dx12.dll": "amd_fidelityfx_dx12.dll",
    "LICENSE": "LICENSE",
    "THIRD-PARTY-NOTICES.md": "THIRD-PARTY-NOTICES.md",
    "licenses/LICENSE-cortao.txt": "licenses/LICENSE-cortao.txt",
    "licenses/LICENSE-snapdragon-gsr.txt": "licenses/LICENSE-snapdragon-gsr.txt",
    "licenses/ffx_api/LICENSE.txt": "licenses/ffx_api/LICENSE.txt",
    "licenses/optiscaler/LICENSE.txt": "licenses/optiscaler/LICENSE.txt",
}
CONFIG = f"""[dittosr]
version={VERSION}
enabled=1
sharpness=0.6
frame_weight=2.0
frame_gen=1
frame_gen_amd=0
menu_key=0
reload_key=0
toggle_key=0

[debug]
enabled=0
indicator=0
"""


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def install(archive, destination):
    if digest(archive) != SHA256:
        raise ValueError("DittoSR archive SHA256 mismatch")
    if destination.exists():
        raise FileExistsError(f"Refusing to overwrite {destination}")
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=destination.parent) as temp:
        stage = Path(temp) / "dittosr"
        stage.mkdir()
        with zipfile.ZipFile(archive) as z:
            for source, name in FILES.items():
                member = "DittoSR/" + source
                if z.namelist().count(member) != 1:
                    raise ValueError(f"Expected exactly one entry: {member}")
                target = stage / name
                target.parent.mkdir(parents=True, exist_ok=True)
                with z.open(member) as incoming, target.open("wb") as outgoing:
                    shutil.copyfileobj(incoming, outgoing)
        (stage / "dittosr.ini").write_bytes(CONFIG.replace("\n", "\r\n").encode("ascii"))
        metadata = {"version": VERSION, "source": URL, "archive_sha256": SHA256,
                    "dll_sha256": digest(stage / "amd_fidelityfx_dx12.dll")}
        (stage / "SOURCE.json").write_text(json.dumps(metadata, indent=2) + "\n", encoding="utf-8")
        stage.rename(destination)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--archive", type=Path)
    parser.add_argument("--destination", type=Path, required=True)
    args = parser.parse_args()
    if args.archive is not None:
        install(args.archive, args.destination)
    else:
        with tempfile.TemporaryDirectory() as temp:
            archive = Path(temp) / "DittoSR.zip"
            with urllib.request.urlopen(URL, timeout=60) as response, archive.open("wb") as out:
                shutil.copyfileobj(response, out)
            install(archive, args.destination)
    print(f"DittoSR {VERSION} ready in {args.destination}")


if __name__ == "__main__":
    main()
