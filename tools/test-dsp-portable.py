import argparse
import os
import shutil
import subprocess
import tempfile
from pathlib import Path

p = argparse.ArgumentParser()
p.add_argument("source", type=Path)
a = p.parse_args()
src = a.source / "crates/larp-hle/src/modules"
with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    modules = root / "modules"
    modules.mkdir()
    shutil.copy2(src / "dsp.rs", modules / "dsp.rs")
    if (src / "dsp").is_dir():
        shutil.copytree(src / "dsp", modules / "dsp")
    (root / "test.rs").write_text(r'''
#![allow(dead_code, unused_imports, unused_variables, unused_macros, non_snake_case)]
extern crate self as tracing;
extern crate self as windows_sys;
#[macro_export] macro_rules! warn { ($($t:tt)*) => {} }
#[macro_export] macro_rules! trace { ($($t:tt)*) => {} }
#[macro_export] macro_rules! debug { ($($t:tt)*) => {} }
#[macro_export] macro_rules! info { ($($t:tt)*) => {} }
#[macro_export] macro_rules! error { ($($t:tt)*) => {} }
#[macro_export] macro_rules! hle_export { ($($t:tt)*) => { () } }
macro_rules! assert_layout {
    ($t:ty, $size:expr, { $($field:ident: $offset:expr),* $(,)? }) => {{
        assert_eq!(::core::mem::size_of::<$t>(), $size);
        $(assert_eq!(::core::mem::offset_of!($t, $field), $offset);)*
    }};
}
pub struct HleModule { name: &'static str, dlls: &'static [&'static str], exports: Vec<()> }
pub mod Win32 { pub mod System { pub mod Threading {
    pub unsafe fn GetCurrentThread() -> usize { 0 }
    pub unsafe fn SetThreadPriority(_: usize, _: i32) {}
    pub const THREAD_PRIORITY_HIGHEST: i32 = 2;
}}}
mod modules {
    pub mod xasync { pub const E_INVALIDARG: i32 = 0x80070057_u32 as i32; }
    pub mod xgameruntime { pub type HRESULT = i32; pub const S_OK: i32 = 0; }
    pub mod apu {
        pub fn asynchronous() -> bool { false }
        pub fn threads_for(_: usize, _: usize, _: usize) -> usize { 1 }
    }
    pub mod placement { pub fn console_float_mode() {} }
    pub mod dsp;
}
''')
    exe = root / ("test.exe" if os.name == "nt" else "test")
    subprocess.run(["rustc", "--edition", "2024", "--test", str(root / "test.rs"), "-o", str(exe)], check=True)
    env = os.environ.copy()
    env.pop("LARP_DSP_REVERB", None)
    subprocess.run([str(exe)], check=True, env=env)
