use crate::{Desktop, Rect};
use anyhow::{Result, ensure};
use x11rb::{
    NONE,
    connection::{Connection, RequestConnection},
    protocol::{
        render,
        render::ConnectionExt as _,
        shape::{ConnectionExt as _, SK, SO},
        xproto::*,
    },
    wrapper::ConnectionExt as _,
};

/// A borderless overlay. It never asks the window manager to switch desktops
/// or steals input focus. The client decides when to map and which input (if
/// any) to grab. A server-side pixmap handles Expose without repainting.
pub struct Surface {
    d: Desktop,
    pub id: Window,
    rect: Rect,
    depth: u8,
    visual: Visualtype,
    composited: bool,
    colormap: Colormap,
    gc: Gcontext,
    pixmap: Pixmap,
    shaped: bool,
    transparent: bool,
}

fn argb(d: &Desktop) -> Option<Visualtype> {
    let atom = d.atom(&format!("_NET_WM_CM_S{}", d.index)).ok()?;
    if d.get_selection_owner(atom).ok()?.reply().ok()?.owner == NONE {
        return None;
    }
    let r = d.render_query_pict_formats().ok()?.reply().ok()?;
    let formats = &r
        .screens
        .get(d.index)?
        .depths
        .iter()
        .find(|depth| depth.depth == 32)?
        .visuals;
    let depth = d
        .screen()
        .allowed_depths
        .iter()
        .find(|depth| depth.depth == 32)?;
    for f in formats {
        if r.formats.iter().any(|p| {
            p.id == f.format
                && p.type_ == render::PictType::DIRECT
                && p.direct.alpha_mask == 255
                && p.direct.alpha_shift == 24
        }) && let Some(v) = depth
            .visuals
            .iter()
            .find(|v| v.visual_id == f.visual && standard(v))
        {
            return Some(*v);
        }
    }
    None
}

fn standard(v: &Visualtype) -> bool {
    v.red_mask == 0x00ff0000 && v.green_mask == 0x0000ff00 && v.blue_mask == 0x000000ff
}

impl Surface {
    pub fn new(
        d: &Desktop,
        rect: Rect,
        app_id: &str,
        title: &str,
        transparent: bool,
    ) -> Result<Self> {
        let r = rect.checked()?;
        let screen = d.screen();
        let argb = transparent.then(|| argb(d)).flatten();
        let composited = argb.is_some();
        let visual = argb
            .or_else(|| {
                screen
                    .allowed_depths
                    .iter()
                    .flat_map(|v| &v.visuals)
                    .find(|v| v.visual_id == screen.root_visual)
                    .copied()
            })
            .ok_or_else(|| anyhow::anyhow!("Missing root visual"))?;
        ensure!(
            visual.class == VisualClass::TRUE_COLOR,
            "TrueColor X11 visual required"
        );
        let depth = if composited { 32 } else { screen.root_depth };
        let id = d.generate_id()?;
        let gc = d.generate_id()?;
        let colormap = if composited {
            let map = d.generate_id()?;
            d.create_colormap(ColormapAlloc::NONE, map, d.root, visual.visual_id)?
                .check()?;
            map
        } else {
            screen.default_colormap
        };
        let mask = EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::PROPERTY_CHANGE
            | EventMask::POINTER_MOTION
            | EventMask::ENTER_WINDOW
            | EventMask::LEAVE_WINDOW
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::KEY_PRESS
            | EventMask::KEY_RELEASE
            | EventMask::FOCUS_CHANGE;
        let aux = CreateWindowAux::new()
            .colormap(colormap)
            .border_pixel(0)
            .background_pixel(0)
            .override_redirect(1)
            .event_mask(mask);
        d.create_window(
            depth,
            id,
            d.root,
            r.x,
            r.y,
            r.width,
            r.height,
            0,
            WindowClass::INPUT_OUTPUT,
            visual.visual_id,
            &aux,
        )?
        .check()?;
        let result = Self {
            d: d.clone(),
            id,
            rect,
            depth,
            visual,
            composited,
            colormap,
            gc,
            pixmap: NONE,
            shaped: false,
            transparent,
        };
        d.create_gc(gc, id, &CreateGCAux::new().graphics_exposures(0))?
            .check()?;
        d.change_property8(
            PropMode::REPLACE,
            id,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            title.as_bytes(),
        )?;
        d.change_property8(
            PropMode::REPLACE,
            id,
            d.atom("_NET_WM_NAME")?,
            d.atom("UTF8_STRING")?,
            title.as_bytes(),
        )?;
        d.change_property8(
            PropMode::REPLACE,
            id,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            format!("{app_id}\0{app_id}\0").as_bytes(),
        )?;
        d.change_property32(
            PropMode::REPLACE,
            id,
            d.atom("_NET_WM_PID")?,
            AtomEnum::CARDINAL,
            &[std::process::id()],
        )?;
        d.change_property32(
            PropMode::REPLACE,
            id,
            d.atom("_NET_WM_WINDOW_TYPE")?,
            AtomEnum::ATOM,
            &[d.atom("_NET_WM_WINDOW_TYPE_POPUP_MENU")?],
        )?;
        Ok(result)
    }
    pub fn rect(&self) -> Rect {
        self.rect
    }
    pub fn composited(&self) -> bool {
        self.composited
    }
    pub fn show(&self) -> Result<()> {
        self.d.map_window(self.id)?;
        self.raise()
    }
    pub fn raise(&self) -> Result<()> {
        self.d.configure_window(
            self.id,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        )?;
        self.d.flush()?;
        Ok(())
    }
    pub fn hide(&self) -> Result<()> {
        self.d.unmap_window(self.id)?;
        self.d.flush()?;
        Ok(())
    }
    pub fn configure(&mut self, rect: Rect) -> Result<()> {
        if rect != self.rect {
            rect.checked()?;
            let mut config = ConfigureWindowAux::new().x(rect.x).y(rect.y);
            if rect.width != self.rect.width || rect.height != self.rect.height {
                config = config.width(rect.width).height(rect.height);
                if self.pixmap != NONE {
                    self.d.change_window_attributes(
                        self.id,
                        &ChangeWindowAttributesAux::new().background_pixel(0),
                    )?;
                    self.d.free_pixmap(self.pixmap)?;
                    self.pixmap = NONE;
                }
            }
            self.d.configure_window(self.id, &config)?;
            self.rect = rect;
            self.d.flush()?;
        }
        Ok(())
    }
    /// Restrict pointer input to a set of local rectangles. None restores the
    /// server's default, while an empty slice makes the entire window pass through.
    pub fn input(&self, areas: Option<&[Rectangle]>) -> Result<()> {
        self.shape(SK::INPUT, areas)?;
        self.d.flush()?;
        Ok(())
    }
    fn shape(&self, kind: SK, areas: Option<&[Rectangle]>) -> Result<()> {
        let Some(areas) = areas else {
            self.d.shape_mask(SO::SET, kind, self.id, 0, 0, NONE)?;
            return Ok(());
        };
        let n = (self.d.maximum_request_bytes() - 64) / 8;
        self.d.shape_rectangles(
            SO::SET,
            kind,
            ClipOrdering::UNSORTED,
            self.id,
            0,
            0,
            &areas[..n.min(areas.len())],
        )?;
        for chunk in areas[n.min(areas.len())..].chunks(n) {
            self.d.shape_rectangles(
                SO::UNION,
                kind,
                ClipOrdering::UNSORTED,
                self.id,
                0,
                0,
                chunk,
            )?;
        }
        Ok(())
    }
    /// Present a premultiplied BGRA8 buffer. X servers without a compositor
    /// receive an opaque, shaped window so invisible pixels never cover the desktop.
    pub fn present(&mut self, pixels: &[u8]) -> Result<()> {
        let r = self.rect.checked()?;
        let len = usize::from(r.width) * usize::from(r.height) * 4;
        ensure!(
            pixels.len() == len,
            "Wrong X11 buffer length ({} vs {len})",
            pixels.len()
        );
        let native = self.d.setup().image_byte_order == ImageOrder::LSB_FIRST
            && standard(&self.visual)
            && self
                .d
                .setup()
                .pixmap_formats
                .iter()
                .any(|fmt| fmt.depth == self.depth && fmt.bits_per_pixel == 32);
        if self.transparent && !self.composited {
            let areas = opaque_runs(pixels, r.width);
            if areas.len() != 1 || areas[0].width != r.width || areas[0].height != r.height {
                self.shape(SK::BOUNDING, Some(&areas))?;
                self.shaped = true;
            } else if self.shaped {
                self.shape(SK::BOUNDING, None)?;
                self.shaped = false;
            }
        }
        if self.pixmap == NONE {
            let pixmap = self.d.generate_id()?;
            self.d
                .create_pixmap(self.depth, pixmap, self.id, r.width, r.height)?
                .check()?;
            self.d.change_window_attributes(
                self.id,
                &ChangeWindowAttributesAux::new().background_pixmap(pixmap),
            )?;
            self.pixmap = pixmap;
        }
        let d = &self.d;
        if native {
            let stride = usize::from(r.width) * 4;
            let rows = ((d.maximum_request_bytes() - 64) / stride).min(256);
            ensure!(rows > 0, "A scanline exceeds the X server request size");
            for (n, data) in pixels.chunks(rows * stride).enumerate() {
                d.put_image(
                    ImageFormat::Z_PIXMAP,
                    self.pixmap,
                    self.gc,
                    r.width,
                    (data.len() / stride) as u16,
                    0,
                    (n * rows) as i16,
                    0,
                    self.depth,
                    data,
                )?;
            }
        } else {
            let mut image =
                x11rb::image::Image::allocate_native(r.width, r.height, self.depth, d.setup())?;
            let pack = |v: u8, mask: u32| {
                ((u64::from(v) * u64::from(mask >> mask.trailing_zeros()) / 255) as u32)
                    << mask.trailing_zeros()
            };
            for (idx, p) in pixels.chunks_exact(4).enumerate() {
                let color = pack(p[2], self.visual.red_mask)
                    | pack(p[1], self.visual.green_mask)
                    | pack(p[0], self.visual.blue_mask);
                let alpha = if self.composited {
                    u32::from(p[3]) << 24
                } else {
                    0
                };
                image.put_pixel(
                    (idx % usize::from(r.width)) as u16,
                    (idx / usize::from(r.width)) as u16,
                    color | alpha,
                );
            }
            image.put(&**d, self.pixmap, self.gc, 0, 0)?;
        }
        self.redraw()
    }
    pub fn redraw(&self) -> Result<()> {
        if self.pixmap != NONE {
            self.d.copy_area(
                self.pixmap,
                self.id,
                self.gc,
                0,
                0,
                0,
                0,
                self.rect.width as u16,
                self.rect.height as u16,
            )?;
            self.d.flush()?;
        }
        Ok(())
    }
}
impl Drop for Surface {
    fn drop(&mut self) {
        let d = &self.d;
        if self.pixmap != NONE {
            let _ = d.free_pixmap(self.pixmap);
        }
        let _ = d.free_gc(self.gc);
        let _ = d.destroy_window(self.id);
        if self.composited {
            let _ = d.free_colormap(self.colormap);
        }
        let _ = d.flush();
    }
}

fn opaque_runs(pixels: &[u8], width: u16) -> Vec<Rectangle> {
    let mut runs = Vec::<Rectangle>::new();
    for (y, row) in pixels.chunks_exact(usize::from(width) * 4).enumerate() {
        let mut start = None;
        for (x, opaque) in row[3..]
            .iter()
            .step_by(4)
            .map(|a| *a > 0)
            .chain(std::iter::once(false))
            .enumerate()
        {
            if opaque {
                start.get_or_insert(x);
                continue;
            }
            let Some(left) = start.take() else { continue };
            let span = (x - left) as u16;
            if let Some(last) = runs.last_mut()
                && last.x == left as i16
                && last.width == span
                && i32::from(last.y) + i32::from(last.height) == y as i32
            {
                last.height += 1;
            } else {
                runs.push(Rectangle {
                    x: left as i16,
                    y: y as i16,
                    width: span,
                    height: 1,
                });
            }
        }
    }
    runs
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shape_has_holes_and_merges_vertical_runs() {
        let mut rgba = [255u8; 72];
        assert_eq!(opaque_runs(&rgba, 6).len(), 1);
        rgba[3] = 0;
        rgba[(6 + 2) * 4 + 3] = 0;
        let areas = opaque_runs(&rgba, 6);
        assert_eq!(areas.len(), 4);
        assert_eq!(areas[0].x, 1);
        assert_eq!(areas[1].width, 2);
        assert_eq!(areas[2].x, 3);
    }
}
