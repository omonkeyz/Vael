use super::host::{Dispatch, Host, Root, View};
use super::{HostShader, lower, validator};
use crate::native::{
    ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
};
use crate::{io, ir, resource, structure};

const S_ENDPGM: u32 = 0xBF81_0000;

fn native_of(body: &[u32], wave64: bool) -> NativeProgram {
    let mut words = vec![
        0xBE85_0380,
        0x3D << 26 | 0x02 << 18 | 8 << 6 | 2,
        125 << 25,
    ];
    words.extend_from_slice(body);
    words.push(S_ENDPGM);
    NativeProgram {
        stage: HwStage::Cs,
        wave64,
        vgprs: 16,
        layout: vec![
            RootParam {
                root: RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 4,
                base_register: 0,
                user_data: 0,
                slot: 0,
            },
            RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 4,
                slot: 1,
            },
        ],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 4,
            user_data: 4,
            slot: 1,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 5 << 1,
            threads: [64, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

fn program(guarded: bool, scaled: bool, wave64: bool) -> Vec<u32> {
    let mut w = vec![0x7E02_0200, 0x3408_0082];
    if scaled {
        w.push(0x3402_0281);
    }
    if guarded {
        w.extend([0x7D88_0001, if wave64 { 0xBE8C_246A } else { 0xBE8C_3C6A }]);
    }
    w.extend([
        0x7E0C_0501,
        0x7E04_0206,
        0x38 << 26 | 0x1C << 18 | 1 << 12,
        0x80 << 24 | 2 << 16 | 2 << 8 | 4,
    ]);
    if guarded {
        w.push(if wave64 { 0xBEFE_040C } else { 0xBEFE_030C });
    }
    w
}

fn lowered(native: &NativeProgram, on: bool) -> (HostShader, super::census::Census) {
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resource::track");
    let io = io::raise(&p, native).expect("io::raise");
    let wave = lower::TEST_HOST_WAVE.replace(Some(32));
    let switches = super::TEST_UNIFORM.replace(Some((on, on)));
    let counting = super::bitcode::census::TEST_ENABLED.replace(true);
    let lowered = lower::lower(&lower::Parts {
        native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    });
    super::TEST_UNIFORM.set(switches);
    super::bitcode::census::TEST_ENABLED.set(counting);
    lower::TEST_HOST_WAVE.set(wave);
    let lowered = lowered.expect("lower");
    let counts = super::census::take(&lowered.dxil).expect("the module's counts");
    let shader = HostShader {
        stage: HwStage::Cs,
        dxil: lowered.dxil,
        user_data: lowered.user_data,
        samplers: lowered.samplers,
        static_samplers: Vec::new(),
        root_cbvs: lowered.root_cbvs,
        root_srvs: lowered.root_srvs,
        root_uavs: lowered.root_uavs,
        root_indexed_views: res.root_indexed_views,
    };
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = shader.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
    (shader, counts)
}

fn count(census: &super::census::Census, kind: &str) -> u32 {
    let at = super::census::KINDS.iter().position(|k| *k == kind).expect("kind");
    census.counts[at]
}

fn dispatched(shader: &HostShader, constants: [u32; 2]) -> Option<Vec<u32>> {
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(host) = Host::new(false) else {
        eprintln!("no SM 6.6 hardware device; not run");
        return None;
    };
    let (root, pso) = host
        .compute_pipeline(shader)
        .unwrap_or_else(|e| panic!("compute_pipeline failed: {e}"));
    let mut ud = vec![0u32; shader.user_data_dwords().max(1) as usize];
    for u in &shader.user_data {
        if u.root == RootType::Constants {
            ud[u.index as usize] = constants.get(u.dword as usize).copied().unwrap_or(0);
        }
    }
    let out = host
        .dispatch(
            &root,
            &pso,
            &Dispatch {
                roots: vec![(0, Root::Constants(ud))],
                views: &[View::RawUav(64)],
                samplers: &[],
                groups: [1, 1, 1],
            },
        )
        .unwrap_or_else(|e| panic!("dispatch failed: {e}"));
    Some(out[0].clone())
}

#[test]
fn a_first_lane_read_of_a_uniform_register_is_the_lanes_own() {
    let mut ran = 0;
    for wave64 in [false, true] {
        for guarded in [false, true] {
            for scaled in [false, true] {
                let native = native_of(&program(guarded, scaled, wave64), wave64);
                let (off, off_counts) = lowered(&native, false);
                let (on, on_counts) = lowered(&native, true);
                let label = format!("wave64 {wave64}, guarded {guarded}, scaled {scaled}");
                assert!(count(&off_counts, "wave_first") > 0, "{label}: the read without the switch");
                assert_eq!(count(&on_counts, "wave_first"), 0, "{label}: the read with the switch");
                assert_eq!(count(&on_counts, "ballot"), 0, "{label}: a ballot with the switch");
                assert!(count(&on_counts, "total") < count(&off_counts, "total"), "{label}: no fewer instructions");
                eprintln!("{label}: {} > {} instructions, {} > 0 first-lane reads, {} > 0 ballots",
                    count(&off_counts, "total"), count(&on_counts, "total"),
                    count(&off_counts, "wave_first"), count(&off_counts, "ballot"));
                for (value, below) in [(0x1234_5678u32, 64u32), (7, 0), (0xFFFF_FFFF, 1), (99, 33), (3, 31), (0x8000_0001, 63)] {
                    let constants = [value, below];
                    let (Some(a), Some(b)) = (dispatched(&off, constants), dispatched(&on, constants)) else {
                        return;
                    };
                    let want = if scaled { value.wrapping_shl(1) } else { value };
                    for (lane, (&x, &y)) in a.iter().zip(&b).enumerate() {
                        assert_eq!(x, y, "{label}: lane {lane}, constants {constants:?}");
                        let runs = !guarded || (lane as u32) < below;
                        assert_eq!(y, if runs { want } else { 0 }, "{label}: lane {lane}, constants {constants:?}");
                    }
                    ran += 1;
                }
            }
        }
    }
    eprintln!("first-lane reads compared on the card: {ran} dispatches");
}
