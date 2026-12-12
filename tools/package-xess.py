import argparse
import json
from pathlib import Path
import tempfile
import urllib.request
import zipfile
import shutil
import importlib.util

spec = importlib.util.spec_from_file_location("package_dittosr", Path(__file__).with_name("package-dittosr.py"))
common = importlib.util.module_from_spec(spec)
spec.loader.exec_module(common)
digest = common.digest

VERSION = "3.0.2"
URL = f"https://github.com/intel/xess/releases/download/v{VERSION}/XeSS_SDK_{VERSION}.zip"
SHA256 = "88b8a373f30e33f3558a77a93e634f11b8132fc3047ea1a8edeead32b8471990"
FILES = {
    "bin/libxess.dll": ("libxess.dll", "251659dd84a3e84de67c886a4186e01f3eca49b00641906fe38bb6b807e5d5b7"),
    "bin/libxess_fg.dll": ("libxess_fg.dll", "ec5e0c65e075570c6ede72618bb666d0be0c2e10b2ea9762c0fe8cb8e375ab27"),
    "bin/libxell.dll": ("libxell.dll", "d2030dcd694fda8f2ec7e044b13e6db8f0b56d4ba9113a5efad334e3f3ded8c7"),
    "LICENSE.txt": ("LICENSE.txt", "784be42c39a4a4d03cf85d88e15e59d75828fca773ce45b8dbfffbd7eaf208df"),
    "third-party-programs.txt": ("third-party-programs.txt", "e8d8899dbfc4de0e8ca25560be9358e03c1405d7c956d20a1838c3c709b9b51c"),
}


def install(archive, destination):
    if digest(archive) != SHA256:
        raise ValueError("XeSS archive SHA256 mismatch")
    if destination.exists():
        raise FileExistsError(f"Refusing to overwrite {destination}")
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=destination.parent) as temp:
        stage = Path(temp) / "xess"
        stage.mkdir()
        with zipfile.ZipFile(archive) as z:
            for member, (name, expected) in FILES.items():
                if z.namelist().count(member) != 1:
                    raise ValueError(f"Expected exactly one entry: {member}")
                target = stage / name
                with z.open(member) as incoming, target.open("wb") as outgoing:
                    shutil.copyfileobj(incoming, outgoing)
                if digest(target) != expected:
                    raise ValueError(f"XeSS member SHA256 mismatch: {member}")
        metadata = {"version": VERSION, "source": URL, "archive_sha256": SHA256,
                    "files": {name: sha for name, sha in FILES.values()}}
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
            archive = Path(temp) / f"XeSS_SDK_{VERSION}.zip"
            with urllib.request.urlopen(URL, timeout=60) as response, archive.open("wb") as out:
                shutil.copyfileobj(response, out)
            install(archive, args.destination)
    print(f"XeSS {VERSION} ready in {args.destination}")


if __name__ == "__main__":
    main()
