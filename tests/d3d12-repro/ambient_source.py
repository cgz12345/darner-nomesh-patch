from pathlib import Path
import re

source = Path("larp/crates/larp-gpu/src/ambient.rs").read_text(encoding="utf-8")
hlsl = re.search(r'const SOURCE: &str = r#"(.*?)"#;', source, re.S)[1]
Path("ambient_source.hlsl").write_text(hlsl, encoding="utf-8")
