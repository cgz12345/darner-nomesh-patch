//! Mesh shader emulation (`cs_6_6` + generated unpack `vs_6_6`) for SM 6.6
//! GPUs that lack hardware mesh shaders (`D3D12_MESH_SHADER_TIER_NOT_SUPPORTED`),
//! such as NVIDIA Volta (V100), Pascal (GTX 10xx), and AMD RDNA1 (RX 5000).
//!
//! An emulated mesh shader compiles as a compute shader (`cs_6_6`) with the
//! aligned console threadgroup size `[threads, 1, 1]` and LDS, writing packed
//! primitive indices, per-vertex attributes (`OSG1`), and per-primitive
//! attributes (`PSG1`) into a fixed-stride per-group slice of a raw UAV buffer
//! at `u0, space 3` ([`super::MESH_EMU_SPACE`]):
//!
//! ```text
//! group g (byte offset = g * group_bytes):
//!   [0 .. index_bytes)                 max_primitives x u32 (9-bit v0 | v1<<10 | v2<<20 | edge_flags | cull<<31)
//!   [index_bytes .. prim_offset_bytes) max_vertices x vertex_dwords x u32
//!   [prim_offset_bytes .. group_bytes) max_primitives x prim_dwords x u32
//! ```
//!
//! [`unpack_vertex_shader`] generates the matching `vs_6_6` that reads that raw
//! buffer at `t0, space 3` by `SV_VertexID`, culls bit-31 primitives via quiet
//! `NaN` on `SV_Position`, and emits every vertex and per-primitive attribute in
//! the exact signature layout the title's pixel shader (`ps_6_6`) expects.

use std::collections::BTreeMap;

use super::bitcode::{Attr, Bin, Cast, Term, pred};
use super::container::SigElement;
use super::shader::Shader;
use crate::ShaderError;
use crate::dxbc::{Container, FourCC, u32_at};

/// Sentinel `base_group` value in `b0, space 3` telling an emulated mesh
/// compute shader that reads `SV_GroupID` to look up its per-record group ID
/// in the `slot_map` raw SRV (`t0, space 3`).
pub const INDIRECT_SLOT_MAP_FLAG: u32 = u32::MAX;

/// One vertex or per-primitive attribute stored in the emulated mesh buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeshOutput {
    pub name: String,
    pub index: u32,
    pub kind: u8,
    pub comp: u8,
    pub interp: u8,
    pub row: Option<u32>,
    pub col: u8,
    pub cols: u8,
    /// Dword offset of channel 0 from the start of a vertex or primitive record.
    pub dword_offset: u32,
}

/// Memory layout and metadata emitted by an emulated mesh compute shader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeshEmu {
    pub threads: u32,
    pub max_vertices: u32,
    pub max_primitives: u32,
    pub vertex_dwords: u32,
    pub prim_dwords: u32,
    pub reads_group_id: bool,
    pub vertex_outputs: Vec<MeshOutput>,
    pub prim_outputs: Vec<MeshOutput>,
}

impl MeshEmu {
    /// Bytes reserved per group for packed primitive index words.
    pub fn index_bytes(&self) -> u32 {
        self.max_primitives * 4
    }

    /// Byte offset of vertex attribute records within one group slice.
    pub fn vertex_offset_bytes(&self) -> u32 {
        self.index_bytes()
    }

    /// Stride in bytes of one vertex record.
    pub fn vertex_stride_bytes(&self) -> u32 {
        self.vertex_dwords * 4
    }

    /// Byte offset of per-primitive attribute records within one group slice.
    pub fn prim_offset_bytes(&self) -> u32 {
        self.index_bytes() + self.max_vertices * self.vertex_stride_bytes()
    }

    /// Stride in bytes of one per-primitive record.
    pub fn prim_stride_bytes(&self) -> u32 {
        self.prim_dwords * 4
    }

    /// Total bytes occupied by one threadgroup in the intermediate buffer.
    pub fn group_bytes(&self) -> u32 {
        self.prim_offset_bytes() + self.max_primitives * self.prim_stride_bytes()
    }
}

#[derive(Clone, Copy)]
enum OutputSource {
    Vertex { dword_offset: u32, avail_cols: u8 },
    Prim { dword_offset: u32, avail_cols: u8 },
    Zero,
}

struct UnpackOutput {
    sig: SigElement,
    src: OutputSource,
}

/// Generates a `vs_6_6` DXIL container that unpacks `emu`'s raw buffer (`t0,
/// space 3`) by `SV_VertexID` into the input signature expected by `ps_dxil`
/// (or rasterizer system values only for depth-only pipelines).
pub fn unpack_vertex_shader(emu: &MeshEmu, ps_dxil: Option<&[u8]>) -> Result<Vec<u8>, ShaderError> {
    if emu.max_vertices == 0 || emu.max_primitives == 0 {
        return Err(ShaderError::Unsupported {
            offset: 0,
            what: "an empty mesh shader output",
        });
    }

    let plan = build_output_plan(emu, ps_dxil)?;

    let mut s = Shader::new(false);
    s.inputs = vec![SigElement {
        name: "SV_VertexID".into(),
        index: 0,
        kind: 1,
        comp: 5,
        interp: 0,
        row: Some(0),
        col: 0,
        cols: 1,
        usage: 1,
        half: false,
    }];
    s.outputs = plan.iter().map(|o| o.sig.clone()).collect();

    let buf = s.emu_srv_handle();
    let e = s.entry;
    let i32t = s.t.i32;
    let undef_i32 = s.m.undef(i32t);
    let vid = {
        let zero = s.m.i32(0);
        let z8 = s.m.i8(0);
        s.op(
            e,
            "loadInput.i32",
            Attr::ReadNone,
            i32t,
            4,
            &[zero, zero, z8, undef_i32],
        )
    };

    let k3 = s.m.i32(3);
    let tri = s.m.bin(e, Bin::UDiv, vid, k3);
    let corner = s.m.bin(e, Bin::URem, vid, k3);
    let (group_idx, prim_idx) = if emu.max_primitives == 1 {
        (tri, s.m.i32(0))
    } else {
        let mp = s.m.i32(emu.max_primitives);
        (
            s.m.bin(e, Bin::UDiv, tri, mp),
            s.m.bin(e, Bin::URem, tri, mp),
        )
    };

    let group_stride = s.m.i32(emu.group_bytes());
    let group_base = s.m.bin(e, Bin::Mul, group_idx, group_stride);
    let k2 = s.m.i32(2);
    let prim_byte = s.m.bin(e, Bin::Shl, prim_idx, k2);
    let idx_off = s.m.bin(e, Bin::Add, group_base, prim_byte);

    let idx_load = {
        let mask1 = s.m.i8(1);
        let align4 = s.m.i32(4);
        s.op(
            e,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            s.t.res_ret,
            139,
            &[buf, idx_off, undef_i32, mask1, align4],
        )
    };
    let idx_f = s.m.extract(e, idx_load, 0);
    let packed = s.m.cast(e, Cast::Bitcast, idx_f, i32t);
    let zero_i = s.m.i32(0);
    let culled = s.m.cmp(e, pred::SLT, packed, zero_i);

    let cull_bb = s.m.new_block();
    let draw_bb = s.m.new_block();
    s.m.terminate(e, Term::CondBr(culled, cull_bb, draw_bb));

    // Culled primitive: write a finite, identical off-screen degenerate position
    // (-2, -2, -2, 1) to SV_Position so every corner lies strictly outside the
    // clip frustum (x < -w, y < -w, z < 0) with zero screen area. This avoids
    // NaN rasterizer hangs observed on AMD RDNA 1 (RX 5700 XT) while remaining
    // guaranteed-culled regardless of DepthClipEnable.
    let neg_two_f = s.m.f32((-2.0f32).to_bits());
    let one_f = s.m.f32(1.0f32.to_bits());
    let zero_f_cull = s.m.f32(0);
    for (id, out) in plan.iter().enumerate() {
        for c in 0..out.sig.cols {
            let (suffix, val) = if out.sig.kind == 3 {
                (".f32", if c == 3 { one_f } else { neg_two_f })
            } else if out.sig.comp == 9 {
                (".f32", zero_f_cull)
            } else {
                (".i32", zero_i)
            };
            let id_k = s.m.i32(id as u32);
            let col_k = s.m.i8(c);
            s.op(
                cull_bb,
                &format!("storeOutput{suffix}"),
                Attr::NoUnwind,
                s.t.void,
                5,
                &[id_k, zero_i, col_k, val],
            );
        }
    }
    s.m.terminate(cull_bb, Term::Ret);

    // Active primitive: load vertex and/or per-primitive attributes and store them.
    let needs_vert = plan
        .iter()
        .any(|o| matches!(o.src, OutputSource::Vertex { .. }));
    let needs_prim = plan
        .iter()
        .any(|o| matches!(o.src, OutputSource::Prim { .. }));

    let v_base = if needs_vert {
        let k10 = s.m.i32(10);
        let shift = s.m.bin(draw_bb, Bin::Mul, corner, k10);
        let shifted = s.m.bin(draw_bb, Bin::LShr, packed, shift);
        // 9-bit vertex index per 10-bit corner field; bits 9, 19, 29 are console edge flags.
        let mask = s.m.i32(0x1FF);
        let v_raw = s.m.bin(draw_bb, Bin::And, shifted, mask);
        let mv = s.m.i32(emu.max_vertices);
        let in_bounds = s.m.cmp(draw_bb, pred::IULT, v_raw, mv);
        let last_v = s.m.i32(emu.max_vertices - 1);
        let v_idx = s.m.select(draw_bb, in_bounds, v_raw, last_v);
        let v_stride = s.m.i32(emu.vertex_stride_bytes());
        let v_rel = s.m.bin(draw_bb, Bin::Mul, v_idx, v_stride);
        let v_off_base = s.m.i32(emu.vertex_offset_bytes());
        let v_off = s.m.bin(draw_bb, Bin::Add, v_off_base, v_rel);
        Some(s.m.bin(draw_bb, Bin::Add, group_base, v_off))
    } else {
        None
    };

    let p_base = if needs_prim {
        let p_stride = s.m.i32(emu.prim_stride_bytes());
        let p_rel = s.m.bin(draw_bb, Bin::Mul, prim_idx, p_stride);
        let p_off_base = s.m.i32(emu.prim_offset_bytes());
        let p_off = s.m.bin(draw_bb, Bin::Add, p_off_base, p_rel);
        Some(s.m.bin(draw_bb, Bin::Add, group_base, p_off))
    } else {
        None
    };

    let zero_f = s.m.f32(0);
    let align4 = s.m.i32(4);
    for (id, out) in plan.iter().enumerate() {
        let (base, dword_offset, avail_cols) = match out.src {
            OutputSource::Vertex {
                dword_offset,
                avail_cols,
            } => (v_base.expect("vertex base"), dword_offset, avail_cols),
            OutputSource::Prim {
                dword_offset,
                avail_cols,
            } => (p_base.expect("prim base"), dword_offset, avail_cols),
            OutputSource::Zero => {
                for c in 0..out.sig.cols {
                    let (suffix, val) = if out.sig.comp == 9 {
                        (".f32", zero_f)
                    } else {
                        (".i32", zero_i)
                    };
                    let id_k = s.m.i32(id as u32);
                    let col_k = s.m.i8(c);
                    s.op(
                        draw_bb,
                        &format!("storeOutput{suffix}"),
                        Attr::NoUnwind,
                        s.t.void,
                        5,
                        &[id_k, zero_i, col_k, val],
                    );
                }
                continue;
            }
        };

        let load_cols = out.sig.cols.min(avail_cols).min(4);
        let loaded = if load_cols > 0 {
            let addr = if dword_offset == 0 {
                base
            } else {
                let disp = s.m.i32(dword_offset * 4);
                s.m.bin(draw_bb, Bin::Add, base, disp)
            };
            let mask = s.m.i8((1u8 << load_cols) - 1);
            Some(s.op(
                draw_bb,
                "rawBufferLoad.f32",
                Attr::ReadOnly,
                s.t.res_ret,
                139,
                &[buf, addr, undef_i32, mask, align4],
            ))
        } else {
            None
        };

        for c in 0..out.sig.cols {
            let (suffix, val) = match loaded {
                Some(agg) if c < load_cols => {
                    let f = s.m.extract(draw_bb, agg, u32::from(c));
                    if out.sig.comp == 9 {
                        (".f32", f)
                    } else {
                        (".i32", s.m.cast(draw_bb, Cast::Bitcast, f, i32t))
                    }
                }
                _ if out.sig.comp == 9 => (".f32", zero_f),
                _ => (".i32", zero_i),
            };
            let id_k = s.m.i32(id as u32);
            let col_k = s.m.i8(c);
            s.op(
                draw_bb,
                &format!("storeOutput{suffix}"),
                Attr::NoUnwind,
                s.t.void,
                5,
                &[id_k, zero_i, col_k, val],
            );
        }
    }
    s.m.terminate(draw_bb, Term::Ret);
    Ok(s.finish())
}

fn build_output_plan(
    emu: &MeshEmu,
    ps_dxil: Option<&[u8]>,
) -> Result<Vec<UnpackOutput>, ShaderError> {
    let mut plan = Vec::new();
    let mut occupied: BTreeMap<u32, u8> = BTreeMap::new();
    let mut next_row: u32 = 0;

    fn occupy(occupied: &mut BTreeMap<u32, u8>, next_row: &mut u32, row: u32, col: u8, cols: u8) {
        let mask = ((1u8 << cols.min(4)) - 1) << col.min(3);
        *occupied.entry(row).or_default() |= mask;
        *next_row = (*next_row).max(row + 1);
    }

    let mut emitted_sys: Vec<(u8, u32)> = Vec::new();

    if let Some(ps_bytes) = ps_dxil {
        let c = Container::parse(ps_bytes)?;
        let ps_inputs = match c.part(FourCC::ISG1) {
            Some(part) => super::signature(part.data)?,
            None => Vec::new(),
        };
        let ps_interps = c
            .part(FourCC::PSV0)
            .map(|p| psv_input_interps(p.data))
            .unwrap_or_default();

        for pi in &ps_inputs {
            if !matches!(pi.kind, 0 | 3 | 4 | 5 | 6 | 7) {
                continue;
            }
            let (found, from_prim) = match find_mesh_output(&emu.vertex_outputs, pi) {
                Some(o) => (Some(o), false),
                None => match find_mesh_output(&emu.prim_outputs, pi) {
                    Some(o) => (Some(o), true),
                    None => (None, false),
                },
            };
            let row = pi.row.unwrap_or(next_row);
            let (col, cols) = if pi.kind == 3 {
                (0, 4)
            } else {
                (pi.col, pi.cols)
            };
            let src = match found {
                Some(o) if pi.kind == 3 => OutputSource::Vertex {
                    dword_offset: o.dword_offset,
                    avail_cols: o.cols,
                },
                Some(o) if col >= o.col && (col - o.col) < o.cols => {
                    let skip = u32::from(col - o.col);
                    let avail_cols = o.cols - skip as u8;
                    let dword_offset = o.dword_offset + skip;
                    if from_prim {
                        OutputSource::Prim {
                            dword_offset,
                            avail_cols,
                        }
                    } else {
                        OutputSource::Vertex {
                            dword_offset,
                            avail_cols,
                        }
                    }
                }
                _ => OutputSource::Zero,
            };

            let ps_interp = ps_interps
                .iter()
                .find(|&&(r, c, k, _)| r == row && c == pi.col && k == pi.kind)
                .map(|&(_, _, _, m)| m)
                .unwrap_or(0);
            let interp = match pi.kind {
                3 => 4,
                4 | 5 => 1,
                6 | 7 => 2,
                _ => match ps_interp {
                    1 => 1,
                    2 | 3 | 6 => 2,
                    4 | 5 | 7 => 4,
                    _ if from_prim => 1,
                    _ if pi.comp == 9 => 2,
                    _ => 1,
                },
            };

            if pi.kind != 0 {
                emitted_sys.push((pi.kind, pi.index));
            }
            occupy(&mut occupied, &mut next_row, row, col, cols);
            plan.push(UnpackOutput {
                sig: SigElement {
                    name: pi.name.clone(),
                    index: pi.index,
                    kind: pi.kind,
                    comp: pi.comp,
                    interp,
                    row: Some(row),
                    col,
                    cols,
                    usage: (1u8 << cols) - 1,
                    half: false,
                },
                src,
            });
        }
    }

    for (outputs, from_prim) in [(&emu.vertex_outputs, false), (&emu.prim_outputs, true)] {
        for o in outputs {
            if !matches!(o.kind, 3..=7) {
                continue;
            }
            if emitted_sys.contains(&(o.kind, o.index)) {
                continue;
            }
            emitted_sys.push((o.kind, o.index));
            let mask = ((1u8 << o.cols.min(4)) - 1) << o.col.min(3);
            let (row, col) = match o.row {
                Some(r) if (occupied.get(&r).copied().unwrap_or(0) & mask) == 0 => (r, o.col),
                _ => (next_row, 0),
            };
            occupy(&mut occupied, &mut next_row, row, col, o.cols);
            let interp = match o.kind {
                3 => 4,
                4 | 5 => 1,
                _ if from_prim => 1,
                _ => 2,
            };
            let src = if from_prim {
                OutputSource::Prim {
                    dword_offset: o.dword_offset,
                    avail_cols: o.cols,
                }
            } else {
                OutputSource::Vertex {
                    dword_offset: o.dword_offset,
                    avail_cols: o.cols,
                }
            };
            plan.push(UnpackOutput {
                sig: SigElement {
                    name: o.name.clone(),
                    index: o.index,
                    kind: o.kind,
                    comp: o.comp,
                    interp,
                    row: Some(row),
                    col,
                    cols: o.cols,
                    usage: (1u8 << o.cols) - 1,
                    half: false,
                },
                src,
            });
        }
    }

    if !plan.iter().any(|o| o.sig.kind == 3) {
        let row = next_row;
        plan.push(UnpackOutput {
            sig: SigElement {
                name: "SV_Position".into(),
                index: 0,
                kind: 3,
                comp: 9,
                interp: 4,
                row: Some(row),
                col: 0,
                cols: 4,
                usage: 0xF,
                half: false,
            },
            src: OutputSource::Zero,
        });
    }

    Ok(plan)
}

fn find_mesh_output<'a>(outputs: &'a [MeshOutput], pi: &SigElement) -> Option<&'a MeshOutput> {
    if pi.kind != 0 {
        return outputs
            .iter()
            .find(|o| o.kind == pi.kind && o.index == pi.index);
    }
    if let Some(row) = pi.row {
        if let Some(o) = outputs.iter().find(|o| {
            o.kind == 0 && o.row == Some(row) && pi.col >= o.col && pi.col < o.col + o.cols
        }) {
            return Some(o);
        }
    }
    outputs
        .iter()
        .find(|o| o.kind == 0 && o.name.eq_ignore_ascii_case(&pi.name) && o.index == pi.index)
}

/// Reads `(row, start_col, semantic_kind, interp_mode)` from a PSV0 part's input
/// signature table (best-effort; returns empty on unknown layout).
fn psv_input_interps(psv: &[u8]) -> Vec<(u32, u8, u8, u8)> {
    let mut out = Vec::new();
    let Some(info_size) = u32_at(psv, 0).ok().map(|n| n as usize) else {
        return out;
    };
    let mut off = 4usize.checked_add(info_size).unwrap_or(usize::MAX);
    let Some(res_count) = u32_at(psv, off).ok().map(|n| n as usize) else {
        return out;
    };
    off += 4;
    if res_count > 0 {
        let Some(res_size) = u32_at(psv, off).ok().map(|n| n as usize) else {
            return out;
        };
        off = off.saturating_add(4 + res_count.saturating_mul(res_size));
    }
    let Some(str_size) = u32_at(psv, off).ok().map(|n| n as usize) else {
        return out;
    };
    off = off.saturating_add(4 + str_size);
    let Some(idx_count) = u32_at(psv, off).ok().map(|n| n as usize) else {
        return out;
    };
    off = off.saturating_add(4 + idx_count.saturating_mul(4));
    let Some(sig_count) = u32_at(psv, off).ok().map(|n| n as usize) else {
        return out;
    };
    off += 4;
    if sig_count == 0 {
        return out;
    }
    let Some(sig_size) = u32_at(psv, off).ok().map(|n| n as usize) else {
        return out;
    };
    off += 4;
    if sig_size < 32 {
        return out;
    }
    // Info header (v1+): sig_input_elements is at byte offset 4 + 32 + 4 = 40 (u8).
    let in_count = psv.get(4 + 32).copied().unwrap_or(0) as usize;
    let take = in_count.min(sig_count);
    for i in 0..take {
        let e = off + i * sig_size;
        if e + 32 > psv.len() {
            break;
        }
        let start_row = psv[e + 8] as u32;
        let start_col = psv[e + 9] & 3;
        let kind = psv[e + 12];
        let interp = psv[e + 14];
        out.push((start_row, start_col, kind, interp));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_emu() -> MeshEmu {
        MeshEmu {
            threads: 64,
            max_vertices: 64,
            max_primitives: 64,
            vertex_dwords: 4,
            prim_dwords: 0,
            reads_group_id: false,
            vertex_outputs: vec![MeshOutput {
                name: "SV_Position".into(),
                index: 0,
                kind: 3,
                comp: 9,
                interp: 4,
                row: Some(0),
                col: 0,
                cols: 4,
                dword_offset: 0,
            }],
            prim_outputs: Vec::new(),
        }
    }

    #[test]
    fn unpack_vs_depth_only_builds_valid_dxil_container() {
        let emu = sample_emu();
        let dxil = unpack_vertex_shader(&emu, None).expect("unpack vs");
        let c = Container::parse(&dxil).expect("valid dxbc container");
        let isg = super::super::signature(c.part(FourCC::ISG1).expect("ISG1").data).unwrap();
        let osg = super::super::signature(c.part(FourCC::OSG1).expect("OSG1").data).unwrap();
        assert_eq!(isg.len(), 1);
        assert_eq!(isg[0].name, "SV_VertexID");
        assert!(osg.iter().any(|e| e.kind == 3 && e.cols == 4));
    }

    #[test]
    fn group_bytes_layout_is_consistent() {
        let emu = sample_emu();
        assert_eq!(emu.index_bytes(), 256);
        assert_eq!(emu.vertex_offset_bytes(), 256);
        assert_eq!(emu.vertex_stride_bytes(), 16);
        assert_eq!(emu.prim_offset_bytes(), 256 + 64 * 16);
        assert_eq!(emu.group_bytes(), 256 + 64 * 16);
    }
}
