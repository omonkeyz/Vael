use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::time::Instant;

use windows::Win32::Foundation::{COLORREF, SIZE};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::core::{PCSTR, PCWSTR, s, w};

use super::{Host, HostList, transition};
use crate::modmenu::layout::{Font, Shape, TICK, geometry, layout};
use crate::modmenu::pages::Setting;
use crate::modmenu::pages::Target;
use crate::modmenu::{LayerCommand, View, lock, shared};

const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t1), DescriptorTable(SRV(t0)), StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_POINT, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP)"
struct Quad { float4 rect; float4 uv; float4 colour; };
cbuffer K : register(b0) { float2 inv; float linear_out; float spare; };
StructuredBuffer<Quad> quads : register(t1);
Texture2D<float> atlas : register(t0);
SamplerState pt : register(s0);
struct V { float4 at : SV_Position; float2 uv : TEXCOORD0; nointerpolation float4 colour : COLOR0; nointerpolation float solid : TEXCOORD1; };
[RootSignature(RS)]
V vs(uint id : SV_VertexID, uint inst : SV_InstanceID) {
    Quad q = quads[inst];
    float2 c = float2((id == 1 || id == 2 || id == 4) ? 1 : 0, (id == 2 || id == 4 || id == 5) ? 1 : 0);
    float2 p = q.rect.xy + c * q.rect.zw;
    V v;
    v.at = float4(p.x * inv.x * 2 - 1, 1 - p.y * inv.y * 2, 0, 1);
    v.uv = q.uv.xy + c * q.uv.zw;
    v.colour = q.colour;
    v.solid = q.uv.x < 0 ? 1 : 0;
    return v;
}
[RootSignature(RS)]
float4 ps(V v) : SV_Target {
    float a = v.solid > 0.5 ? 1 : atlas.SampleLevel(pt, v.uv, 0);
    float4 c = v.colour;
    c.a *= a;
    if (linear_out > 0.5) c.rgb = pow(abs(c.rgb), 2.2);
    return c;
}
"#;

const RING: usize = 8;
const CAPACITY: usize = 4096;
const RETIRE_AFTER: u32 = 16;
const ATLAS_WIDTH: u32 = 2048;
const ATLAS_HEIGHT: u32 = 2048;

#[derive(Clone, Copy, Debug)]
struct Glyph {
    at: [u32; 4],
    left: f32,
    advance: f32,
}

pub(crate) struct Atlas {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    glyphs: HashMap<(Font, char), Glyph>,
    lines: HashMap<Font, f32>,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Quad {
    rect: [f32; 4],
    uv: [f32; 4],
    colour: [f32; 4],
}

impl Atlas {
    pub(crate) fn build(body_px: u32, title_px: u32) -> Option<Atlas> {
        let fonts: [(Font, u32, i32, u32, PCWSTR, Vec<char>); 3] = [
            (Font::Body, body_px, 500, 0, w!("Segoe UI"), (' '..='~').collect()),
            (Font::Title, title_px, 700, 1, w!("Segoe UI"), (' '..='~').collect()),
            (Font::Symbol, body_px, 400, 0, w!("Segoe UI Symbol"), TICK.chars().collect()),
        ];
        let mut glyphs = HashMap::new();
        let mut lines = HashMap::new();
        let (width, height) = (ATLAS_WIDTH, ATLAS_HEIGHT);
        let mut used = 0u32;
        let mut pixels = Vec::new();
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return None;
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let Ok(bitmap) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
                let _ = DeleteDC(dc);
                return None;
            };
            let old_bitmap = SelectObject(dc, bitmap.into());
            SetTextColor(dc, COLORREF(0x00FF_FFFF));
            SetBkMode(dc, TRANSPARENT);
            let (mut x, mut y, mut shelf) = (0u32, 0u32, 0u32);
            let mut ok = true;
            for (font, px, weight, italic, face, chars) in &fonts {
                let hfont = CreateFontW(
                    -(*px as i32),
                    0,
                    0,
                    0,
                    *weight,
                    *italic,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_TT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    ANTIALIASED_QUALITY,
                    0,
                    *face,
                );
                if hfont.is_invalid() {
                    ok = false;
                    break;
                }
                let old_font = SelectObject(dc, hfont.into());
                let mut tm = TEXTMETRICW::default();
                let _ = GetTextMetricsW(dc, &mut tm);
                let cell_h = tm.tmHeight.max(1) as u32;
                lines.insert(*font, cell_h as f32);
                let pad = (*px / 8).max(2);
                let slant = if *italic != 0 { cell_h / 4 } else { 0 };
                for &c in chars {
                    let mut units = [0u16; 2];
                    let text = c.encode_utf16(&mut units);
                    let mut size = SIZE::default();
                    let _ = GetTextExtentPoint32W(dc, text, &mut size);
                    let cell_w = size.cx.max(0) as u32 + 2 * (pad + slant);
                    if x + cell_w > width {
                        x = 0;
                        y += shelf + 1;
                        shelf = 0;
                    }
                    if y + cell_h > height || cell_w > width {
                        ok = false;
                        break;
                    }
                    let _ = TextOutW(dc, (x + pad + slant) as i32, y as i32, text);
                    glyphs.insert((*font, c), Glyph { at: [x, y, cell_w, cell_h], left: -((pad + slant) as f32), advance: size.cx as f32 });
                    x += cell_w + 2;
                    shelf = shelf.max(cell_h);
                    used = used.max(y + cell_h);
                }
                SelectObject(dc, old_font);
                let _ = DeleteObject(hfont.into());
                if !ok {
                    break;
                }
            }
            let _ = GdiFlush();
            if ok {
                let used = used.max(1);
                let src = std::slice::from_raw_parts(bits as *const u8, (width * height * 4) as usize);
                pixels = src[..(width * used * 4) as usize].chunks_exact(4).map(|p| p[0].max(p[1]).max(p[2])).collect();
            }
            SelectObject(dc, old_bitmap);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(dc);
            if !ok {
                return None;
            }
        }
        Some(Atlas { width, height: used.max(1), pixels, glyphs, lines })
    }

    pub(crate) fn measure(&self, font: Font, text: &str) -> f32 {
        text.chars().map(|c| self.glyph(font, c).map_or(0.0, |g| g.advance)).sum()
    }

    pub(crate) fn line(&self, font: Font) -> f32 {
        self.lines.get(&font).copied().unwrap_or(0.0)
    }

    fn glyph(&self, font: Font, c: char) -> Option<&Glyph> {
        self.glyphs.get(&(font, c)).or_else(|| self.glyphs.get(&(font, '?')))
    }

    pub(crate) fn quads(&self, shapes: &[Shape]) -> Vec<Quad> {
        let (aw, ah) = (self.width as f32, self.height as f32);
        let mut out = Vec::new();
        for shape in shapes {
            match shape {
                Shape::Rect { at, colour } => out.push(Quad { rect: *at, uv: [-1.0, 0.0, 0.0, 0.0], colour: *colour }),
                Shape::Text { x, y, font, text, colour } => {
                    let mut pen = *x;
                    for c in text.chars() {
                        let Some(g) = self.glyph(*font, c) else { continue };
                        if c != ' ' {
                            let [gx, gy, gw, gh] = g.at.map(|v| v as f32);
                            out.push(Quad {
                                rect: [(pen + g.left).round(), *y, gw, gh],
                                uv: [gx / aw, gy / ah, gw / aw, gh / ah],
                                colour: *colour,
                            });
                        }
                        pen += g.advance;
                    }
                }
            }
        }
        out
    }

    pub(crate) fn shapes(&self, view: &View, width: u32, height: u32) -> Vec<Shape> {
        layout(view, width, height, &|f, t| self.measure(f, t), &|f| self.line(f))
    }
}

fn compile(entry: PCSTR, target: PCSTR) -> Option<ID3DBlob> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    let made = unsafe {
        D3DCompile(SOURCE.as_ptr().cast(), SOURCE.len(), s!("modmenu"), None, None, entry, target, 0, 0, &mut code, Some(&mut errors))
    };
    if let Err(e) = made {
        let text = errors
            .map(|b| unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())).into_owned() })
            .unwrap_or_default();
        tracing::warn!(error = %e, text, "mod menu: shader not compiled");
        return None;
    }
    code
}

fn buffer(device: &ID3D12Device, kind: D3D12_HEAP_TYPE, bytes: u64, state: D3D12_RESOURCE_STATES) -> Option<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut out: Option<ID3D12Resource> = None;
    unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut out).ok()? };
    out.inspect(|o| crate::cardbytes::resource(o, crate::cardbytes::OVERLAYS))
}

fn mapped(resource: &ID3D12Resource) -> Option<*mut u8> {
    let mut data = std::ptr::null_mut();
    unsafe { resource.Map(0, None, Some(&mut data)).ok()? };
    Some(data.cast())
}

struct GpuAtlas {
    key: (u32, u32),
    atlas: Atlas,
    texture: ID3D12Resource,
    upload: ID3D12Resource,
    pitch: u32,
    heap: ID3D12DescriptorHeap,
    uploaded: bool,
}

impl GpuAtlas {
    fn new(device: &ID3D12Device, key: (u32, u32)) -> Option<GpuAtlas> {
        let atlas = Atlas::build(key.0, key.1)?;
        let pitch = atlas.width.next_multiple_of(256);
        let upload = buffer(device, D3D12_HEAP_TYPE_UPLOAD, u64::from(pitch) * u64::from(atlas.height), D3D12_RESOURCE_STATE_GENERIC_READ)?;
        let data = mapped(&upload)?;
        for (row, line) in atlas.pixels.chunks_exact(atlas.width as usize).enumerate() {
            unsafe { std::ptr::copy_nonoverlapping(line.as_ptr(), data.add(row * pitch as usize), line.len()) };
        }
        let heap_props = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(atlas.width),
            Height: atlas.height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let mut texture: Option<ID3D12Resource> = None;
        unsafe {
            device
                .CreateCommittedResource(&heap_props, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut texture)
                .ok()?;
        }
        let texture = texture?;
        crate::cardbytes::resource(&texture, crate::cardbytes::OVERLAYS);
        let heap: ID3D12DescriptorHeap = unsafe {
            device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .ok()?
        };
        let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8_UNORM,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() } },
        };
        unsafe { device.CreateShaderResourceView(&texture, Some(&view), heap.GetCPUDescriptorHandleForHeapStart()) };
        Some(GpuAtlas { key, atlas, texture, upload, pitch, heap, uploaded: false })
    }

    fn record_upload(&mut self, list: &ID3D12GraphicsCommandList) {
        if std::mem::replace(&mut self.uploaded, true) {
            return;
        }
        unsafe {
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&self.upload),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: DXGI_FORMAT_R8_UNORM,
                            Width: self.atlas.width,
                            Height: self.atlas.height,
                            Depth: 1,
                            RowPitch: self.pitch,
                        },
                    },
                },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&self.texture),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            crate::host::record_barriers(&list, &[transition(&self.texture, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE)]);
        }
    }
}

pub(crate) struct Renderer {
    root: ID3D12RootSignature,
    vs: ID3DBlob,
    ps: ID3DBlob,
    pipelines: HashMap<i32, ID3D12PipelineState>,
    atlas: Option<GpuAtlas>,
    retired: Vec<(GpuAtlas, u32)>,
    ring: Vec<(ID3D12Resource, *mut u8)>,
    turn: usize,
    bad_formats: HashSet<i32>,
    bad_atlases: HashSet<(u32, u32)>,
}

unsafe impl Send for Renderer {}

impl Renderer {
    pub(crate) fn new(device: &ID3D12Device) -> Option<Renderer> {
        let vs = compile(s!("vs"), s!("vs_5_1"))?;
        let ps = compile(s!("ps"), s!("ps_5_1"))?;
        let root: ID3D12RootSignature = unsafe {
            device.CreateRootSignature(0, std::slice::from_raw_parts(vs.GetBufferPointer().cast::<u8>(), vs.GetBufferSize())).ok()?
        };
        let bytes = (CAPACITY * size_of::<Quad>()) as u64;
        let ring = (0..RING)
            .map(|_| {
                let b = buffer(device, D3D12_HEAP_TYPE_UPLOAD, bytes, D3D12_RESOURCE_STATE_GENERIC_READ)?;
                let p = mapped(&b)?;
                Some((b, p))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Renderer { root, vs, ps, pipelines: HashMap::new(), atlas: None, retired: Vec::new(), ring, turn: 0, bad_formats: HashSet::new(), bad_atlases: HashSet::new() })
    }

    fn pipeline(&mut self, device: &ID3D12Device, format: DXGI_FORMAT) -> Option<ID3D12PipelineState> {
        if let Some(p) = self.pipelines.get(&format.0) {
            return Some(p.clone());
        }
        if self.bad_formats.contains(&format.0) {
            return None;
        }
        let code = |b: &ID3DBlob| unsafe { D3D12_SHADER_BYTECODE { pShaderBytecode: b.GetBufferPointer(), BytecodeLength: b.GetBufferSize() } };
        let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: unsafe { std::mem::transmute_copy(&self.root) },
            VS: code(&self.vs),
            PS: code(&self.ps),
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC { FillMode: D3D12_FILL_MODE_SOLID, CullMode: D3D12_CULL_MODE_NONE, ..Default::default() },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        desc.RTVFormats[0] = format;
        desc.BlendState.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            LogicOpEnable: false.into(),
            SrcBlend: D3D12_BLEND_SRC_ALPHA,
            DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ZERO,
            DestBlendAlpha: D3D12_BLEND_ONE,
            BlendOpAlpha: D3D12_BLEND_OP_ADD,
            LogicOp: D3D12_LOGIC_OP_NOOP,
            RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let made: Option<ID3D12PipelineState> = unsafe { device.CreateGraphicsPipelineState(&desc).ok() };
        if made.is_none() {
            tracing::warn!(format = format.0, "mod menu: no pipeline for this format");
            self.bad_formats.insert(format.0);
        }
        let made = made?;
        self.pipelines.insert(format.0, made.clone());
        Some(made)
    }

    fn atlas_for(&mut self, device: &ID3D12Device, key: (u32, u32)) -> Option<&mut GpuAtlas> {
        for r in &mut self.retired {
            r.1 += 1;
        }
        self.retired.retain(|r| r.1 < RETIRE_AFTER);
        if self.atlas.as_ref().is_none_or(|a| a.key != key) {
            if self.bad_atlases.contains(&key) {
                return None;
            }
            let Some(fresh) = GpuAtlas::new(device, key) else {
                tracing::warn!(?key, "mod menu: glyph atlas not made");
                self.bad_atlases.insert(key);
                return None;
            };
            if let Some(old) = self.atlas.replace(fresh) {
                self.retired.push((old, 0));
            }
        }
        self.atlas.as_mut()
    }

    pub(crate) fn record(
        &mut self,
        device: &ID3D12Device,
        list: &ID3D12GraphicsCommandList,
        rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
        view: &View,
    ) -> bool {
        let g = geometry(view, width, height);
        let Some(pipeline) = self.pipeline(device, format) else { return false };
        let Some(atlas) = self.atlas_for(device, (g.body_px, g.title_px)) else { return false };
        let shapes = atlas.atlas.shapes(view, width, height);
        let mut quads = atlas.atlas.quads(&shapes);
        quads.truncate(CAPACITY);
        atlas.record_upload(list);
        let heap = atlas.heap.clone();
        self.turn = (self.turn + 1) % RING;
        let (ring, data) = &self.ring[self.turn];
        unsafe {
            std::ptr::copy_nonoverlapping(quads.as_ptr().cast::<u8>(), *data, quads.len() * size_of::<Quad>());
            let linear = if format == DXGI_FORMAT_R16G16B16A16_FLOAT { 1.0f32 } else { 0.0 };
            let constants = [1.0 / width as f32, 1.0 / height as f32, linear, 0.0];
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.SetDescriptorHeaps(&[Some(heap.clone())]);
            list.SetGraphicsRootSignature(&self.root);
            list.SetPipelineState(&pipeline);
            list.SetGraphicsRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
            list.SetGraphicsRootShaderResourceView(1, ring.GetGPUVirtualAddress());
            list.SetGraphicsRootDescriptorTable(2, heap.GetGPUDescriptorHandleForHeapStart());
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.RSSetViewports(&[D3D12_VIEWPORT { Width: width as f32, Height: height as f32, MaxDepth: 1.0, ..Default::default() }]);
            list.RSSetScissorRects(&[windows::Win32::Foundation::RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 }]);
            list.DrawInstanced(6, quads.len() as u32, 0, 0);
        }
        true
    }
}

pub(super) struct ModMenu {
    renderer: Option<Renderer>,
    failed: bool,
    warned: bool,
}

impl ModMenu {
    pub(super) fn new() -> ModMenu {
        let _ = shared();
        ModMenu { renderer: None, failed: false, warned: false }
    }

    fn sync(&self) -> Option<View> {
        let mut menu = lock(shared());
        for command in menu.take_layer() {
            match command {
                LayerCommand::FpsLine(on) => super::menu::fps_line_on().store(on, Ordering::Relaxed),
                LayerCommand::StatsPanel(on) => super::panel::shown().store(on, Ordering::Relaxed),
            }
        }
        menu.sync_toggle(Target::Layer(Setting::FpsLine), super::menu::fps_line_on().load(Ordering::Relaxed));
        menu.sync_toggle(Target::Layer(Setting::StatsPanel), super::panel::shown().load(Ordering::Relaxed));
        if menu.open { Some(menu.view(Instant::now())) } else { crate::modmenu::banner(&menu) }
    }

    pub(super) fn draw(&mut self, host: &Host, list: &HostList, back: &ID3D12Resource, size: (u32, u32), format: DXGI_FORMAT) {
        let Some(view) = self.sync() else { return };
        if self.failed {
            return;
        }
        #[cfg(feature = "diagnostics")]
        let _ours = crate::replay::record::unrecorded();
        if self.renderer.is_none() {
            self.renderer = Renderer::new(&host.device);
            self.failed = self.renderer.is_none();
            if self.failed {
                tracing::warn!("mod menu: renderer not made; the menu will not be drawn");
            }
        }
        let Some(renderer) = &mut self.renderer else { return };
        let list = &list.list;
        unsafe {
            crate::host::record_barriers(&list, &[transition(back, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
            let rtv = host.rtv(Some(back), None);
            if !renderer.record(&host.device, list, rtv, size, format, &view) && !std::mem::replace(&mut self.warned, true) {
                tracing::warn!("mod menu: not drawn");
            }
            crate::host::record_barriers(&list, &[transition(back, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_DEST)]);
        }
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Graphics::Dxgi::*;
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
    use windows::core::Interface;

    use super::*;
    use crate::modmenu::Menu;
    use crate::modmenu::pages::PageId;

    #[test]
    fn atlas_has_every_glyph_and_sane_metrics() {
        let atlas = Atlas::build(20, 52).expect("GDI atlas");
        for c in ' '..='~' {
            assert!(atlas.glyphs.contains_key(&(Font::Body, c)), "{c}");
            assert!(atlas.glyphs.contains_key(&(Font::Title, c)), "{c}");
        }
        assert!(atlas.glyphs.contains_key(&(Font::Symbol, '\u{2714}')));
        assert!(atlas.line(Font::Title) > atlas.line(Font::Body));
        assert!(atlas.measure(Font::Body, "Player") > atlas.measure(Font::Body, "P"));
        assert!(atlas.pixels.iter().any(|&p| p > 200));
        let g = atlas.glyphs[&(Font::Body, 'M')];
        let lit = (g.at[1]..g.at[1] + g.at[3])
            .flat_map(|y| (g.at[0]..g.at[0] + g.at[2]).map(move |x| (x, y)))
            .filter(|&(x, y)| atlas.pixels[(y * atlas.width + x) as usize] > 128)
            .count();
        assert!(lit > 10);
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            }
        }
        !crc
    }

    fn png(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
        let mut raw = Vec::new();
        for line in rgb.chunks_exact(width as usize * 3) {
            raw.push(0);
            raw.extend_from_slice(line);
        }
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut chunk = |kind: &[u8; 4], data: &[u8]| {
            out.extend((data.len() as u32).to_be_bytes());
            let start = out.len();
            out.extend(kind);
            out.extend(data);
            let crc = crc32(&out[start..]);
            out.extend(crc.to_be_bytes());
        };
        let mut header = Vec::new();
        header.extend(width.to_be_bytes());
        header.extend(height.to_be_bytes());
        header.extend([8, 2, 0, 0, 0]);
        chunk(b"IHDR", &header);
        let mut packed = vec![0u8; zlib_rs::compress_bound(raw.len())];
        let (idat, _) = zlib_rs::compress_slice(&mut packed, &raw, zlib_rs::DeflateConfig::new(6));
        chunk(b"IDAT", idat);
        chunk(b"IEND", &[]);
        out
    }

    fn scene(width: u32, height: u32) -> Vec<u8> {
        let mut px = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let t = y as f32 / height as f32;
                let (r, g, b) = if t < 0.55 {
                    (0.35 + 0.4 * t, 0.55 + 0.3 * t, 0.85)
                } else {
                    let stripe = if (x / 60 + y / 60) % 2 == 0 { 0.06 } else { 0.0 };
                    (0.45 + stripe, 0.38 + stripe, 0.28)
                };
                let sun = (((x as f32 - width as f32 * 0.7).powi(2) + (y as f32 - height as f32 * 0.25).powi(2)).sqrt() < height as f32 * 0.08) as u8 as f32;
                px.extend([
                    ((r + sun).min(1.0) * 255.0) as u8,
                    ((g + sun * 0.4).min(1.0) * 255.0) as u8,
                    (b * 255.0) as u8,
                    255,
                ]);
            }
        }
        px
    }

    fn half(bits: u16) -> f32 {
        let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
        let exp = i32::from((bits >> 10) & 0x1F);
        let frac = f32::from(bits & 0x3FF);
        sign * if exp == 0 { frac * 2f32.powi(-24) } else { (1.0 + frac / 1024.0) * 2f32.powi(exp - 15) }
    }

    fn decode(format: DXGI_FORMAT, p: &[u8]) -> [f32; 3] {
        match format {
            DXGI_FORMAT_B8G8R8A8_UNORM => [p[2], p[1], p[0]].map(|v| f32::from(v) / 255.0),
            DXGI_FORMAT_R10G10B10A2_UNORM => {
                let v = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
                [v & 0x3FF, (v >> 10) & 0x3FF, (v >> 20) & 0x3FF].map(|c| c as f32 / 1023.0)
            }
            DXGI_FORMAT_R16G16B16A16_FLOAT => [0, 2, 4].map(|i| half(u16::from_le_bytes([p[i], p[i + 1]])).max(0.0).powf(1.0 / 2.2)),
            _ => [p[0], p[1], p[2]].map(|v| f32::from(v) / 255.0),
        }
    }

    #[test]
    fn draws_on_every_swap_chain_format() {
        let (width, height) = (1280u32, 720u32);
        for (format, bytes) in [
            (DXGI_FORMAT_R8G8B8A8_UNORM, 4u32),
            (DXGI_FORMAT_B8G8R8A8_UNORM, 4),
            (DXGI_FORMAT_R10G10B10A2_UNORM, 4),
            (DXGI_FORMAT_R16G16B16A16_FLOAT, 8),
        ] {
            unsafe {
                let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).expect("factory");
                let adapter: IDXGIAdapter = factory.EnumWarpAdapter().expect("WARP");
                let mut device: Option<ID3D12Device> = None;
                D3D12CreateDevice(&adapter, windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0, &mut device).expect("device");
                let device = device.unwrap();
                let queue: ID3D12CommandQueue = device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                    .unwrap();
                let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
                let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
                let heap_props = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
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
                let mut target: Option<ID3D12Resource> = None;
                device.CreateCommittedResource(&heap_props, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_RENDER_TARGET, None, &mut target).unwrap();
                let target = target.unwrap();
                let rtvs: ID3D12DescriptorHeap = device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 1, ..Default::default() })
                    .unwrap();
                let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
                device.CreateRenderTargetView(&target, None, rtv);
                let base = [0.5f32, 0.6, 0.8];
                let clear = if format == DXGI_FORMAT_R16G16B16A16_FLOAT { [base[0].powf(2.2), base[1].powf(2.2), base[2].powf(2.2), 1.0] } else { [base[0], base[1], base[2], 1.0] };
                list.ClearRenderTargetView(rtv, &clear, None);
                let mut renderer = Renderer::new(&device).expect("renderer");
                let mut menu = Menu::with_available(|_| true);
                menu.set_open(true);
                let view = menu.view(Instant::now());
                assert!(renderer.record(&device, &list, rtv, (width, height), format, &view), "format {}", format.0);
                let pitch = (width * bytes).next_multiple_of(256);
                let size = u64::from(pitch) * u64::from(height);
                let readback = buffer(&device, D3D12_HEAP_TYPE_READBACK, size, D3D12_RESOURCE_STATE_COPY_DEST).unwrap();
                crate::host::record_barriers(&list, &[transition(&target, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                let to = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&readback),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: format, Width: width, Height: height, Depth: 1, RowPitch: pitch },
                        },
                    },
                };
                let from = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&target),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                list.Close().unwrap();
                queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
                let event = CreateEventW(None, false, false, None).unwrap();
                queue.Signal(&fence, 1).unwrap();
                fence.SetEventOnCompletion(1, event).unwrap();
                WaitForSingleObject(event, INFINITE);
                let data = std::slice::from_raw_parts(mapped(&readback).unwrap(), size as usize);
                let at = |x: f32, y: f32| {
                    let i = (y as u32 * pitch + x as u32 * bytes) as usize;
                    decode(format, &data[i..i + bytes as usize])
                };
                let g = geometry(&view, width, height);
                let header = at(g.x + 2.0, g.y + 2.0);
                let want = crate::modmenu::layout::HEADER_COLOURS[0];
                assert!(header.iter().zip(want).all(|(a, b)| (a - b).abs() < 0.03), "format {}: header {header:?}", format.0);
                let row = at(g.x + g.w - 4.0, g.y + g.header + g.sub + g.row * 2.5);
                assert!(row.iter().zip(base).all(|(a, b)| *a < b * 0.75 && *a > 0.02), "format {}: row {row:?}", format.0);
                let outside = at(g.x + g.w + 20.0, g.y + 2.0);
                assert!(outside.iter().zip(base).all(|(a, b)| (a - b).abs() < 0.03), "format {}: outside {outside:?}", format.0);
            }
        }
    }

    #[test]
    fn renders_the_menu_off_screen_to_a_png() {
        let (width, height) = (1920u32, 1080u32);
        let format = DXGI_FORMAT_R8G8B8A8_UNORM;
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).expect("factory");
            let adapter: IDXGIAdapter = factory.EnumWarpAdapter().expect("WARP");
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(&adapter, windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0, &mut device).expect("device");
            let device = device.unwrap();
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                .unwrap();
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
            let heap_props = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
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
            let mut target: Option<ID3D12Resource> = None;
            device.CreateCommittedResource(&heap_props, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut target).unwrap();
            let target = target.unwrap();
            let pitch = width * 4;
            let bytes = u64::from(pitch) * u64::from(height);
            let upload = buffer(&device, D3D12_HEAP_TYPE_UPLOAD, bytes, D3D12_RESOURCE_STATE_GENERIC_READ).unwrap();
            let picture = scene(width, height);
            std::ptr::copy_nonoverlapping(picture.as_ptr(), mapped(&upload).unwrap(), picture.len());
            let readback = buffer(&device, D3D12_HEAP_TYPE_READBACK, bytes, D3D12_RESOURCE_STATE_COPY_DEST).unwrap();
            let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: format, Width: width, Height: height, Depth: 1, RowPitch: pitch },
            };
            let placed = |r: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(r),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
            };
            let whole = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&target),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            list.CopyTextureRegion(&whole, 0, 0, 0, &placed(&upload), None);
            crate::host::record_barriers(&list, &[transition(&target, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
            let rtvs: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 1, ..Default::default() })
                .unwrap();
            let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
            device.CreateRenderTargetView(&target, None, rtv);
            let mut renderer = Renderer::new(&device).expect("renderer");
            let t = Instant::now();
            let mut left = Menu::with_available(|_| true);
            left.set_open(true);
            left.press(crate::modmenu::PAD_A, t);
            assert_eq!(left.page(), PageId::Player);
            for _ in 0..6 {
                left.press(crate::modmenu::PAD_DOWN, t);
            }
            let mut right = Menu::new();
            right.set_open(true);
            right.press(crate::modmenu::PAD_UP, t);
            right.press(crate::modmenu::PAD_A, t);
            assert_eq!(right.page(), PageId::Settings);
            right.press(crate::modmenu::PAD_RIGHT, t);
            right.sync_toggle(Target::Layer(Setting::FpsLine), true);
            right.press(crate::modmenu::PAD_DOWN, t);
            let left_view = left.view(t);
            let mut right_view = right.view(t);
            assert!(renderer.record(&device, &list, rtv, (width, height), format, &left_view));
            right_view.side = 1;
            assert!(renderer.record(&device, &list, rtv, (width, height), format, &right_view));
            crate::host::record_barriers(&list, &[transition(&target, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            list.CopyTextureRegion(&placed(&readback), 0, 0, 0, &whole, None);
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let event = CreateEventW(None, false, false, None).unwrap();
            queue.Signal(&fence, 1).unwrap();
            fence.SetEventOnCompletion(1, event).unwrap();
            WaitForSingleObject(event, INFINITE);
            let data = mapped(&readback).unwrap();
            let pixels = std::slice::from_raw_parts(data, bytes as usize);
            let rgb: Vec<u8> = pixels.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
            let g = geometry(&left_view, width, height);
            let at = |x: f32, y: f32| {
                let i = ((y as u32 * width + x as u32) * 3) as usize;
                [rgb[i], rgb[i + 1], rgb[i + 2]]
            };
            assert_eq!(at(g.x + 2.0, g.y + 2.0), [0x2E, 0x6B, 0xD8]);
            let behind = at(g.x + g.w / 2.0, g.y + g.header + g.sub + g.row * 3.5);
            let original = &picture[(((g.y + g.header + g.sub + g.row * 3.5) as u32 * width + (g.x + g.w / 2.0) as u32) * 4) as usize..][..3];
            assert!(behind.iter().zip(original).all(|(a, b)| *a < *b && *a > 0 || *b == 0), "{behind:?} over {original:?}");
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("menu-preview.png");
            std::fs::write(&path, png(width, height, &rgb)).unwrap();
        }
    }

    fn drawn(view: &View, width: u32, height: u32, base: [f32; 3]) -> Vec<[f32; 3]> {
        let format = DXGI_FORMAT_R8G8B8A8_UNORM;
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).expect("factory");
            let adapter: IDXGIAdapter = factory.EnumWarpAdapter().expect("WARP");
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(&adapter, windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0, &mut device).expect("device");
            let device = device.unwrap();
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                .unwrap();
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
            let heap_props = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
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
            let mut target: Option<ID3D12Resource> = None;
            device.CreateCommittedResource(&heap_props, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_RENDER_TARGET, None, &mut target).unwrap();
            let target = target.unwrap();
            let rtvs: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 1, ..Default::default() })
                .unwrap();
            let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
            device.CreateRenderTargetView(&target, None, rtv);
            list.ClearRenderTargetView(rtv, &[base[0], base[1], base[2], 1.0], None);
            let mut renderer = Renderer::new(&device).expect("renderer");
            assert!(renderer.record(&device, &list, rtv, (width, height), format, view));
            let pitch = (width * 4).next_multiple_of(256);
            let size = u64::from(pitch) * u64::from(height);
            let readback = buffer(&device, D3D12_HEAP_TYPE_READBACK, size, D3D12_RESOURCE_STATE_COPY_DEST).unwrap();
            crate::host::record_barriers(&list, &[transition(&target, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&readback),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: format, Width: width, Height: height, Depth: 1, RowPitch: pitch },
                    },
                },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&target),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let event = CreateEventW(None, false, false, None).unwrap();
            queue.Signal(&fence, 1).unwrap();
            fence.SetEventOnCompletion(1, event).unwrap();
            WaitForSingleObject(event, INFINITE);
            let data = std::slice::from_raw_parts(mapped(&readback).unwrap(), size as usize);
            let mut out = Vec::with_capacity((width * height) as usize);
            for y in 0..height {
                for x in 0..width {
                    let i = (y * pitch + x * 4) as usize;
                    out.push(decode(format, &data[i..i + 4]));
                }
            }
            out
        }
    }

    #[test]
    fn the_world_page_draws_what_each_unverified_row_lacks() {
        let (width, height) = (1280u32, 720u32);
        let t = Instant::now();
        let mut menu = Menu::with_available(|_| false);
        menu.set_open(true);
        for _ in 0..2 {
            menu.press(crate::modmenu::PAD_DOWN, t);
        }
        menu.press(crate::modmenu::PAD_A, t);
        assert_eq!(menu.page(), PageId::World);
        let view = menu.view(t);
        assert_eq!(view.rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(), vec!["Time of Day", "Weather", "Freeze Time", "Water Level"]);
        let g = geometry(&view, width, height);
        let atlas = Atlas::build(g.body_px, g.title_px).expect("GDI atlas");
        let texts: Vec<String> = atlas
            .shapes(&view, width, height)
            .into_iter()
            .filter_map(|s| match s {
                Shape::Text { text, .. } => Some(text),
                Shape::Rect { .. } => None,
            })
            .collect();
        for want in ["World", "1/4", "Time of Day", "< not found >", "Weather", "Freeze Time", "Water Level", "needs discovery"] {
            assert!(texts.iter().any(|x| x == want), "{want} in {texts:?}");
        }
        assert_eq!(texts.iter().filter(|x| x.as_str() == "not found").count(), 2);
        assert!(!texts.iter().any(|x| x == TICK));
        let base = [0.5f32, 0.6, 0.8];
        let pixels = drawn(&view, width, height, base);
        let at = |x: u32, y: u32| pixels[(y * width + x) as usize];
        let lit = |x0: f32, x1: f32, y0: f32, y1: f32| {
            let mut n = 0;
            for y in y0 as u32..y1 as u32 {
                for x in x0 as u32..x1 as u32 {
                    if at(x, y).iter().all(|c| *c > 0.8) {
                        n += 1;
                    }
                }
            }
            n
        };
        let top = g.y + g.header + g.sub;
        let middle = g.x + g.w / 2.0;
        let needs = atlas.measure(Font::Body, "needs discovery");
        let found = atlas.measure(Font::Body, "not found");
        for row in 0..4 {
            let (y0, y1) = (top + g.row * row as f32, top + g.row * (row + 1) as f32);
            assert!(lit(g.x + g.pad, middle, y0, y1) > 20, "row {row} label");
            let value = lit(g.x + g.w - g.pad - needs.max(found) - g.pad * 3.0, g.x + g.w - g.pad, y0, y1);
            assert!(value > 20, "row {row} value: {value} lit pixels");
        }
        let outside = at((g.x + g.w + 20.0) as u32, (top + g.row) as u32);
        assert!(outside.iter().zip(base).all(|(a, b)| (a - b).abs() < 0.03), "outside {outside:?}");
    }
}
