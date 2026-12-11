use larp_shader::emit::{MeshEmu, MeshOutput, unpack_vertex_shader};

fn output(name: &str, kind: u8, comp: u8, interp: u8, row: u32, cols: u8, offset: u32) -> MeshOutput {
    MeshOutput {
        name: name.into(),
        index: 0,
        kind,
        comp,
        interp,
        row: Some(row),
        col: 0,
        cols,
        dword_offset: offset,
    }
}

fn main() {
    let mut args = std::env::args_os().skip(1);
    let ps = std::fs::read(args.next().expect("pixel shader path")).expect("read pixel shader");
    let out = args.next().expect("output vertex shader path");
    let mode = args.next();
    if mode.as_deref().is_some_and(|arg| arg == "--amd") {
        larp_shader::emit::set_host_amd(true);
    }
    let emu = MeshEmu {
        threads: 32,
        max_vertices: 3,
        max_primitives: 2,
        vertex_dwords: 8,
        prim_dwords: 1,
        reads_group_id: false,
        vertex_outputs: vec![
            output("SV_Position", 3, 9, 4, 0, 4, 0),
            output("COLOR", 0, 9, 2, 1, 3, 4),
            output("TEXCOORD", 0, 9, 4, 2, 1, 7),
        ],
        prim_outputs: vec![output("MATERIAL", 0, 5, 1, 3, 1, 0)],
    };
    assert_eq!(emu.group_bytes(), 112);
    let dxil = unpack_vertex_shader(&emu, Some(&ps)).expect("production vertex shader");
    let code = if mode.as_deref().is_some_and(|arg| arg == "--guard-gs") {
        larp_shader::emit::mesh_position_guard_gs(&dxil, Some(&ps)).expect("production guarded geometry shader")
    } else { dxil };
    std::fs::write(out, code).expect("write shader");
}
