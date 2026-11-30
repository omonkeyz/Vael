use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

pub(crate) const RGBA: u8 = 0;
pub(crate) const BGRA: u8 = 1;
pub(crate) const RGB10: u8 = 2;
const FRAMES_BEFORE_THE_ASK: u32 = 4;

struct Settings {
    folder: PathBuf,
    every_ms: u64,
}

pub(crate) fn every_ms_of(value: Option<&str>) -> u64 {
    value.and_then(|v| v.trim().parse::<f64>().ok()).filter(|s| s.is_finite() && *s >= 0.1).map_or(30_000, |s| (s * 1000.0) as u64)
}

fn settings() -> Option<&'static Settings> {
    static SETTINGS: OnceLock<Option<Settings>> = OnceLock::new();
    SETTINGS
        .get_or_init(|| {
            let folder = PathBuf::from(std::env::var_os("VAEL_FRAME_SHOT").filter(|v| !v.is_empty())?);
            if let Err(e) = std::fs::create_dir_all(&folder) {
                tracing::warn!("frame shots: no folder {} ({e}); none are taken", folder.display());
                return None;
            }
            let every_ms = every_ms_of(std::env::var("VAEL_FRAME_SHOT_EVERY_S").ok().as_deref());
            tracing::info!(
                "frame shots: the back buffer is saved to {} every {:.1} s after the world is seen (VAEL_FRAME_SHOT, VAEL_FRAME_SHOT_EVERY_S)",
                folder.display(),
                every_ms as f64 / 1000.0
            );
            Some(Settings { folder, every_ms })
        })
        .as_ref()
}

pub(crate) fn due(began_ms: Option<u64>, now_ms: u64, every_ms: u64, taken: u64) -> Option<u64> {
    let elapsed = now_ms.checked_sub(began_ms?)?;
    let n = elapsed / every_ms.max(1);
    (n > taken).then_some(n)
}

pub(crate) fn name(seconds: u64) -> String {
    format!("shot-{seconds:05}s.bmp")
}

pub(crate) fn kind_of(format: DXGI_FORMAT) -> Option<u8> {
    match format {
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => Some(RGBA),
        DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => Some(BGRA),
        DXGI_FORMAT_R10G10B10A2_UNORM => Some(RGB10),
        _ => None,
    }
}

pub(crate) fn bmp(width: u32, height: u32, pitch: usize, kind: u8, rows: &[u8]) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let line = (w * 3).next_multiple_of(4);
    let size = 54 + line * h;
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&(height as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&((line * h) as u32).to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..h).rev() {
        let row = &rows[y * pitch..y * pitch + w * 4];
        for p in row.chunks_exact(4) {
            let bgr = match kind {
                BGRA => [p[0], p[1], p[2]],
                RGB10 => {
                    let v = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
                    [((v >> 22) & 0xFF) as u8, ((v >> 12) & 0xFF) as u8, ((v >> 2) & 0xFF) as u8]
                }
                _ => [p[2], p[1], p[0]],
            };
            out.extend_from_slice(&bgr);
        }
        out.resize(out.len() + line - w * 3, 0);
    }
    out
}

struct Shot {
    seconds: u64,
    buffer: ID3D12Resource,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    kind: u8,
    frames: u32,
    asked: Option<u64>,
}

unsafe impl Send for Shot {}

#[derive(Default)]
struct State {
    began_ms: Option<u64>,
    taken: u64,
    shots: Vec<Shot>,
    fence: Option<ID3D12Fence>,
    value: u64,
}

unsafe impl Send for State {}

static STATE: Mutex<Option<State>> = Mutex::new(None);

pub(crate) fn wanted() -> Option<u64> {
    let settings = settings()?;
    if !crate::world_seen() {
        return None;
    }
    let now = crate::host::now_ms().max(1);
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let state = state.get_or_insert_with(State::default);
    if state.began_ms.is_none() {
        state.began_ms = Some(now);
    }
    let n = due(state.began_ms, now, settings.every_ms, state.taken)?;
    state.taken = n;
    Some(n * settings.every_ms / 1000)
}

pub(crate) unsafe fn record(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    state: D3D12_RESOURCE_STATES,
    seconds: u64,
) -> Option<Pending> {
    let Some(kind) = kind_of(unsafe { back.GetDesc() }.Format) else {
        tracing::warn!("frame shots: the back buffer's format {} is not one that is saved", unsafe { back.GetDesc() }.Format.0);
        return None;
    };
    unsafe {
        crate::host::record_barriers(list, &[crate::host::transition(back, state, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
        let read = read_back(device, list, back);
        crate::host::record_barriers(list, &[crate::host::transition(back, D3D12_RESOURCE_STATE_COPY_SOURCE, state)]);
        let (buffer, footprint) = read?;
        Some(Pending(Shot { seconds, buffer, footprint, kind, frames: FRAMES_BEFORE_THE_ASK, asked: None }))
    }
}

pub(crate) struct Pending(Shot);

unsafe fn read_back(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
) -> Option<(ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)> {
    let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let mut total = 0;
    unsafe {
        let desc = texture.GetDesc();
        device.GetCopyableFootprints(&desc, 0, 1, 0, Some(&mut footprint), None, None, Some(&mut total));
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: total,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut buffer).ok()?;
        let buffer = buffer?;
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&buffer),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(texture),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
        Some((buffer, footprint))
    }
}

pub(crate) fn sent(pending: Pending) {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    state.get_or_insert_with(State::default).shots.push(pending.0);
}

pub(crate) fn frame(device: &ID3D12Device, queue: &ID3D12CommandQueue) {
    let Some(settings) = settings() else {
        return;
    };
    let _ = advance(&settings.folder, device, queue);
}

fn advance(folder: &std::path::Path, device: &ID3D12Device, queue: &ID3D12CommandQueue) -> Vec<std::thread::JoinHandle<()>> {
    let mut saving = Vec::new();
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(state) = state.as_mut() else {
        return saving;
    };
    if state.shots.is_empty() {
        return saving;
    }
    if state.fence.is_none() {
        state.fence = unsafe { device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) }.ok();
    }
    let Some(fence) = state.fence.clone() else {
        state.shots.clear();
        return saving;
    };
    let done = unsafe { fence.GetCompletedValue() };
    let mut value = state.value;
    let mut ready = Vec::new();
    let mut waiting = Vec::new();
    for mut shot in state.shots.drain(..) {
        match shot.asked {
            Some(asked) if done >= asked => ready.push(shot),
            Some(_) => waiting.push(shot),
            None if shot.frames > 0 => {
                shot.frames -= 1;
                waiting.push(shot);
            }
            None => {
                value += 1;
                if unsafe { queue.Signal(&fence, value) }.is_ok() {
                    shot.asked = Some(value);
                    waiting.push(shot);
                }
            }
        }
    }
    state.value = value;
    state.shots = waiting;
    for shot in ready {
        let path = folder.join(name(shot.seconds));
        match std::thread::Builder::new().name("vael-frame-shot".into()).spawn(move || save(shot, path)) {
            Ok(handle) => saving.push(handle),
            Err(e) => tracing::warn!("frame shots: no thread to save one ({e})"),
        }
    }
    saving
}

fn save(shot: Shot, path: PathBuf) {
    let f = shot.footprint.Footprint;
    let mut data = std::ptr::null_mut();
    let bytes = unsafe {
        if let Err(e) = shot.buffer.Map(0, None, Some(&mut data)) {
            tracing::warn!("frame shots: the copy of the back buffer could not be read ({e})");
            return;
        }
        let rows = std::slice::from_raw_parts(data.cast::<u8>(), f.RowPitch as usize * (f.Height as usize - 1) + f.Width as usize * 4);
        let bytes = bmp(f.Width, f.Height, f.RowPitch as usize, shot.kind, rows);
        shot.buffer.Unmap(0, None);
        bytes
    };
    match std::fs::write(&path, &bytes) {
        Ok(()) => tracing::info!("frame shots: {} saved, {}x{}, {} s after the world was seen", path.display(), f.Width, f.Height, shot.seconds),
        Err(e) => tracing::warn!("frame shots: {} not saved ({e})", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shot_is_due_once_per_step_after_the_world_is_seen() {
        assert_eq!(due(None, 99_000, 30_000, 0), None);
        assert_eq!(due(Some(1_000), 30_999, 30_000, 0), None);
        assert_eq!(due(Some(1_000), 31_000, 30_000, 0), Some(1));
        assert_eq!(due(Some(1_000), 40_000, 30_000, 1), None);
        assert_eq!(due(Some(1_000), 61_000, 30_000, 1), Some(2));
        assert_eq!(due(Some(1_000), 200_000, 30_000, 2), Some(6));
        assert_eq!(due(Some(5_000), 1_000, 30_000, 0), None);
    }

    #[test]
    fn the_step_is_thirty_seconds_unless_told() {
        assert_eq!(every_ms_of(None), 30_000);
        assert_eq!(every_ms_of(Some("10")), 10_000);
        assert_eq!(every_ms_of(Some(" 2.5 ")), 2_500);
        assert_eq!(every_ms_of(Some("0")), 30_000);
        assert_eq!(every_ms_of(Some("soon")), 30_000);
    }

    #[test]
    fn shots_are_named_by_their_seconds() {
        assert_eq!(name(30), "shot-00030s.bmp");
        assert_eq!(name(180), "shot-00180s.bmp");
    }

    #[test]
    fn the_file_is_a_bottom_up_bmp_of_the_rows() {
        let pitch = 16;
        let mut rows = vec![0u8; pitch * 2];
        rows[0..4].copy_from_slice(&[10, 20, 30, 255]);
        rows[4..8].copy_from_slice(&[40, 50, 60, 255]);
        rows[8..12].copy_from_slice(&[70, 80, 90, 255]);
        rows[16..20].copy_from_slice(&[1, 2, 3, 255]);
        rows[20..24].copy_from_slice(&[4, 5, 6, 255]);
        rows[24..28].copy_from_slice(&[7, 8, 9, 255]);
        let file = bmp(3, 2, pitch, RGBA, &rows[..pitch + 12]);
        assert_eq!(&file[..2], b"BM");
        assert_eq!(file.len(), 54 + 12 * 2);
        assert_eq!(u32::from_le_bytes(file[2..6].try_into().unwrap()), 78);
        assert_eq!(i32::from_le_bytes(file[18..22].try_into().unwrap()), 3);
        assert_eq!(i32::from_le_bytes(file[22..26].try_into().unwrap()), 2);
        assert_eq!(&file[54..66], &[3, 2, 1, 6, 5, 4, 9, 8, 7, 0, 0, 0]);
        assert_eq!(&file[66..78], &[30, 20, 10, 60, 50, 40, 90, 80, 70, 0, 0, 0]);
        let swapped = bmp(3, 2, pitch, BGRA, &rows[..pitch + 12]);
        assert_eq!(&swapped[66..69], &[10, 20, 30]);
        let ten = (1023u32 | (512 << 10) | (4 << 20)).to_le_bytes();
        assert_eq!(&bmp(1, 1, 4, RGB10, &ten)[54..57], &[1, 128, 255]);
    }

    #[test]
    fn a_texture_on_the_card_comes_back_as_its_file() {
        let Some(gpu) = crate::host::host() else {
            return;
        };
        let (width, height) = (5u32, 3u32);
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(width),
            Height: height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut total = 0;
        unsafe { gpu.device.GetCopyableFootprints(&desc, 0, 1, 0, Some(&mut footprint), None, None, Some(&mut total)) };
        let pitch = footprint.Footprint.RowPitch as usize;
        let (from, data) = gpu.upload_buffer(total).unwrap();
        let mut rows = vec![0u8; total as usize];
        for y in 0..height as usize {
            for x in 0..width as usize {
                rows[y * pitch + x * 4..y * pitch + x * 4 + 4].copy_from_slice(&[(x * 40 + 1) as u8, (y * 70 + 2) as u8, (x + y * 5 + 3) as u8, 255]);
            }
        }
        let mut texture: Option<ID3D12Resource> = None;
        let list = gpu.new_list().unwrap();
        let pending = unsafe {
            std::ptr::copy_nonoverlapping(rows.as_ptr(), data, rows.len());
            gpu.device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut texture,
                )
                .unwrap();
            let texture = texture.as_ref().unwrap();
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(texture),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let source = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&from),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
            };
            list.list.CopyTextureRegion(&to, 0, 0, 0, &source, None);
            record(&gpu.device, &list.list, texture, D3D12_RESOURCE_STATE_COPY_DEST, 30).expect("the copy is recorded")
        };
        list.close();
        gpu.execute(&[&list]);
        sent(pending);
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join(name(30));
        let mut frames = 0;
        for _ in 0..2000 {
            frames += 1;
            let saving = advance(folder.path(), &gpu.device, gpu.engine_queue(0));
            let saved = !saving.is_empty();
            for handle in saving {
                handle.join().unwrap();
            }
            if saved {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(frames > FRAMES_BEFORE_THE_ASK, "the copy is not read in the frame it was recorded in");
        let file = std::fs::read(&path).expect("the shot is saved");
        assert_eq!(file, bmp(width, height, pitch, RGBA, &rows[..pitch * (height as usize - 1) + width as usize * 4]));
    }

    #[test]
    fn the_formats_saved_are_the_eight_and_ten_bit_ones() {
        assert_eq!(kind_of(DXGI_FORMAT_R8G8B8A8_UNORM), Some(RGBA));
        assert_eq!(kind_of(DXGI_FORMAT_B8G8R8A8_UNORM_SRGB), Some(BGRA));
        assert_eq!(kind_of(DXGI_FORMAT_R10G10B10A2_UNORM), Some(RGB10));
        assert_eq!(kind_of(DXGI_FORMAT_R16G16B16A16_FLOAT), None);
    }
}
