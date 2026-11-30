use windows::Win32::Foundation::{COLORREF, SIZE};
use windows::Win32::Graphics::Gdi::*;
use windows::core::w;

pub(super) const COLS: u32 = 16;
pub(super) const GLYPHS: u32 = 96;
pub(super) const DEGREE: u32 = 95;

pub(super) struct Atlas {
    pub(super) texels: Vec<u32>,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) cell_w: u32,
    pub(super) cell_h: u32,
    pub(super) pad: u32,
    pub(super) advance: u32,
    pub(super) line: u32,
}

impl Atlas {
    pub(super) fn glyph(&self, c: char) -> Option<u32> {
        match c {
            ' ' => None,
            '°' => Some(DEGREE),
            c if (c as u32) > 32 && (c as u32) < 127 => Some(c as u32 - 32),
            _ => Some('?' as u32 - 32),
        }
    }

    pub(super) fn origin(&self, g: u32) -> (u32, u32) {
        ((g % COLS) * self.cell_w, (g / COLS) * self.cell_h)
    }
}

pub(super) fn build(px: i32) -> Result<Atlas, String> {
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return Err("CreateCompatibleDC failed".into());
        }
        let font = CreateFontW(-px, 0, 0, 0, 700, 0, 0, 0, DEFAULT_CHARSET, OUT_TT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY, 1 | 0x30, w!("Consolas"));
        if font.is_invalid() {
            let _ = DeleteDC(dc);
            return Err("CreateFontW(Consolas) failed".into());
        }
        let old_font = SelectObject(dc, HGDIOBJ(font.0));
        let mut tm = TEXTMETRICW::default();
        let _ = GetTextMetricsW(dc, &mut tm);
        let m: Vec<u16> = "M".encode_utf16().collect();
        let mut sz = SIZE::default();
        let _ = GetTextExtentPoint32W(dc, &m, &mut sz);
        let advance = sz.cx.max(tm.tmAveCharWidth).max(1) as u32;
        let glyph_h = tm.tmHeight.max(1) as u32;
        let radius = ((px as u32) / 14).max(1);
        let pad = radius + 1;
        let cell_w = advance + pad * 2;
        let cell_h = glyph_h + pad * 2;
        let rows = GLYPHS.div_ceil(COLS);
        let width = COLS * cell_w;
        let height = rows * cell_h;
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = core::ptr::null_mut();
        let bmp = match CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(b) if !bits.is_null() => b,
            _ => {
                SelectObject(dc, old_font);
                let _ = DeleteObject(HGDIOBJ(font.0));
                let _ = DeleteDC(dc);
                return Err("CreateDIBSection failed".into());
            }
        };
        let old_bmp = SelectObject(dc, HGDIOBJ(bmp.0));
        SetTextColor(dc, COLORREF(0x00ff_ffff));
        SetBkMode(dc, TRANSPARENT);
        for g in 0..GLYPHS {
            let ch = if g == DEGREE { '°' } else { char::from_u32(g + 32).unwrap_or('?') };
            let s: Vec<u16> = ch.encode_utf16(&mut [0u16; 2]).to_vec();
            let (x, y) = ((g % COLS) * cell_w + pad, (g / COLS) * cell_h + pad);
            let _ = TextOutW(dc, x as i32, y as i32, &s);
        }
        let _ = GdiFlush();
        let n = (width * height) as usize;
        let src = core::slice::from_raw_parts(bits.cast::<u8>(), n * 4);
        let fill: Vec<u8> = (0..n).map(|i| src[i * 4].max(src[i * 4 + 1]).max(src[i * 4 + 2])).collect();
        SelectObject(dc, old_bmp);
        SelectObject(dc, old_font);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteObject(HGDIOBJ(font.0));
        let _ = DeleteDC(dc);
        let r = radius as i32;
        let r2 = r * r + r;
        let mut texels = vec![0u32; n];
        for y in 0..height as i32 {
            for x in 0..width as i32 {
                let mut o = 0u8;
                for dy in -r..=r {
                    for dx in -r..=r {
                        if dx * dx + dy * dy > r2 {
                            continue;
                        }
                        let (sx, sy) = (x + dx, y + dy);
                        if sx < 0 || sy < 0 || sx >= width as i32 || sy >= height as i32 {
                            continue;
                        }
                        o = o.max(fill[(sy as u32 * width + sx as u32) as usize]);
                    }
                }
                let i = (y as u32 * width + x as u32) as usize;
                texels[i] = fill[i] as u32 | (o as u32) << 8;
            }
        }
        Ok(Atlas { texels, width, height, cell_w, cell_h, pad, advance, line: glyph_h })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_atlas_has_ink_for_every_glyph() {
        let a = build(20).unwrap();
        assert_eq!(a.texels.len(), (a.width * a.height) as usize);
        assert_eq!(a.width, COLS * a.cell_w);
        for c in "0123456789%/-.°CMHzBFPSrametimGUxdopVRAg".chars() {
            let g = a.glyph(c).unwrap();
            let (u, v) = a.origin(g);
            let lit = (0..a.cell_h).flat_map(|y| (0..a.cell_w).map(move |x| (x, y))).filter(|&(x, y)| a.texels[((v + y) * a.width + u + x) as usize] & 255 > 128).count();
            assert!(lit > 0, "{c} has no ink");
        }
        assert!(a.glyph(' ').is_none());
    }
}
