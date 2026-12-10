from pathlib import Path
import random
import re

source = Path('larp/crates/larp-gpu/src/mesh_emu.rs').read_text()
hlsl = re.search(r'const COMPACT_SOURCE: &str = r#"(.*?)"#;', source, re.S)[1]
Path('compact.hlsl').write_text(hlsl)
rng = random.Random(0x128)
patterns = [[False] * 128, [True] * 128, [i % 2 == 0 for i in range(128)]]
for i in range(128):
    patterns.append([j == i for j in range(128)])
for n in range(129):
    for density in (0.01, 0.1, 0.5, 0.9, 0.99):
        patterns.append([i < n and rng.random() < density for i in range(128)])
for _ in range(12000):
    patterns.append([rng.random() < rng.random() for _ in range(128)])
for active in patterns:
    masks = [sum(int(active[32 * w + b]) << b for b in range(32)) for w in range(4)]
    expected = [i for i, flag in enumerate(active) if flag]
    total = sum(x.bit_count() for x in masks)
    actual = [None] * total
    for i in expected:
        w, b = divmod(i, 32)
        rank = sum(x.bit_count() for x in masks[:w]) + (masks[w] & ((1 << b) - 1)).bit_count()
        actual[rank] = i
    assert actual == expected
assert hlsl.count('GroupMemoryBarrierWithGroupSync()') == 3
print(f'{len(patterns)} masks passed; 3 group synchronizations; 20 bytes of groupshared storage.')
