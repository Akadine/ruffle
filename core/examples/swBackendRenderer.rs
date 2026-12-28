//! Software `RenderBackend` for the headless AVM1 debug worker.
//!
//! This backend rasterizes Ruffle tessellator meshes into a premultiplied software surface and
//! captures submitted frames as bottom-up, uncompressed 24-bit BMP images.

use std::any::Any;
use std::borrow::Cow;
use std::collections::HashMap;
use std::env;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ruffle_render::backend::{
    BitmapCacheEntry, Context3D, Context3DProfile, PixelBenderOutput, PixelBenderTarget,
    RenderBackend, ShapeHandle, ShapeHandleImpl, ViewportDimensions,
};
use ruffle_render::bitmap::{
    Bitmap, BitmapHandle, BitmapHandleImpl, BitmapSource, PixelRegion, PixelSnapping, RgbaBufRead,
    SyncHandle,
};
use ruffle_render::commands::{CommandHandler, CommandList, RenderBlendMode};
use ruffle_render::error::Error;
use ruffle_render::lines::{emulate_line, emulate_line_rect};
use ruffle_render::matrix::Matrix;
use ruffle_render::pixel_bender::{PixelBenderShader, PixelBenderShaderHandle};
use ruffle_render::pixel_bender_support::PixelBenderShaderArgument;
use ruffle_render::quality::StageQuality;
use ruffle_render::shape_utils::{DistilledShape, GradientType};
use ruffle_render::tessellator::{DrawType, Gradient, Mesh, ShapeTessellator};
use ruffle_render::transform::Transform;
use swf::{BlendMode, Color, ColorTransform, GradientInterpolation, GradientSpread};

#[derive(Clone, Debug)]
struct SwShapeMarker {
    id: usize,
}

impl ShapeHandleImpl for SwShapeMarker {}

#[derive(Clone, Debug)]
struct SwBitmapMarker {
    id: usize,
}

impl BitmapHandleImpl for SwBitmapMarker {}

/// Looks up the stable table key stored in the shape handle marker.
fn shapeId(shape: &ShapeHandle) -> usize {
    let marker: &dyn Any = &*shape.0;
    marker
        .downcast_ref::<SwShapeMarker>()
        .map_or(0, |marker| marker.id)
}

/// Looks up the stable table key stored in the bitmap handle marker.
fn bitmapId(handle: &BitmapHandle) -> usize {
    let marker: &dyn Any = &*handle.0;
    marker
        .downcast_ref::<SwBitmapMarker>()
        .map_or(0, |marker| marker.id)
}

struct MaskLayer {
    pixels: Vec<f64>,
    collecting: bool,
}

static swbackendTraceGate: AtomicBool = AtomicBool::new(false);

/// True when the software surface's draw diagnostics are on (runtime enable or env fallback).
fn swbackendTraceActive() -> bool {
    if swbackendTraceGate.load(Ordering::Relaxed) {
        return true;
    }
    return env::var_os("RUFFLE_TRACE_SWBACKEND").is_some();
}

/// Turn the software-surface draw diagnostics on for the rest of the run.
fn swbackendTraceEnable() {
    swbackendTraceGate.store(true, Ordering::Relaxed);
}

/// Turn the software-surface draw diagnostics off again, keeping a window bounded.
fn swbackendTraceDisable() {
    swbackendTraceGate.store(false, Ordering::Relaxed);
}

#[derive(Clone)]
struct GradientSurface {
    lookup: Vec<f64>,
    focal: f64,
    shape: usize,
    repeat: usize,
    linearRgb: bool,
}

pub struct SwBackend {
    dimensions: ViewportDimensions,
    quality: StageQuality,
    capturePath: PathBuf,
    shapeMeshes: HashMap<usize, Mesh>,
    shapeKeepAlive: Vec<ShapeHandle>,
    gradientSurfaces: HashMap<(usize, usize), GradientSurface>,
    bitmapPixels: HashMap<usize, (u32, u32, Vec<u8>)>,
    bitmapKeepAlive: Vec<BitmapHandle>,
    bitmapById: HashMap<(usize, u16), usize>,
    frame: Vec<f64>,
    maskStack: Vec<MaskLayer>,
    nextId: usize,
    unsupported: usize,
}

/// Converts stage coordinates from pixels through a Ruffle matrix.
fn projectVertex(matrix: Matrix, x: f32, y: f32) -> (f64, f64) {
    (
        f64::from(matrix.a) * f64::from(x)
            + f64::from(matrix.c) * f64::from(y)
            + matrix.tx.to_pixels(),
        f64::from(matrix.b) * f64::from(x)
            + f64::from(matrix.d) * f64::from(y)
            + matrix.ty.to_pixels(),
    )
}

/// Clamps a floating-point channel to the shader's normalized range.
fn saturate(value: f64) -> f64 {
    value.clamp(0.0, 1.0)
}

/// Returns the rectangular supersampling grid used by the software surface.
fn sampleDimensions(quality: StageQuality) -> (usize, usize) {
    match quality.sample_count() {
        1 => (1, 1),
        2 => (2, 1),
        4 => (2, 2),
        8 => (4, 2),
        16 => (4, 4),
        _ => (1, 1),
    }
}

/// Converts an SWF color into normalized sRGB channels.
fn rgbaOf(color: Color) -> (f64, f64, f64, f64) {
    (
        f64::from(color.r) / 255.0,
        f64::from(color.g) / 255.0,
        f64::from(color.b) / 255.0,
        f64::from(color.a) / 255.0,
    )
}

/// Converts one sRGB channel to linear RGB as in `render/wgpu/src/mesh.rs`.
fn channelSrgbToLinear(value: f64) -> f64 {
    if value <= 0.04045 {
        value / 12.92
    } else {
        f64::powf((value + 0.055) / 1.055, 2.4)
    }
}

/// Converts one linear RGB channel to sRGB as in `render/wgpu/shaders/common.wgsl`.
fn channelLinearToSrgb(value: f64) -> f64 {
    if value < 0.0031308 {
        value * 12.92
    } else {
        1.055 * f64::powf(value, 1.0 / 2.4) - 0.055
    }
}

/// Applies the normalized shader color transform and saturates each channel.
fn transformChannels(
    color: (f64, f64, f64, f64),
    mult: (f64, f64, f64, f64),
    add: (f64, f64, f64, f64),
) -> (f64, f64, f64, f64) {
    (
        saturate(color.0 * mult.0 + add.0),
        saturate(color.1 * mult.1 + add.1),
        saturate(color.2 * mult.2 + add.2),
        saturate(color.3 * mult.3 + add.3),
    )
}

/// Reads the color transform channels in the format used by Ruffle shaders.
fn colorTransformChannels(ct: ColorTransform) -> ((f64, f64, f64, f64), (f64, f64, f64, f64)) {
    let mult = ct.mult_rgba_normalized();
    let add = ct.add_rgba_normalized();
    (
        (
            f64::from(mult[0]),
            f64::from(mult[1]),
            f64::from(mult[2]),
            f64::from(mult[3]),
        ),
        (
            f64::from(add[0]),
            f64::from(add[1]),
            f64::from(add[2]),
            f64::from(add[3]),
        ),
    )
}

/// Converts normalized RGBA into the premultiplied surface representation.
fn premultiply(color: (f64, f64, f64, f64)) -> (f64, f64, f64, f64) {
    (
        color.0 * color.3,
        color.1 * color.3,
        color.2 * color.3,
        color.3,
    )
}

/// Evaluates `find_t` from `render/wgpu/shaders/gradient.wgsl`.
fn findGradientT(surface: &GradientSurface, u: f64, v: f64) -> f64 {
    if surface.shape == 2 {
        let x = 2.0 * u - 1.0;
        let y = 2.0 * v - 1.0;
        (x * x + y * y).sqrt()
    } else if surface.shape == 3 {
        let x = 2.0 * u - 1.0;
        let y = 2.0 * v - 1.0;
        let dx = surface.focal - x;
        let dy = -y;
        let length = (dx * dx + dy * dy).sqrt();
        if length == 0.0 {
            0.0
        } else {
            let nx = dx / length;
            let ny = dy / length;
            let focal = surface.focal;
            length / ((1.0 - focal * focal * ny * ny).sqrt() + focal * nx)
        }
    } else {
        u
    }
}

/// Applies Pad, Reflect, or Repeat as in `render/wgpu/shaders/gradient.wgsl`.
fn gradientSpread(surface: &GradientSurface, t: f64) -> f64 {
    if surface.repeat == 2 {
        let folded = t.abs();
        let whole = folded.floor();
        let fraction = folded - whole;
        if whole as i64 % 2 == 0 {
            fraction
        } else {
            1.0 - fraction
        }
    } else if surface.repeat == 3 {
        t - t.floor()
    } else {
        saturate(t)
    }
}

/// Clamps a gradient texture texel index as the WGPU sampler does.
fn clampTexel(coordinate: f64, count: usize) -> usize {
    if coordinate <= 0.0 {
        0
    } else if coordinate >= (count - 1) as f64 {
        count - 1
    } else {
        coordinate as usize
    }
}

/// Samples the gradient lookup with the WGPU linear sampler's texel-center convention.
fn sampleGradient(lookup: &[f64], t: f64) -> (f64, f64, f64, f64) {
    let coordinate = t * 256.0 - 0.5;
    let base = coordinate.floor();
    let weight = coordinate - base;
    let near = clampTexel(base, 256);
    let far = clampTexel(base + 1.0, 256);
    let channel =
        |index: usize| lookup[near * 4 + index] * (1.0 - weight) + lookup[far * 4 + index] * weight;
    (channel(0), channel(1), channel(2), channel(3))
}

/// Maps a texel coordinate through repeat or clamp addressing.
fn texelIndex(coordinate: f64, count: usize, repeating: bool) -> usize {
    if repeating {
        let span = count as f64;
        let wrapped = coordinate - span * (coordinate / span).floor();
        wrapped as usize % count
    } else {
        clampTexel(coordinate, count)
    }
}

/// Samples a bitmap with nearest or bilinear filtering, matching `render/wgpu/shaders/bitmap.wgsl`.
fn sampleBitmap(
    pixels: &[u8],
    width: u32,
    height: u32,
    u: f64,
    v: f64,
    smoothed: bool,
    repeating: bool,
) -> (f64, f64, f64, f64) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let (x0, x1, wx) = if smoothed {
        let p = u * w as f64 - 0.5;
        let b = p.floor();
        (
            texelIndex(b, w, repeating),
            texelIndex(b + 1.0, w, repeating),
            p - b,
        )
    } else {
        let x = texelIndex((u * w as f64).floor(), w, repeating);
        (x, x, 0.0)
    };
    let (y0, y1, wy) = if smoothed {
        let p = v * h as f64 - 0.5;
        let b = p.floor();
        (
            texelIndex(b, h, repeating),
            texelIndex(b + 1.0, h, repeating),
            p - b,
        )
    } else {
        let y = texelIndex((v * h as f64).floor(), h, repeating);
        (y, y, 0.0)
    };
    let at = |x: usize, y: usize| {
        let off = (y * w + x) * 4;
        (
            f64::from(pixels[off]) / 255.0,
            f64::from(pixels[off + 1]) / 255.0,
            f64::from(pixels[off + 2]) / 255.0,
            f64::from(pixels[off + 3]) / 255.0,
        )
    };
    let a = at(x0, y0);
    let b = at(x1, y0);
    let c = at(x0, y1);
    let d = at(x1, y1);
    let mix = |x: f64, y: f64, t: f64| x * (1.0 - t) + y * t;
    (
        mix(mix(a.0, b.0, wx), mix(c.0, d.0, wx), wy),
        mix(mix(a.1, b.1, wx), mix(c.1, d.1, wx), wy),
        mix(mix(a.2, b.2, wx), mix(c.2, d.2, wx), wy),
        mix(mix(a.3, b.3, wx), mix(c.3, d.3, wx), wy),
    )
}

/// Builds the 256-entry RGBA lookup used by `render/wgpu/src/mesh.rs::CommonGradient::new`.
fn gradientSurface(gradient: &Gradient) -> GradientSurface {
    let focal = f64::from(gradient.focal_point.to_f32()).clamp(-0.98, 0.98);
    let shape = match gradient.gradient_type {
        GradientType::Linear => 1,
        GradientType::Radial => 2,
        GradientType::Focal => 3,
    };
    let repeat = match gradient.repeat_mode {
        GradientSpread::Pad => 1,
        GradientSpread::Reflect => 2,
        GradientSpread::Repeat => 3,
    };
    let linearRgb = gradient.interpolation == GradientInterpolation::LinearRgb;
    let mut lookup = vec![0.0; 256 * 4];
    for step in 0..256usize {
        let position = step as f64;
        let mut last = 0usize;
        while last + 1 < gradient.records.len()
            && position > f64::from(gradient.records[last + 1].ratio)
        {
            last += 1;
        }
        if gradient.records.is_empty() {
            continue;
        }
        let next = (last + 1).min(gradient.records.len() - 1);
        let a = &gradient.records[last];
        let b = &gradient.records[next];
        let weight = if a.ratio == b.ratio || position <= f64::from(a.ratio) {
            0.0
        } else {
            ((position - f64::from(a.ratio)) / (f64::from(b.ratio) - f64::from(a.ratio)))
                .clamp(0.0, 1.0)
        };
        let convert = |value: u8| {
            let channel = f64::from(value) / 255.0;
            if linearRgb {
                channelSrgbToLinear(channel)
            } else {
                channel
            }
        };
        let lerp = |x: f64, y: f64| x + (y - x) * weight;
        lookup[step * 4] = lerp(convert(a.color.r), convert(b.color.r));
        lookup[step * 4 + 1] = lerp(convert(a.color.g), convert(b.color.g));
        lookup[step * 4 + 2] = lerp(convert(a.color.b), convert(b.color.b));
        lookup[step * 4 + 3] = lerp(f64::from(a.color.a) / 255.0, f64::from(b.color.a) / 255.0);
    }
    GradientSurface {
        lookup,
        focal,
        shape,
        repeat,
        linearRgb,
    }
}

struct PreparedDraw {
    xy: Vec<(f64, f64)>,
    uvz: Vec<(f64, f64, f64)>,
    indices: Vec<u32>,
    solid: (f64, f64, f64, f64),
    solidColors: Vec<(f64, f64, f64, f64)>,
    gradient: Option<GradientSurface>,
    pixels: Option<(u32, u32, Vec<u8>)>,
    smoothed: bool,
    repeating: bool,
    mult: (f64, f64, f64, f64),
    add: (f64, f64, f64, f64),
}

/// One triangle's solid color. The real backends hand the tessellated mesh's per-vertex
/// colors to the shader (`render/src/tessellator.rs` `RuffleVertexCtor`), so a shape that
/// switches styles mid-`EndEdges` keeps every style's color; a solid draw's triangles
/// share one style, so the triangle's first vertex is exact. Draws without a per-triangle
/// list (gradients, bitmaps, emulated lines) keep their single draw color.
fn solidOf(draw: &PreparedDraw, triangle: usize) -> (f64, f64, f64, f64) {
    draw.solidColors
        .get(triangle)
        .copied()
        .unwrap_or(draw.solid)
}

/// Converts one sampled gradient through its shader color transform and premultiplication.
fn shadeGradient(
    surface: &GradientSurface,
    u: f64,
    v: f64,
    mult: (f64, f64, f64, f64),
    add: (f64, f64, f64, f64),
) -> (f64, f64, f64, f64) {
    let t = gradientSpread(surface, findGradientT(surface, u, v));
    let sample = sampleGradient(&surface.lookup, t);
    let color = if surface.linearRgb {
        (
            channelLinearToSrgb(sample.0),
            channelLinearToSrgb(sample.1),
            channelLinearToSrgb(sample.2),
            sample.3,
        )
    } else {
        sample
    };
    premultiply(transformChannels(color, mult, add))
}

/// Converts a sampled premultiplied bitmap through the bitmap shader color transform.
fn shadeBitmap(
    bitmap: &(u32, u32, Vec<u8>),
    draw: &PreparedDraw,
    u: f64,
    v: f64,
) -> (f64, f64, f64, f64) {
    let sample = sampleBitmap(
        &bitmap.2,
        bitmap.0,
        bitmap.1,
        u,
        v,
        draw.smoothed,
        draw.repeating,
    );
    if sample.3 <= 0.0 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    premultiply(transformChannels(
        (
            sample.0 / sample.3,
            sample.1 / sample.3,
            sample.2 / sample.3,
            sample.3,
        ),
        draw.mult,
        draw.add,
    ))
}

impl SwBackend {
    /// Rasterizes a prepared draw with clipped bounds and top-left edge ownership.
    fn paintPrepared(&mut self, mut draw: PreparedDraw) {
        let (samplesX, samplesY) = sampleDimensions(self.quality);
        for (x, y) in &mut draw.xy {
            *x *= samplesX as f64;
            *y *= samplesY as f64;
        }
        let width = self.dimensions.width as usize * samplesX;
        let height = self.dimensions.height as usize * samplesY;
        let (mut tested, mut painted) = (0usize, 0usize);
        let (mut covered, mut alphaZero, mut uvReject) = (0usize, 0usize, 0usize);
        let collecting = self.maskStack.iter().rposition(|layer| layer.collecting);
        let activeMasks: Vec<usize> = self
            .maskStack
            .iter()
            .enumerate()
            .filter_map(|(index, layer)| (!layer.collecting).then_some(index))
            .collect();
        for (triangleIndex, triangle) in draw.indices.chunks_exact(3).enumerate() {
            let i0 = triangle[0] as usize;
            let i1 = triangle[1] as usize;
            let i2 = triangle[2] as usize;
            if i0 >= draw.xy.len() || i1 >= draw.xy.len() || i2 >= draw.xy.len() {
                continue;
            }
            if (draw.pixels.is_some() || draw.gradient.is_some())
                && (i0 >= draw.uvz.len() || i1 >= draw.uvz.len() || i2 >= draw.uvz.len())
            {
                continue;
            }
            let (ax, ay) = draw.xy[i0];
            let (bx, by) = draw.xy[i1];
            let (cx, cy) = draw.xy[i2];
            let area = (bx - ax) * (cy - ay) - (by - ay) * (cx - ax);
            if area == 0.0 || !area.is_finite() {
                continue;
            }
            let minX = ax.min(bx).min(cx).max(0.0).floor().max(0.0);
            let maxX = ax.max(bx).max(cx).min(width as f64).ceil().max(0.0);
            let minY = ay.min(by).min(cy).max(0.0).floor().max(0.0);
            let maxY = ay.max(by).max(cy).min(height as f64).ceil().max(0.0);
            if maxX <= minX || maxY <= minY {
                continue;
            }
            tested += (maxX as usize - minX as usize) * (maxY as usize - minY as usize);
            let side = if area > 0.0 { 1.0 } else { -1.0 };
            // WebGPU uses the top-left fill convention in framebuffer
            // coordinates. Normalize the edge direction for triangle winding
            // first; otherwise opposite-winding glyph triangles choose
            // opposite outer edges.
            let includeTopLeft = |x0: f64, y0: f64, x1: f64, y1: f64| {
                if side > 0.0 {
                    y1 < y0 || (y1 == y0 && x1 > x0)
                } else {
                    y1 > y0 || (y1 == y0 && x1 < x0)
                }
            };
            for py in minY as usize..maxY as usize {
                for px in minX as usize..maxX as usize {
                    let qx = px as f64 + 0.5;
                    let qy = py as f64 + 0.5;
                    let e0 = (qx - ax) * (by - ay) - (qy - ay) * (bx - ax);
                    let e1 = (qx - bx) * (cy - by) - (qy - by) * (cx - bx);
                    let e2 = (qx - cx) * (ay - cy) - (qy - cy) * (ax - cx);
                    if e0 * side > 0.0 || e1 * side > 0.0 || e2 * side > 0.0 {
                        continue;
                    }
                    if e0 == 0.0 && !includeTopLeft(ax, ay, bx, by) {
                        continue;
                    }
                    if e1 == 0.0 && !includeTopLeft(bx, by, cx, cy) {
                        continue;
                    }
                    if e2 == 0.0 && !includeTopLeft(cx, cy, ax, ay) {
                        continue;
                    }
                    let l0 = -e1 / area;
                    let l1 = -e2 / area;
                    let l2 = -e0 / area;
                    let (u, v) = if draw.pixels.is_some() || draw.gradient.is_some() {
                        let z = l0 * draw.uvz[i0].2 + l1 * draw.uvz[i1].2 + l2 * draw.uvz[i2].2;
                        if z == 0.0 {
                            uvReject += 1;
                            continue;
                        }
                        (
                            (l0 * draw.uvz[i0].0 + l1 * draw.uvz[i1].0 + l2 * draw.uvz[i2].0) / z,
                            (l0 * draw.uvz[i0].1 + l1 * draw.uvz[i1].1 + l2 * draw.uvz[i2].1) / z,
                        )
                    } else {
                        (0.0, 0.0)
                    };
                    let (mut r, mut g, mut b, mut a) = if let Some(bitmap) = &draw.pixels {
                        shadeBitmap(bitmap, &draw, u, v)
                    } else if let Some(gradient) = &draw.gradient {
                        shadeGradient(gradient, u, v, draw.mult, draw.add)
                    } else {
                        solidOf(&draw, triangleIndex)
                    };
                    let pixel = py * width + px;
                    if let Some(mask) = collecting {
                        covered += 1;
                        self.maskStack[mask].pixels[pixel] =
                            self.maskStack[mask].pixels[pixel].max(a);
                        continue;
                    }
                    for mask in &activeMasks {
                        let coverage = self.maskStack[*mask].pixels[pixel];
                        r *= coverage;
                        g *= coverage;
                        b *= coverage;
                        a *= coverage;
                    }
                    if a <= 0.0 {
                        alphaZero += 1;
                        continue;
                    }
                    painted += 1;
                    let offset = pixel * 4;
                    let inverse = 1.0 - a;
                    self.frame[offset] = r + self.frame[offset] * inverse;
                    self.frame[offset + 1] = g + self.frame[offset + 1] * inverse;
                    self.frame[offset + 2] = b + self.frame[offset + 2] * inverse;
                    self.frame[offset + 3] = a + self.frame[offset + 3] * inverse;
                }
            }
        }
        if swbackendTraceActive() {
            eprintln!(
                "[swbackend.draw] tris={} tested={} edge={} uvReject={} alphaZero={} covered={} painted={}",
                draw.indices.chunks(3).count(),
                tested,
                tested.saturating_sub(covered + alphaZero + uvReject + painted),
                uvReject,
                alphaZero,
                covered,
                painted,
            );
        }
    }

    /// Maps a vertex through a tessellator-provided homogeneous texture matrix.
    fn textureCoords(matrix: &[[f32; 3]; 3], x: f32, y: f32) -> (f64, f64, f64) {
        let x = f64::from(x);
        let y = f64::from(y);
        (
            f64::from(matrix[0][0]) * x + f64::from(matrix[1][0]) * y + f64::from(matrix[2][0]),
            f64::from(matrix[0][1]) * x + f64::from(matrix[1][1]) * y + f64::from(matrix[2][1]),
            f64::from(matrix[0][2]) * x + f64::from(matrix[1][2]) * y + f64::from(matrix[2][2]),
        )
    }

    /// Rasterizes a unit quad using the bitmap path from `render/wgpu/src/surface/commands.rs`.
    fn drawQuad(
        &mut self,
        corners: [(f64, f64, f64, f64); 4],
        bitmap: (u32, u32, Vec<u8>),
        mult: (f64, f64, f64, f64),
        add: (f64, f64, f64, f64),
        smoothing: bool,
    ) {
        for triangle in [(0, 1, 2), (0, 2, 3)] {
            let draw = PreparedDraw {
                xy: vec![
                    (corners[triangle.0].0, corners[triangle.0].1),
                    (corners[triangle.1].0, corners[triangle.1].1),
                    (corners[triangle.2].0, corners[triangle.2].1),
                ],
                uvz: vec![
                    (corners[triangle.0].2, corners[triangle.0].3, 1.0),
                    (corners[triangle.1].2, corners[triangle.1].3, 1.0),
                    (corners[triangle.2].2, corners[triangle.2].3, 1.0),
                ],
                indices: vec![0, 1, 2],
                solid: (0.0, 0.0, 0.0, 0.0),
                solidColors: Vec::new(),
                gradient: None,
                pixels: Some(bitmap.clone()),
                smoothed: smoothing,
                repeating: false,
                mult,
                add,
            };
            self.paintPrepared(draw);
        }
    }
}

impl SwBackend {
    /// Shared shape registration: tessellates at `scale` and keeps the mesh, its
    /// gradients and its bitmap handles alive. `scale` is the placement's world scale,
    /// which is what makes the reference's stroke floor
    /// (`render/src/tessellator.rs` `width.max(1.0 / scale)`) come out in DEVICE pixels.
    fn registerShape(
        &mut self,
        shape: DistilledShape,
        bitmap_source: &dyn BitmapSource,
        scale: f32,
    ) -> ShapeHandle {
        let mut tessellator = ShapeTessellator::new();
        let mesh = tessellator.tessellate_shape_with_scale(shape, bitmap_source, scale);
        self.nextId += 1;
        let handle = ShapeHandle(Arc::new(SwShapeMarker { id: self.nextId }));
        let id = shapeId(&handle);
        for (index, gradient) in mesh.gradients.iter().enumerate() {
            self.gradientSurfaces
                .insert((id, index), gradientSurface(gradient));
        }
        for draw in &mesh.draws {
            if let DrawType::Bitmap(bitmap) = &draw.draw_type {
                if let Some(handle) = bitmap_source.bitmap_handle(bitmap.bitmap_id, self) {
                    self.bitmapById
                        .insert((id, bitmap.bitmap_id), bitmapId(&handle));
                    self.bitmapKeepAlive.push(handle);
                }
            }
        }
        self.shapeMeshes.insert(id, mesh);
        self.shapeKeepAlive.push(handle.clone());
        handle
    }

    /// Constructs the software renderer and its empty registration tables.
    pub fn new(dimensions: ViewportDimensions, capturePath: PathBuf) -> Self {
        Self {
            dimensions,
            quality: StageQuality::High,
            capturePath,
            shapeMeshes: HashMap::new(),
            shapeKeepAlive: Vec::new(),
            gradientSurfaces: HashMap::new(),
            bitmapPixels: HashMap::new(),
            bitmapKeepAlive: Vec::new(),
            bitmapById: HashMap::new(),
            frame: Vec::new(),
            maskStack: Vec::new(),
            nextId: 0,
            unsupported: 0,
        }
    }
}

/// Writes a u32 as four little-endian BMP header bytes.
fn le32(value: u32) -> [u8; 4] {
    value.to_le_bytes()
}

/// Encodes the premultiplied surface as a bottom-up, uncompressed BGR BMP.
fn encodeBmp(
    width: u32,
    height: u32,
    clear: Color,
    premul: &[f64],
    samplesX: usize,
    samplesY: usize,
) -> Vec<u8> {
    let rowBytes = width * 3;
    let stride = (rowBytes + 3) / 4 * 4;
    let background = rgbaOf(clear);
    let sourceWidth = width as usize * samplesX;
    let sampleCount = (samplesX * samplesY) as f64;
    let mut out = Vec::with_capacity((54 + stride * height) as usize);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&le32(54 + stride * height));
    out.extend_from_slice(&le32(0));
    out.extend_from_slice(&le32(54));
    out.extend_from_slice(&le32(40));
    out.extend_from_slice(&le32(width));
    out.extend_from_slice(&le32(height));
    // The header must stay exactly 54 bytes and match the old worker's field order
    // (`0, 24, 0, 0, 0, 0, 0` after the height): an extra field here makes strict
    // viewers reject the file as carrying extra bytes.
    out.extend_from_slice(&le32(0));
    out.extend_from_slice(&le32(24));
    out.extend_from_slice(&le32(0));
    out.extend_from_slice(&le32(0));
    out.extend_from_slice(&le32(0));
    out.extend_from_slice(&le32(0));
    out.extend_from_slice(&le32(0));
    for y in (0..height).rev() {
        for x in 0..width {
            let mut resolved = [0.0; 4];
            for sampleY in 0..samplesY {
                for sampleX in 0..samplesX {
                    let sourcePixel = (y as usize * samplesY + sampleY) * sourceWidth
                        + x as usize * samplesX
                        + sampleX;
                    let source = sourcePixel * 4;
                    for channel in 0..4 {
                        resolved[channel] += premul[source + channel];
                    }
                }
            }
            let alpha = resolved[3] / sampleCount;
            let r = saturate(resolved[0] / sampleCount + background.0 * (1.0 - alpha));
            let g = saturate(resolved[1] / sampleCount + background.1 * (1.0 - alpha));
            let b = saturate(resolved[2] / sampleCount + background.2 * (1.0 - alpha));
            out.push((b * 255.0).round() as u8);
            out.push((g * 255.0).round() as u8);
            out.push((r * 255.0).round() as u8);
        }
        out.resize(out.len() + (stride - rowBytes) as usize, 0);
    }
    out
}

impl RenderBackend for SwBackend {
    /// Returns the current viewport dimensions.
    fn viewport_dimensions(&self) -> ViewportDimensions {
        self.dimensions
    }

    /// Replaces the viewport dimensions and resizes the surface if needed.
    fn set_viewport_dimensions(&mut self, dimensions: ViewportDimensions) {
        self.dimensions = dimensions;
        let (samplesX, samplesY) = sampleDimensions(self.quality);
        self.frame.resize(
            dimensions.width as usize * samplesX * dimensions.height as usize * samplesY * 4,
            0.0,
        );
        self.maskStack.clear();
    }

    /// Tessellates and retains a shape mesh and its registered bitmap handles.
    /// Tessellates at the backend's default scale and retains the mesh.
    fn register_shape(
        &mut self,
        shape: DistilledShape,
        bitmap_source: &dyn BitmapSource,
    ) -> ShapeHandle {
        self.registerShape(shape, bitmap_source, 1.0)
    }

    /// Retessellates at the placement's own scale, the way the real backends do: the
    /// reference tessellator floors every stroke at `width.max(1.0 / scale)`
    /// (`render/src/tessellator.rs`), and `core/src/display_object/graphic.rs` calls this
    /// with the scale it derives from the world matrix, so a hairline stays one DEVICE
    /// pixel wide at any zoom instead of one pixel of the shape's own space.
    fn register_shape_with_scale(
        &mut self,
        shape: DistilledShape,
        bitmap_source: &dyn BitmapSource,
        scale: f32,
    ) -> ShapeHandle {
        self.registerShape(shape, bitmap_source, scale)
    }

    /// Reports render-to-texture work unsupported by this software surface.
    fn render_offscreen(
        &mut self,
        _handle: BitmapHandle,
        _commands: CommandList,
        _quality: StageQuality,
        _bounds: PixelRegion,
    ) -> Option<Box<dyn SyncHandle>> {
        self.unsupported += 1;
        None
    }

    /// Clears, executes the submitted commands, and captures the complete viewport.
    fn submit_frame(
        &mut self,
        clear: Color,
        commands: CommandList,
        _cache_entries: Vec<BitmapCacheEntry>,
    ) {
        let width = self.dimensions.width;
        let height = self.dimensions.height;
        let (samplesX, samplesY) = sampleDimensions(self.quality);
        let surfaceWidth = width as usize * samplesX;
        let surfaceHeight = height as usize * samplesY;
        let background = premultiply(rgbaOf(clear));
        self.frame = vec![0.0; surfaceWidth * surfaceHeight * 4];
        for pixel in 0..surfaceWidth * surfaceHeight {
            self.frame[pixel * 4] = background.0;
            self.frame[pixel * 4 + 1] = background.1;
            self.frame[pixel * 4 + 2] = background.2;
            self.frame[pixel * 4 + 3] = background.3;
        }
        self.maskStack.clear();
        if swbackendTraceActive() {
            eprintln!(
                "[swbackend.frame] size={}x{} commands={}",
                width,
                height,
                commands.commands.len(),
            );
        }
        commands.execute(self);
        let bytes = encodeBmp(width, height, clear, &self.frame, samplesX, samplesY);
        if let Err(error) = std::fs::write(&self.capturePath, bytes) {
            eprintln!("swbackend: capture write failed: {error}");
        }
        if self.unsupported > 0 {
            eprintln!(
                "swbackend: frame is not faithful: {} unsupported command(s)",
                self.unsupported
            );
        }
        self.unsupported = 0;
    }

    /// Allocates an empty software texture.
    fn create_empty_texture(
        &mut self,
        width: NonZeroU32,
        height: NonZeroU32,
    ) -> Result<BitmapHandle, Error> {
        self.nextId += 1;
        let handle = BitmapHandle(Arc::new(SwBitmapMarker { id: self.nextId }));
        let id = bitmapId(&handle);
        self.bitmapPixels.insert(
            id,
            (
                width.get(),
                height.get(),
                vec![0; (width.get() * height.get()) as usize * 4],
            ),
        );
        self.bitmapKeepAlive.push(handle.clone());
        Ok(handle)
    }

    /// Registers a decoded bitmap as RGBA software pixels.
    fn register_bitmap(&mut self, bitmap: Bitmap<'_>) -> Result<BitmapHandle, Error> {
        let rgba = bitmap.to_rgba();
        self.nextId += 1;
        let handle = BitmapHandle(Arc::new(SwBitmapMarker { id: self.nextId }));
        let id = bitmapId(&handle);
        if swbackendTraceActive() {
            let data = rgba.data();
            let mut opaque = 0usize;
            for pixel in 0..(f64::from(rgba.width()) * f64::from(rgba.height())).floor() as usize {
                if data[pixel * 4 + 3] > 0 {
                    opaque += 1;
                }
            }
            eprintln!(
                "[swbackend.bitmap] id={} format={:?} w={} h={} pixels={} opaque={} first=({},{},{},{})",
                id,
                rgba.format(),
                rgba.width(),
                rgba.height(),
                f64::from(rgba.width()) * f64::from(rgba.height()),
                opaque,
                data[0],
                data[1],
                data[2],
                data[3],
            );
        }
        self.bitmapPixels
            .insert(id, (rgba.width(), rgba.height(), rgba.data().to_vec()));
        self.bitmapKeepAlive.push(handle.clone());
        Ok(handle)
    }

    /// Updates a bounded texture region using the decoded source row stride.
    fn update_texture(
        &mut self,
        handle: &BitmapHandle,
        bitmap: Bitmap<'_>,
        region: PixelRegion,
    ) -> Result<(), Error> {
        let rgba = bitmap.to_rgba();
        let id = bitmapId(handle);
        if let Some((width, height, pixels)) = self.bitmapPixels.get_mut(&id) {
            let sourceWidth = rgba.width();
            let sourceHeight = rgba.height();
            let cols = region.width().min(sourceWidth);
            let rows = region.height().min(sourceHeight);
            for row in 0..rows {
                let dy = region.y_min.saturating_add(row);
                if dy >= *height {
                    break;
                }
                for col in 0..cols {
                    let dx = region.x_min.saturating_add(col);
                    if dx >= *width {
                        break;
                    }
                    // BitmapAtlas passes the complete atlas bitmap plus an absolute dirty
                    // region (the WGPU backend likewise slices the source at region.x/y).
                    let sx = region.x_min.saturating_add(col);
                    let sy = region.y_min.saturating_add(row);
                    if sx >= sourceWidth || sy >= sourceHeight {
                        continue;
                    }
                    let source = ((sy * sourceWidth + sx) * 4) as usize;
                    let dest = ((dy * *width + dx) * 4) as usize;
                    pixels[dest..dest + 4].copy_from_slice(&rgba.data()[source..source + 4]);
                }
            }
        }
        Ok(())
    }

    /// Counts and reports the unsupported Context3D capability.
    fn create_context3d(
        &mut self,
        _profile: Context3DProfile,
    ) -> Result<Box<dyn Context3D>, Error> {
        self.unsupported += 1;
        Err(Error::Unimplemented("createContext3D".into()))
    }

    /// Exposes unsupported-operation diagnostics through the backend debug string.
    fn debug_info(&self) -> Cow<'static, str> {
        Cow::Owned(format!(
            "Renderer: SwVirtualSurface; unsupported commands: {}",
            self.unsupported
        ))
    }

    /// Names this diagnostic renderer.
    fn name(&self) -> &'static str {
        "SwVirtualSurface"
    }

    /// Applies the stage's requested sample count to the software surface.
    fn set_quality(&mut self, quality: StageQuality) {
        self.quality = quality;
        self.frame.clear();
        self.maskStack.clear();
    }

    /// Counts and reports unsupported Pixel Bender shader compilation.
    fn compile_pixelbender_shader(
        &mut self,
        _shader: PixelBenderShader,
    ) -> Result<PixelBenderShaderHandle, Error> {
        self.unsupported += 1;
        Err(Error::Unimplemented(
            "Pixel Bender shader compilation".into(),
        ))
    }

    /// Counts and reports unsupported Pixel Bender execution.
    fn run_pixelbender_shader(
        &mut self,
        _handle: PixelBenderShaderHandle,
        _arguments: &[PixelBenderShaderArgument],
        _target: &PixelBenderTarget,
    ) -> Result<PixelBenderOutput, Error> {
        self.unsupported += 1;
        Err(Error::Unimplemented("Pixel Bender shader".into()))
    }

    /// Counts and reports unsupported sync-handle resolution.
    fn resolve_sync_handle(
        &mut self,
        _handle: Box<dyn SyncHandle>,
        _with_rgba: RgbaBufRead,
    ) -> Result<(), Error> {
        self.unsupported += 1;
        Err(Error::Unimplemented("Sync handle resolution".into()))
    }
}

impl CommandHandler for SwBackend {
    // GlyphRenderData::AtlasGlyph is submitted as RenderBitmap by Glyph::render; this
    // existing path also matches WGPU SurfaceCommandHandler::render_bitmap semantics.
    /// Samples a bitmap over the requested pixel region using the snapped transform.
    fn render_bitmap(
        &mut self,
        bitmap: BitmapHandle,
        transform: Transform,
        smoothing: bool,
        pixel_snapping: PixelSnapping,
        region: PixelRegion,
    ) {
        let id = bitmapId(&bitmap);
        let Some((bw, bh, pixels)) = self.bitmapPixels.get(&id).cloned() else {
            return;
        };
        if bw == 0 || bh == 0 || region.width() == 0 || region.height() == 0 {
            return;
        }
        let mut matrix = transform.matrix;
        pixel_snapping.apply(&mut matrix);
        let rw = region.width();
        let rh = region.height();
        let (mult, add) = colorTransformChannels(transform.color_transform);
        let corners = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
        let corners = corners.map(|(x, y)| {
            (
                f64::from(matrix.a) * f64::from(rw) * x
                    + f64::from(matrix.c) * f64::from(rh) * y
                    + matrix.tx.to_pixels(),
                f64::from(matrix.b) * f64::from(rw) * x
                    + f64::from(matrix.d) * f64::from(rh) * y
                    + matrix.ty.to_pixels(),
                (f64::from(region.x_min) + f64::from(rw) * x) / f64::from(bw),
                (f64::from(region.y_min) + f64::from(rh) * y) / f64::from(bh),
            )
        });
        self.drawQuad(corners, (bw, bh, pixels), mult, add, smoothing);
    }

    /// Samples a Stage3D texture through the supplied transform.
    fn render_stage3d(&mut self, bitmap: BitmapHandle, transform: Transform) {
        let id = bitmapId(&bitmap);
        let Some((width, height, pixels)) = self.bitmapPixels.get(&id).cloned() else {
            self.unsupported += 1;
            return;
        };
        let matrix = transform.matrix * Matrix::scale(width as f32, height as f32);
        let (mult, add) = colorTransformChannels(transform.color_transform);
        let corners = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)].map(|(u, v)| {
            (
                f64::from(matrix.a) * f64::from(u)
                    + f64::from(matrix.c) * f64::from(v)
                    + matrix.tx.to_pixels(),
                f64::from(matrix.b) * f64::from(u)
                    + f64::from(matrix.d) * f64::from(v)
                    + matrix.ty.to_pixels(),
                u,
                v,
            )
        });
        self.drawQuad(corners, (width, height, pixels), mult, add, false);
    }

    /// Rasterizes every tessellated draw in a registered shape mesh.
    fn render_shape(&mut self, shape: ShapeHandle, transform: Transform) {
        let id = shapeId(&shape);
        let collecting = self.maskStack.iter().any(|layer| layer.collecting);
        let (mult, add) = colorTransformChannels(transform.color_transform);
        let Some(mesh) = self.shapeMeshes.get(&id) else {
            return;
        };
        if swbackendTraceActive() {
            let (mut minX, mut minY, mut maxX, mut maxY) = (
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            );
            for draw in mesh.draws.iter() {
                for vertex in draw.vertices.iter() {
                    minX = minX.min(f64::from(vertex.x));
                    minY = minY.min(f64::from(vertex.y));
                    maxX = maxX.max(f64::from(vertex.x));
                    maxY = maxY.max(f64::from(vertex.y));
                }
            }
            // The color an unfused solid draw would paint: mesh vertex colors are the
            // authored style colors (`RuffleVertexCtor`), folded by this placement's
            // color transform channels; exposing both separates shape-style bugs from
            // cxform-propagation bugs in one line.
            let mut types = String::new();
            let mut colors = String::new();
            for draw in mesh.draws.iter() {
                types.push(match &draw.draw_type {
                    DrawType::Color => 'C',
                    DrawType::Gradient { .. } => 'G',
                    DrawType::Bitmap { .. } => 'B',
                });
                if colors.len() > 0 {
                    colors.push(';');
                }
                let base = draw.vertices.first().map_or(
                    Color {
                        r: 0,
                        g: 0,
                        b: 0,
                        a: 0,
                    },
                    |vertex| vertex.color,
                );
                colors.push_str(&format!("{}, {}, {},{}", base.r, base.g, base.b, base.a));
            }
            eprintln!(
                "[swbackend.shape] id={} draws={} tris={} types={} colors={} ct={:.3},{:.3},{:.3}+{:.3},{:.3},{:.3} bbox=({:.0},{:.0})..({:.0},{:.0})",
                id,
                mesh.draws.len(),
                mesh.draws
                    .iter()
                    .map(|draw| draw.indices.len() / 3)
                    .fold(0usize, |total, count| total + count),
                types,
                colors,
                mult.0,
                mult.1,
                mult.2,
                add.0,
                add.1,
                add.2,
                minX,
                minY,
                maxX,
                maxY,
            );
        }
        let mut draws = Vec::new();
        for draw in &mesh.draws {
            let xy: Vec<_> = draw
                .vertices
                .iter()
                .map(|vertex| projectVertex(transform.matrix, vertex.x, vertex.y))
                .collect();
            let indices: Vec<u32> = if collecting {
                draw.indices
                    .iter()
                    .take(draw.mask_index_count as usize)
                    .copied()
                    .collect()
            } else {
                draw.indices.clone()
            };
            // The real backends hand each triangle the mesh's per-vertex colors
            // (`render/src/tessellator.rs` `RuffleVertexCtor`), so a shape that switches
            // styles mid-`EndEdges` paints every style, not the first fill everywhere.
            // A solid draw's triangles share one style, so that style's first vertex is
            // its exact color; gradient and bitmap draws still shade per sample.
            let solidColors: Vec<(f64, f64, f64, f64)> = match &draw.draw_type {
                DrawType::Color => indices
                    .chunks_exact(3)
                    .map(|triangle| {
                        premultiply(transformChannels(
                            rgbaOf(draw.vertices.get(triangle[0] as usize).map_or(
                                Color {
                                    r: 0,
                                    g: 0,
                                    b: 0,
                                    a: 0,
                                },
                                |vertex| vertex.color,
                            )),
                            mult,
                            add,
                        ))
                    })
                    .collect(),
                _ => Vec::new(),
            };
            let (uvz, solid, gradient, pixels, smoothed, repeating) = match &draw.draw_type {
                DrawType::Color => (
                    Vec::new(),
                    premultiply(transformChannels(
                        rgbaOf(draw.vertices.first().map_or(
                            Color {
                                r: 0,
                                g: 0,
                                b: 0,
                                a: 0,
                            },
                            |vertex| vertex.color,
                        )),
                        mult,
                        add,
                    )),
                    None,
                    None,
                    false,
                    false,
                ),
                DrawType::Gradient { matrix, gradient } => {
                    let uvz = draw
                        .vertices
                        .iter()
                        .map(|vertex| Self::textureCoords(matrix, vertex.x, vertex.y))
                        .collect();
                    (
                        uvz,
                        (0.0, 0.0, 0.0, 0.0),
                        self.gradientSurfaces.get(&(id, *gradient)).cloned(),
                        None,
                        false,
                        false,
                    )
                }
                DrawType::Bitmap(bitmap) => {
                    if swbackendTraceActive() {
                        let bm = bitmap.matrix;
                        eprintln!(
                            "[swbackend.bmat] id={} bitmap_id={} m0=({},{},{}) m1=({},{},{}) m2=({},{},{}) repeat={} smooth={}",
                            id,
                            bitmap.bitmap_id,
                            bm[0][0],
                            bm[0][1],
                            bm[0][2],
                            bm[1][0],
                            bm[1][1],
                            bm[1][2],
                            bm[2][0],
                            bm[2][1],
                            bm[2][2],
                            bitmap.is_repeating,
                            bitmap.is_smoothed,
                        );
                    }
                    let uvz = draw
                        .vertices
                        .iter()
                        .map(|vertex| Self::textureCoords(&bitmap.matrix, vertex.x, vertex.y))
                        .collect();
                    let pixels = self
                        .bitmapById
                        .get(&(id, bitmap.bitmap_id))
                        .and_then(|bitmapId| self.bitmapPixels.get(bitmapId))
                        .cloned();
                    (
                        uvz,
                        (0.0, 0.0, 0.0, 0.0),
                        None,
                        pixels,
                        bitmap.is_smoothed,
                        bitmap.is_repeating,
                    )
                }
            };
            draws.push(PreparedDraw {
                xy,
                uvz,
                indices,
                solid,
                solidColors,
                gradient,
                pixels,
                smoothed,
                repeating,
                mult,
                add,
            });
        }
        if swbackendTraceActive() {
            for draw in draws.iter() {
                let (mut minX, mut minY, mut maxX, mut maxY) = (
                    f64::INFINITY,
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                    f64::NEG_INFINITY,
                );
                for point in draw.xy.iter() {
                    let (x, y) = *point;
                    minX = minX.min(x);
                    minY = minY.min(y);
                    maxX = maxX.max(x);
                    maxY = maxY.max(y);
                }
                let uvText = draw
                    .uvz
                    .iter()
                    .map(|point| {
                        let (u, v, w) = *point;
                        [
                            "(",
                            &(u * 1000.0).round().to_string(),
                            ",",
                            &(v * 1000.0).round().to_string(),
                            ",",
                            &(w * 1000.0).round().to_string(),
                            ")",
                        ]
                        .join("")
                    })
                    .collect::<Vec<String>>()
                    .join(" ");
                eprintln!(
                    "[swbackend.pre] verts={} idx={} uvz={} xybbox=({:.0},{:.0})..({:.0},{:.0}) hasPixels={} uv={}",
                    draw.xy.len(),
                    draw.indices.len(),
                    draw.uvz.len(),
                    minX,
                    minY,
                    maxX,
                    maxY,
                    draw.pixels.is_some(),
                    uvText,
                );
            }
        }
        for draw in draws {
            self.paintPrepared(draw);
        }
    }

    /// Composites alpha-masked commands using temporary software layers.
    fn render_alpha_mask(&mut self, maskee_commands: CommandList, mask_commands: CommandList) {
        let size = self.frame.len();
        let destination = std::mem::replace(&mut self.frame, vec![0.0; size]);
        mask_commands.execute(self);
        let mask = std::mem::replace(&mut self.frame, vec![0.0; size]);
        maskee_commands.execute(self);
        let maskee = std::mem::replace(&mut self.frame, vec![0.0; size]);
        self.frame = destination;
        for pixel in 0..size / 4 {
            let offset = pixel * 4;
            let coverage = mask[offset + 3];
            let alpha = maskee[offset + 3] * coverage;
            let inverse = 1.0 - alpha;
            self.frame[offset] = maskee[offset] * coverage + self.frame[offset] * inverse;
            self.frame[offset + 1] =
                maskee[offset + 1] * coverage + self.frame[offset + 1] * inverse;
            self.frame[offset + 2] =
                maskee[offset + 2] * coverage + self.frame[offset + 2] * inverse;
            self.frame[offset + 3] = alpha + self.frame[offset + 3] * inverse;
        }
    }

    /// Rasterizes the unit rectangle used by the WGPU rectangle command.
    fn draw_rect(&mut self, color: Color, matrix: Matrix) {
        let solid = premultiply(rgbaOf(color));
        let corners = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)].map(|(x, y)| {
            (
                f64::from(matrix.a) * x + f64::from(matrix.c) * y + matrix.tx.to_pixels(),
                f64::from(matrix.b) * x + f64::from(matrix.d) * y + matrix.ty.to_pixels(),
                0.0,
                0.0,
            )
        });
        for triangle in [[0usize, 1usize, 2usize], [0usize, 2usize, 3usize]] {
            self.paintPrepared(PreparedDraw {
                xy: triangle
                    .iter()
                    .map(|index| (corners[*index].0, corners[*index].1))
                    .collect(),
                uvz: vec![(0.0, 0.0, 1.0); 3],
                indices: vec![0, 1, 2],
                solid,
                solidColors: Vec::new(),
                gradient: None,
                pixels: None,
                smoothed: false,
                repeating: false,
                mult: (1.0, 1.0, 1.0, 1.0),
                add: (0.0, 0.0, 0.0, 0.0),
            });
        }
    }

    /// Delegates line rendering to `render/src/lines.rs::emulate_line`.
    fn draw_line(&mut self, color: Color, matrix: Matrix) {
        let mut commands = CommandList::new();
        emulate_line(&mut commands, color, matrix);
        commands.execute(self);
    }

    /// Delegates rectangle-line rendering to `render/src/lines.rs::emulate_line_rect`.
    fn draw_line_rect(&mut self, color: Color, matrix: Matrix) {
        let mut commands = CommandList::new();
        emulate_line_rect(&mut commands, color, matrix);
        commands.execute(self);
    }

    /// Begins collecting alpha coverage for a new mask as in `render/wgpu/src/surface/commands.rs`.
    fn push_mask(&mut self) {
        let (samplesX, samplesY) = sampleDimensions(self.quality);
        let count =
            self.dimensions.width as usize * samplesX * self.dimensions.height as usize * samplesY;
        self.maskStack.push(MaskLayer {
            pixels: vec![0.0; count],
            collecting: true,
        });
    }

    /// Activates the most recently collected mask.
    fn activate_mask(&mut self) {
        if let Some(mask) = self.maskStack.last_mut() {
            mask.collecting = false;
        }
    }

    /// Resumes collecting the current mask after its masked content.
    fn deactivate_mask(&mut self) {
        if let Some(mask) = self.maskStack.last_mut() {
            mask.collecting = true;
        }
    }

    /// Pops the current clipping mask after its masked content.
    fn pop_mask(&mut self) {
        self.maskStack.pop();
    }

    /// Renders blend commands in isolation and composites them with the requested mode.
    fn blend(&mut self, commands: CommandList, blend_mode: RenderBlendMode) {
        if matches!(
            blend_mode,
            RenderBlendMode::Builtin(BlendMode::Normal | BlendMode::Layer)
        ) {
            commands.execute(self);
            return;
        }
        if matches!(blend_mode, RenderBlendMode::Shader(_)) {
            self.unsupported += 1;
            commands.execute(self);
            return;
        }
        // Resolve the builtin mode once per blend command: `RenderBlendMode` is only `Clone`, so
        // the per-pixel loop below takes the already-`Copy` `swf::BlendMode` instead.
        let mode = match blend_mode {
            RenderBlendMode::Builtin(mode) => mode,
            RenderBlendMode::Shader(_) => BlendMode::Normal,
        };
        let size = self.frame.len();
        let destination = std::mem::replace(&mut self.frame, vec![0.0; size]);
        commands.execute(self);
        let source = std::mem::replace(&mut self.frame, vec![0.0; size]);
        self.frame = destination;
        for pixel in 0..size / 4 {
            let offset = pixel * 4;
            let src = (
                source[offset],
                source[offset + 1],
                source[offset + 2],
                source[offset + 3],
            );
            let dst = (
                self.frame[offset],
                self.frame[offset + 1],
                self.frame[offset + 2],
                self.frame[offset + 3],
            );
            let out = compositePixel(mode, src, dst);
            self.frame[offset] = out.0;
            self.frame[offset + 1] = out.1;
            self.frame[offset + 2] = out.2;
            self.frame[offset + 3] = out.3;
        }
    }
}

/// Evaluates a channel's complex blend function from `render/wgpu/shaders/blend/*.wgsl`.
fn blendChannel(mode: BlendMode, src: f64, dst: f64) -> f64 {
    match mode {
        BlendMode::Multiply => src * dst,
        BlendMode::Lighten => src.max(dst),
        BlendMode::Darken => src.min(dst),
        BlendMode::Difference => (dst - src).abs(),
        BlendMode::Overlay => {
            if dst <= 0.5 {
                2.0 * src * dst
            } else {
                1.0 - 2.0 * (1.0 - dst) * (1.0 - src)
            }
        }
        BlendMode::HardLight => {
            if src <= 0.5 {
                2.0 * src * dst
            } else {
                1.0 - 2.0 * (1.0 - dst) * (1.0 - src)
            }
        }
        BlendMode::Invert => 1.0 - dst,
        _ => src,
    }
}

/// Composites premultiplied pixels using the formulas in `render/wgpu/src/blend.rs`.
fn compositePixel(
    mode: BlendMode,
    src: (f64, f64, f64, f64),
    dst: (f64, f64, f64, f64),
) -> (f64, f64, f64, f64) {
    let sa = src.3;
    let da = dst.3;
    if sa <= 0.0 {
        return dst;
    }
    match mode {
        BlendMode::Add => (
            saturate(src.0 + dst.0),
            saturate(src.1 + dst.1),
            saturate(src.2 + dst.2),
            sa + da * (1.0 - sa),
        ),
        BlendMode::Subtract => (
            saturate(dst.0 - src.0),
            saturate(dst.1 - src.1),
            saturate(dst.2 - src.2),
            sa + da * (1.0 - sa),
        ),
        BlendMode::Screen => (
            src.0 + dst.0 * (1.0 - src.0),
            src.1 + dst.1 * (1.0 - src.1),
            src.2 + dst.2 * (1.0 - src.2),
            sa + da * (1.0 - sa),
        ),
        BlendMode::Alpha => (dst.0 * sa, dst.1 * sa, dst.2 * sa, sa * da),
        BlendMode::Erase => (
            dst.0 * (1.0 - sa),
            dst.1 * (1.0 - sa),
            dst.2 * (1.0 - sa),
            (1.0 - sa) * da,
        ),
        mode => {
            if da <= 0.0 {
                return src;
            }
            let sr = src.0 / sa;
            let sg = src.1 / sa;
            let sb = src.2 / sa;
            let dr = dst.0 / da;
            let dg = dst.1 / da;
            let db = dst.2 / da;
            (
                src.0 * (1.0 - da) + dst.0 * (1.0 - sa) + sa * da * blendChannel(mode, sr, dr),
                src.1 * (1.0 - da) + dst.1 * (1.0 - sa) + sa * da * blendChannel(mode, sg, dg),
                src.2 * (1.0 - da) + dst.2 * (1.0 - sa) + sa * da * blendChannel(mode, sb, db),
                sa + da * (1.0 - sa),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn triangleFrame(quality: StageQuality) -> Vec<u8> {
        let dimensions = ViewportDimensions {
            width: 8,
            height: 8,
            scale_factor: 1.0,
        };
        let mut backend = SwBackend::new(dimensions, PathBuf::new());
        backend.set_quality(quality);
        backend.set_viewport_dimensions(dimensions);
        for pixel in backend.frame.chunks_exact_mut(4) {
            pixel.copy_from_slice(&[0.0, 0.0, 0.0, 1.0]);
        }
        backend.paintPrepared(PreparedDraw {
            xy: vec![(0.2, 0.3), (7.4, 1.2), (1.1, 7.6)],
            uvz: vec![],
            indices: vec![0, 1, 2],
            solid: (1.0, 1.0, 1.0, 1.0),
            solidColors: vec![],
            gradient: None,
            pixels: None,
            smoothed: false,
            repeating: false,
            mult: (1.0, 1.0, 1.0, 1.0),
            add: (0.0, 0.0, 0.0, 0.0),
        });
        let (samplesX, samplesY) = sampleDimensions(quality);
        encodeBmp(
            dimensions.width,
            dimensions.height,
            Color {
                r: 0,
                g: 0,
                b: 0,
                a: 255,
            },
            &backend.frame,
            samplesX,
            samplesY,
        )
    }

    #[test]
    fn stage_quality_changes_software_edge_coverage() {
        assert_eq!(sampleDimensions(StageQuality::Low), (1, 1));
        assert_eq!(sampleDimensions(StageQuality::High), (2, 2));
        let low = triangleFrame(StageQuality::Low);
        let high = triangleFrame(StageQuality::High);
        assert_ne!(low, high);
        assert!(
            high[54..]
                .iter()
                .any(|channel| *channel > 0 && *channel < 255)
        );
    }
}
