import argparse
import hashlib
import re
import zipfile
from pathlib import Path, PurePosixPath

VERSION = "v0.7.0"
BINARY = f"larp-nomesh-{VERSION}-win64.zip"
SOURCE = f"larp-nomesh-{VERSION}-source.zip"
EXPECTED = {BINARY, SOURCE}
SHARED = ("README.md", "THIRD-PARTY-NOTICES.md", "docs/releases/v0.7.0.md", "patches/series.txt")


def require(condition, message):
    if not condition:
        raise ValueError(message)


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def members(archive):
    result = {}
    for info in archive.infolist():
        name = info.filename.replace("\\", "/")
        path = PurePosixPath(name)
        require(not path.is_absolute() and ".." not in path.parts and ":" not in name, f"Unsafe archive path: {name}")
        if info.is_dir() or name.endswith("/"):
            continue
        require(name not in result, f"Duplicate archive member: {name}")
        result[name] = info
    require(archive.testzip() is None, "ZIP integrity failure")
    return result


def read(archive, index, name):
    require(name in index, f"Archive member missing: {name}")
    return archive.read(index[name])


def verify(directory, commit):
    require(re.fullmatch(r"[0-9a-f]{40}", commit), "Expected full lowercase commit SHA")
    records = {}
    for line in (directory / "SHA256SUMS.txt").read_text(encoding="utf-8-sig").splitlines():
        match = re.fullmatch(r"([0-9a-f]{64})  (.+)", line)
        require(match is not None, "Malformed SHA256SUMS.txt")
        digest, name = match.groups()
        require(name in EXPECTED and name not in records, f"Unexpected or duplicate checksum entry: {name}")
        records[name] = digest
    require(set(records) == EXPECTED, "Missing checksums")
    for name, digest in records.items():
        require(sha256(directory / name) == digest, f"SHA-256 mismatch: {name}")
    with zipfile.ZipFile(directory / BINARY) as binary, zipfile.ZipFile(directory / SOURCE) as source:
        b, s = members(binary), members(source)
        require(source.comment.decode("ascii") == commit, "Source archive commit differs")
        require(read(binary, b, "BUILD-COMMIT.txt").decode("ascii").strip() == commit, "Binary build revision differs")
        require(read(binary, b, "VERSION.txt").decode("ascii").strip() == VERSION, "Binary version differs")
        for name in ("larp.exe", "LICENSE", "Play-LARP-NoMesh.cmd", "Launch-LARP-NoMesh.ps1", "D3D12/D3D12Core.dll", "fidelityfx/amd_fidelityfx_framegeneration_dx12.dll", "dittosr/amd_fidelityfx_dx12.dll", "dittosr/THIRD-PARTY-NOTICES.md"):
            require(name in b, f"Binary package missing {name}")
        for name in ("larp/Cargo.lock", "larp/Cargo.toml", "larp/LICENSE", "larp/tools/fetch-ffx.ps1", "larp/crates/larp-gpu/src/host.rs", "tools/verify-v070-package.py"):
            require(name in s, f"Source package missing {name}")
        require(read(binary, b, "LICENSE").replace(b"\r\n", b"\n") == read(source, s, "larp/LICENSE").replace(b"\r\n", b"\n"), "License differs")
        patches = read(source, s, "patches/series.txt").decode("utf-8").splitlines()
        for name in (*SHARED, *(f"patches/{patch}" for patch in patches if patch)):
            require(read(binary, b, name) == read(source, s, name), f"Source/binary content differs: {name}")
        print(f"Verified {len(b)} binary and {len(s)} source members for {commit}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--directory", required=True, type=Path)
    parser.add_argument("--commit", required=True)
    args = parser.parse_args()
    verify(args.directory, args.commit)
