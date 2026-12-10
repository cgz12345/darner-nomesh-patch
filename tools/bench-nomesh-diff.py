import argparse
import os
import re
import subprocess
import tempfile
from pathlib import Path

root = Path(__file__).resolve().parents[1]
code = (root / "larp/crates/larp-gpu/src/shadow.rs").read_text(encoding="utf-8-sig")

def extract(name, kind="fn"):
    pat = r"(?m)^((?:#\[[^\n]+\]\n)*)(?:unsafe )?" + kind + " " + name + r"\b"
    m = re.search(pat, code)
    if kind == "const":
        return code[m.start():code.index(";", m.end()) + 1]
    end = code.index("{", m.end()) + 1
    depth = 1
    while depth:
        depth += (code[end] == "{") - (code[end] == "}")
        end += 1
    return code[m.start():end]

parts = [extract("DIFF_CHUNK", "const")]
parts += [extract(n) for n in (
    "first_difference_scalar", "last_difference_scalar", "first_difference_avx2",
    "last_difference_avx2", "first_difference", "last_difference"
)]
parts.append(r'''
use std::{hint::black_box, time::Instant};
type Find = fn(&[u8], &[u8]) -> Option<usize>;

fn trial(first: Find, last: Find, a: &[u8], b: &[u8], n: usize, reps: usize) -> f64 {
    let start = Instant::now();
    let mut sum = 0usize;
    for _ in 0..reps {
        for (x, y) in a.chunks_exact(n).zip(b.chunks_exact(n)) {
            let found = first(black_box(x), black_box(y));
            sum = sum.wrapping_add(found.unwrap_or(usize::MAX));
            if found.is_some() {
                sum = sum.wrapping_add(last(black_box(x), black_box(y)).unwrap());
            }
        }
    }
    black_box(sum);
    start.elapsed().as_nanos() as f64 / (a.len()/n*reps) as f64
}

fn main() {
    let reps: usize = std::env::args().nth(1).unwrap().parse().unwrap();
    let n = 65536;
    let pages = 64;
    let mut seed = 0x9e3779b97f4a7c15u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let a: Vec<u8> = (0..n*pages).map(|_| next() as u8).collect();
    println!("case,old_ns_per_page,new_ns_per_page,speedup");
    for scenario in ["equal", "single-middle", "sparse", "dense", "edge"] {
        let mut b = a.clone();
        for page in b.chunks_exact_mut(n) {
            match scenario {
                "single-middle" => page[n/2] ^= 1,
                "sparse" => for _ in 0..8 { page[n/4 + next() as usize % (n/2)] ^= 1; },
                "dense" => for v in page { *v ^= 1; },
                "edge" => { page[0] ^= 1; page[n-1] ^= 1; },
                _ => (),
            }
        }
        for (x, y) in a.chunks_exact(n).zip(b.chunks_exact(n)) {
            assert_eq!(first_difference(x,y), first_difference_scalar(x,y));
            assert_eq!(last_difference(x,y), last_difference_scalar(x,y));
        }
        let mut old = [0.0;9];
        let mut new = [0.0;9];
        for i in 0..9 {
            let a_run = || trial(first_difference_scalar,last_difference_scalar,&a,&b,n,reps);
            let b_run = || trial(first_difference,last_difference,&a,&b,n,reps);
            if i % 2 == 0 { old[i] = a_run(); new[i] = b_run(); }
            else { new[i] = b_run(); old[i] = a_run(); }
        }
        old.sort_by(f64::total_cmp);
        new.sort_by(f64::total_cmp);
        println!("{scenario},{:.2},{:.2},{:.3}", old[4],new[4],old[4]/new[4]);
    }
}
''')

parser = argparse.ArgumentParser()
parser.add_argument("--reps", type=int, default=300)
args = parser.parse_args()
if args.reps < 1:
    parser.error("--reps must be positive")
with tempfile.TemporaryDirectory(prefix="nomesh-cpu-bench-") as d:
    d = Path(d)
    source = d / "bench.rs"
    binary = d / ("bench.exe" if os.name == "nt" else "bench")
    source.write_text("\n\n".join(parts))
    subprocess.run([os.environ.get("RUSTC", "rustc"), "--edition=2024", "-O", str(source), "-o", str(binary)], check=True)
    subprocess.run([str(binary), str(args.reps)], check=True)
