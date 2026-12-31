//! Premultiplied BGRA software rendering for egui 0.33 on Linux and Windows.
//! The calling presenter owns buffers, window lifetimes and frame submission.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::{collections::HashMap, sync::Arc};

use egui::{
    ColorImage, TextureId, TextureOptions,
    epaint::{ClippedPrimitive, ImageData, Primitive, Vertex, textures::TexturesDelta},
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PaintError {
    #[error("invalid egui canvas")]
    InvalidCanvas,
    #[error("invalid egui texture update")]
    InvalidTexture,
    #[error("unsupported egui paint primitive")]
    UnsupportedPrimitive,
    #[error("experimental GPU renderer: {0}")]
    Gpu(String),
}

#[derive(Default)]
pub struct SoftwarePainter {
    textures: HashMap<TextureId, (Arc<ColorImage>, TextureOptions)>,
}

impl SoftwarePainter {
    /// Apply uploads before painting, and frees afterwards, as required by egui.
    ///
    /// # Errors
    /// Returns a paint error for invalid textures, geometry or canvas dimensions.
    pub fn paint(
        &mut self,
        canvas: &mut [u8],
        size: [usize; 2],
        pixels_per_point: f32,
        primitives: &[ClippedPrimitive],
        delta: &TexturesDelta,
    ) -> Result<(), PaintError> {
        self.paint_viewport(
            canvas,
            size,
            pixels_per_point,
            primitives,
            delta,
            egui::Vec2::ZERO,
        )
    }

    /// Translate in physical pixels after scaling so adjacent outputs share
    /// identical tessellation coordinates, including at scale 3.
    pub fn paint_viewport(
        &mut self,
        canvas: &mut [u8],
        size: [usize; 2],
        pixels_per_point: f32,
        primitives: &[ClippedPrimitive],
        delta: &TexturesDelta,
        origin: egui::Vec2,
    ) -> Result<(), PaintError> {
        let result = self.paint_inner(canvas, size, pixels_per_point, primitives, delta, origin);
        for id in &delta.free {
            self.textures.remove(id);
        }
        result
    }

    /// Mirror texture changes without rasterizing the frame.
    ///
    /// # Errors
    /// Returns an error for an invalid upload or subregion.
    pub fn remember(&mut self, delta: &TexturesDelta) -> Result<(), PaintError> {
        self.upload(delta)?;
        for id in &delta.free {
            self.textures.remove(id);
        }
        Ok(())
    }

    fn upload(&mut self, delta: &TexturesDelta) -> Result<(), PaintError> {
        for (id, update) in &delta.set {
            let ImageData::Color(image) = &update.image;
            if image.size.contains(&0)
                || image.size[0].checked_mul(image.size[1]) != Some(image.pixels.len())
            {
                return Err(PaintError::InvalidTexture);
            }
            if let Some([x, y]) = update.pos {
                let (texture, options) = self
                    .textures
                    .get_mut(id)
                    .ok_or(PaintError::InvalidTexture)?;
                if x.checked_add(image.width())
                    .is_none_or(|r| r > texture.width())
                    || y.checked_add(image.height())
                        .is_none_or(|b| b > texture.height())
                {
                    return Err(PaintError::InvalidTexture);
                }
                let texture = Arc::make_mut(texture);
                let stride = texture.width();
                for row in 0..image.height() {
                    let start = (y + row) * stride + x;
                    texture.pixels[start..start + image.width()].copy_from_slice(
                        &image.pixels[row * image.width()..(row + 1) * image.width()],
                    );
                }
                *options = update.options;
            } else {
                self.textures
                    .insert(*id, (Arc::clone(image), update.options));
            }
        }
        Ok(())
    }

    fn paint_inner(
        &mut self,
        canvas: &mut [u8],
        size: [usize; 2],
        pixels_per_point: f32,
        primitives: &[ClippedPrimitive],
        delta: &TexturesDelta,
        origin: egui::Vec2,
    ) -> Result<(), PaintError> {
        if size.contains(&0)
            || size[0].checked_mul(size[1]).and_then(|n| n.checked_mul(4)) != Some(canvas.len())
            || !pixels_per_point.is_finite()
            || pixels_per_point <= 0.0
            || !origin.is_finite()
        {
            return Err(PaintError::InvalidCanvas);
        }
        self.upload(delta)?;
        for primitive in primitives {
            let Primitive::Mesh(mesh) = &primitive.primitive else {
                return Err(PaintError::UnsupportedPrimitive);
            };
            if !mesh.is_valid() {
                return Err(PaintError::UnsupportedPrimitive);
            }
            let texture = self
                .textures
                .get(&mesh.texture_id)
                .ok_or(PaintError::InvalidTexture)?;
            let offset = origin * pixels_per_point;
            let clip = primitive.clip_rect * pixels_per_point;
            // Rect::translate reconstructs from size; an unbounded clip would
            // produce infinity + -infinity. Translate the endpoints directly.
            let clip = egui::Rect::from_min_max(clip.min - offset, clip.max - offset);
            // Pixel-center clipping agrees with triangle coverage, including
            // negative/fractional clip coordinates at output edges.
            let clip = [
                (clip.min.x - 0.5).ceil().clamp(0.0, size[0] as f32) as usize,
                (clip.min.y - 0.5).ceil().clamp(0.0, size[1] as f32) as usize,
                (clip.max.x - 0.5).ceil().clamp(0.0, size[0] as f32) as usize,
                (clip.max.y - 0.5).ceil().clamp(0.0, size[1] as f32) as usize,
            ];
            for triangle in mesh.indices.chunks_exact(3) {
                if clip[0] >= clip[2] || clip[1] >= clip[3] {
                    continue;
                }
                let vertices = std::array::from_fn(|i| {
                    let mut vertex = mesh.vertices[triangle[i] as usize];
                    vertex.pos = (vertex.pos.to_vec2() * pixels_per_point - offset).to_pos2();
                    vertex
                });
                rasterize(canvas, size[0], clip, vertices, texture);
            }
        }
        Ok(())
    }
}

struct Edge {
    start: egui::Pos2,
    delta: egui::Vec2,
    sign: f32,
    inclusive: bool,
}

impl Edge {
    fn new(a: egui::Pos2, b: egui::Pos2) -> Self {
        let inclusive = top_left(a, b);
        let (start, end, sign) = if inclusive { (a, b, 1.0) } else { (b, a, -1.0) };
        Self {
            start,
            delta: end - start,
            sign,
            inclusive,
        }
    }

    fn at(&self, point: egui::Pos2) -> f32 {
        let point = point - self.start;
        // Both owners evaluate a shared edge from the same endpoint. Reversing
        // an edge then negates the exact same result, avoiding rounding cracks
        // or double blending along long diagonals in wide sectors.
        self.sign * self.delta.x.mul_add(point.y, -self.delta.y * point.x)
    }
}

// Adjacent triangles share an edge but must never blend the same pixel twice.
#[allow(clippy::float_cmp)] // Exact shared-edge ownership; epsilon would double-blend seams.
fn top_left(a: egui::Pos2, b: egui::Pos2) -> bool {
    b.y < a.y || (b.y == a.y && b.x > a.x)
}

fn rasterize(
    canvas: &mut [u8],
    stride: usize,
    clip: [usize; 4],
    mut vertices: [Vertex; 3],
    texture: &(Arc<ColorImage>, TextureOptions),
) {
    let mut area = Edge::new(vertices[0].pos, vertices[1].pos).at(vertices[2].pos);
    if !area.is_finite() || area.abs() < f32::EPSILON {
        return;
    }
    if area < 0.0 {
        vertices.swap(1, 2);
        area = -area;
    }
    let [a, b, c] = vertices;
    let left = (a.pos.x.min(b.pos.x).min(c.pos.x) - 0.5)
        .ceil()
        .clamp(clip[0] as f32, clip[2].max(clip[0]) as f32) as usize;
    let right = (a.pos.x.max(b.pos.x).max(c.pos.x) - 0.5)
        .floor()
        .clamp(clip[0] as f32 - 1.0, clip[2] as f32 - 1.0) as isize;
    let top = (a.pos.y.min(b.pos.y).min(c.pos.y) - 0.5)
        .ceil()
        .clamp(clip[1] as f32, clip[3].max(clip[1]) as f32) as usize;
    let bottom = (a.pos.y.max(b.pos.y).max(c.pos.y) - 0.5)
        .floor()
        .clamp(clip[1] as f32 - 1.0, clip[3] as f32 - 1.0) as isize;
    if right < isize::try_from(left).expect("canvas width fits isize")
        || bottom < isize::try_from(top).expect("canvas height fits isize")
    {
        return;
    }
    let edges = [
        Edge::new(b.pos, c.pos),
        Edge::new(c.pos, a.pos),
        Edge::new(a.pos, b.pos),
    ];
    // Flat editor panels use egui's white texel with a single opaque
    // tint. Skip UV interpolation and blending for these solid triangles.
    if a.color.a() == u8::MAX
        && a.color == b.color
        && a.color == c.color
        && [a.uv, b.uv, c.uv]
            .iter()
            .all(|&uv| uv == egui::epaint::WHITE_UV)
        && texture.0.pixels[0] == egui::Color32::WHITE
    {
        let bgra = [a.color.b(), a.color.g(), a.color.r(), u8::MAX];
        let (pixels, _) = canvas.as_chunks_mut::<4>();
        for y in top..=bottom as usize {
            let span = solid_span(&edges, y, left..right as usize + 1);
            let offset = y * stride;
            pixels[offset + span.start..offset + span.end].fill(bgra);
        }
        return;
    }
    for y in top..=bottom as usize {
        for x in left..=right as usize {
            let p = egui::pos2(x as f32 + 0.5, y as f32 + 0.5);
            let values = edges.each_ref().map(|edge| edge.at(p));
            if values
                .iter()
                .zip(&edges)
                .any(|(&value, edge)| value < 0.0 || (value == 0.0 && !edge.inclusive))
            {
                continue;
            }
            let weights = values.map(|value| value / area);
            let uv = a.uv.to_vec2() * weights[0]
                + b.uv.to_vec2() * weights[1]
                + c.uv.to_vec2() * weights[2];
            let texel = sample(&texture.0, uv, texture.1);
            let mut source = [0_u8; 4];
            for channel in 0..4 {
                let tint = f32::from(a.color[channel]) * weights[0]
                    + f32::from(b.color[channel]) * weights[1]
                    + f32::from(c.color[channel]) * weights[2];
                source[channel] = (texel[channel] * tint / 255.0).round().clamp(0.0, 255.0) as u8;
            }
            let offset = (y * stride + x) * 4;
            let inverse = 255 - u32::from(source[3]);
            for (channel, src) in [source[2], source[1], source[0], source[3]]
                .into_iter()
                .enumerate()
            {
                canvas[offset + channel] = (u32::from(src)
                    + (u32::from(canvas[offset + channel]) * inverse + 127) / 255)
                    .min(255) as u8;
            }
        }
    }
}

/// Edge coverage is monotonic along one scanline. Intersect the three
/// accepted spans using the regular pixel-center tests, preserving exactly
/// the same boundary ownership even for subpixel coordinates.
fn solid_span(
    edges: &[Edge; 3],
    y: usize,
    mut span: std::ops::Range<usize>,
) -> std::ops::Range<usize> {
    for edge in edges {
        if span.is_empty() {
            break;
        }
        let inside = |x: usize| {
            let v = edge.at(egui::pos2(x as f32 + 0.5, y as f32 + 0.5));
            v > 0.0 || (v == 0.0 && edge.inclusive)
        };
        let left = inside(span.start);
        if left == inside(span.end - 1) {
            if !left {
                span.end = span.start;
            }
            continue;
        }
        let (mut lo, mut hi) = (span.start, span.end - 1);
        while hi - lo > 1 {
            let mid = lo.midpoint(hi);
            if inside(mid) == left {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        if left {
            span.end = hi;
        } else {
            span.start = hi;
        }
    }
    span
}

fn sample(image: &ColorImage, uv: egui::Vec2, options: TextureOptions) -> [f32; 4] {
    let x = uv.x * image.width() as f32 - 0.5;
    let y = uv.y * image.height() as f32 - 0.5;
    let texel = |x: f32, y: f32| {
        image.pixels[y.clamp(0.0, (image.height() - 1) as f32) as usize * image.width()
            + x.clamp(0.0, (image.width() - 1) as f32) as usize]
            .to_array()
            .map(f32::from)
    };
    if options.magnification == egui::TextureFilter::Nearest {
        return texel((x + 0.5).floor(), (y + 0.5).floor());
    }
    let tx = x - x.floor();
    let ty = y - y.floor();
    let upper_left = texel(x.floor(), y.floor());
    let upper_right = texel(x.floor() + 1.0, y.floor());
    let lower_left = texel(x.floor(), y.floor() + 1.0);
    let lower_right = texel(x.floor() + 1.0, y.floor() + 1.0);
    std::array::from_fn(|i| {
        (upper_left[i] * (1.0 - tx) + upper_right[i] * tx) * (1.0 - ty)
            + (lower_left[i] * (1.0 - tx) + lower_right[i] * tx) * ty
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{
        Color32, Pos2, Rect,
        epaint::{ImageDelta, Mesh},
        pos2,
    };

    fn white_texture() -> TexturesDelta {
        TexturesDelta {
            set: vec![(
                TextureId::Managed(0),
                ImageDelta::full(
                    ColorImage::filled([1, 1], Color32::WHITE),
                    TextureOptions::NEAREST,
                ),
            )],
            ..Default::default()
        }
    }

    #[test]
    fn fallback_retains_uploaded_textures_and_honors_frees() {
        let mut painter = SoftwarePainter::default();
        painter.remember(&white_texture()).unwrap();
        let primitive = rectangle(
            Rect::from_min_max(pos2(0., 0.), pos2(2., 2.)),
            Color32::RED,
            Rect::EVERYTHING,
        );
        let mut canvas = [0; 16];
        painter
            .paint(
                &mut canvas,
                [2, 2],
                1.,
                &[primitive],
                &TexturesDelta::default(),
            )
            .unwrap();
        assert!(
            canvas
                .chunks_exact(4)
                .all(|pixel| pixel == [0, 0, 255, 255])
        );
        let mut release = TexturesDelta::default();
        release.free.push(TextureId::Managed(0));
        painter.remember(&release).unwrap();
        assert!(painter.textures.is_empty());
    }

    fn rectangle(rect: Rect, color: Color32, clip_rect: Rect) -> ClippedPrimitive {
        let mut mesh = Mesh::default();
        mesh.add_colored_rect(rect, color);
        ClippedPrimitive {
            clip_rect,
            primitive: Primitive::Mesh(mesh),
        }
    }

    #[test]
    fn solid_spans_match_textured_coverage_on_clipped_scaled_edges() {
        let size = [117, 84];
        let mut canvas = vec![0; size[0] * size[1] * 4];
        let mut reference = canvas.clone();
        let texture = (
            Arc::new(ColorImage::filled([1, 1], Color32::WHITE)),
            TextureOptions::LINEAR,
        );
        let color = Color32::from_rgb(33, 111, 248);
        for i in 0..90 {
            let angle = (i as f32).to_radians();
            let points = [0.0, 1.73, 3.89].map(|offset| {
                let (s, c) = (angle + offset).sin_cos();
                egui::pos2(40.5 + c * 76.8, 35.2 + s * 43.2)
            });
            let mut vertices = points.map(|pos| Vertex {
                pos,
                uv: egui::epaint::WHITE_UV,
                color,
            });
            canvas.fill(0);
            reference.fill(0);
            let clip = [7, 5, 110, 77];
            rasterize(&mut canvas, size[0], clip, vertices, &texture);
            // Nonzero UVs still sample the same white pixel but require
            // the regular interpolation path.
            for v in &mut vertices {
                v.uv = pos2(0.5, 0.5);
            }
            rasterize(&mut reference, size[0], clip, vertices, &texture);
            assert!(canvas == reference, "different coverage at angle {i}");
        }
    }

    #[test]
    fn shared_triangle_edges_blend_once_and_preserve_premultiplied_bgra() {
        let primitive = rectangle(
            Rect::from_min_max(Pos2::ZERO, pos2(4.0, 4.0)),
            Color32::from_rgba_premultiplied(64, 32, 16, 128),
            Rect::EVERYTHING,
        );
        let mut canvas = vec![0; 4 * 4 * 4];
        SoftwarePainter::default()
            .paint(&mut canvas, [4, 4], 1.0, &[primitive], &white_texture())
            .unwrap();
        assert!(
            canvas.chunks_exact(4).all(|p| p == [16, 32, 64, 128]),
            "diagonal seam or channel-order error: {canvas:?}"
        );
    }

    #[test]
    fn long_fractional_shared_edges_have_neither_cracks_nor_double_blending() {
        let primitive = rectangle(
            Rect::from_min_max(pos2(0.12345, 0.12345), pos2(255.7654, 255.7654)),
            Color32::from_rgba_premultiplied(64, 32, 16, 128),
            Rect::EVERYTHING,
        );
        let mut canvas = vec![0; 256 * 256 * 4];
        SoftwarePainter::default()
            .paint(&mut canvas, [256, 256], 1.0, &[primitive], &white_texture())
            .unwrap();
        for y in 1..255 {
            for x in 1..255 {
                let offset = (y * 256 + x) * 4;
                assert_eq!(
                    &canvas[offset..offset + 4],
                    &[16, 32, 64, 128],
                    "shared edge at {x},{y}"
                );
            }
        }
    }

    #[test]
    fn scale_clip_and_reversed_winding_are_respected() {
        let mut primitive = rectangle(
            Rect::from_min_max(pos2(-1.0, -1.0), pos2(3.0, 3.0)),
            Color32::WHITE,
            Rect::from_min_max(pos2(0.5, 0.5), pos2(1.5, 1.5)),
        );
        let Primitive::Mesh(mesh) = &mut primitive.primitive else {
            unreachable!()
        };
        for triangle in mesh.indices.chunks_exact_mut(3) {
            triangle.swap(0, 2);
        }
        let mut canvas = vec![0; 4 * 4 * 4];
        SoftwarePainter::default()
            .paint(&mut canvas, [4, 4], 2.0, &[primitive], &white_texture())
            .unwrap();
        for y in 0..4 {
            for x in 0..4 {
                assert_eq!(
                    canvas[(y * 4 + x) * 4 + 3],
                    if (1..3).contains(&x) && (1..3).contains(&y) {
                        255
                    } else {
                        0
                    }
                );
            }
        }
    }

    #[test]
    fn texture_updates_and_free_follow_egui_frame_order() {
        let mut painter = SoftwarePainter::default();
        let mut canvas = vec![0; 16];
        let mut mesh = Mesh::default();
        mesh.add_rect_with_uv(
            Rect::from_min_max(Pos2::ZERO, pos2(2.0, 2.0)),
            Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        let primitive = ClippedPrimitive {
            clip_rect: Rect::EVERYTHING,
            primitive: Primitive::Mesh(mesh),
        };
        let delta = TexturesDelta {
            set: vec![(
                TextureId::Managed(0),
                ImageDelta::full(
                    ColorImage::filled([2, 2], Color32::RED),
                    TextureOptions::NEAREST,
                ),
            )],
            ..Default::default()
        };
        painter
            .paint(
                &mut canvas,
                [2, 2],
                1.0,
                std::slice::from_ref(&primitive),
                &delta,
            )
            .unwrap();
        let patch = TexturesDelta {
            set: vec![(
                TextureId::Managed(0),
                ImageDelta::partial(
                    [1, 0],
                    ColorImage::filled([1, 1], Color32::BLUE),
                    TextureOptions::NEAREST,
                ),
            )],
            free: vec![TextureId::Managed(0)],
        };
        painter
            .paint(&mut canvas, [2, 2], 1.0, &[primitive], &patch)
            .unwrap();
        assert_eq!(&canvas[4..8], &[255, 0, 0, 255]);
        assert_eq!(&canvas[0..4], &[0, 0, 255, 255]);
        assert!(painter.textures.is_empty());
    }

    #[test]
    #[allow(clippy::float_cmp)] // Binary fractions are exactly representable.
    fn linear_filter_interpolates_premultiplied_texels() {
        let image = ColorImage::new(
            [2, 1],
            vec![
                Color32::TRANSPARENT,
                Color32::from_rgba_premultiplied(128, 0, 0, 128),
            ],
        );
        assert_eq!(
            sample(&image, egui::vec2(0.5, 0.5), TextureOptions::LINEAR),
            [64.0, 0.0, 0.0, 64.0]
        );
    }

    #[test]
    fn invalid_canvas_and_out_of_bounds_texture_patch_fail_closed() {
        let mut painter = SoftwarePainter::default();
        assert!(matches!(
            painter.paint(&mut [0; 3], [1, 1], 1.0, &[], &TexturesDelta::default()),
            Err(PaintError::InvalidCanvas)
        ));
        painter
            .paint(&mut [0; 4], [1, 1], 1.0, &[], &white_texture())
            .unwrap();
        let patch = TexturesDelta {
            set: vec![(
                TextureId::Managed(0),
                ImageDelta::partial(
                    [1, 0],
                    ColorImage::filled([1, 1], Color32::WHITE),
                    TextureOptions::NEAREST,
                ),
            )],
            ..Default::default()
        };
        assert!(matches!(
            painter.paint(&mut [0; 4], [1, 1], 1.0, &[], &patch),
            Err(PaintError::InvalidTexture)
        ));
    }
}
