
use super::bitcode::{Attr, V};
use super::container::SigElement;
use super::shader::{Geometry, Shader};
use crate::ShaderError;
use crate::dxbc::{Container, FourCC};

const MAX_SCALARS: u32 = 1024;

#[derive(Clone, Copy)]
enum Src {
    Pass { id: usize, col: u8 },
    Corner { k: usize, id: usize, col: u8 },
    Weights,
    Primitive,
    Zero,
}

pub fn barycentric_gs(vs: &[u8], ps: &[u8]) -> Result<Vec<u8>, ShaderError> {
    let unsupported = |what| ShaderError::Unsupported { offset: 0, what };
    let sig = |dxil: &[u8], fourcc| -> Result<Vec<SigElement>, ShaderError> {
        let c = Container::parse(dxil)?;
        match c.part(fourcc) {
            Some(part) => super::signature(part.data),
            None => Ok(Vec::new()),
        }
    };
    let mut inputs = sig(vs, FourCC::OSG1)?;
    let ps_inputs = sig(ps, FourCC::ISG1)?;
    let interps = Container::parse(ps)?
        .part(FourCC::PSV0)
        .map(|p| super::mesh_emu::psv_input_interps(p.data))
        .unwrap_or_default();
    if inputs.iter().any(|e| e.row.is_none()) {
        return Err(unsupported("a vertex shader output without a register"));
    }
    validate_raster_signature(&inputs)?;
    for e in &mut inputs {
        e.interp = match (e.kind, e.comp) {
            (3, _) => 4,
            (0 | 6 | 7, 9) => 2,
            (0, _) => 1,
            _ => 0,
        };
        e.usage = (1 << e.cols) - 1;
    }
    for k in 0..inputs.len() {
        let row = inputs[k].row;
        let mode = if inputs.iter().any(|o| o.row == row && o.kind == 0 && o.comp != 9) {
            1
        } else {
            inputs.iter().find(|o| o.row == row).map_or(inputs[k].interp, |o| o.interp)
        };
        if inputs[k].kind == 0 {
            inputs[k].interp = mode;
        }
    }
    let Some(position) = inputs.iter().position(|e| e.kind == 3) else {
        return Err(unsupported("a vertex shader without a position"));
    };

    let find = |of: &SigElement| {
        let matches = |o: &SigElement| {
            let same = if of.kind == 0 {
                o.kind == 0 && o.name.eq_ignore_ascii_case(&of.name) && o.index == of.index
            } else {
                o.kind == of.kind && o.index == of.index
            };
            same && o.cols >= of.cols
        };
        let mut candidates = inputs.iter().enumerate().filter(|(_, o)| matches(o));
        let (id, _) = candidates.next()?;
        if candidates.next().is_none() {
            return Some((id, 0));
        }
        let mut exact = inputs.iter().enumerate().filter(|(_, o)| matches(o) && o.col == of.col);
        let (id, _) = exact.next()?;
        exact.next().is_none().then_some((id, 0))
    };
    let mut outputs: Vec<(SigElement, Src)> = Vec::new();
    let mut described: Vec<bool> = Vec::new();
    for pi in ps_inputs.iter().filter(|e| e.row.is_some()) {
        let mode = interps
            .iter()
            .find(|&&(r, c, k, _)| Some(r) == pi.row && c == pi.col && k == pi.kind)
            .map(|&(_, _, _, m)| m);
        let corner = (pi.kind == 0)
            .then(|| pi.name.strip_prefix(super::lower::EMULATED_CORNER))
            .flatten()
            .and_then(|rest| {
                let (k, name) = rest.split_once('_')?;
                let k: usize = k.parse().ok().filter(|k| (0..=2).contains(k))?;
                Some((k, SigElement { name: name.into(), ..pi.clone() }))
            });
        let (src, interp) = if pi.kind == 0 && pi.name == super::lower::EMULATED_BARYCENTRICS {
            (Src::Weights, mode.unwrap_or(pi.interp.max(2)))
        } else if let Some((k, of)) = corner {
            let (id, col) = find(&of).ok_or_else(|| unsupported("barycentric corner without a vertex output"))?;
            let src = Src::Corner { k, id, col };
            (src, 1)
        } else if pi.kind == 10 {
            (Src::Primitive, 1)
        } else if matches!(pi.kind, 0 | 3 | 4 | 5 | 6 | 7) {
            let src = find(pi).map_or(Src::Zero, |(id, col)| Src::Pass { id, col });
            let fallback = if pi.kind == 3 { 4 } else { pi.interp };
            (src, mode.unwrap_or(fallback))
        } else {
            continue;
        };
        outputs.push((SigElement { interp, usage: (1 << pi.cols) - 1, ..pi.clone() }, src));
        described.push(mode.is_some());
    }
    for k in 0..outputs.len() {
        if described[k] {
            continue;
        }
        let (row, kind) = (outputs[k].0.row, outputs[k].0.kind);
        if let Some(mode) = (0..outputs.len())
            .find(|&j| described[j] && outputs[j].0.row == row && outputs[j].0.kind == kind)
            .map(|j| outputs[j].0.interp)
        {
            outputs[k].0.interp = mode;
        }
    }
    for (id, input) in inputs.iter().enumerate().filter(|(_, input)| matches!(input.kind, 3..=7)) {
        let existing = outputs.iter().position(|(e, _)| e.kind == input.kind && e.index == input.index);
        if let Some(at) = existing {
            let (e, src) = &mut outputs[at];
            if e.comp != input.comp || e.cols > input.cols {
                return Err(unsupported("incompatible rasterizer output in barycentric geometry stage"));
            }
            if input.kind == 3 || input.cols > e.cols {
                e.cols = input.cols;
                if input.kind == 3 { e.col = 0; }
                e.usage = (1 << e.cols) - 1;
                *src = Src::Pass { id, col: 0 };
            }
        } else {
            let mut occupied = [0u8; 32];
            for (e, _) in &outputs {
                let row = e.row.ok_or_else(|| unsupported("unpacked geometry output"))? as usize;
                if row >= 32 || e.col >= 4 || e.cols == 0 || e.cols > 4 - e.col {
                    return Err(unsupported("invalid packed geometry output"));
                }
                occupied[row] |= ((1u8 << e.cols) - 1) << e.col;
            }
            let row = occupied.iter().position(|&mask| mask == 0)
                .ok_or_else(|| unsupported("no row for a rasterizer output in barycentric geometry stage"))? as u32;
            let e = SigElement { row: Some(row), col: 0, ..input.clone() };
            outputs.push((e, Src::Pass { id, col: 0 }));
        }
    }
    if inputs[position].comp != 9 || inputs[position].cols != 4 {
        return Err(unsupported("incomplete position in barycentric geometry stage"));
    }
    let output_signature: Vec<_> = outputs.iter().map(|(e, _)| e.clone()).collect();
    validate_raster_signature(&output_signature)?;
    let scalars: u32 = outputs.iter().map(|(e, _)| u32::from(e.cols)).sum();
    if scalars * 3 > MAX_SCALARS {
        return Err(unsupported("more pixel inputs than a geometry shader emits for a triangle"));
    }

    let mut s = Shader::new(false);
    s.geometry = Some(Geometry { max_vertices: 3 });
    s.inputs = inputs;
    s.outputs = output_signature;
    let b = s.entry;
    let primitive = outputs
        .iter()
        .any(|(_, src)| matches!(src, Src::Primitive))
        .then(|| s.op(b, "primitiveID.i32", Attr::ReadNone, s.t.i32, 108, &[]));
    let stream = s.m.i8(0);
    for vertex in 0..3u32 {
        for (out, (e, src)) in outputs.iter().enumerate() {
            let float = e.comp == 9;
            for c in 0..e.cols {
                let value = match *src {
                    Src::Pass { id, col } => column(&mut s, id, col + c, vertex, float),
                    Src::Corner { k, id, col } => column(&mut s, id, col + c, k as u32, float),
                    Src::Weights => s.m.f32(if u32::from(c) == vertex { 1f32.to_bits() } else { 0 }),
                    Src::Primitive => primitive.unwrap_or_else(|| s.m.i32(0)),
                    Src::Zero => {
                        if float {
                            s.m.f32(0)
                        } else {
                            s.m.i32(0)
                        }
                    }
                };
                let name = if float { "storeOutput.f32" } else { "storeOutput.i32" };
                let args = [s.m.i32(out as u32), s.m.i32(0), s.m.i8(c), value];
                s.op(b, name, Attr::NoUnwind, s.t.void, 5, &args);
            }
        }
        s.op(b, "emitStream", Attr::NoUnwind, s.t.void, 97, &[stream]);
    }
    s.op(b, "cutStream", Attr::NoUnwind, s.t.void, 98, &[stream]);
    s.m.terminate(b, super::bitcode::Term::Ret);
    Ok(s.finish())
}

pub fn mesh_position_guard_gs(vs: &[u8], ps: Option<&[u8]>) -> Result<Vec<u8>, ShaderError> {
    use super::bitcode::{Bin, Cast, Term};
    use super::bitcode::pred;
    let unsupported = |what| ShaderError::Unsupported { offset: 0, what };
    let vs = Container::parse(vs)?;
    let mut inputs = super::signature(vs.part(FourCC::OSG1)
        .ok_or_else(|| unsupported("guard geometry requires a vertex output signature"))?.data)?;
    validate_raster_signature(&inputs)?;
    if inputs.iter().any(|e| !matches!(e.kind, 0 | 3) || !matches!(e.comp, 4 | 5 | 9))
        || inputs.iter().filter(|e| e.kind == 3).count() != 1
        || inputs.iter().map(|e| u32::from(e.cols)).sum::<u32>() * 3 > MAX_SCALARS
    {
        return Err(unsupported("unsupported guard geometry output signature"));
    }
    let position = inputs.iter().position(|e| e.kind == 3 && e.comp == 9 && e.cols == 4)
        .ok_or_else(|| unsupported("guard geometry requires a complete float position"))?;
    let (ps_inputs, interps) = match ps {
        Some(ps) => {
            let ps = Container::parse(ps)?;
            let sig = ps.part(FourCC::ISG1).map(|p| super::signature(p.data)).transpose()?.unwrap_or_default();
            let interps = ps.part(FourCC::PSV0).map(|p| super::mesh_emu::psv_input_interps(p.data)).unwrap_or_default();
            (sig, interps)
        }
        None => (Vec::new(), Vec::new()),
    };
    if ps_inputs.iter().any(|e| !matches!(e.kind, 0 | 3) || (e.kind == 0 && !inputs.iter().any(|i|
        i.kind == e.kind && i.name.eq_ignore_ascii_case(&e.name) && i.index == e.index
        && i.comp == e.comp && i.cols >= e.cols))) {
        return Err(unsupported("guard geometry cannot preserve the pixel signature"));
    }
    for e in &mut inputs {
        e.interp = if e.kind == 3 { 4 } else if e.comp == 9 { 2 } else { 1 };
        e.usage = (1 << e.cols) - 1;
    }
    for k in 0..inputs.len() {
        if inputs[k].kind == 0 && inputs.iter().any(|e| e.row == inputs[k].row && e.comp != 9) {
            inputs[k].interp = 1;
        }
    }
    let mut outputs = inputs.clone();
    for e in &mut outputs {
        if e.kind == 0 {
            let mode = ps_inputs.iter().find(|p| p.kind == 0 && p.name.eq_ignore_ascii_case(&e.name)
                && p.index == e.index && p.col == e.col)
                .and_then(|p| interps.iter().find(|&&(r,c,k,_)| Some(r) == p.row && c == p.col && k == p.kind))
                .map(|&(_,_,_,m)| m);
            if let Some(mode) = mode {
                e.interp = mode;
            } else if ps.is_some() {
                return Err(unsupported("guard geometry without known pixel interpolation"));
            }
        }
    }
    let mut s = Shader::new(false);
    s.geometry = Some(Geometry { max_vertices: 3 });
    s.inputs = inputs;
    s.outputs = outputs.clone();
    let b = s.entry;
    let mask = s.m.i32(0x7f80_0000);
    let mut bad = s.m.bool(false);
    let mut positions = [[s.m.f32(0); 4]; 3];
    for vertex in 0..3u32 {
        for c in 0..4u8 {
            let value = column(&mut s, position, c, vertex, true);
            positions[vertex as usize][c as usize] = value;
            let bits = s.m.cast(b, Cast::Bitcast, value, s.t.i32);
            let exponent = s.m.bin(b, Bin::And, bits, mask);
            let invalid = s.m.cmp(b, pred::EQ, exponent, mask);
            bad = s.m.bin(b, Bin::Or, bad, invalid);
        }
    }
    let stream = s.m.i8(0);
    let row = s.m.i32(0);
    for vertex in 0..3u32 {
        for (id, e) in outputs.iter().enumerate() {
            let float = e.comp == 9;
            for c in 0..e.cols {
                let value = if id == position { positions[vertex as usize][c as usize] }
                    else { column(&mut s, id, c, vertex, float) };
                let safe = if id == position { s.m.f32(if c == 3 { 1f32.to_bits() } else { (-2f32).to_bits() }) }
                    else if float { s.m.f32(0) } else { s.m.i32(0) };
                let value = s.m.select(b, bad, safe, value);
                let args = [s.m.i32(id as u32), row, s.m.i8(c), value];
                s.op(b, if float { "storeOutput.f32" } else { "storeOutput.i32" }, Attr::NoUnwind, s.t.void, 5, &args);
            }
        }
        s.op(b, "emitStream", Attr::NoUnwind, s.t.void, 97, &[stream]);
    }
    s.op(b, "cutStream", Attr::NoUnwind, s.t.void, 98, &[stream]);
    s.m.terminate(b, Term::Ret);
    Ok(s.finish())
}

pub(super) fn validate_raster_signature(elements: &[SigElement]) -> Result<(), ShaderError> {
    let invalid = || ShaderError::Unsupported { offset: 0, what: "invalid or overlapping rasterizer output signature" };
    let mut rows = [0u8; 32];
    for e in elements {
        let row = e.row.ok_or_else(invalid)? as usize;
        if row >= rows.len() || e.col >= 4 || e.cols == 0 || e.cols > 4 - e.col {
            return Err(invalid());
        }
        let mask = ((1u8 << e.cols) - 1) << e.col;
        if rows[row] & mask != 0 {
            return Err(invalid());
        }
        rows[row] |= mask;
    }
    Ok(())
}

fn column(s: &mut Shader, id: usize, col: u8, vertex: u32, float: bool) -> V {
    let e = &s.inputs[id];
    if col >= e.cols {
        return if float { s.m.f32(0) } else { s.m.i32(0) };
    }
    let input_float = e.comp == 9;
    let (name, ty) = if input_float { ("loadInput.f32", s.t.f32) } else { ("loadInput.i32", s.t.i32) };
    let args = [s.m.i32(id as u32), s.m.i32(0), s.m.i8(col), s.m.i32(vertex)];
    let entry = s.entry;
    let v = s.op(entry, name, Attr::ReadNone, ty, 4, &args);
    match (input_float, float) {
        (true, false) => s.m.cast(entry, super::bitcode::Cast::Bitcast, v, s.t.i32),
        (false, true) => s.m.cast(entry, super::bitcode::Cast::Bitcast, v, s.t.f32),
        _ => v,
    }
}

pub fn reads_emulated_barycentrics(ps: &[u8]) -> bool {
    let Ok(c) = Container::parse(ps) else { return false };
    let Some(Ok(inputs)) = c.part(FourCC::ISG1).map(|p| super::signature(p.data)) else { return false };
    inputs.iter().any(|e| {
        e.kind == 0 && (e.name == super::lower::EMULATED_BARYCENTRICS || e.name.starts_with(super::lower::EMULATED_CORNER))
    })
}

#[cfg(test)]
mod tests {
    use super::super::bitcode::{Attr, Bin, Term};
    use super::super::container::SigElement;
    use super::super::shader::Shader;
    use super::{barycentric_gs, reads_emulated_barycentrics};
    use crate::dxbc::{Container, FourCC};

    fn element(name: &str, kind: u8, interp: u8, row: u32, cols: u8) -> SigElement {
        SigElement {
            name: name.into(),
            index: 0,
            kind,
            comp: 9,
            interp,
            row: Some(row),
            col: 0,
            cols,
            usage: (1 << cols) - 1,
            half: false,
        }
    }

    fn vertex() -> Vec<u8> {
        vertex_outputs(vec![
            element("SV_Position", 3, 4, 0, 4),
            element("TEXCOORD", 0, 2, 1, 4),
        ])
    }

    fn vertex_outputs(outputs: Vec<SigElement>) -> Vec<u8> {
        let mut s = Shader::new(false);
        let widths: Vec<_> = outputs.iter().map(|e| e.cols).collect();
        s.outputs = outputs;
        let b = s.entry;
        for (out, width) in widths.into_iter().enumerate() {
            for c in 0..width {
                let args = [
                    s.m.i32(out as u32),
                    s.m.i32(0),
                    s.m.i8(c),
                    s.m.f32(0.5f32.to_bits()),
                ];
                s.op(b, "storeOutput.f32", Attr::NoUnwind, s.t.void, 5, &args);
            }
        }
        s.m.terminate(b, Term::Ret);
        s.finish()
    }

    fn pixel(inputs: Vec<SigElement>) -> Vec<u8> {
        let mut s = Shader::new(true);
        s.outputs = vec![SigElement {
            interp: 0,
            ..element("SV_Target", 16, 0, 0, 4)
        }];
        let count = inputs.len();
        s.inputs = inputs;
        let b = s.entry;
        let mut sum = s.m.f32(0);
        for id in 0..count {
            let args = [
                s.m.i32(id as u32),
                s.m.i32(0),
                s.m.i8(0),
                s.m.undef(s.t.i32),
            ];
            let v = s.op(b, "loadInput.f32", Attr::ReadNone, s.t.f32, 4, &args);
            sum = s.m.bin(b, Bin::Add, sum, v);
        }
        for c in 0..4u8 {
            let args = [s.m.i32(0), s.m.i32(0), s.m.i8(c), sum];
            s.op(b, "storeOutput.f32", Attr::NoUnwind, s.t.void, 5, &args);
        }
        s.m.terminate(b, Term::Ret);
        s.finish()
    }

    fn emulated_inputs() -> Vec<SigElement> {
        vec![
            element("SV_Position", 3, 4, 0, 4),
            element("TEXCOORD", 0, 1, 1, 4),
            element(super::super::lower::EMULATED_BARYCENTRICS, 0, 2, 2, 3),
            element(
                &format!("{}0_TEXCOORD", super::super::lower::EMULATED_CORNER),
                0,
                1,
                3,
                4,
            ),
            element(
                &format!("{}1_TEXCOORD", super::super::lower::EMULATED_CORNER),
                0,
                1,
                4,
                4,
            ),
            element(
                &format!("{}2_TEXCOORD", super::super::lower::EMULATED_CORNER),
                0,
                1,
                5,
                4,
            ),
        ]
    }

    fn signature(dxil: &[u8], part: FourCC) -> Vec<SigElement> {
        let c = Container::parse(dxil).expect("container");
        super::super::signature(c.part(part).expect("signature part").data).expect("signature")
    }

    #[cfg(windows)]
    fn validate_generated(bytes: &[u8]) {
        use super::super::validator::Validator;
        let path = Validator::default_path();
        match Validator::load(path.as_deref()) {
            Ok(mut validator) => validator.validate(&mut bytes.to_vec()).expect("generated shader DXIL validation"),
            Err(e) if std::env::var_os("LARP_DXIL").is_some() => panic!("{e}"),
            Err(e) => eprintln!("DXIL validation unavailable: {e}"),
        }
    }

    #[test]
    fn a_pixel_shader_reading_emulated_barycentrics_is_recognised() {
        assert!(reads_emulated_barycentrics(&pixel(emulated_inputs())));
        let plain = vec![
            element("SV_Position", 3, 4, 0, 4),
            element("TEXCOORD", 0, 2, 1, 4),
        ];
        assert!(!reads_emulated_barycentrics(&pixel(plain)));
    }

    #[test]
    fn all_corner_semantics_are_written() {
        let ps = pixel(emulated_inputs());
        let gs = barycentric_gs(&vertex(), &ps).unwrap();
        #[cfg(windows)]
        validate_generated(&gs);
        let outputs = signature(&gs, FourCC::OSG1);
        for wanted in signature(&ps, FourCC::ISG1) {
            assert!(outputs.iter().any(|e| e.name == wanted.name && e.index == wanted.index && e.cols == wanted.cols));
        }
    }
    #[test]
    fn packed_pixel_corner_links_by_semantic_not_physical_column() {
        let vs = vertex_outputs(vec![
            element("SV_Position", 3, 4, 0, 4),
            element("TEXCOORD", 0, 2, 1, 2),
        ]);
        let ps = pixel(vec![
            element("SV_Position", 3, 4, 0, 4),
            SigElement { col: 2, ..element("TEXCOORD", 0, 1, 1, 2) },
            SigElement { col: 2, ..element("LARPV1_TEXCOORD", 0, 1, 2, 2) },
        ]);
        let gs = barycentric_gs(&vs, &ps).unwrap();
        assert!(signature(&gs, FourCC::OSG1).iter().any(|e| e.name == "LARPV1_TEXCOORD" && e.col == 2 && e.cols == 2));
    }

    #[test]
    fn geometry_preserves_full_position_and_unread_clip_distance() {
        let vs = vertex_outputs(vec![
            element("SV_Position", 3, 4, 0, 4),
            element("TEXCOORD", 0, 2, 1, 4),
            element("SV_ClipDistance", 6, 2, 2, 2),
        ]);
        let ps = pixel(vec![
            element("SV_Position", 3, 4, 0, 2),
            element("LARPV1_TEXCOORD", 0, 1, 1, 4),
        ]);
        let gs = barycentric_gs(&vs, &ps).unwrap();
        let out = signature(&gs, FourCC::OSG1);
        assert!(out.iter().any(|e| e.kind == 3 && e.cols == 4));
        assert!(out.iter().any(|e| e.kind == 6 && e.cols == 2));
    }

    #[test]
    fn guarded_mesh_geometry_preserves_vertex_outputs_and_rejects_unsupported_signatures() {
        let vs = vertex();
        let ps = pixel(vec![
            element("SV_Position", 3, 4, 0, 4),
            element("TEXCOORD", 0, 2, 1, 4),
        ]);
        let gs = super::mesh_position_guard_gs(&vs, Some(&ps)).unwrap();
        #[cfg(windows)]
        validate_generated(&gs);
        let out = signature(&gs, FourCC::OSG1);
        assert!(out.iter().any(|e| e.kind == 3 && e.cols == 4));
        assert!(out.iter().any(|e| e.name == "TEXCOORD" && e.cols == 4));
        let depth = vertex_outputs(vec![element("SV_Position", 3, 4, 0, 4)]);
        let gs = super::mesh_position_guard_gs(&depth, None).unwrap();
        #[cfg(windows)]
        validate_generated(&gs);
        let unsupported = vertex_outputs(vec![
            element("SV_Position", 3, 4, 0, 4),
            element("SV_ClipDistance", 6, 2, 1, 1),
        ]);
        assert!(super::mesh_position_guard_gs(&unsupported, None).is_err());
    }

    #[test]
    fn invalid_raster_signatures_are_rejected() {
        let a = element("A", 0, 1, 31, 2);
        let b = SigElement { col: 2, ..element("B", 0, 1, 31, 2) };
        assert!(super::validate_raster_signature(&[a.clone(), b.clone()]).is_ok());
        assert!(super::validate_raster_signature(&[a.clone(), SigElement { col: 1, ..b.clone() }]).is_err());
        assert!(super::validate_raster_signature(&[SigElement { row: Some(32), ..a.clone() }]).is_err());
        assert!(super::validate_raster_signature(&[SigElement { cols: 0, ..a }]).is_err());
    }

    #[test]
    fn mesh_unpack_produces_synthetic_inputs() {
        use super::super::mesh_emu::{MeshEmu, MeshOutput, unpack_vertex_shader};
        let emu = MeshEmu {
            threads: 32, max_vertices: 3, max_primitives: 1,
            vertex_dwords: 8, prim_dwords: 0, reads_group_id: false,
            vertex_outputs: vec![
                MeshOutput { name: "SV_Position".into(), index: 0, kind: 3, comp: 9, interp: 4, row: Some(0), col: 0, cols: 4, dword_offset: 0 },
                MeshOutput { name: "TEXCOORD".into(), index: 0, kind: 0, comp: 9, interp: 2, row: Some(1), col: 0, cols: 4, dword_offset: 4 },
            ],
            prim_outputs: vec![],
        };
        let ps = pixel(emulated_inputs());
        let vs = unpack_vertex_shader(&emu, Some(&ps)).unwrap();
        #[cfg(windows)]
        validate_generated(&vs);
        let outputs = signature(&vs, FourCC::OSG1);
        for wanted in signature(&ps, FourCC::ISG1) {
            assert!(outputs.iter().any(|e| e.name == wanted.name && e.index == wanted.index && e.cols == wanted.cols));
        }
    }
}
