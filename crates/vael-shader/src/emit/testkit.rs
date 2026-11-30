use super::bitcode::{Attr, Term};
use super::container::SigElement;
use super::{FormInfo, HostShader, MeshForm, emit, lower};
use crate::dxbc::{Container, FourCC};
use crate::native::{HwStage, NativeProgram, StageIo, Usage, VsOutput};
use crate::{io, ir, resource, structure};

const CULL: u32 = 1 << 31;

fn element(name: &str, kind: u8, comp: u8, interp: u8, row: u32, cols: u8) -> SigElement {
    SigElement {
        name: name.into(),
        index: 0,
        kind,
        comp,
        interp,
        row: Some(row),
        col: 0,
        cols,
        usage: 0,
        half: false,
    }
}

pub fn program(count_base: u32, cull_odd: bool) -> Vec<u32> {
    program_with(count_base, cull_odd, 0, 0)
}

pub fn program_with(count_base: u32, cull_odd: bool, params: u32, heavy: u32) -> Vec<u32> {
    let mut w = vec![
        0xD765_0001, 0x0001_00C1,
        0x3604_0287,
        0x2C06_0283,
        0x7E04_0D02,
        0x7E06_0D03,
        0x1008_04FF, 0.25f32.to_bits(),
        0x0608_08FF, (-0.9f32).to_bits(),
        0x100A_06F0,
        0x060A_0AFF, (-0.8f32).to_bits(),
        0x2C1A_0A85,
        0x361A_1A83,
        0x7E1A_0D0D,
        0x101A_1AFF, 0.03f32.to_bits(),
        0x0608_1B04,
        0x7E0C_02F0,
        0x7E0E_02F2,
        0x4A10_0281,
        0x4A14_0288,
        0x3410_108A,
        0x3414_1494,
        0x3812_1101,
        0x3812_1509,
        0x2C18_0A84,
        0x3618_188F,
        0x4A16_1901,
        0x4A16_16FF, count_base,
        0x7E04_050B,
        0x7D88_0202,
        0x0212_12FF, CULL,
    ];
    if cull_odd {
        w.extend([0x3618_0281, 0x7D84_1880, 0x0212_12FF, CULL]);
    }
    if heavy > 0 {
        w.extend([0x7E1C_0305, 0x7E1E_0306]);
        for _ in 0..heavy {
            w.extend([0x101C_1D0E, 0x101E_1F0F]);
        }
        w.extend([0x5608_1EFF, 1.0e-30f32.to_bits(), 0x7C08_1EFF, 2.0f32.to_bits(), 0x0212_12FF, CULL]);
    }
    w.extend([0xF800_0941, 0x0000_0009, 0xF800_0201, 0x0000_0001]);
    let attribute = if heavy > 0 { 0x0E0E_0E0E } else { 0x0706_0504 };
    for k in 1..=params {
        w.extend([0xF800_020F + 0x10 * k, attribute]);
    }
    w.extend([0xF800_08CF, 0x0706_0504, 0xBF81_0000]);
    w
}

pub fn synth(words: &[u32], threads: u32, max_vertices: u32, max_primitives: u32, form: MeshForm) -> Result<(HostShader, Option<FormInfo>), String> {
    synth_with(words, threads, max_vertices, max_primitives, form, 0)
}

pub fn synth_with(words: &[u32], threads: u32, max_vertices: u32, max_primitives: u32, form: MeshForm, params: u8) -> Result<(HostShader, Option<FormInfo>), String> {
    let mut rows = vec![VsOutput { usage: Usage::Generic, row: 1, param: 0, fp16: false, pack2: false }];
    let mut outputs = vec![element("SV_Position", 3, 9, 0, 0, 4), element("TEXCOORD", 0, 5, 0, 1, 1)];
    for k in 1..=params {
        rows.push(VsOutput { usage: Usage::Generic, row: 1 + k, param: k, fp16: false, pack2: false });
        let mut e = element("TEXCOORD", 0, 9, 0, 1 + u32::from(k), 4);
        e.index = u32::from(k);
        outputs.push(e);
    }
    let native = NativeProgram {
        stage: HwStage::Ms,
        wave64: false,
        vgprs: if params > 0 { 16 } else { 14 },
        layout: vec![],
        used: vec![],
        io: StageIo::Ms(crate::native::MeshIo {
            outputs: rows,
            clip_cntl: 0,
            threads,
            max_vertices,
            max_primitives,
            topology: 2,
            lds_bytes: 0,
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let osg1 = super::container::signature(&outputs, false);
    let bytes = crate::dxbc::build(&[(FourCC::OSG1, &osg1)]);
    let c = Container::parse(&bytes).map_err(|e| e.to_string())?;
    let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).map_err(|e| e.to_string())?;
    let st = structure::structure(&p).map_err(|e| e.to_string())?;
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).map_err(|e| e.to_string())?;
    let io = io::raise(&p, &native).map_err(|e| e.to_string())?;
    let (done, info) = lower::with_form(form, || emit(&c, &native, &p, &st, &io, &res));
    Ok((done.map_err(|e| e.to_string())?, info))
}

pub fn probe_ps() -> HostShader {
    probe_ps_with(0)
}

pub fn probe_ps_with(params: u8) -> HostShader {
    let mut s = super::shader::Shader::new(true);
    let b = s.entry;
    s.inputs = vec![element("SV_Position", 3, 9, 4, 0, 4), element("TEXCOORD", 0, 5, 1, 1, 1)];
    s.inputs[0].usage = 0xF;
    s.inputs[1].usage = 1;
    for k in 1..=params {
        let mut e = element("TEXCOORD", 0, 9, 1, 1 + u32::from(k), 4);
        e.index = u32::from(k);
        e.usage = 0xF;
        s.inputs.push(e);
    }
    let i32t = s.t.i32;
    let f32t = s.t.f32;
    let undef = s.m.undef(i32t);
    let attr = {
        let args = [s.m.i32(1), s.m.i32(0), s.m.i8(0), undef];
        s.op(b, "loadInput.i32", Attr::ReadNone, i32t, 4, &args)
    };
    let mut attr = attr;
    for k in 1..=params {
        for col in 0..4u8 {
            let args = [s.m.i32(u32::from(1 + k)), s.m.i32(0), s.m.i8(col), undef];
            let f = s.op(b, "loadInput.f32", Attr::ReadNone, f32t, 4, &args);
            let i = s.m.cast(b, super::bitcode::Cast::Bitcast, f, i32t);
            attr = s.m.bin(b, super::bitcode::Bin::Xor, attr, i);
        }
    }
    let mut values = vec![attr];
    for col in 0..3u8 {
        let args = [s.m.i32(0), s.m.i32(0), s.m.i8(col), undef];
        let f = s.op(b, "loadInput.f32", Attr::ReadNone, f32t, 4, &args);
        values.push(s.m.cast(b, super::bitcode::Cast::Bitcast, f, i32t));
    }
    for (col, v) in values.into_iter().enumerate() {
        let args = [s.m.i32(0), s.m.i32(0), s.m.i8(col as u8), v];
        s.op(b, "storeOutput.i32", Attr::NoUnwind, s.t.void, 5, &args);
    }
    let mut target = element("SV_Target", 16, 5, 0, 0, 4);
    target.usage = 0xF;
    s.outputs = vec![target];
    s.m.terminate(b, Term::Ret);
    HostShader {
        stage: HwStage::Ps,
        dxil: s.finish(),
        user_data: Vec::new(),
        samplers: Vec::new(),
        static_samplers: Vec::new(),
        root_cbvs: Vec::new(),
        root_srvs: Vec::new(),
        root_uavs: Vec::new(),
        root_indexed_views: Vec::new(),
    }
}
