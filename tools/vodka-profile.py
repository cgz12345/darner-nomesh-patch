import argparse
import json
import os
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[1]
LARP = ROOT / "larp"
PROFILE = "vodka-perf"


def command(args, capture=False, env=None, cwd=LARP):
    if capture:
        return subprocess.check_output(args, cwd=cwd, env=env, text=True).strip()
    subprocess.run(args, cwd=cwd, env=env, check=True)


def identity(target):
    if command(["git", "status", "--porcelain", "--", "larp"], capture=True, cwd=ROOT):
        raise RuntimeError("PGO requires a clean tracked source tree")
    return {
        "commit": command(["git", "rev-parse", "HEAD"], capture=True, cwd=ROOT),
        "rustc": command(["rustc", "-vV"], capture=True),
        "target": target,
    }


def build(target, directory, flags=()):
    env = os.environ.copy()
    env.pop("RUSTFLAGS", None)
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(flags)
    command([
        "cargo", "build", "--locked", "--profile", PROFILE, "-p", "larp",
        "--target", target, "--target-dir", str(directory),
    ], env=env)
    exe = directory / target / PROFILE / ("larp.exe" if "windows" in target else "larp")
    if not exe.is_file():
        raise RuntimeError(f"expected executable not found: {exe}")
    return exe


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("mode", choices=["fat", "generate", "train", "use"])
    parser.add_argument("--target", default="x86_64-pc-windows-msvc")
    parser.add_argument("--work", type=Path, default=LARP / "target" / "vodka-pgo")
    parser.add_argument("--game-args", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if args.game_args and args.mode != "train":
        parser.error("--game-args is only for train")
    directory = args.work.resolve()
    if args.mode == "fat":
        print(build(args.target, directory / "fat"))
        return
    stamp = identity(args.target)
    directory = directory / stamp["commit"] / args.target
    raw = directory / "raw"
    metadata = directory / "identity.json"
    if args.mode == "generate":
        raw.mkdir(parents=True, exist_ok=True)
        if metadata.exists() and json.loads(metadata.read_text()) != stamp:
            raise RuntimeError("PGO identity changed; select a new --work directory")
        metadata.write_text(json.dumps(stamp, indent=2))
        print(build(args.target, directory / "generate", [f"-Cprofile-generate={raw}"]))
        print(f"Raw profiles: {raw}")
        return
    if not metadata.is_file() or json.loads(metadata.read_text()) != stamp:
        raise RuntimeError("generate a profile for this exact revision, compiler and target first")
    if args.mode == "train":
        if not args.game_args:
            parser.error("train requires --game-args followed by the normal larp arguments")
        executable = directory / "generate" / args.target / PROFILE / (
            "larp.exe" if "windows" in args.target else "larp"
        )
        if not executable.is_file():
            raise RuntimeError("instrumented executable missing; run generate first")
        env = os.environ.copy()
        env["LLVM_PROFILE_FILE"] = str(raw / "larp-%m-%p.profraw")
        command([str(executable), *args.game_args], cwd=executable.parent, env=env)
        return
    inputs = sorted(p for p in raw.glob("*.profraw") if p.stat().st_size)
    if not inputs:
        raise RuntimeError("no nonempty .profraw files; run training and exit normally")
    host = next(line.split(": ", 1)[1] for line in stamp["rustc"].splitlines() if line.startswith("host: "))
    sysroot = Path(command(["rustc", "--print", "sysroot"], capture=True))
    tool = sysroot / "lib" / "rustlib" / host / "bin" / (
        "llvm-profdata.exe" if "windows" in host else "llvm-profdata"
    )
    if not tool.is_file():
        raise RuntimeError("install the matching LLVM tools: rustup component add llvm-tools-preview")
    merged = directory / "merged.profdata"
    command([str(tool), "merge", "-o", str(merged), *map(str, inputs)])
    print(build(args.target, directory / "optimized", [
        f"-Cprofile-use={merged}", "-Cllvm-args=-pgo-warn-missing-function",
    ]))


if __name__ == "__main__":
    main()
