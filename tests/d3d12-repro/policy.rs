#[path = "../../larp/crates/larp-gpu/src/barriers/scope.rs"]
mod scope;

#[unsafe(no_mangle)]
pub extern "C" fn larp_texture_scope(layout: u32, access: u32, sync: u32) -> u64 {
    let (access, sync) = scope::texture_scope(layout, access, sync);
    (u64::from(access) << 32) | u64::from(sync)
}
