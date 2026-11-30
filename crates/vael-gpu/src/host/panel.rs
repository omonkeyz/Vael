mod font;
mod sensors;

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{PCSTR, s};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F3};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use self::font::Atlas;
use self::sensors::Snapshot;
use super::{Host, HostList, transition};

const EVERY: Duration = Duration::from_millis(500);
const MAX_INST: usize = 1536;
const INST_BYTES: usize = 64;
const RING: usize = 512;
const SECONDS: usize = 30;

const LABEL: [f32; 3] = [0.56, 0.84, 1.0];
const VALUE: [f32; 3] = [1.0, 1.0, 1.0];
const UNIT: [f32; 3] = [0.66, 0.80, 0.94];
const GRAPH: [f32; 3] = [0.56, 0.86, 1.0];
const SCALES: [f32; 10] = [8.33, 16.67, 33.33, 50.0, 66.67, 100.0, 200.0, 500.0, 1000.0, 5000.0];

const HLSL: &str = r#"#define RS "RootConstants(num32BitConstants=5, b0), SRV(t0), SRV(t1)"
cbuffer C : register(b0) { float2 inv; uint aw; uint texels; uint lin; };
struct Q { float4 a; float4 uv; float4 col; float4 p; };
StructuredBuffer<Q> qs : register(t0);
ByteAddressBuffer atlas : register(t1);
struct V { float4 pos : SV_Position; float2 uv : TEXCOORD0; float4 col : COLOR0; nointerpolation uint kind : KIND0; };
[RootSignature(RS)]
V vs_main(uint vid : SV_VertexID, uint iid : SV_InstanceID) {
    Q q = qs[iid];
    float2 c = float2((vid == 1 || vid == 2 || vid == 4) ? 1.0 : 0.0, (vid == 2 || vid == 4 || vid == 5) ? 1.0 : 0.0);
    uint kind = min((uint)max(q.p.x, 0.0), 2u);
    float2 pos;
    if (kind == 2) {
        float2 d = q.a.zw - q.a.xy;
        d /= max(length(d), 1e-4);
        float2 n = float2(-d.y, d.x);
        float h = q.p.y * 0.5;
        pos = lerp(q.a.xy - d * h, q.a.zw + d * h, c.x) + n * (c.y * 2.0 - 1.0) * h;
    } else {
        pos = lerp(q.a.xy, q.a.zw, c);
    }
    V o;
    o.pos = float4(pos.x * inv.x * 2.0 - 1.0, 1.0 - pos.y * inv.y * 2.0, 0.0, 1.0);
    o.uv = lerp(q.uv.xy, q.uv.zw, c);
    o.col = float4(lin != 0 ? pow(abs(q.col.rgb), 2.2) : q.col.rgb, q.col.a);
    o.kind = kind;
    return o;
}
[RootSignature(RS)]
float4 ps_main(V i) : SV_Target {
    if (i.kind == 1) {
        uint2 t = (uint2)i.uv;
        uint v = atlas.Load(min(t.y * aw + min(t.x, aw - 1), texels - 1) * 4);
        float f = (v & 255) / 255.0;
        float o = ((v >> 8) & 255) / 255.0;
        return float4(i.col.rgb * f, max(f, o * i.col.a));
    }
    return float4(i.col.rgb * i.col.a, i.col.a);
}
"#;

fn starts_shown(value: Option<&OsStr>) -> bool {
    value.is_none_or(|v| v != "0")
}

pub(super) fn shown() -> &'static AtomicBool {
    static SHOWN: OnceLock<AtomicBool> = OnceLock::new();
    SHOWN.get_or_init(|| AtomicBool::new(starts_shown(std::env::var_os("VAEL_PANEL").as_deref())))
}

fn pressed() -> bool {
    static DOWN: AtomicBool = AtomicBool::new(false);
    let down = unsafe { GetAsyncKeyState(i32::from(VK_F3)) } < 0;
    if DOWN.swap(down, Ordering::Relaxed) || !down {
        return false;
    }
    let mut process = 0;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    process == std::process::id()
}

struct Timing {
    last: Option<f64>,
    ring: [f32; RING],
    head: usize,
    count: usize,
    win_start: f64,
    win_frames: u32,
    cur_fps: Option<f32>,
    cur_ft: Option<f32>,
    sec_start: f64,
    sec_frames: u32,
    secs: VecDeque<f32>,
}

impl Timing {
    fn new() -> Timing {
        Timing {
            last: None,
            ring: [0.0; RING],
            head: 0,
            count: 0,
            win_start: 0.0,
            win_frames: 0,
            cur_fps: None,
            cur_ft: None,
            sec_start: 0.0,
            sec_frames: 0,
            secs: VecDeque::new(),
        }
    }

    fn tick(&mut self, now: f64) {
        let Some(last) = self.last.filter(|&l| now - l <= 2.0) else {
            self.last = Some(now);
            self.win_start = now;
            self.win_frames = 0;
            self.sec_start = now;
            self.sec_frames = 0;
            return;
        };
        self.last = Some(now);
        self.ring[self.head] = ((now - last) * 1000.0) as f32;
        self.head = (self.head + 1) % RING;
        self.count = (self.count + 1).min(RING);
        self.win_frames += 1;
        self.sec_frames += 1;
        if now - self.win_start >= 0.25 {
            let ms = (now - self.win_start) * 1000.0;
            self.cur_fps = Some((f64::from(self.win_frames) * 1000.0 / ms) as f32);
            self.cur_ft = Some((ms / f64::from(self.win_frames)) as f32);
            self.win_start = now;
            self.win_frames = 0;
        }
        if now - self.sec_start >= 1.0 {
            self.secs.push_back((f64::from(self.sec_frames) / (now - self.sec_start)) as f32);
            if self.secs.len() > SECONDS {
                self.secs.pop_front();
            }
            self.sec_start = now;
            self.sec_frames = 0;
        }
    }

    fn graph(&self) -> Vec<f32> {
        let n = self.count;
        (0..n).map(|i| self.ring[(self.head + RING - n + i) % RING]).collect()
    }
}

#[derive(Clone, Copy, Default)]
struct Counters([u64; COUNTERS]);

const COUNTERS: usize = 2;

impl Counters {
    fn now() -> Counters {
        Counters([crate::draw::drawn(), crate::draw::dropped_now()])
    }

    fn since(self, before: Counters, frames: f64) -> [f64; COUNTERS] {
        let mut out = [0.0; COUNTERS];
        for (i, out) in out.iter_mut().enumerate() {
            let (was, is) = (before.0[i], self.0[i]);
            *out = if is >= was { is - was } else { is } as f64 / frames;
        }
        out
    }
}

fn process_memory() -> Option<(u64, u64)> {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) } != 0;
    ok.then_some((c.WorkingSetSize as u64, c.PagefileUsage as u64))
}

#[derive(Clone, Copy, Default)]
struct Extra {
    draws: Option<f32>,
    dropped: Option<f32>,
    memory: Option<(u64, u64)>,
    video: Option<[u64; 4]>,
    per: u32,
}

type Rows = Vec<(String, Vec<(String, &'static str)>)>;

fn num(v: Option<f32>, prec: usize) -> String {
    match v {
        Some(v) if v.is_finite() => format!("{v:.prec$}"),
        _ => "--".into(),
    }
}

fn gb(bytes: Option<u64>) -> String {
    num(bytes.map(|b| (b as f64 / (1u64 << 30) as f64) as f32), 1)
}

fn base_rows(s: &Snapshot, t: &Timing) -> Rows {
    let (mn, avg, mx) = if t.secs.is_empty() {
        (None, None, None)
    } else {
        let mn = t.secs.iter().copied().fold(f32::MAX, f32::min);
        let mx = t.secs.iter().copied().fold(0.0f32, f32::max);
        (Some(mn), Some(t.secs.iter().sum::<f32>() / t.secs.len() as f32), Some(mx))
    };
    let minavg = match (mn, avg) {
        (Some(a), Some(b)) => format!("{a:.0}/{b:.0}"),
        _ => "--/--".into(),
    };
    vec![
        (s.cpu_name.clone().unwrap_or_else(|| "CPU".into()), vec![(num(s.cpu_usage, 0), "%"), (num(s.cpu_temp, 0), "°C"), (num(s.cpu_mhz, 0), "MHz")]),
        (
            s.gpu_name.clone().unwrap_or_else(|| "GPU".into()),
            vec![(num(s.gpu_usage, 0), "%"), (num(s.gpu_temp, 0), "°C"), (num(s.gpu_mhz, 0), "MHz"), (num(s.vram_mb, 0), "MB")],
        ),
        ("FPS".into(), vec![(num(t.cur_fps, 0), ""), (minavg, ""), (num(mx, 0), "")]),
        ("Frametime".into(), vec![(num(t.cur_ft, 1), "ms")]),
    ]
}

fn generated(fps: Option<f32>, per: u32) -> Vec<(String, &'static str)> {
    match per {
        0 | 1 => vec![("off".into(), "")],
        per => vec![(per.to_string(), "x"), (num(fps.map(|f| f * per as f32), 0), "FPS")],
    }
}

fn extra_rows(e: &Extra, fps: Option<f32>) -> Rows {
    vec![
        ("Draws".into(), vec![(num(e.draws, 0), ""), (num(e.dropped, 0), "dropped")]),
        ("RAM".into(), vec![(gb(e.memory.map(|m| m.1)), "GB"), (gb(e.memory.map(|m| m.0)), "GB")]),
        ("VRAM".into(), vec![(gb(e.video.map(|v| v[1])), "GB"), (gb(e.video.map(|v| v[0])), "GB"), (gb(e.video.map(|v| v[3])), "GB")]),
        ("Frame gen".into(), generated(fps, e.per)),
    ]
}

fn scale_for(peak: f32) -> f32 {
    SCALES.into_iter().find(|&s| s >= peak).unwrap_or(peak.max(1.0))
}

struct Builder<'a> {
    q: Vec<[f32; 16]>,
    font: &'a Atlas,
}

impl Builder<'_> {
    fn push(&mut self, v: [f32; 16]) {
        if self.q.len() < MAX_INST {
            self.q.push(v);
        }
    }

    fn rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, c: [f32; 3], a: f32) {
        self.push([x0, y0, x1, y1, 0.0, 0.0, 0.0, 0.0, c[0], c[1], c[2], a, 0.0, 0.0, 0.0, 0.0]);
    }

    fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, w: f32, c: [f32; 3], a: f32) {
        self.push([x0, y0, x1, y1, 0.0, 0.0, 0.0, 0.0, c[0], c[1], c[2], a, 2.0, w, 0.0, 0.0]);
    }

    fn text(&mut self, x: f32, y: f32, s: &str, c: [f32; 3]) {
        let f = self.font;
        let (x, y) = (x.round(), y.round());
        for (i, ch) in s.chars().enumerate() {
            let Some(g) = f.glyph(ch) else { continue };
            let (u, v) = f.origin(g);
            let gx = x + (i as u32 * f.advance) as f32 - f.pad as f32;
            let gy = y - f.pad as f32;
            let (cw, chh) = (f.cell_w as f32, f.cell_h as f32);
            self.push([gx, gy, gx + cw, gy + chh, u as f32, v as f32, u as f32 + cw, v as f32 + chh, c[0], c[1], c[2], 0.95, 1.0, 0.0, 0.0, 0.0]);
        }
    }
}

fn field_width(v: &str, u: &str, adv: f32, unit_gap: f32) -> f32 {
    v.chars().count() as f32 * adv + if u.is_empty() { 0.0 } else { unit_gap + u.chars().count() as f32 * adv }
}

fn columns(rows: &Rows, adv: f32, unit_gap: f32) -> Vec<f32> {
    let mut colw = vec![0.0f32; rows.iter().map(|r| r.1.len()).max().unwrap_or(0)];
    for r in rows {
        for (k, (v, u)) in r.1.iter().enumerate() {
            colw[k] = colw[k].max(field_width(v, u, adv, unit_gap));
        }
    }
    colw
}

fn table(b: &mut Builder, rows: &Rows, colw: &[f32], x0: f32, y0: f32, name_w: f32, gap: f32, line_h: f32) {
    let adv = b.font.advance as f32;
    let unit_gap = (adv * 0.3).round();
    for (ri, (name, fields)) in rows.iter().enumerate() {
        let y = y0 + ri as f32 * line_h;
        b.text(x0, y, name, LABEL);
        let mut cx = x0 + name_w + gap;
        for (k, (v, u)) in fields.iter().enumerate() {
            let right = cx + colw[k];
            let vx = right - field_width(v, u, adv, unit_gap);
            b.text(vx, y, v, VALUE);
            if !u.is_empty() {
                b.text(vx + v.chars().count() as f32 * adv + unit_gap, y, u, UNIT);
            }
            cx = right + gap;
        }
    }
}

fn layout(b: &mut Builder, rows: &Rows, extra: &Rows, graph: &[f32], w: u32) {
    let f = b.font;
    let adv = f.advance as f32;
    let unit_gap = (adv * 0.3).round();
    let line_h = f.line as f32 + (f.line as f32 * 0.12).round();
    let name_w = rows.iter().chain(extra).map(|r| r.0.chars().count()).max().unwrap_or(0) as f32 * adv;
    let colw = columns(rows, adv, unit_gap);
    let extra_colw = columns(extra, adv, unit_gap);
    let gap = (adv * 1.5).round();
    let margin = (adv * 0.8).round();
    let x0 = margin;
    let y0 = margin;
    let total_w = name_w + colw.iter().map(|c| c + gap).sum::<f32>();
    let extra_w = name_w + extra_colw.iter().map(|c| c + gap).sum::<f32>();
    let graph_w = total_w.max(adv * 24.0).min(w as f32 * 0.5).round();
    let graph_h = (line_h * 3.0).round();
    let pad = (adv * 0.5).round();
    let text_h = line_h * rows.len() as f32;
    let extra_h = if extra.is_empty() { 0.0 } else { pad * 0.5 + line_h * extra.len() as f32 };
    let bg_h = text_h + pad * 0.5 + graph_h + extra_h + pad * 2.0;
    b.rect(x0 - pad, y0 - pad, x0 + total_w.max(graph_w).max(extra_w) + pad, y0 + bg_h - pad, [0.0, 0.0, 0.0], 0.32);
    table(b, rows, &colw, x0, y0, name_w, gap, line_h);
    let gy0 = (y0 + text_h + pad * 0.5).round();
    let gy1 = gy0 + graph_h;
    let gx1 = x0 + graph_w;
    table(b, extra, &extra_colw, x0, gy1 + pad * 0.5, name_w, gap, line_h);
    b.rect(x0, gy0, gx1, gy1, [0.0, 0.0, 0.0], 0.25);
    b.line(x0, gy0, gx1, gy0, 1.0, UNIT, 0.35);
    b.line(x0, gy1, gx1, gy1, 1.0, UNIT, 0.35);
    b.line(x0, (gy0 + gy1) * 0.5, gx1, (gy0 + gy1) * 0.5, 1.0, UNIT, 0.15);
    let step = 2.0f32;
    let n = graph.len().min((graph_w / step) as usize + 1);
    if n >= 2 {
        let pts = &graph[graph.len() - n..];
        let scale = scale_for(pts.iter().copied().fold(0.0f32, f32::max) * 1.1);
        let label = format!("{scale:.0} ms");
        b.text(gx1 - label.chars().count() as f32 * adv - pad * 0.5, gy0 + pad * 0.3, &label, UNIT);
        let pt = |i: usize| (gx1 - (n - 1 - i) as f32 * step, gy1 - (pts[i] / scale).clamp(0.0, 1.0) * (graph_h - 2.0) - 1.0);
        for pass in 0..2 {
            for i in 1..n {
                let (ax, ay) = pt(i - 1);
                let (bx, by) = pt(i);
                if pass == 0 {
                    b.line(ax, ay, bx, by, 3.5, [0.0, 0.0, 0.0], 0.55);
                } else {
                    b.line(ax, ay, bx, by, 1.6, GRAPH, 1.0);
                }
            }
        }
    }
}

fn font_px(height: u32) -> i32 {
    (height as i32 / 54).clamp(12, 40)
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob, String> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    let made = unsafe { D3DCompile(HLSL.as_ptr().cast(), HLSL.len(), s!("vael_panel"), None, None, entry, target, 1 << 15, 0, &mut code, Some(&mut errors)) };
    match (made, code) {
        (Ok(()), Some(code)) => Ok(code),
        (made, _) => {
            let said = errors.map(|b| unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())).into_owned() });
            Err(format!("D3DCompile: {:?} {}", made.err(), said.unwrap_or_default()))
        }
    }
}

struct Mapped(ID3D12Resource, *mut u8);

unsafe impl Send for Mapped {}

struct Gpu {
    format: DXGI_FORMAT,
    px: i32,
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    atlas: Mapped,
    font: Atlas,
}

unsafe impl Send for Gpu {}

impl Gpu {
    fn new(host: &Host, format: DXGI_FORMAT, px: i32) -> Result<Gpu, String> {
        let began = Instant::now();
        let (vs, ps) = (compile(s!("vs_main"), s!("vs_5_1"))?, compile(s!("ps_main"), s!("ps_5_1"))?);
        let font = font::build(px)?;
        let bytes = font.texels.len() * 4;
        let (atlas, at) = host.upload_buffer(bytes.max(256) as u64).ok_or("no upload buffer for the glyph atlas")?;
        unsafe {
            std::ptr::copy_nonoverlapping(font.texels.as_ptr().cast::<u8>(), at, bytes);
            let code = |b: &ID3DBlob| D3D12_SHADER_BYTECODE {
                pShaderBytecode: b.GetBufferPointer(),
                BytecodeLength: b.GetBufferSize(),
            };
            let device = &host.device;
            let root: ID3D12RootSignature = device
                .CreateRootSignature(0, std::slice::from_raw_parts(vs.GetBufferPointer().cast::<u8>(), vs.GetBufferSize()))
                .map_err(|e| format!("CreateRootSignature: {e}"))?;
            let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                VS: code(&vs),
                PS: code(&ps),
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            desc.RTVFormats[0] = format;
            desc.BlendState.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                LogicOpEnable: false.into(),
                SrcBlend: D3D12_BLEND_ONE,
                DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D12_BLEND_OP_ADD,
                SrcBlendAlpha: D3D12_BLEND_ZERO,
                DestBlendAlpha: D3D12_BLEND_ONE,
                BlendOpAlpha: D3D12_BLEND_OP_ADD,
                LogicOp: D3D12_LOGIC_OP_NOOP,
                RenderTargetWriteMask: (D3D12_COLOR_WRITE_ENABLE_RED.0 | D3D12_COLOR_WRITE_ENABLE_GREEN.0 | D3D12_COLOR_WRITE_ENABLE_BLUE.0) as u8,
            };
            let pso: ID3D12PipelineState = device.CreateGraphicsPipelineState(&desc).map_err(|e| format!("CreateGraphicsPipelineState format {}: {e}", format.0))?;
            tracing::info!(
                "stats panel ready: format {} font Consolas bold {px}px cell {}x{} atlas {}x{} ({} KB), made in {:.1} ms",
                format.0,
                font.cell_w,
                font.cell_h,
                font.width,
                font.height,
                bytes / 1024,
                began.elapsed().as_secs_f64() * 1e3
            );
            Ok(Gpu { format, px, root, pso, atlas: Mapped(atlas, at), font })
        }
    }
}

fn adapter_name(host: &Host) -> Option<String> {
    let desc = unsafe { host.adapter.as_ref()?.GetDesc1() }.ok()?;
    let n = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
    let name = sensors::short_gpu(&String::from_utf16_lossy(&desc.Description[..n]));
    (!name.is_empty()).then_some(name)
}

pub(super) struct Panel {
    epoch: Instant,
    timing: Timing,
    since: Instant,
    frames: u32,
    before: Counters,
    extra: Extra,
    adapter: Option<Option<String>>,
    gpu: Option<Gpu>,
    instances: Vec<Mapped>,
    failed: bool,
    loading: Option<String>,
}

fn loading_line(b: &mut Builder, s: &str, w: u32, h: u32) {
    let f = b.font;
    let adv = f.advance as f32;
    let pad = (adv * 0.6).round();
    let text_w = s.chars().count() as f32 * adv;
    let x0 = ((w as f32 - text_w) * 0.5).round();
    let y0 = (h as f32 - f.line as f32 * 3.0).round();
    b.rect(x0 - pad, y0 - pad, x0 + text_w + pad, y0 + f.line as f32 + pad, [0.0, 0.0, 0.0], 0.55);
    b.text(x0, y0, s, VALUE);
}

impl Panel {
    pub(super) fn new() -> Panel {
        let now = Instant::now();
        Panel {
            epoch: now,
            timing: Timing::new(),
            since: now,
            frames: 0,
            before: Counters::default(),
            extra: Extra::default(),
            adapter: None,
            gpu: None,
            instances: Vec::new(),
            failed: false,
            loading: None,
        }
    }

    pub(super) fn set_loading(&mut self, line: Option<String>) {
        self.loading = line;
    }

    pub(super) fn frame(&mut self, line: bool) {
        if pressed() {
            shown().fetch_xor(true, Ordering::Relaxed);
        }
        let now = Instant::now();
        self.timing.tick((now - self.epoch).as_secs_f64());
        if !shown().load(Ordering::Relaxed) {
            self.frames = 0;
            return;
        }
        if self.frames == 0 {
            (self.since, self.before) = (now, Counters::now());
        }
        self.frames += 1;
        let elapsed = now - self.since;
        if elapsed < EVERY && !(line && elapsed * 2 >= EVERY) {
            return;
        }
        let counters = Counters::now();
        let c = counters.since(self.before, f64::from(self.frames));
        self.extra = Extra {
            draws: Some(c[0] as f32),
            dropped: Some(c[1] as f32),
            memory: process_memory(),
            video: super::host().and_then(|h| h.video_memory()),
            per: crate::streamline::shown_per_frame(),
        };
        (self.since, self.frames, self.before) = (now, 0, counters);
    }

    fn quads(&mut self, host: &Host, width: u32, height: u32) -> Vec<[f32; 16]> {
        let Some(gpu) = &self.gpu else { return Vec::new() };
        if !shown().load(Ordering::Relaxed) {
            let mut b = Builder { q: Vec::with_capacity(64), font: &gpu.font };
            if let Some(line) = &self.loading {
                loading_line(&mut b, line, width, height);
            }
            return b.q;
        }
        let mut snap = sensors::latest().unwrap_or_default();
        if snap.gpu_name.is_none() {
            snap.gpu_name = self.adapter.get_or_insert_with(|| adapter_name(host)).clone();
        }
        if snap.vram_mb.is_none() {
            snap.vram_mb = self.extra.video.map(|v| (v[1] as f64 / (1u64 << 20) as f64) as f32);
        }
        let mut b = Builder { q: Vec::with_capacity(512), font: &gpu.font };
        layout(&mut b, &base_rows(&snap, &self.timing), &extra_rows(&self.extra, self.timing.cur_fps), &self.timing.graph(), width);
        if let Some(line) = &self.loading {
            loading_line(&mut b, line, width, height);
        }
        b.q
    }

    fn record(&mut self, host: &Host, list: &ID3D12GraphicsCommandList, slot: usize, back: &ID3D12Resource, (width, height): (u32, u32), format: DXGI_FORMAT) -> Result<(), String> {
        let px = font_px(height);
        if self.gpu.as_ref().is_none_or(|g| (g.format, g.px) != (format, px)) {
            std::mem::forget(self.gpu.take());
            self.gpu = Some(Gpu::new(host, format, px)?);
        }
        while self.instances.len() <= slot {
            let (buffer, at) = host.upload_buffer((MAX_INST * INST_BYTES) as u64).ok_or("no upload buffer for the panel's quads")?;
            self.instances.push(Mapped(buffer, at));
        }
        let quads = self.quads(host, width, height);
        let Some(gpu) = &self.gpu else { return Ok(()) };
        if quads.is_empty() {
            return Ok(());
        }
        let instances = &self.instances[slot];
        let lin = u32::from(format == DXGI_FORMAT_R16G16B16A16_FLOAT);
        let consts: [u32; 5] = [(1.0 / width as f32).to_bits(), (1.0 / height as f32).to_bits(), gpu.font.width, gpu.font.width * gpu.font.height, lin];
        unsafe {
            std::ptr::copy_nonoverlapping(quads.as_ptr().cast::<u8>(), instances.1, quads.len() * INST_BYTES);
            crate::host::record_barriers(&list, &[transition(back, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
            let rtv = host.rtv(Some(back), None);
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.SetGraphicsRootSignature(&gpu.root);
            list.SetPipelineState(&gpu.pso);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.RSSetViewports(&[D3D12_VIEWPORT {
                Width: width as f32,
                Height: height as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]);
            list.RSSetScissorRects(&[RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            }]);
            list.SetGraphicsRoot32BitConstants(0, consts.len() as u32, consts.as_ptr().cast(), 0);
            list.SetGraphicsRootShaderResourceView(1, instances.0.GetGPUVirtualAddress());
            list.SetGraphicsRootShaderResourceView(2, gpu.atlas.0.GetGPUVirtualAddress());
            list.DrawInstanced(6, quads.len() as u32, 0, 0);
            crate::host::record_barriers(&list, &[transition(back, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_DEST)]);
        }
        Ok(())
    }

    pub(super) fn draw(&mut self, host: &Host, list: &HostList, slot: usize, back: &ID3D12Resource, size: (u32, u32), format: DXGI_FORMAT) {
        if (!shown().load(Ordering::Relaxed) && self.loading.is_none()) || self.failed {
            return;
        }
        #[cfg(feature = "diagnostics")]
        let _ours = crate::replay::record::unrecorded();
        if let Err(error) = self.record(host, &list.list, slot, back, size, format) {
            self.failed = true;
            tracing::warn!(error, "the stats panel could not be made and stays off");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_font() -> Atlas {
        Atlas { texels: Vec::new(), width: 16 * 14, height: 6 * 24, cell_w: 14, cell_h: 24, pad: 2, advance: 10, line: 20 }
    }

    fn fed(times: impl IntoIterator<Item = f64>) -> Timing {
        let mut t = Timing::new();
        for now in times {
            t.tick(now);
        }
        t
    }

    #[test]
    fn shown_unless_switched_off() {
        assert!(starts_shown(None));
        assert!(starts_shown(Some(OsStr::new("1"))));
        assert!(starts_shown(Some(OsStr::new(""))));
        assert!(!starts_shown(Some(OsStr::new("0"))));
    }

    #[test]
    fn every_frame_time_reaches_the_graph() {
        let t = fed((0..=100).map(|i| f64::from(i) * 0.010));
        let g = t.graph();
        assert_eq!(g.len(), 100);
        assert!(g.iter().all(|ms| (ms - 10.0).abs() < 0.01), "{g:?}");
        let mut t = fed([0.0, 0.010, 0.030, 0.035]);
        assert_eq!(t.graph().iter().map(|ms| ms.round() as u32).collect::<Vec<_>>(), [10, 20, 5]);
        t.tick(5.0);
        assert_eq!(t.graph().len(), 3);
        t.tick(5.016);
        assert_eq!(t.graph().len(), 4);
    }

    #[test]
    fn the_ring_keeps_the_latest_frames() {
        let t = fed((0..=RING + 40).map(|i| i as f64 * 0.001 * if i > RING { 2.0 } else { 1.0 }));
        let g = t.graph();
        assert_eq!(g.len(), RING);
        assert!(*g.last().unwrap() > 1.5);
    }

    #[test]
    fn rates_and_seconds_are_counted() {
        let t = fed((0..=300).map(|i| f64::from(i) / 100.0));
        assert!((t.cur_fps.unwrap() - 100.0).abs() < 1.0);
        assert!((t.cur_ft.unwrap() - 10.0).abs() < 0.1);
        assert!(t.secs.len() >= 2 && t.secs.len() <= SECONDS);
        let rows = base_rows(&Snapshot::default(), &t);
        assert_eq!(rows[2].0, "FPS");
        assert_eq!(rows[2].1[0].0, "100");
        assert_eq!(rows[2].1[1].0, "100/100");
        assert_eq!(rows[2].1[2].0, "100");
        assert_eq!(rows[3], ("Frametime".to_owned(), vec![("10.0".to_owned(), "ms")]));
    }

    #[test]
    fn unread_sensors_show_dashes() {
        let rows = base_rows(&Snapshot::default(), &Timing::new());
        assert_eq!(rows[0].0, "CPU");
        assert_eq!(rows[0].1, vec![("--".to_owned(), "%"), ("--".to_owned(), "°C"), ("--".to_owned(), "MHz")]);
        assert_eq!(rows[1].0, "GPU");
        assert_eq!(rows[1].1.len(), 4);
        assert!(rows[1].1.iter().all(|f| f.0 == "--"));
        assert_eq!(rows[1].1[3].1, "MB");
        assert_eq!(rows[2].1.iter().map(|f| f.0.as_str()).collect::<Vec<_>>(), ["--", "--/--", "--"]);
        assert_eq!(rows[3].1[0].0, "--");
        let extra = extra_rows(&Extra::default(), None);
        assert_eq!(extra[0].1[0].0, "--");
        assert_eq!(extra[1].1[0].0, "--");
        assert_eq!(extra[2].1[1].0, "--");
    }

    #[test]
    fn read_sensors_are_shown_with_units() {
        let s = Snapshot {
            cpu_name: Some("AMD Ryzen 7 9800X3D".into()),
            cpu_usage: Some(41.4),
            cpu_temp: Some(63.2),
            cpu_mhz: Some(5012.0),
            gpu_name: Some("RTX 5080".into()),
            gpu_usage: Some(99.0),
            gpu_temp: Some(70.0),
            gpu_mhz: Some(2610.0),
            vram_mb: Some(9123.4),
        };
        let rows = base_rows(&s, &Timing::new());
        assert_eq!(rows[0], ("AMD Ryzen 7 9800X3D".to_owned(), vec![("41".to_owned(), "%"), ("63".to_owned(), "°C"), ("5012".to_owned(), "MHz")]));
        assert_eq!(rows[1].1[3], ("9123".to_owned(), "MB"));
    }

    #[test]
    fn the_extra_numbers_follow() {
        let e = Extra {
            draws: Some(5231.4),
            dropped: Some(0.0),
            memory: Some((3 << 30, 5 << 30)),
            video: Some([12 << 30, 9 << 30, 16 << 30, 1 << 30]),
            per: 4,
        };
        let rows = extra_rows(&e, Some(30.0));
        assert_eq!(rows[0], ("Draws".to_owned(), vec![("5231".to_owned(), ""), ("0".to_owned(), "dropped")]));
        assert_eq!(rows[1], ("RAM".to_owned(), vec![("5.0".to_owned(), "GB"), ("3.0".to_owned(), "GB")]));
        assert_eq!(rows[2].1.iter().map(|f| f.0.as_str()).collect::<Vec<_>>(), ["9.0", "12.0", "1.0"]);
        assert_eq!(rows[3], ("Frame gen".to_owned(), vec![("4".to_owned(), "x"), ("120".to_owned(), "FPS")]));
        assert_eq!(generated(Some(27.5), 1), vec![("off".to_owned(), "")]);
        assert_eq!(generated(None, 2)[1].0, "--");
    }

    #[test]
    fn the_graph_scale_steps() {
        assert_eq!(scale_for(5.0), 8.33);
        assert_eq!(scale_for(8.34), 16.67);
        assert_eq!(scale_for(20.0), 33.33);
        assert_eq!(scale_for(40.0), 50.0);
        assert_eq!(scale_for(7000.0), 7000.0);
        assert_eq!(scale_for(0.0), 8.33);
    }

    #[test]
    fn the_layout_is_a_box_rows_and_a_graph() {
        let font = fake_font();
        let t = fed((0..=200).map(|i| f64::from(i) * 0.016));
        let rows = base_rows(&Snapshot::default(), &t);
        let extra = extra_rows(&Extra::default(), t.cur_fps);
        let graph = t.graph();
        let mut b = Builder { q: Vec::new(), font: &font };
        layout(&mut b, &rows, &extra, &graph, 1920);
        let q = &b.q;
        assert!(q.len() < MAX_INST);
        assert_eq!(&q[0][8..12], &[0.0, 0.0, 0.0, 0.32]);
        assert_eq!(q[0][12], 0.0);
        let (left, top, right, bottom) = (q[0][0], q[0][1], q[0][2], q[0][3]);
        assert!(left >= 0.0 && top >= 0.0 && right <= 960.0 + 20.0);
        let glyphs: Vec<_> = q.iter().filter(|v| v[12] == 1.0).collect();
        let lines: Vec<_> = q.iter().filter(|v| v[12] == 2.0).collect();
        assert!(glyphs.iter().any(|v| v[8..11] == LABEL));
        assert!(glyphs.iter().any(|v| v[8..11] == VALUE));
        assert!(glyphs.iter().any(|v| v[8..11] == UNIT));
        assert!(glyphs.iter().all(|v| v[0] >= left - 4.0 && v[2] <= right + 4.0 && v[1] >= top - 4.0 && v[3] <= bottom + 4.0));
        let curve = lines.iter().filter(|v| v[8..11] == GRAPH).count();
        assert!(curve >= 100, "{curve} graph segments");
        assert_eq!(lines.iter().filter(|v| v[13] == 3.5).count(), curve);
        assert!(lines.iter().all(|v| v[1] >= top && v[3] <= bottom && v[2] <= right));
        let label = "17 ms".chars().filter(|c| *c != ' ').count();
        let mut empty = Builder { q: Vec::new(), font: &font };
        layout(&mut empty, &rows, &extra, &[], 1920);
        assert_eq!(b.q.len() - empty.q.len(), curve * 2 + label);
    }

    #[test]
    fn values_end_at_their_column() {
        let font = fake_font();
        let rows: Rows = vec![("A".into(), vec![("1".into(), "%")]), ("B".into(), vec![("100".into(), "%")])];
        let mut b = Builder { q: Vec::new(), font: &font };
        layout(&mut b, &rows, &Vec::new(), &[], 1920);
        let units: Vec<f32> = b.q.iter().filter(|v| v[12] == 1.0 && v[8..11] == UNIT).map(|v| v[0]).collect();
        assert_eq!(units.len(), 2);
        assert_eq!(units[0], units[1]);
    }

    #[test]
    fn counters_that_went_back_to_nothing_count_from_there() {
        let (mut a, mut b) = (Counters::default(), Counters::default());
        (a.0[0], b.0[0]) = (10, 30);
        (a.0[1], b.0[1]) = (50, 20);
        let c = b.since(a, 10.0);
        assert_eq!((c[0], c[1]), (2.0, 2.0));
    }

    #[test]
    fn the_shaders_compile() {
        compile(s!("vs_main"), s!("vs_5_1")).unwrap();
        compile(s!("ps_main"), s!("ps_5_1")).unwrap();
    }

    #[test]
    fn the_panel_is_drawn_on_the_card() {
        let Some(host) = crate::host::host() else {
            eprintln!("skipping the panel's draw: no D3D12 device");
            return;
        };
        let (width, height) = (1280u32, 720u32);
        for format in [DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT] {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(width),
                Height: height,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            };
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            };
            let mut target: Option<ID3D12Resource> = None;
            unsafe {
                host.device
                    .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_RENDER_TARGET, None, &mut target)
                    .unwrap()
            };
            let target = target.unwrap();
            let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
            let mut bytes = 0u64;
            unsafe { host.device.GetCopyableFootprints(&desc, 0, 1, 0, Some(&mut footprint), None, None, Some(&mut bytes)) };
            let read = host.read_back_buffer(bytes).unwrap();
            let mut panel = Panel::new();
            for i in 0..200 {
                panel.timing.tick(f64::from(i) * 0.016 + if i % 37 == 0 { 0.02 } else { 0.0 });
            }
            let list = host.new_list().unwrap();
            let cmds = &list.list;
            unsafe {
                cmds.ClearRenderTargetView(host.rtv(Some(&target), None), &[0.0, 0.0, 0.0, 1.0], None);
                crate::host::record_barriers(&cmds, &[transition(&target, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_DEST)]);
                panel.record(host, cmds, 0, &target, (width, height), format).unwrap();
                crate::host::record_barriers(&cmds, &[transition(&target, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                let from = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&target),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                let to = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&read),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
                };
                cmds.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                list.close();
                host.execute(&[&list]);
                host.device.GetDeviceRemovedReason().unwrap();
                let mut mapped = std::ptr::null_mut();
                read.Map(0, None, Some(&mut mapped)).unwrap();
                let data = std::slice::from_raw_parts(mapped.cast::<u8>().add(footprint.Offset as usize), bytes as usize);
                let pitch = footprint.Footprint.RowPitch as usize;
                let bright = |x: usize, y: usize| match format {
                    DXGI_FORMAT_R8G8B8A8_UNORM => data[y * pitch + x * 4 + 1] > 200,
                    DXGI_FORMAT_R10G10B10A2_UNORM => (u32::from_le_bytes(data[y * pitch + x * 4..][..4].try_into().unwrap()) >> 10) & 0x3ff > 800,
                    _ => u16::from_le_bytes(data[y * pitch + x * 8 + 2..][..2].try_into().unwrap()) >= 0x3800 && data[y * pitch + x * 8 + 3] < 0x7c,
                };
                let lit = (0..height as usize).flat_map(|y| (0..width as usize).map(move |x| (x, y))).filter(|&(x, y)| bright(x, y)).count();
                let outside = (0..height as usize).flat_map(|y| (width as usize * 3 / 4..width as usize).map(move |x| (x, y))).filter(|&(x, y)| bright(x, y)).count();
                read.Unmap(0, None);
                eprintln!("the panel drew {lit} bright pixels in format {}", format.0);
                assert!(lit > 500, "the panel drew only {lit} bright pixels in format {}", format.0);
                assert_eq!(outside, 0);
                if let Ok(path) = std::env::var("VAEL_PANEL_SHOT")
                    && format == DXGI_FORMAT_R8G8B8A8_UNORM
                {
                    let mut bmp = Vec::with_capacity(54 + (width * height * 4) as usize);
                    bmp.extend_from_slice(b"BM");
                    bmp.extend_from_slice(&(54 + width * height * 4).to_le_bytes());
                    bmp.extend_from_slice(&0u32.to_le_bytes());
                    bmp.extend_from_slice(&54u32.to_le_bytes());
                    bmp.extend_from_slice(&40u32.to_le_bytes());
                    bmp.extend_from_slice(&(width as i32).to_le_bytes());
                    bmp.extend_from_slice(&(-(height as i32)).to_le_bytes());
                    bmp.extend_from_slice(&1u16.to_le_bytes());
                    bmp.extend_from_slice(&32u16.to_le_bytes());
                    bmp.extend_from_slice(&[0u8; 24]);
                    let mapped_again = {
                        let mut again = std::ptr::null_mut();
                        read.Map(0, None, Some(&mut again)).unwrap();
                        std::slice::from_raw_parts(again.cast::<u8>().add(footprint.Offset as usize), bytes as usize)
                    };
                    for y in 0..height as usize {
                        for x in 0..width as usize {
                            let o = y * pitch + x * 4;
                            bmp.extend_from_slice(&[mapped_again[o + 2], mapped_again[o + 1], mapped_again[o], 255]);
                        }
                    }
                    read.Unmap(0, None);
                    std::fs::write(path, bmp).unwrap();
                }
            }
        }
    }
}
