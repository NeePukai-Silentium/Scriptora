//! Drawing into a picture: filled rectangles and the glyphs of parley layouts, rasterized by swash.
//! The picture is premultiplied RGBA over a transparent background; the window's own background shows through.

use std::collections::HashMap;

use parley::{Layout, PositionedLayoutItem};
use slint::{Rgba8Pixel, SharedPixelBuffer};
use swash::scale::{Render, ScaleContext, Source, StrikeWith, image::Content};
use swash::zeno::{Angle, Format, Transform, Vector};

pub type Color = [u8; 4];

/// How many steps a glyph may sit between two pixels: a word keeps its spacing without a cache entry per position.
const SUBPIXEL: u8 = 4;

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
struct GlyphKey {
    blob: u64,
    index: u32,
    glyph: u32,
    size: u32,
    subpixel: u8,
    coords: u64,
    skew: bool,
    bold: bool,
}

enum Mask {
    /// Coverage: the text's color goes over it.
    Alpha(Vec<u8>),
    /// A glyph in its own colors (emoji), premultiplied.
    Color(Vec<u8>),
}

struct Glyph {
    left: i32,
    top: i32,
    width: u32,
    height: u32,
    mask: Mask,
}

#[derive(Default)]
pub struct Glyphs {
    context: ScaleContext,
    cache: HashMap<GlyphKey, Option<Glyph>>,
}

impl Glyphs {
    /// Fonts or sizes changed a lot: start over instead of growing.
    pub fn trim(&mut self) {
        if self.cache.len() > 20_000 {
            self.cache.clear();
        }
    }
}

pub struct Canvas {
    pub width: u32,
    pub height: u32,
    pub pixels: SharedPixelBuffer<Rgba8Pixel>,
    /// Nothing is drawn left and right of these x: a table wider than its place.
    pub clip: Option<(f32, f32)>,
}

/// Blends `color` (straight alpha) at coverage `cover` (0–255) over a premultiplied pixel.
#[inline]
fn blend(pixel: &mut Rgba8Pixel, color: Color, cover: u32) {
    let alpha = color[3] as u32 * cover / 255;
    if alpha == 0 {
        return;
    }
    let keep = 255 - alpha;
    pixel.r = ((color[0] as u32 * alpha + pixel.r as u32 * keep) / 255) as u8;
    pixel.g = ((color[1] as u32 * alpha + pixel.g as u32 * keep) / 255) as u8;
    pixel.b = ((color[2] as u32 * alpha + pixel.b as u32 * keep) / 255) as u8;
    pixel.a = (alpha + pixel.a as u32 * keep / 255) as u8;
}

impl Canvas {
    pub fn new(width: u32, height: u32) -> Self {
        Self { width: width.max(1), height: height.max(1), pixels: SharedPixelBuffer::new(width.max(1), height.max(1)), clip: None }
    }

    /// The columns of pixels that may be drawn on.
    fn columns(&self) -> (i32, i32) {
        let width = self.width as i32;
        self.clip.map_or((0, width), |(left, right)| ((left.round() as i32).clamp(0, width), (right.round() as i32).clamp(0, width)))
    }

    /// A rectangle in pixels, with rounded corners of `radius`.
    pub fn fill(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, color: Color, radius: f32) {
        let height = self.height as i32;
        let (from, to) = self.columns();
        let left = (x0.floor() as i32).max(from);
        let right = (x1.ceil() as i32).min(to);
        let top = (y0.floor() as i32).max(0);
        let bottom = (y1.ceil() as i32).min(height);
        if left >= right || top >= bottom || color[3] == 0 {
            return;
        }
        let stride = self.width as usize;
        let radius = radius.min((x1 - x0) / 2.0).min((y1 - y0) / 2.0).max(0.0);
        let data = self.pixels.make_mut_slice();
        for y in top..bottom {
            let cy = y as f32 + 0.5;
            let vertical = (cy - y0 + 0.5).clamp(0.0, 1.0).min((y1 - cy + 0.5).clamp(0.0, 1.0));
            for x in left..right {
                let cx = x as f32 + 0.5;
                let mut cover = vertical.min((cx - x0 + 0.5).clamp(0.0, 1.0)).min((x1 - cx + 0.5).clamp(0.0, 1.0));
                if radius > 0.0 {
                    let dx = if cx < x0 + radius { x0 + radius - cx } else if cx > x1 - radius { cx - (x1 - radius) } else { 0.0 };
                    let dy = if cy < y0 + radius { y0 + radius - cy } else if cy > y1 - radius { cy - (y1 - radius) } else { 0.0 };
                    if dx > 0.0 && dy > 0.0 {
                        let distance = (dx * dx + dy * dy).sqrt();
                        cover = cover.min((radius - distance + 0.5).clamp(0.0, 1.0));
                    }
                }
                if cover > 0.0 {
                    blend(&mut data[y as usize * stride + x as usize], color, (cover * 255.0) as u32);
                }
            }
        }
    }

    /// The pixels of an area, each covered by `distance`: how deep inside the shape its middle is, pixels.
    fn shape(&mut self, [x0, y0, x1, y1]: [f32; 4], color: Color, distance: impl Fn(f32, f32) -> f32) {
        let (from, to) = self.columns();
        let (left, right) = ((x0.floor() as i32).max(from), (x1.ceil() as i32).min(to));
        let (top, bottom) = ((y0.floor() as i32).max(0), (y1.ceil() as i32).min(self.height as i32));
        let stride = self.width as usize;
        let data = self.pixels.make_mut_slice();
        for y in top..bottom {
            for x in left..right {
                let cover = (distance(x as f32 + 0.5, y as f32 + 0.5) + 0.5).clamp(0.0, 1.0);
                if cover > 0.0 {
                    blend(&mut data[y as usize * stride + x as usize], color, (cover * 255.0) as u32);
                }
            }
        }
    }

    /// The outline of a rounded rectangle, `stroke` pixels thick, inside its edges.
    pub fn frame(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, stroke: f32, color: Color, radius: f32) {
        let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
        let (half_x, half_y) = ((x1 - x0) / 2.0 - radius, (y1 - y0) / 2.0 - radius);
        self.shape([x0, y0, x1, y1], color, |x, y| {
            let (dx, dy) = ((x - cx).abs() - half_x, (y - cy).abs() - half_y);
            let depth = radius - dx.max(0.0).hypot(dy.max(0.0)) - dx.max(dy).min(0.0);
            depth.min(stroke - depth)
        });
    }

    /// A line through `points`, round at its ends and corners.
    pub fn stroke(&mut self, points: &[(f32, f32)], width: f32, color: Color) {
        let half = width / 2.0;
        let edge = |pick: fn(&(f32, f32)) -> f32| points.iter().map(pick).fold((f32::MAX, f32::MIN), |(low, high), at| (low.min(at), high.max(at)));
        let ((left, right), (top, bottom)) = (edge(|p| p.0), edge(|p| p.1));
        let room = half + 1.0;
        self.shape([left - room, top - room, right + room, bottom + room], color, |x, y| {
            let near = points.windows(2).map(|part| {
                let ((ax, ay), (bx, by)) = (part[0], part[1]);
                let (dx, dy) = (bx - ax, by - ay);
                let t = (((x - ax) * dx + (y - ay) * dy) / (dx * dx + dy * dy).max(1e-6)).clamp(0.0, 1.0);
                (x - ax - dx * t).hypot(y - ay - dy * t)
            });
            half - near.fold(f32::MAX, f32::min)
        });
    }

    /// A circle's outline, `stroke` pixels thick, inside `radius`.
    pub fn ring(&mut self, cx: f32, cy: f32, radius: f32, stroke: f32, color: Color) {
        self.shape([cx - radius, cy - radius, cx + radius, cy + radius], color, |x, y| {
            let depth = radius - (x - cx).hypot(y - cy);
            depth.min(stroke - depth)
        });
    }

    /// A layout's glyphs and decorations, its origin at (`x`, `y`) in pixels. Runs with a transparent brush are
    /// not drawn (hidden markup).
    pub fn layout(&mut self, glyphs: &mut Glyphs, layout: &Layout<Color>, x: f32, y: f32) {
        let height = self.height as f32;
        for line in layout.lines() {
            let metrics = line.metrics();
            if y + metrics.block_max_coord < 0.0 {
                continue;
            }
            if y + metrics.block_min_coord > height {
                break;
            }
            for item in line.items() {
                let PositionedLayoutItem::GlyphRun(run) = item else { continue };
                let style = run.style();
                let color = style.brush;
                if color[3] == 0 {
                    continue;
                }
                let font = run.run().font();
                let size = run.run().font_size();
                if size < 1.0 {
                    continue;
                }
                let synthesis = run.run().synthesis();
                let coords: Vec<i16> = run.run().normalized_coords().iter().map(|c| c.to_bits()).collect();
                let coords_hash = coords.iter().fold(0u64, |hash, c| hash.wrapping_mul(31).wrapping_add(*c as u16 as u64));
                let Some(font_ref) = swash::FontRef::from_index(font.data.as_ref(), font.index as usize) else { continue };
                for glyph in run.positioned_glyphs() {
                    let gx = x + glyph.x;
                    let gy = y + glyph.y;
                    let whole = gx.floor();
                    let subpixel = ((gx - whole) * SUBPIXEL as f32).floor() as u8 % SUBPIXEL;
                    let key = GlyphKey {
                        blob: font.data.id(),
                        index: font.index,
                        glyph: glyph.id,
                        size: size.to_bits(),
                        subpixel,
                        coords: coords_hash,
                        skew: synthesis.skew().is_some(),
                        bold: synthesis.embolden(),
                    };
                    if !glyphs.cache.contains_key(&key) {
                        let rendered = rasterize(&mut glyphs.context, font_ref, size, &coords, subpixel, &synthesis, glyph.id);
                        glyphs.cache.insert(key, rendered);
                    }
                    if let Some(Some(rendered)) = glyphs.cache.get(&key) {
                        self.glyph(rendered, whole as i32, gy.round() as i32, color);
                    }
                }
                let start = x + run.offset();
                let end = start + run.advance();
                let baseline = y + run.baseline();
                let metrics = run.run().font_metrics();
                if let Some(underline) = &style.underline {
                    let offset = underline.offset.unwrap_or(metrics.underline_offset);
                    let size = underline.size.unwrap_or(metrics.underline_size).max(1.0);
                    let top = baseline - offset;
                    self.fill(start, top, end, top + size, underline.brush, 0.0);
                }
                if let Some(strike) = &style.strikethrough {
                    let offset = strike.offset.unwrap_or(metrics.strikethrough_offset);
                    let size = strike.size.unwrap_or(metrics.strikethrough_size).max(1.0);
                    let top = baseline - offset;
                    self.fill(start, top, end, top + size, strike.brush, 0.0);
                }
            }
        }
    }

    fn glyph(&mut self, glyph: &Glyph, x: i32, baseline: i32, color: Color) {
        let left = x + glyph.left;
        let top = baseline - glyph.top;
        let height = self.height as i32;
        let (from, to) = self.columns();
        let stride = self.width as usize;
        let data = self.pixels.make_mut_slice();
        for row in 0..glyph.height as i32 {
            let py = top + row;
            if py < 0 || py >= height {
                continue;
            }
            for column in 0..glyph.width as i32 {
                let px = left + column;
                if px < from || px >= to {
                    continue;
                }
                let at = (row * glyph.width as i32 + column) as usize;
                let pixel = &mut data[py as usize * stride + px as usize];
                match &glyph.mask {
                    Mask::Alpha(mask) => blend(pixel, color, mask[at] as u32),
                    Mask::Color(rgba) => {
                        let p = &rgba[at * 4..at * 4 + 4];
                        let alpha = p[3] as u32 * color[3] as u32 / 255;
                        if alpha == 0 {
                            continue;
                        }
                        let keep = 255 - alpha;
                        let scale = |c: u8| c as u32 * color[3] as u32 / 255;
                        pixel.r = (scale(p[0]) + pixel.r as u32 * keep / 255).min(255) as u8;
                        pixel.g = (scale(p[1]) + pixel.g as u32 * keep / 255).min(255) as u8;
                        pixel.b = (scale(p[2]) + pixel.b as u32 * keep / 255).min(255) as u8;
                        pixel.a = (alpha + pixel.a as u32 * keep / 255).min(255) as u8;
                    }
                }
            }
        }
    }
}

fn rasterize(
    context: &mut ScaleContext,
    font_ref: swash::FontRef<'_>,
    size: f32,
    coords: &[i16],
    subpixel: u8,
    synthesis: &parley::fontique::Synthesis,
    glyph: u32,
) -> Option<Glyph> {
    let mut scaler = context.builder(font_ref).size(size).normalized_coords(coords).build();
    let mut render = Render::new(&[Source::ColorOutline(0), Source::ColorBitmap(StrikeWith::BestFit), Source::Outline]);
    render.format(Format::Alpha).offset(Vector::new(subpixel as f32 / SUBPIXEL as f32, 0.0));
    if let Some(degrees) = synthesis.skew() {
        render.transform(Some(Transform::skew(Angle::from_degrees(degrees), Angle::ZERO)));
    }
    if synthesis.embolden() {
        render.embolden(size / 40.0);
    }
    let image = render.render(&mut scaler, glyph as u16)?;
    let mask = match image.content {
        Content::Mask => Mask::Alpha(image.data),
        Content::Color => Mask::Color(image.data),
        Content::SubpixelMask => Mask::Alpha(image.data.chunks(4).map(|p| p[1]).collect()),
    };
    Some(Glyph { left: image.placement.left, top: image.placement.top, width: image.placement.width, height: image.placement.height, mask })
}
