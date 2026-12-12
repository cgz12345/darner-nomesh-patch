import argparse
import json
import re
import shutil
import subprocess
import tempfile
from collections import Counter
from pathlib import Path
from prepare_vodka_shaders import prepare as prepare_shader_variants

VODKA = "8c65543e1b02bdb7c3c84e28a6f285f5685c7121"
VODKA_TARGET = "a3afc7a9efc494d1eb05b530003071f0ca55211d"
REPO = Path(__file__).resolve().parents[1]
EXCLUDED = {".gitattributes", "Cargo.toml", "README.md"}
DEFERRED = ("docs/", "locales/", "shaders/replace/")
MANUAL = ("vodka-port/adapt-source.patch", "vodka-port/shader-source.patch", "vodka-port/gpu-source.patch", "vodka-port/diagnostics-source.patch", "vodka-port/frontend-source.patch", "vodka-port/v071-crash-source.patch", "vodka-port/v071-visual-source.patch", "vodka-port/v071-xess-source.patch", "vodka-port/v071-storage-source.patch", "vodka-port/app-source.patch", "vodka-port/v071-regression-source.patch", "vodka-port/audit-followup-source.patch", "vodka-port/dual-maintenance-source.patch", "vodka-port/v071-perf-visual-source.patch", "vodka-port/heap-counted-mesh-source.patch", "vodka-port/audio-fallback-source.patch", "vodka-port/stream-budget-source.patch")

def run(args, cwd=None, check=True, **kw):
    return subprocess.run(args, cwd=cwd, check=check, **kw)

def git(cwd, *args, **kw):
    return run(["git", *args], cwd=cwd, **kw)

def content(p):
    return p.read_bytes().replace(b"\r\n", b"\n") if p.is_file() else None

def put(p, data):
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_bytes(data)

def paths_and_patches():
    patches = [REPO / "patches" / p for p in (REPO / "patches/series.txt").read_text().splitlines() if p.strip()]
    paths = set()
    for patch in patches:
        for line in patch.read_text(encoding="utf-8", errors="replace").splitlines():
            if line.startswith("diff --git a/") and " b/" in line:
                paths.add(line.split(" b/", 1)[1])
    return sorted(paths), patches

def materialize(vodka, destination, ledger, omit_manual=False):
    if destination.exists():
        raise SystemExit(f"destination already exists: {destination}")
    actual = git(vodka, "rev-parse", "HEAD", capture_output=True, text=True).stdout.strip()
    if actual != VODKA:
        raise SystemExit(f"wrong Vodka revision: {actual}")
    if git(vodka, "status", "--porcelain", capture_output=True, text=True).stdout:
        raise SystemExit("Vodka checkout must be clean")
    destination.mkdir(parents=True)
    files = git(vodka, "ls-files", "-z", capture_output=True).stdout.decode().split("\0")
    for name in filter(None, files):
        if name.startswith(".github/"):
            continue
        p = vodka / name
        if p.is_file():
            target = destination / name
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(p, target)
    paths, patches = paths_and_patches()
    report = {}
    with tempfile.TemporaryDirectory() as d:
        base = Path(d)
        source = REPO / "larp"
        for path in paths:
            p = source / path
            if p.is_file():
                put(base / path, content(p) if p.suffix in {".ps1", ".cmd"} else p.read_bytes())
        for patch in reversed(patches):
            git(base, "apply", "--reverse", "--whitespace=nowarn", str(patch))
        for path in paths:
            a, n, v = content(base / path), content(source / path), content(destination / path)
            if a == n:
                continue
            if path in EXCLUDED or path.startswith(DEFERRED):
                report[path] = {"status": "review-metadata-or-replacement"}
                continue
            if n is None:
                report[path] = {"status": "review-delete"}
                continue
            if v == n:
                report[path] = {"status": "already-present"}
                continue
            if v == a:
                put(destination / path, n)
                report[path] = {"status": "ported-clean"}
                continue
            if v is None or a is None:
                report[path] = {"status": "review-vodka-deletion" if v is None else "review-add-add"}
                continue
            with tempfile.TemporaryDirectory() as tmp:
                temp = Path(tmp)
                for label, data in [("vodka", v), ("base", a), ("nomesh", n)]:
                    (temp / label).write_bytes(data)
                cmd = ["git", "merge-file", "-p", "--diff3", "-L", "VODKA", "-L", "BASE", "-L", "NOMESH",
                       str(temp / "vodka"), str(temp / "base"), str(temp / "nomesh")]
                merge = run(cmd, check=False, capture_output=True)
                if merge.returncode < 0 or merge.returncode > 127:
                    raise RuntimeError(f"merge-file failed for {path}: {merge.stderr!r}")
                if merge.returncode == 0:
                    put(destination / path, merge.stdout)
                    report[path] = {"status": "merged-clean"}
                else:
                    result = re.sub(rb"^<<<<<<< VODKA\n(.*?)^\|\|\|\|\|\|\| BASE\n.*?^=======\n.*?^>>>>>>> NOMESH\n",
                                    lambda m: m.group(1), merge.stdout, flags=re.M | re.S)
                    if b"<<<<<<< VODKA" in result:
                        raise RuntimeError(f"unprocessed conflict markers: {path}")
                    if path != "crates/larp-gpu/src/dlssfg.rs":
                        put(destination / path, result)
                    report[path] = {"status": "partial-vodka-conflicts-retained", "hunks": merge.returncode}
        for item in ["AGENTS.md"]:
            if (source / item).exists():
                shutil.copy2(source / item, destination / item)
    if not omit_manual:
        git(destination, "init", "-q")
        try:
            for patch in (*MANUAL, *(str(p.relative_to(REPO)) for p in sorted((REPO / "vodka-port").glob("upstream-061-*.patch"))), "vodka-port/issue48-49-source.patch", "vodka-port/fg-inputs-source.patch", "vodka-port/all-fg-source.patch", "vodka-port/ditto-sr-source.patch", "vodka-port/crash-shader-guard-source.patch", "vodka-port/xess-fg-sdk302-source.patch", "vodka-port/stage-dxil-source.patch", "vodka-port/client-size-source.patch", "vodka-port/mesh-list-context-source.patch"):
                git(destination, "apply", "--check", str(REPO / patch))
                git(destination, "apply", str(REPO / patch))
                git(destination, "apply", "--reverse", "--check", str(REPO / patch))
        finally:
            shutil.rmtree(destination / ".git")
    if not omit_manual:
        prepare_shader_variants(destination, REPO / "larp" / "shaders" / "replace")
    counts = Counter(x["status"] for x in report.values())
    result = {"vodka_commit": VODKA_TARGET if not omit_manual else VODKA, "replay_scaffold_commit": VODKA, "nomesh_commit": git(REPO, "rev-parse", "HEAD", capture_output=True, text=True).stdout.strip(),
              "production_ready": False, "counts": dict(counts), "unresolved_hunks": sum(x.get("hunks", 0) for x in report.values()),
              "files": report}
    ledger.parent.mkdir(parents=True, exist_ok=True)
    ledger.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({k:v for k,v in result.items() if k != "files"}, indent=2))

def main():
    p = argparse.ArgumentParser()
    p.add_argument("--vodka", required=True, type=Path)
    p.add_argument("--out", required=True, type=Path)
    p.add_argument("--ledger", required=True, type=Path)
    p.add_argument("--omit-manual", action="store_true")
    a = p.parse_args()
    materialize(a.vodka.resolve(), a.out.resolve(), a.ledger.resolve(), a.omit_manual)

if __name__ == "__main__":
    main()
