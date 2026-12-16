use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub(super) struct Shape {
    pub w: u32,
    pub h: u32,
    pub hot: (u32, u32),
    /// Straight-alpha BGRA, top-down.
    pub bgra: Vec<u8>,
}

unsafe fn bitmap_size(b: HBITMAP) -> Option<(i32, i32)> {
    if b.is_invalid() {
        return None;
    }
    let mut bm = BITMAP::default();
    let n = GetObjectW(
        b,
        std::mem::size_of::<BITMAP>() as i32,
        Some(&mut bm as *mut _ as *mut _),
    );
    (n != 0).then_some((bm.bmWidth, bm.bmHeight))
}

/// The cursor's picture, `scale` times its size. `stroke`: how wide the lines of an inverting one
/// (the standard text pointer) must be, see pixels.rs.
pub(super) unsafe fn render(h: HCURSOR, scale: f32, stroke: u32) -> Option<Shape> {
    let mut ii = ICONINFO::default();
    GetIconInfo(HICON(h.0), &mut ii).ok()?;
    let size =
        bitmap_size(ii.hbmColor).or_else(|| bitmap_size(ii.hbmMask).map(|(w, h)| (w, h / 2)));
    if !ii.hbmColor.is_invalid() {
        let _ = DeleteObject(ii.hbmColor);
    }
    if !ii.hbmMask.is_invalid() {
        let _ = DeleteObject(ii.hbmMask);
    }
    let (sw, sh) = size?;
    if sw <= 0 || sh <= 0 {
        return None;
    }
    let (sw, sh) = (sw as u32, sh as u32);
    let scale = if scale.is_finite() && scale > 0.05 {
        scale
    } else {
        1.0
    };
    let tw = ((sw as f32 * scale).round() as u32).clamp(8, 128);
    let th = ((sh as f32 * scale).round() as u32).clamp(8, 128);
    let (own, invert) = picture(h, sw, sh)?;
    let bgra = if invert.contains(&true) {
        // Not left to GDI: made smaller by it, the text pointer loses its one-pixel lines, all
        // of them at 3/4 (a 1440p desktop sent as 1080p).
        crate::pixels::pointer_image(&own, &invert, (sw, sh), (tw, th), stroke)
    } else if (tw, th) == (sw, sh) {
        own
    } else {
        picture(h, tw, th)?.0
    };
    let hot = (
        (ii.xHotspot as f32 * tw as f32 / sw as f32) as u32,
        (ii.yHotspot as f32 * th as f32 / sh as f32) as u32,
    );
    Some(Shape {
        w: tw,
        h: th,
        hot: (hot.0.min(tw - 1), hot.1.min(th - 1)),
        bgra,
    })
}

/// Draws the cursor on black and on white; the difference gives the alpha (straight-alpha BGRA),
/// and which pixels invert what is under them (left transparent).
unsafe fn picture(h: HCURSOR, w: u32, hh: u32) -> Option<(Vec<u8>, Vec<bool>)> {
    let black = draw(h, w, hh, 0x00)?;
    let white = draw(h, w, hh, 0xFF)?;
    let n = (w * hh) as usize;
    let mut out = vec![0u8; n * 4];
    let mut invert = vec![false; n];
    for i in 0..n {
        let (b, w) = (&black[i * 4..i * 4 + 4], &white[i * 4..i * 4 + 4]);
        if b[1] > 128 && w[1] < 128 {
            invert[i] = true;
            continue;
        }
        let a = 255 - (w[1] as i32 - b[1] as i32).clamp(0, 255);
        if a == 0 {
            continue;
        }
        for c in 0..3 {
            out[i * 4 + c] = ((b[c] as i32 * 255 / a).min(255)) as u8;
        }
        out[i * 4 + 3] = a as u8;
    }
    Some((out, invert))
}

unsafe fn draw(h: HCURSOR, w: u32, hh: u32, bg: u8) -> Option<Vec<u8>> {
    let dc = CreateCompatibleDC(None);
    if dc.is_invalid() {
        return None;
    }
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(hh as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    let out = match CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
        Ok(dib) if !bits.is_null() => {
            let old = SelectObject(dc, dib);
            let len = (w * hh * 4) as usize;
            std::ptr::write_bytes(bits as *mut u8, bg, len);
            let ok = DrawIconEx(
                dc,
                0,
                0,
                HICON(h.0),
                w as i32,
                hh as i32,
                0,
                None,
                DI_NORMAL,
            )
            .is_ok();
            let _ = GdiFlush();
            let v = ok.then(|| std::slice::from_raw_parts(bits as *const u8, len).to_vec());
            SelectObject(dc, old);
            let _ = DeleteObject(dib);
            v
        }
        _ => None,
    };
    let _ = DeleteDC(dc);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_pointer_is_seen_at_every_scale() {
        // A 1440p desktop sent as 1080p, a 4K one as 1080p and 720p.
        for scale in [1.0, 0.75, 0.5, 1.0 / 3.0] {
            for (name, id) in [
                ("text", IDC_IBEAM),
                ("cross", IDC_CROSS),
                ("arrow", IDC_ARROW),
            ] {
                let s = unsafe { render(LoadCursorW(None, id).unwrap(), scale, 1) }.unwrap();
                let dark = s
                    .bgra
                    .chunks_exact(4)
                    .filter(|p| p[3] > 128 && p[1] < 128)
                    .count();
                let light = s
                    .bgra
                    .chunks_exact(4)
                    .filter(|p| p[3] > 128 && p[1] > 128)
                    .count();
                assert!(
                    dark > 3 && light > 3,
                    "{name} at {scale}: {dark} dark, {light} light pixels"
                );
            }
        }
    }
}
