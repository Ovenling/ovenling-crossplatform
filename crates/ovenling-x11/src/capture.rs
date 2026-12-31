use crate::{Desktop, Rect};
use anyhow::{Context, Result, ensure};
use x11rb::{
    connection::Connection,
    protocol::{xfixes::ConnectionExt as _, xproto::*},
};

impl Desktop {
    /// Read the root in bounded strips, returning opaque RGBA8 pixels.
    pub fn capture(&self, rect: Rect, include_cursor: bool, max_pixels: usize) -> Result<Vec<u8>> {
        let r = rect.checked()?;
        ensure!(
            rect.intersection(self.bounds()?) == Some(rect),
            "Screenshot extends beyond the X11 screen"
        );
        let pixels = usize::from(r.width) * usize::from(r.height);
        ensure!(
            pixels <= max_pixels,
            "Screenshot exceeds the configured pixel limit"
        );
        let mut out = Vec::new();
        out.try_reserve_exact(pixels * 4)?;
        out.resize(pixels * 4, 0);
        self.capture_into(rect, include_cursor, &mut out, || false)?;
        Ok(out)
    }
    /// Fill a caller-owned RGBA buffer without allocating a second full frame.
    pub fn capture_into(
        &self,
        rect: Rect,
        include_cursor: bool,
        out: &mut [u8],
        cancel: impl Fn() -> bool,
    ) -> Result<()> {
        let r = rect.checked()?;
        ensure!(
            rect.intersection(self.bounds()?) == Some(rect),
            "Screenshot extends beyond the X11 screen"
        );
        ensure!(
            out.len() == usize::from(r.width) * usize::from(r.height) * 4,
            "Incorrect X11 frame length"
        );
        let visual = self
            .screen()
            .allowed_depths
            .iter()
            .flat_map(|v| &v.visuals)
            .find(|v| v.visual_id == self.screen().root_visual)
            .context("Missing root visual")?;
        ensure!(
            visual.class == VisualClass::TRUE_COLOR,
            "X11 screenshot requires TrueColor"
        );
        let mut target = out.chunks_exact_mut(4);
        let native = visual.red_mask == 0xff0000
            && visual.green_mask == 0xff00
            && visual.blue_mask == 255
            && self.setup().image_byte_order == ImageOrder::LSB_FIRST;
        let channel = |v: u32, mask: u32| {
            let component = (v & mask) >> mask.trailing_zeros();
            let max = mask >> mask.trailing_zeros();
            ((component * 255 + max / 2) / max) as u8
        };
        for y in (0..r.height).step_by(256) {
            ensure!(!cancel(), "Screenshot cancelled");
            let rows = 256.min(r.height - y);
            let (image, _) = x11rb::image::Image::get(
                &**self,
                self.root,
                r.x,
                r.y.checked_add_unsigned(y)
                    .context("X11 capture y overflow")?,
                r.width,
                rows,
            )?;
            if native && u8::from(image.bits_per_pixel()) == 32 {
                for p in image
                    .data()
                    .chunks_exact(4)
                    .take(usize::from(r.width) * usize::from(rows))
                {
                    target
                        .next()
                        .context("X11 frame overflow")?
                        .copy_from_slice(&[p[2], p[1], p[0], 255]);
                }
            } else {
                for j in 0..rows {
                    for i in 0..r.width {
                        let v = image.get_pixel(i, j);
                        target
                            .next()
                            .context("X11 frame overflow")?
                            .copy_from_slice(&[
                                channel(v, visual.red_mask),
                                channel(v, visual.green_mask),
                                channel(v, visual.blue_mask),
                                255,
                            ]);
                    }
                }
            }
        }
        ensure!(target.next().is_none(), "Truncated X11 screenshot");
        if include_cursor {
            self.xfixes_query_version(5, 0)?
                .reply()
                .context("XFixes is required for cursor capture")?;
            let c = self.xfixes_get_cursor_image()?.reply()?;
            ensure!(
                c.width > 0 || c.cursor_image.is_empty(),
                "Invalid X11 cursor size"
            );
            for (index, argb) in c.cursor_image.iter().copied().enumerate() {
                let x = i32::from(c.x) - i32::from(c.xhot) + (index % usize::from(c.width)) as i32;
                let y = i32::from(c.y) - i32::from(c.yhot) + (index / usize::from(c.width)) as i32;
                if rect.contains(x, y) {
                    let offset =
                        ((y - rect.y) as usize * usize::from(r.width) + (x - rect.x) as usize) * 4;
                    let [a, r, g, b] = argb.to_be_bytes();
                    for (bg, fg) in out[offset..offset + 3].iter_mut().zip([r, g, b]) {
                        *bg = fg.saturating_add(
                            ((u16::from(*bg) * u16::from(255 - a) + 127) / 255) as u8,
                        );
                    }
                }
            }
        }
        Ok(())
    }
}
