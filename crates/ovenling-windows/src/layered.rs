//! Premultiplied BGRA for UpdateLayeredWindow, on the owning UI thread.
use std::{io, mem::size_of, ptr::null_mut};
use windows_sys::Win32::{Foundation::*, Graphics::Gdi::*, UI::WindowsAndMessaging::*};

pub struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    data: *mut u8,
    size: SIZE,
}
impl Surface {
    pub fn new(size: SIZE) -> Result<Self, String> {
        // The DIB stride is exactly four bytes per pixel. Bound the total
        // before entering GDI and before exposing a Rust slice.
        if size.cx <= 0
            || size.cy <= 0
            || i64::from(size.cx) * i64::from(size.cy) > i64::from(i32::MAX) / 4
        {
            return Err("Invalid layered window dimensions".into());
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.cx,
                biHeight: -size.cy,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: dimensions are bounded by the validated visible region; the
        // bitmap is selected into only this DC and released in reverse order.
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            if dc.is_null() {
                return Err(io::Error::last_os_error().to_string());
            }
            let mut data = null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut data, null_mut(), 0);
            if bitmap.is_null() || data.is_null() {
                let e = io::Error::last_os_error();
                if !bitmap.is_null() {
                    DeleteObject(bitmap);
                }
                DeleteDC(dc);
                return Err(e.to_string());
            }
            let previous = SelectObject(dc, bitmap);
            if previous.is_null() {
                DeleteObject(bitmap);
                DeleteDC(dc);
                return Err("Cannot select layer bitmap".into());
            }
            // CreateDIBSection does not promise initialized pixels.
            data.cast::<u8>()
                .write_bytes(0, size.cx as usize * size.cy as usize * 4);
            Ok(Self {
                dc,
                bitmap,
                previous,
                data: data.cast(),
                size,
            })
        }
    }
    pub fn matches(&self, size: SIZE) -> bool {
        self.size.cx == size.cx && self.size.cy == size.cy
    }
    pub fn pixels(&mut self) -> &mut [u8] {
        // SAFETY: 32 bpp is tightly packed; a mutable borrow excludes any GDI call.
        unsafe {
            std::slice::from_raw_parts_mut(
                self.data,
                self.size.cx as usize * self.size.cy as usize * 4,
            )
        }
    }
    /// Update the supplied window, optionally moving it at the same time.
    ///
    /// # Safety
    /// The caller must own a live layered HWND on this thread through the call.
    pub unsafe fn submit(
        &self,
        window: HWND,
        origin: Option<POINT>,
        opacity: f64,
    ) -> Result<(), String> {
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: (opacity * 255.).round() as u8,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        // SAFETY: GDI reads the completed surface synchronously.
        if unsafe {
            UpdateLayeredWindow(
                window,
                null_mut(),
                origin.as_ref().map_or(std::ptr::null(), std::ptr::from_ref),
                &self.size,
                self.dc,
                &POINT::default(),
                0,
                &blend,
                ULW_ALPHA,
            )
        } == 0
        {
            return Err(io::Error::last_os_error().to_string());
        }
        Ok(())
    }
}
impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: these handles belong exclusively to this surface.
        unsafe {
            SelectObject(self.dc, self.previous);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_sizes_are_rejected_before_gdi_allocation() {
        for (cx, cy) in [(0, 2), (-1, 4), (5, i32::MIN), (65535, 65535)] {
            assert!(Surface::new(SIZE { cx, cy }).is_err());
        }
    }
    #[test]
    fn layered_pixels_are_tightly_packed_and_initialized() {
        let size = SIZE { cx: 113, cy: 97 };
        let mut surface = Surface::new(size).unwrap();
        assert!(surface.matches(size));
        assert_eq!(surface.pixels(), vec![0; 113 * 97 * 4]);
        surface.pixels()[113 * 97 * 4 - 1] = 223;
        assert_eq!(surface.pixels().last(), Some(&223));
    }
}
