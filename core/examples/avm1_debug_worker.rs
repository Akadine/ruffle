//! Headless AVM1 debug worker for this instrumented checkout.
//!
//! It speaks the same JSON-line command protocol the native debug worker speaks
//! (`src/worker.cpp` in NativeSwfRunner), so ONE probe script drives either engine through
//! `debug-tmp/leo56/probe_runner.py`. Run it from the NativeSwfRunner repo root:
//!
//!   ../../RuffleTrace/target/debug/examples/avm1_debug_worker .
//!
//! Commands understood, with the replies NativeSwfRunner's worker sends for them:
//!
//! * `negotiate` -> `{"type":"negotiated","frames":"png-binary"}` — this side now carries a
//!   software "virtual surface" (`SwBackend` below): a `render` reply is followed by a
//!   `@FRAME <bytecount>` marker and uncompressed BMP bytes of the stage (the rendered scene
//!   clipped to the viewport), so a probe's `shot` step saves a picture from BOTH engines.
//!   `negotiate` itself warms one frame and sends its bytes first, matching the native worker.
//! * `tick` (seconds) -> `{"type":"advanced","tick":n,"paused":b}`.
//! * `input` (event mouse|mousemove, x, y, pressed) -> `{"type":"input-accepted"}`; a bare
//!   move replies nothing, matching the native worker.
//! * `debug-state` -> `{"type":"debug-state","tick":n,"scalars":[[key,value],...]}`. Keys
//!   mirror the native worker's flat scalars: `avm1.clip.<instance path>.<field>` for the
//!   playhead and display fields the native side reports per instance (`currentFrame`,
//!   `playing`, `visible`, `x`, `y`, `scaleX`, `scaleY`, `rotation`), with the instance path
//!   dot-joined from `_root` and an unnamed placement carrying the auto-named `instanceN`
//!   handle the engine gives it. A list of pairs normalizes to the same dictionary the
//!   probe reads from the native worker, so one wait predicate reads one key on both
//!   engines. Positions are stage pixels and scales unit proportions, matching the native
//!   worker; matrix coefficients are still not emitted.
//! * `trace` (what opcodes|display, on) -> `{"type":"traced"}`, the gate a probe script's
//!   opcode-trace steps drive; `quit` -> `{"type":"bye"}`.
//!
//! Trace lines still honour the checkout's env gates (`RUFFLE_TRACE_AVM1`, `RUFFLE_TRACE_DISPLAY`),
//! so a run sets the env for the lines it wants and the `trace` steps for when to open the gate.
use ruffle_core::config::NetworkingAccessMode;
use ruffle_core::events::{MouseButton, PlayerEvent};
use ruffle_core::events::{KeyDescriptor, KeyLocation, LogicalKey, NamedKey, PhysicalKey};
use ruffle_core::focus_tracker::{DisplayObject, TDisplayObject, TDisplayObjectContainer};
use ruffle_core::BoundsMode;
use ruffle_core::logger;
use ruffle_core::tag_utils::movie_from_path;
use ruffle_core::{FloatDuration, PlayerBuilder};
use serde_json::{Value, json};
use std::env;
use std::fs::read_to_string;
use std::io::{stdin, BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::collections::HashMap;
use std::num::NonZeroU32;
use std::any::Any;
use std::borrow::Cow;
use ruffle_render::backend::{RenderBackend, ShapeHandle, ShapeHandleImpl, ViewportDimensions, BitmapCacheEntry, Context3D, Context3DProfile, PixelBenderOutput, PixelBenderTarget};
use ruffle_render::bitmap::{Bitmap, BitmapHandle, BitmapHandleImpl, BitmapFormat, BitmapSource, PixelRegion, PixelSnapping, RgbaBufRead, SyncHandle};
use ruffle_render::commands::{CommandHandler, CommandList, RenderBlendMode};
use ruffle_render::tessellator::{Mesh, Draw, DrawType, Gradient, Vertex, ShapeTessellator};
use ruffle_render::transform::Transform;
use ruffle_render::matrix::Matrix;
use ruffle_render::quality::StageQuality;
use ruffle_render::filters::Filter;
use ruffle_render::error::Error;
use ruffle_render::pixel_bender::{PixelBenderShader, PixelBenderShaderHandle};
use ruffle_render::pixel_bender_support::PixelBenderShaderArgument;
use ruffle_render::shape_utils::DistilledShape;
use swf::{Color, ColorTransform, Twips};
use swf::{FillStyle, Gradient as SwGradient, GradientSpread, GradientInterpolation, Shape, Tag};
use swf::read::Reader;

/// The clip-tree walk stops here, mirroring the native worker's bounded instance scan.
const MAX_CLIP_DEPTH: usize = 12;
/// The clip-tree scan stops after this many scalars, counting fields rather than clips, so
/// the holo subtree below the game's unnamed container is not cut off behind the cap. The
/// widened `path#depth` key doubles the fields per placed instance, so the cap doubled too.
const MAX_CLIP_SCALARS: usize = 8192;

/// Load one JSON file, yielding a null value when it is missing or malformed.
fn read_json(path: PathBuf) -> Value {
    if let Ok(text) = read_to_string(path) {
        if let Ok(value) = serde_json::from_str(&text) {
            return value;
        }
    }

    return Value::Null;
}

/// Decode the probe's portable key token into the reference's key descriptor.
///
/// The token names the key's IDENTITY rather than any host's key code, using the
/// vocabulary the SWF spec itself documents for `CondKeyPress` (NativeSwfRunner's
/// `docs/swf-spec-19.txt:5501-5522`): the named trap keys and any single character
/// for the "32 to 126: follows ASCII" range. Each engine's own input layer then
/// decides the Flash `keyPress` code, so the probe compares the two translations
/// instead of pinning one engine's host space. Unlike Qt's codes, `W` and `w` are
/// distinct here, which is what the spec's "the key event that is trapped is
/// composite--it takes into account the effect of the Shift key" sentence needs.
fn probe_key_descriptor(token: &str) -> (KeyDescriptor, Option<char>) {
    if token.len() == 1 {
        return character_key_descriptor(token.chars().next().unwrap());
    }

    if token.chars().all(|c| c.is_ascii_digit()) {
        return qt_host_key_descriptor(token.parse::<u32>().unwrap_or(0));
    }

    let named = |key: NamedKey| -> (KeyDescriptor, Option<char>) {
        (
            KeyDescriptor {
                physical_key: PhysicalKey::Unknown,
                logical_key: LogicalKey::Named(key),
                key_location: KeyLocation::Standard,
            },
            None,
        )
    };

    match token.to_uppercase().as_str() {
        "LEFT" => named(NamedKey::ArrowLeft),
        "RIGHT" => named(NamedKey::ArrowRight),
        "UP" => named(NamedKey::ArrowUp),
        "DOWN" => named(NamedKey::ArrowDown),
        "HOME" => named(NamedKey::Home),
        "END" => named(NamedKey::End),
        "INSERT" => named(NamedKey::Insert),
        "DELETE" => named(NamedKey::Delete),
        "BACKSPACE" => named(NamedKey::Backspace),
        "RETURN" => named(NamedKey::Enter),
        "PGUP" => named(NamedKey::PageUp),
        "PGDOWN" => named(NamedKey::PageDown),
        "TAB" => named(NamedKey::Tab),
        "ESCAPE" => named(NamedKey::Escape),
        // The spec's 32 is a typed space, so it answers as text input rather than
        // as a named key: `ButtonKeyCode::from_input_event` derives 32 from the
        // codepoint, and `SPACE` is only the probe's readable spelling of it.
        "SPACE" => character_key_descriptor(' '),
        _ => (
            KeyDescriptor {
                physical_key: PhysicalKey::Unknown,
                logical_key: LogicalKey::Unknown,
                key_location: KeyLocation::Standard,
            },
            None,
        ),
    }
}

/// Decode the probe's `key:<n>` Qt host code, the form the native worker's
/// `QtDisplaySurface::keyPressEvent` (`src/display.cpp:133`) and a recorded
/// replay emit. Kept so a replay captured from the GUI still plays here.
fn qt_host_key_descriptor(code: u32) -> (KeyDescriptor, Option<char>) {
    let named = |key: NamedKey| -> (KeyDescriptor, Option<char>) {
        (
            KeyDescriptor {
                physical_key: PhysicalKey::Unknown,
                logical_key: LogicalKey::Named(key),
                key_location: KeyLocation::Standard,
            },
            None,
        )
    };

    match code {
        0x25 => named(NamedKey::ArrowLeft),
        0x26 => named(NamedKey::ArrowRight),
        0x40 => named(NamedKey::ArrowUp),
        0x41 => named(NamedKey::ArrowDown),
        0x0d => named(NamedKey::Enter),
        0x09 => named(NamedKey::Tab),
        0x08 => named(NamedKey::Backspace),
        _ if code >= 32 && code <= 0x7e =>
            character_key_descriptor(char::from_u32(code).unwrap()),
        _ => (
            KeyDescriptor {
                physical_key: PhysicalKey::Unknown,
                logical_key: LogicalKey::Unknown,
                key_location: KeyLocation::Standard,
            },
            None,
        ),
    }
}

/// A typed character answers as both a logical key and the text input that
/// carries the case-sensitive ASCII code a `keyPress` condition traps.
fn character_key_descriptor(codepoint: char) -> (KeyDescriptor, Option<char>) {
    (
        KeyDescriptor {
            physical_key: PhysicalKey::Unknown,
            logical_key: LogicalKey::Character(codepoint),
            key_location: KeyLocation::Standard,
        },
        Some(codepoint),
    )
}

/// The parsed shape-style surface: the fill styles every `DefineShape` tag declares, keyed by
/// character id. A fixture asserts the gradient matrix, spread mode and stop values against
/// these, which is the same parse the display objects are built from (`Graphic::from_swf_tag`
/// stores the `swf::Shape` verbatim), so the keys describe the tag stream, not a re-encode.
fn shape_scalars(data: &[u8], version: u8) -> Vec<(String, f64)> {
    let mut found: Vec<(String, f64)> = vec![];
    let mut reader = Reader::new(data, version);
    loop {
        let Ok(tag) = reader.read_tag() else { break };
        if tag == Tag::End {
            break;
        }
        if let Tag::DefineShape(boxed) = tag {
            emit_shape(*boxed, &mut found);
        }
    }
    found
}

/// One character's fill styles as `avm1.shape.<id>.fill<i>.*` scalars. The style TABLE is
/// what a gradient assertion needs: the tessellated mesh has already folded the stops into
/// vertices, so the table is the only place the authored matrix, spread and ratios survive.
fn emit_shape(shape: Shape, found: &mut Vec<(String, f64)>) {
    let prefix = format!("avm1.shape.{}", shape.id);
    found.push((format!("{}.fillCount", prefix), shape.styles.fill_styles.len() as f64));
    for (index, style) in shape.styles.fill_styles.iter().enumerate() {
        let fill = format!("{}.fill{}", prefix, index);
        let gradient: Option<&SwGradient>;
        let kind: i32;
        match style {
            FillStyle::Color(color) => {
                found.push((format!("{}.solid.r", fill), color.r as f64));
                found.push((format!("{}.solid.g", fill), color.g as f64));
                found.push((format!("{}.solid.b", fill), color.b as f64));
                found.push((format!("{}.solid.a", fill), color.a as f64));
                kind = 0;
                gradient = None;
            }
            FillStyle::LinearGradient(inner) => {
                kind = 1;
                gradient = Some(inner);
            }
            FillStyle::RadialGradient(inner) => {
                kind = 2;
                gradient = Some(inner);
            }
            FillStyle::FocalGradient { gradient: inner, focal_point: _ } => {
                kind = 3;
                gradient = Some(inner);
            }
            FillStyle::Bitmap {
                id: bitmap,
                matrix: _,
                is_smoothed,
                is_repeating,
            } => {
                found.push((format!("{}.bitmap", fill), *bitmap as f64));
                found.push((format!("{}.smoothed", fill), if *is_smoothed { 1.0 } else { 0.0 }));
                found.push((format!("{}.repeating", fill), if *is_repeating { 1.0 } else { 0.0 }));
                kind = 4;
                gradient = None;
            }
        }
        found.push((format!("{}.type", fill), kind as f64));
        if let Some(inner) = gradient {
            let m = inner.matrix;
            found.push((format!("{}.matrix.a", fill), m.a.to_f32() as f64));
            found.push((format!("{}.matrix.b", fill), m.b.to_f32() as f64));
            found.push((format!("{}.matrix.c", fill), m.c.to_f32() as f64));
            found.push((format!("{}.matrix.d", fill), m.d.to_f32() as f64));
            found.push((format!("{}.matrix.tx", fill), m.tx.to_pixels()));
            found.push((format!("{}.matrix.ty", fill), m.ty.to_pixels()));
            found.push(
                (format!("{}.spread", fill),
                    match inner.spread {
                        GradientSpread::Pad => 0,
                        GradientSpread::Reflect => 1,
                        GradientSpread::Repeat => 2,
                    } as f64)
            );
            found.push(
                (format!("{}.interpolation", fill),
                    match inner.interpolation {
                        GradientInterpolation::Rgb => 0,
                        GradientInterpolation::LinearRgb => 1,
                    } as f64)
            );
            found.push((format!("{}.stopCount", fill), inner.records.len() as f64));
            for (stop, record) in inner.records.iter().enumerate() {
                let key = format!("{}.stop{}", fill, stop);
                found.push((format!("{}.ratio", key), record.ratio as f64));
                found.push((format!("{}.r", key), record.color.r as f64));
                found.push((format!("{}.g", key), record.color.g as f64));
                found.push((format!("{}.b", key), record.color.b as f64));
                found.push((format!("{}.a", key), record.color.a as f64));
            }
        }
    }
}

/// Append `avm1.clip.<path>.<field>` scalars for every placed object below one node.
/// Every placed object also answers a widened key whose segment is `name#depth` for a named
/// placement and `@depth` for a nameless one: placement depths are unique among siblings, so
/// among siblings, so several placements authored with the same name (leo56's container 234
/// carries `a` at three depths) each answer their own scalars instead of colliding on one key
/// where the last writer wins. The collapsed path key is written only by the placement the
/// AVM1 name lookup resolves to — `child_by_name`/`get_name` takes the LOWEST-depth same-named
/// child (`container.rs:841-869`), and a nameless placement has no name for a path to reach,
/// so it never overwrites its parent's own key. The native worker mirrors both rules.
fn emit_clips<'gc>(
    node: DisplayObject<'gc>,
    path: &str,
    uniquePath: &str,
    depth: usize,
    scalars: &mut Vec<(String, f64)>,
    collapsed: bool,
) {
    if !path.is_empty() && scalars.len() < MAX_CLIP_SCALARS {
        // The native worker reports every placed instance, shapes and texts included, so the
        // reference answers the same transform fields for them; only a movie clip adds the
        // playhead pair on top. Without these the two debug-state key sets never intersect.
        // The native worker also reports alpha, the character id and the script bounds (AVM1
        // `_width`/`_height` semantics) for every instance, so the reference answers them too.
        // The trait accessor for the character id is `id()` (`fn id(self) -> CharacterId`),
        // not a `character_id()` method.
        let bounds = node.bounds(BoundsMode::Script);
        // The placement's OWN color transform, not the concatenated one: `alpha()` below
        // already derives from `a_multiply` (`display_object.rs:655`), so the RGB multipliers
        // and addends are the only transform data the surface was missing. A fixture asserts
        // these per placement, which is where a tinted egg's `mul`/`add` actually lives.
        let ct = node.base().color_transform();
        let mut fields: Vec<(&str, f64)> = vec![
            ("colorMul.r", ct.r_multiply.to_f32() as f64),
            ("colorMul.g", ct.g_multiply.to_f32() as f64),
            ("colorMul.b", ct.b_multiply.to_f32() as f64),
            ("colorAdd.r", ct.r_add as f64),
            ("colorAdd.g", ct.g_add as f64),
            ("colorAdd.b", ct.b_add as f64),
            ("alpha", node.alpha()),
            ("characterId", f64::from(node.id())),
            ("visible", if node.visible() { 1.0 } else { 0.0 }),
            ("x", node.local_to_global_matrix().tx.to_pixels()),
            ("y", node.local_to_global_matrix().ty.to_pixels()),
            ("scaleX", node.scale_x().unit()),
            ("scaleY", node.scale_y().unit()),
            ("rotation", f64::from(node.rotation())),
            ("width", (bounds.x_max - bounds.x_min).to_pixels()),
            ("height", (bounds.y_max - bounds.y_min).to_pixels()),
            // The placement depth disambiguates the collapsed-path collisions: a nameless
            // child shares its parent's debug key under the path rule, so the last writer
            // wins and two different objects answer one key without this scalar.
            ("depth", f64::from(node.depth())),
        ];
        if let Some(clip) = node.as_movie_clip() {
            fields.insert(0, ("currentFrame", f64::from(clip.current_frame())));
            fields.insert(1, ("playing", if clip.playing() { 1.0 } else { 0.0 }));
        }
        // `fields` is scanned twice (widened key, then collapsed key), so both passes borrow it.
        for (field, value) in &fields {
            scalars.push((format!("avm1.clip.{}.{}", uniquePath, field), *value));
        }
        if collapsed {
            for (field, value) in &fields {
                scalars.push((format!("avm1.clip.{}.{}", path, field), *value));
            }
        }
    }
    // Positions are the placement origin in STAGE space (the global matrix translation), which
    // is what the native worker reports; `x()`/`y()` are the object's own untransformed offset.

    if depth >= MAX_CLIP_DEPTH {
        return;
    }

    if let Some(container) = node.as_container() {
        // The render list is depth-ordered, so the first child carrying a name is the
        // lowest-depth one — the placement `child_by_name` resolves to and the only one
        // allowed to write the collapsed key.
        let mut seenNames: Vec<String> = vec![];
        for child in container.iter_render_list() {
            let name = child.name().map(|unit| unit.to_string()).unwrap_or(String::from(""));
            let childCollapsed = !name.is_empty() && !seenNames.contains(&name);
            if !name.is_empty() {
                seenNames.push(name.clone());
            }
            let child_path = if name.is_empty() { path.to_string() } else { format!("{}.{}", path, name) };
            // The widened segment: a named placement carries its name plus the placement
            // depth (unique among siblings), a nameless one carries only `@depth`, so it
            // never shares a key with the parent its path collapses onto.
            let childSegment = if name.is_empty() {
                format!("@{}", child.depth())
            } else {
                format!("{}#{}", name, child.depth())
            };
            let childUnique = format!("{}.{}", uniquePath, childSegment);
            emit_clips(child, &child_path, &childUnique, depth + 1, scalars, childCollapsed);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The virtual surface: a software `RenderBackend` so the headless worker answers `render` with
// real pixels — the rendered scene clipped to the stage viewport, saved as an uncompressed BMP
// the probe can save. Shapes tessellate through the checkout's own `ShapeTessellator`; meshes
// and bitmap pixels are keyed by handle identity because the `CommandList` only carries opaque
// handles, and the Arcs are kept alive so those addresses are never recycled mid-frame.
#[derive(Clone, Debug)]
struct SwShapeMarker {
    pub id: usize,
}
impl ShapeHandleImpl for SwShapeMarker {}

#[derive(Clone, Debug)]
struct SwBitmapMarker {
    pub id: usize,
}
impl BitmapHandleImpl for SwBitmapMarker {}

/// The table key for a shape handle: the id carried in the marker payload, read back through
/// the `Any` supertrait (the checkout's `std::ptr` offers no `address_of`, so identity
/// travels inside the handle).
fn shapeId(shape: &ShapeHandle) -> usize {
    let marker: &dyn Any = &*shape.0;
    marker.downcast_ref::<SwShapeMarker>().map(|marker| marker.id).unwrap_or(0usize)
}

/// The table key for a bitmap handle.
fn bitmapId(handle: &BitmapHandle) -> usize {
    let marker: &dyn Any = &*handle.0;
    marker.downcast_ref::<SwBitmapMarker>().map(|marker| marker.id).unwrap_or(0usize)
}

struct MaskLayer {
    pub pixels: Vec<u8>,
    pub collecting: bool,
}

struct SwBackend {
    dimensions: ViewportDimensions,
    capturePath: PathBuf,
    // Meshes keyed by the ShapeHandle payload address; the Arcs are kept alive so addresses
    // are never recycled while a CommandList still references them.
    shapeMeshes: HashMap<usize, Mesh>,
    shapeKeepAlive: Vec<ShapeHandle>,
    // Bitmap pixels (RGBA rows, top-down) keyed by the BitmapHandle payload address.
    bitmapPixels: HashMap<usize, (u32, u32, Vec<u8>)>,
    bitmapKeepAlive: Vec<BitmapHandle>,
    // Per-shape bitmap fetches: (shape handle address, swf bitmap id) -> pixels address.
    bitmapById: HashMap<(usize, u16), usize>,
    frame: Vec<u8>,
    maskStack: Vec<MaskLayer>,
    // Handle ids are monotonic per backend, so table keys never collide or get recycled.
    nextId: usize,
}

impl SwBackend {
    pub fn new(dimensions: ViewportDimensions, capturePath: PathBuf) -> Self {
        Self {
            dimensions,
            capturePath,
            shapeMeshes: HashMap::new(),
            shapeKeepAlive: vec![],
            bitmapPixels: HashMap::new(),
            bitmapKeepAlive: vec![],
            bitmapById: HashMap::new(),
            frame: vec![],
            maskStack: vec![],
            nextId: 0usize,
        }
    }
}

/// Stage-pixel position of a tessellated vertex: mesh vertices are already stage pixels
/// (`ruffle_path_to_lyon_path` converts with `to_pixels`), the matrix carries unit
/// coefficients plus a Twips translation.
fn projectVertex(matrix: Matrix, x: f32, y: f32) -> (f64, f64) {
    (
        f64::from(matrix.a) * f64::from(x) + f64::from(matrix.c) * f64::from(y) + matrix.tx.to_pixels(),
        f64::from(matrix.b) * f64::from(x) + f64::from(matrix.d) * f64::from(y) + matrix.ty.to_pixels(),
    )
}

/// One channel of a SWF color transform: multiply (normalized) then add (normalized).
fn colorChannel(value: u8, mult: f32, add: f32) -> u8 {
    let scaled = f64::from(value) / 255.0 * f64::from(mult) + f64::from(add);
    if scaled <= 0.0 {
        0u8
    } else if scaled >= 1.0 {
        255u8
    } else {
        (scaled * 255.0).round() as u8
    }
}

/// Apply a SWF color transform (multiply then add, both normalized) to a color.
fn transformColor(color: Color, ct: ColorTransform) -> Color {
    let mult = ct.mult_rgba_normalized();
    let add = ct.add_rgba_normalized();
    Color {
        r: colorChannel(color.r, mult[0], add[0]),
        g: colorChannel(color.g, mult[1], add[1]),
        b: colorChannel(color.b, mult[2], add[2]),
        a: colorChannel(color.a, mult[3], add[3]),
    }
}

/// Source-over composite of one channel onto the destination.
fn blendChannel(src: u8, dst: u8, sa: f64, inv: f64) -> u8 {
    let v = f64::from(src) * sa + f64::from(dst) * inv;
    if v <= 0.0 {
        0u8
    } else if v >= 255.0 {
        255u8
    } else {
        v.round() as u8
    }
}

/// Average stop color of a gradient — the diagnostic surface shades gradient triangles flat.
fn gradientAverage(gradient: &Gradient) -> Color {
    if gradient.records.is_empty() {
        return Color { r: 0u8, g: 0u8, b: 0u8, a: 0u8 };
    }
    let mut r: u32 = 0u32;
    let mut g: u32 = 0u32;
    let mut b: u32 = 0u32;
    let mut a: u32 = 0u32;
    for record in gradient.records.iter() {
        r += u32::from(record.color.r);
        g += u32::from(record.color.g);
        b += u32::from(record.color.b);
        a += u32::from(record.color.a);
    }
    let n = gradient.records.len() as u32;
    Color {
        r: (r / n) as u8,
        g: (g / n) as u8,
        b: (b / n) as u8,
        a: (a / n) as u8,
    }
}

/// One draw flattened for the software rasterizer: stage-pixel vertices, texture coords
/// (bitmap draws), a flat color plus its color transform, and sampled pixels when set.
struct PreparedDraw {
    pub xy: Vec<(f64, f64)>,
    pub uv: Vec<(f64, f64)>,
    pub indices: Vec<u32>,
    pub solid: Color,
    pub ct: ColorTransform,
    pub pixels: Option<(u32, u32, Vec<u8>)>,
}

/// Rasterize one prepared draw: solid triangles flat-shaded, bitmap triangles sampled
/// nearest through the handle's pixel table; a collecting mask layer swallows the draw into
/// coverage instead of color, and active layers clip the draw to their coverage.
impl SwBackend {
    fn paintPrepared(&mut self, draw: PreparedDraw) {
        let width = self.dimensions.width;
        let height = self.dimensions.height;
        let collecting = self.maskStack.iter().position(|layer| layer.collecting);
        for step in 0..(draw.indices.len() / 3) {
            let i0 = draw.indices[step * 3] as usize;
            let i1 = draw.indices[step * 3 + 1] as usize;
            let i2 = draw.indices[step * 3 + 2] as usize;
            if i0 >= draw.xy.len() || i1 >= draw.xy.len() || i2 >= draw.xy.len() {
                continue;
            }
            let (ax, ay) = draw.xy[i0];
            let (bx, by) = draw.xy[i1];
            let (cx, cy) = draw.xy[i2];
            let area = (bx - ax) * (cy - ay) - (by - ay) * (cx - ax);
            if area == 0.0 {
                continue;
            }
            let minX = ax.min(bx).min(cx).max(0.0).floor();
            let maxX = ax.max(bx).max(cx).min(f64::from(width)).ceil();
            let minY = ay.min(by).min(cy).max(0.0).floor();
            let maxY = ay.max(by).max(cy).min(f64::from(height)).ceil();
            for py in minY as usize..maxY as usize {
                for px in minX as usize..maxX as usize {
                    let qx = px as f64 + 0.5;
                    let qy = py as f64 + 0.5;
                    let w0 = (bx - qx) * (ay - qy) - (by - qy) * (ax - qx);
                    let w1 = (cx - qx) * (by - qy) - (cy - qy) * (bx - qx);
                    let w2 = (ax - qx) * (cy - qy) - (ay - qy) * (cx - qx);
                    let inside = (w0 >= 0.0 && w1 >= 0.0 && w2 >= 0.0) || (w0 <= 0.0 && w1 <= 0.0 && w2 <= 0.0);
                    if !inside {
                        continue;
                    }
                    let l0 = w0 / area;
                    let l1 = w1 / area;
                    let l2 = w2 / area;
                    let (sr, sg, sb, sa) = if let Some((bw, bh, ref pixels)) = draw.pixels {
                        let u = l0 * draw.uv[i0].0 + l1 * draw.uv[i1].0 + l2 * draw.uv[i2].0;
                        let v = l0 * draw.uv[i0].1 + l1 * draw.uv[i1].1 + l2 * draw.uv[i2].1;
                        let tx = (u * f64::from(bw)) as i32;
                        let ty = (v * f64::from(bh)) as i32;
                        if tx < 0 || ty < 0 || tx as usize >= bw as usize || ty as usize >= bh as usize {
                            (0u8, 0u8, 0u8, 0u8)
                        } else {
                            let off = (ty as usize * bw as usize + tx as usize) * 4;
                            (pixels[off], pixels[off + 1], pixels[off + 2], pixels[off + 3])
                        }
                    } else {
                        (draw.solid.r, draw.solid.g, draw.solid.b, draw.solid.a)
                    };
                    let color = transformColor(Color { r: sr, g: sg, b: sb, a: sa }, draw.ct);
                    let idx = py * (width as usize) + px;
                    if let Some(layer) = collecting {
                        if color.a > self.maskStack[layer].pixels[idx] {
                            self.maskStack[layer].pixels[idx] = color.a;
                        }
                        continue;
                    }
                    let clipped = self.maskStack.iter().any(|layer| !layer.collecting && layer.pixels[idx] == 0);
                    if clipped {
                        continue;
                    }
                    let off = idx * 4;
                    let sa = f64::from(color.a) / 255.0;
                    let inv = 1.0 - sa;
                    self.frame[off] = blendChannel(color.r, self.frame[off], sa, inv);
                    self.frame[off + 1] = blendChannel(color.g, self.frame[off + 1], sa, inv);
                    self.frame[off + 2] = blendChannel(color.b, self.frame[off + 2], sa, inv);
                    self.frame[off + 3] = blendChannel(255u8, self.frame[off + 3], sa, inv);
                }
            }
        }
    }
}

impl RenderBackend for SwBackend {
    fn viewport_dimensions(&self) -> ViewportDimensions {
        self.dimensions
    }
    fn set_viewport_dimensions(&mut self, dimensions: ViewportDimensions) {
        self.dimensions = dimensions;
    }

    fn register_shape(
        &mut self,
        shape: DistilledShape,
        bitmap_source: &dyn BitmapSource,
    ) -> ShapeHandle {
        let mut tess = ShapeTessellator::new();
        let mesh = tess.tessellate_shape(shape, bitmap_source);
        self.nextId += 1;
        let handle = ShapeHandle(Arc::new(SwShapeMarker { id: self.nextId }));
        let addr = shapeId(&handle);
        for draw in mesh.draws.iter() {
            if let DrawType::Bitmap(bitmapDraw) = &draw.draw_type {
                if let Some(bitmapHandle) = bitmap_source.bitmap_handle(bitmapDraw.bitmap_id, self) {
                    self.bitmapById.insert((addr, bitmapDraw.bitmap_id), bitmapId(&bitmapHandle));
                    self.bitmapKeepAlive.push(bitmapHandle);
                }
            }
        }
        self.shapeMeshes.insert(addr, mesh);
        self.shapeKeepAlive.push(handle);
        ShapeHandle(Arc::new(SwShapeMarker { id: addr }))
    }

    fn render_offscreen(
        &mut self,
        _handle: BitmapHandle,
        _commands: CommandList,
        _quality: StageQuality,
        _bounds: PixelRegion,
    ) -> Option<Box<dyn SyncHandle>> {
        None
    }

    fn submit_frame(
        &mut self,
        clear: Color,
        commands: CommandList,
        _cache_entries: Vec<BitmapCacheEntry>,
    ) {
        // `render` is the only caller of this path (ticks never rasterize), so capturing
        // every submitted frame is as cheap as capturing one.
        let width = self.dimensions.width;
        let height = self.dimensions.height;
        self.frame = vec![0u8; (width * height) as usize * 4];
        for pixel in 0usize..(width * height) as usize {
            self.frame[pixel * 4] = clear.r;
            self.frame[pixel * 4 + 1] = clear.g;
            self.frame[pixel * 4 + 2] = clear.b;
            self.frame[pixel * 4 + 3] = 255u8;
        }
        self.maskStack = vec![];
        commands.execute(self);
        let bytes = encodeBmp(self.dimensions.width, self.dimensions.height, &self.frame);
        let _ = std::fs::write(self.capturePath.clone(), bytes);
    }

    fn create_empty_texture(
        &mut self,
        width: NonZeroU32,
        height: NonZeroU32,
    ) -> Result<BitmapHandle, Error> {
        self.nextId += 1;
        let handle = BitmapHandle(Arc::new(SwBitmapMarker { id: self.nextId }));
        let addr = bitmapId(&handle);
        self.bitmapPixels.insert(addr, (width.get(), height.get(), vec![0u8; (width.get() * height.get()) as usize * 4]));
        self.bitmapKeepAlive.push(handle);
        Ok(BitmapHandle(Arc::new(SwBitmapMarker { id: addr })))
    }

    fn register_bitmap(&mut self, bitmap: Bitmap<'_>) -> Result<BitmapHandle, Error> {
        let converted = bitmap.to_rgba();
        self.nextId += 1;
        let handle = BitmapHandle(Arc::new(SwBitmapMarker { id: self.nextId }));
        let addr = bitmapId(&handle);
        self.bitmapPixels.insert(addr, (converted.width(), converted.height(), converted.data().to_vec()));
        self.bitmapKeepAlive.push(handle);
        Ok(BitmapHandle(Arc::new(SwBitmapMarker { id: addr })))
    }

    fn update_texture(
        &mut self,
        handle: &BitmapHandle,
        bitmap: Bitmap<'_>,
        region: PixelRegion,
    ) -> Result<(), Error> {
        let converted = bitmap.to_rgba();
        let addr = bitmapId(handle);
        if let Some(entry) = self.bitmapPixels.get_mut(&addr) {
            let dw = entry.0;
            let dh = entry.1;
            let dest = &mut entry.2;
            let src = converted.data();
            let bw = converted.width();
            let rows = (region.y_max - region.y_min).min(converted.height());
            let cols = (region.x_max - region.x_min).min(bw);
            for row in 0..rows {
                let dy = region.y_min + row;
                if dy >= dh {
                    break;
                }
                for col in 0..cols {
                    let dx = region.x_min + col;
                    if dx >= dw {
                        break;
                    }
                    let srcOff = ((row * bw + col) as usize) * 4;
                    let dstOff = ((dy * dw + dx) as usize) * 4;
                    dest[dstOff] = src[srcOff];
                    dest[dstOff + 1] = src[srcOff + 1];
                    dest[dstOff + 2] = src[srcOff + 2];
                    dest[dstOff + 3] = src[srcOff + 3];
                }
            }
        }
        Ok(())
    }

    fn create_context3d(
        &mut self,
        _profile: Context3DProfile,
    ) -> Result<Box<dyn Context3D>, Error> {
        Err(Error::Unimplemented("createContext3D".into()))
    }

    fn debug_info(&self) -> Cow<'static, str> {
        Cow::Borrowed("Renderer: SwVirtualSurface")
    }

    fn name(&self) -> &'static str {
        ""
    }

    fn set_quality(&mut self, _quality: StageQuality) {}

    fn compile_pixelbender_shader(
        &mut self,
        _shader: PixelBenderShader,
    ) -> Result<PixelBenderShaderHandle, Error> {
        Err(Error::Unimplemented("Pixel bender shader compilation".into()))
    }

    fn run_pixelbender_shader(
        &mut self,
        _handle: PixelBenderShaderHandle,
        _arguments: &[PixelBenderShaderArgument],
        _target: &PixelBenderTarget,
    ) -> Result<PixelBenderOutput, Error> {
        Err(Error::Unimplemented("Pixel bender shader".into()))
    }

    fn resolve_sync_handle(
        &mut self,
        _handle: Box<dyn SyncHandle>,
        _with_rgba: RgbaBufRead,
    ) -> Result<(), Error> {
        Err(Error::Unimplemented("Sync handle resolution".into()))
    }
}

/// Little-endian 4 bytes of a u32, for the BMP header.
fn le32(value: u32) -> Vec<u8> {
    vec![
        (value & 0xff) as u8,
        ((value >> 8) & 0xff) as u8,
        ((value >> 16) & 0xff) as u8,
        ((value >> 24) & 0xff) as u8,
    ]
}

/// Uncompressed 24-bit BMP (bottom-up rows, padded to 4 bytes) of the RGBA frame buffer.
fn encodeBmp(width: u32, height: u32, rgba: &Vec<u8>) -> Vec<u8> {
    let rowBytes = width * 3;
    let stride = (rowBytes + 3) / 4 * 4;
    let mut out: Vec<u8> = vec![];
    out.push(0x42u8);
    out.push(0x4du8);
    out.extend(le32(54 + stride * height));
    out.extend(le32(0));
    out.extend(le32(54));
    out.extend(le32(40));
    out.extend(le32(width));
    out.extend(le32(height));
    out.extend(le32(0));
    out.extend(le32(24));
    out.extend(le32(0));
    out.extend(le32(0));
    out.extend(le32(0));
    out.extend(le32(0));
    out.extend(le32(0));
    for y in 0..height {
        let row = height - 1 - y;
        for x in 0..width {
            let off = ((row * width + x) as usize) * 4;
            out.push(rgba[off + 2]);
            out.push(rgba[off + 1]);
            out.push(rgba[off]);
        }
        for _ in rowBytes..stride {
            out.push(0u8);
        }
    }
    out
}

impl CommandHandler for SwBackend {
    fn render_bitmap(
        &mut self,
        bitmap: BitmapHandle,
        transform: Transform,
        _smoothing: bool,
        pixel_snapping: PixelSnapping,
        region: PixelRegion,
    ) {
        let addr = bitmapId(&bitmap);
        let entry = self.bitmapPixels.get(&addr);
        let (bw, bh, pixels) = entry.map(|(w, h, p)| (*w, *h, p.clone())).unwrap_or((0u32, 0u32, vec![0u8; 0]));
        if bw == 0 || bh == 0 {
            return;
        }
        let mut matrix = transform.matrix;
        pixel_snapping.apply(&mut matrix);
        let rw = region.width();
        let rh = region.height();
        // The webgl backend draws a unit quad scaled by the region: dest = matrix * (q * region),
        // and the texture matrix maps the same unit quad onto the region's rectangle of pixels.
        let corners: Vec<(f64, f64, f64, f64)> = vec![
            (0.0, 0.0),
            (1.0, 0.0),
            (1.0, 1.0),
            (0.0, 1.0),
        ].iter().map(|(qx, qy)| {
            let x = f64::from(matrix.a) * f64::from(rw) * qx + f64::from(matrix.c) * f64::from(rh) * qy + matrix.tx.to_pixels();
            let y = f64::from(matrix.b) * f64::from(rw) * qx + f64::from(matrix.d) * f64::from(rh) * qy + matrix.ty.to_pixels();
            let u = f64::from(rw) / f64::from(bw) * qx + f64::from(region.x_min) / f64::from(bw);
            let v = f64::from(rh) / f64::from(bh) * qy + f64::from(region.y_min) / f64::from(bh);
            (x, y, u, v)
        }).collect();
        for tri in [(0usize, 1usize, 2usize), (0usize, 2usize, 3usize)] {
            let draw = PreparedDraw {
                xy: vec![(corners[tri.0].0, corners[tri.0].1), (corners[tri.1].0, corners[tri.1].1), (corners[tri.2].0, corners[tri.2].1)],
                uv: vec![(corners[tri.0].2, corners[tri.0].3), (corners[tri.1].2, corners[tri.1].3), (corners[tri.2].2, corners[tri.2].3)],
                indices: vec![0u32, 1u32, 2u32],
                solid: Color { r: 0u8, g: 0u8, b: 0u8, a: 255u8 },
                ct: transform.color_transform,
                pixels: Some((bw, bh, pixels.clone())),
            };
            self.paintPrepared(draw);
        }
    }

    fn render_stage3d(&mut self, _bitmap: BitmapHandle, _transform: Transform) {}

    fn render_shape(&mut self, shape: ShapeHandle, transform: Transform) {
        let addr = shapeId(&shape);
        let prepared: Vec<PreparedDraw> = self.shapeMeshes.get(&addr).map(|mesh| {
            mesh.draws.iter().map(|draw| {
                let xy = draw.vertices.iter().map(|v| projectVertex(transform.matrix, v.x, v.y)).collect();
                let mut uv: Vec<(f64, f64)> = vec![];
                let mut pixels: Option<(u32, u32, Vec<u8>)> = None;
                let solid = match &draw.draw_type {
                    DrawType::Color => draw.vertices.get(0).map(|v| v.color).unwrap_or(Color { r: 0u8, g: 0u8, b: 0u8, a: 0u8 }),
                    DrawType::Gradient { gradient, .. } => mesh.gradients.get(*gradient).map(|g| gradientAverage(g)).unwrap_or(Color { r: 0u8, g: 0u8, b: 0u8, a: 0u8 }),
                    DrawType::Bitmap(bitmapDraw) => {
                        // The GL bitmap matrix maps the shape-local vertex (stage pixels) to
                        // texture coords; the shape transform then maps local to stage.
                        let m = bitmapDraw.matrix;
                        uv = draw.vertices.iter().map(|v| (
                            f64::from(m[0][0]) * f64::from(v.x) + f64::from(m[1][0]) * f64::from(v.y) + f64::from(m[2][0]),
                            f64::from(m[0][1]) * f64::from(v.x) + f64::from(m[1][1]) * f64::from(v.y) + f64::from(m[2][1]),
                        )).collect();
                        pixels = self.bitmapById.get(&(addr, bitmapDraw.bitmap_id)).map(|pixelsAddr| self.bitmapPixels.get(&pixelsAddr)).flatten().map(|(w, h, p)| (*w, *h, p.clone()));
                        Color { r: 255u8, g: 255u8, b: 255u8, a: 255u8 }
                    }
                };
                PreparedDraw { xy, uv, indices: draw.indices.clone(), solid, ct: transform.color_transform, pixels }
            }).collect()
        }).unwrap_or(vec![]);
        for draw in prepared {
            self.paintPrepared(draw);
        }
    }

    fn render_alpha_mask(&mut self, maskee_commands: CommandList, mask_commands: CommandList) {
        let width = self.dimensions.width;
        let height = self.dimensions.height;
        self.maskStack.push(MaskLayer { pixels: vec![0u8; (width * height) as usize], collecting: true });
        mask_commands.execute(self);
        if let Some(top) = self.maskStack.last_mut() {
            top.collecting = false;
        }
        maskee_commands.execute(self);
        self.maskStack.pop();
    }

    fn draw_rect(&mut self, color: Color, matrix: Matrix) {
        // Not emitted by this core, but drawn as the unit rect the webgl backend would use.
        let corners: Vec<(f64, f64)> = vec![
            (0.0, 0.0),
            (1.0, 0.0),
            (1.0, 1.0),
            (0.0, 1.0),
        ].iter().map(|(qx, qy)| (
            f64::from(matrix.a) * qx + f64::from(matrix.c) * qy + matrix.tx.to_pixels(),
            f64::from(matrix.b) * qx + f64::from(matrix.d) * qy + matrix.ty.to_pixels(),
        )).collect();
        for tri in [(0usize, 1usize, 2usize), (0usize, 2usize, 3usize)] {
            let draw = PreparedDraw {
                xy: vec![corners[tri.0], corners[tri.1], corners[tri.2]],
                uv: vec![(0.0, 0.0), (0.0, 0.0), (0.0, 0.0)],
                indices: vec![0u32, 1u32, 2u32],
                solid: color,
                ct: ColorTransform::IDENTITY,
                pixels: None,
            };
            self.paintPrepared(draw);
        }
    }

    fn draw_line(&mut self, _color: Color, _matrix: Matrix) {}

    fn draw_line_rect(&mut self, _color: Color, _matrix: Matrix) {}

    fn push_mask(&mut self) {
        let width = self.dimensions.width;
        let height = self.dimensions.height;
        self.maskStack.push(MaskLayer { pixels: vec![0u8; (width * height) as usize], collecting: true });
    }

    fn activate_mask(&mut self) {
        if let Some(top) = self.maskStack.last_mut() {
            top.collecting = false;
        }
    }

    fn deactivate_mask(&mut self) {
        if let Some(top) = self.maskStack.last_mut() {
            top.collecting = true;
        }
    }

    fn pop_mask(&mut self) {
        self.maskStack.pop();
    }

    fn blend(&mut self, commands: CommandList, _blend_mode: RenderBlendMode) {
        // The diagnostic surface composites everything source-over; blend modes are ignored.
        commands.execute(self);
    }
}

/// Stream one captured frame: the `@FRAME <bytecount>` marker line then the raw BMP bytes,
/// matching the native worker's binary-frame protocol (stdout is line-buffered, so the
/// marker line written with `println!` lands before the raw write).
fn emitFrame(path: &PathBuf) {
    if let Ok(bytes) = std::fs::read(path.clone()) {
        println!("@FRAME {}", bytes.len());
        let mut out = std::io::stdout().lock();
        let mut off = 0usize;
        while off < bytes.len() {
            let chunk = &bytes[off..bytes.len()];
            let n = out.write(chunk).unwrap_or(0usize);
            if n == 0 {
                break;
            }
            off += n;
        }
        let _ = out.flush();
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let root = args
        .next()
        .map(PathBuf::from)
        .ok_or("usage: avm1_debug_worker [run-root]")?;
    let scratch = PathBuf::from("debug-tmp/leo56");

    let worker = read_json(root.join(scratch.clone()).join("worker.json"));
    let swf_rel = worker.get("swf").unwrap_or(&Value::Null).as_str().unwrap_or("SWF GAMES/Old Swf Games(415x)/Adventure/leo56.swf");
    let movie = movie_from_path(root.join(swf_rel), None)?;
    // The parsed shape-style surface is static: the tag stream never changes after load, so
    // scan it once and append the same scalars to every `debug-state` reply.
    let shapeScalars: Vec<(String, f64)> = shape_scalars(movie.data(), movie.version());
    // The virtual surface rasterizes into this file; `render` replies stream its bytes to the
    // probe after the frame JSON and the `@FRAME <bytecount>` marker.
    let framePath = root.join(scratch.clone()).join("ruffle-frame.bmp");
    let player = PlayerBuilder::new()
        .with_movie(movie)
        .with_autoplay(true)
        .with_allow_networking(NetworkingAccessMode::None)
        .with_renderer(SwBackend::new(ViewportDimensions { width: 550u32, height: 400u32, scale_factor: 1.0 }, framePath.clone()))
        .build();
    let mut player = player.lock().map_err(|_| "player lock poisoned")?;
    // Match the renderer's viewport to the movie size so the grab is the whole stage.
    let stageWidth = player.movie_width();
    let stageHeight = player.movie_height();
    player.set_viewport_dimensions(ViewportDimensions { width: stageWidth, height: stageHeight, scale_factor: 1.0 });
    // Autoplay only sets the run state: a real player displays frame 1 at load, while an
    // unprimed headless worker runs frame 1 on the FIRST tick, trailing every playhead by
    // one frame against the native worker's warmed first frame. Run frame 1 once here —
    // exactly one frame duration, so the frame accumulator stays aligned afterwards.
    let frame_rate = player.frame_rate();
    if frame_rate > 0.0 {
        player.tick(FloatDuration::from_secs(1.0 / frame_rate));
    }
    println!("READY");

    // The probe script drives commands on stdin; every reply is one JSON line on stdout.
    for line in stdin().lock().lines() {
        let Ok(text) = line else { break };
        if text.trim().is_empty() {
            continue;
        }

        let parsed = serde_json::from_str::<Value>(&text);
        if let Err(error) = parsed {
            println!("{}", json!({"type":"error", "message":error.to_string()}));
            continue;
        }

        let command = parsed.unwrap();
        let name = command["command"].as_str().unwrap_or("");
        if name == "quit" {
            println!("{}", json!({"type":"bye"}));
            break;
        }

        if name == "negotiate" {
            println!("{}", json!({"type":"negotiated", "frames":"png-binary"}));
            // `negotiate` warms one frame, and its bytes come first, matching the native worker.
            player.render();
            println!("{}", json!({"type":"frame", "tick":player.current_frame()}));
            emitFrame(&framePath);
            continue;
        }

        if name == "tick" {
            let seconds = command["seconds"].as_f64().unwrap_or(0.0);
            // `from_secs` truncates a fractional tick (the fixture sweep's dt=0.034) to
            // zero, freezing every playhead; carry the sub-second remainder as millis so
            // one sweep tick advances exactly one frame at the fixture's frame rate.
            player.tick(FloatDuration::from_millis(seconds * 1000.0));
            println!("{}", json!({"type":"advanced", "tick":player.current_frame(), "paused":!player.is_playing()}));
            continue;
        }

        if name == "render" {
            // The virtual surface rasterized the stage into `framePath`; stream it back.
            player.render();
            println!("{}", json!({"type":"frame", "tick":player.current_frame()}));
            emitFrame(&framePath);
            continue;
        }

        if name == "debug-state" || name == "state" {
            // The clip scan runs inside the arena update, so the closure returns the scan.
            let mut scalars = player.mutate_with_update_context(|context| {
                let mut found: Vec<(String, f64)> = vec![];
                let root = context.stage.root_clip();
                if let Some(stage) = root {
                    let rootPath = String::from("_root");
                    emit_clips(stage, &rootPath, &rootPath, 0usize, &mut found, true);
                }

                // The accumulator is the closure's value; a trailing `;` here would answer null.
                found
            });

            for pair in shapeScalars.clone() {
                scalars.push(pair);
            }

            scalars.push(("avm1.player.frame_rate".to_string(), frame_rate));
            println!("{}", json!({"type":"debug-state", "tick":player.current_frame(), "scalars":scalars}));
            continue;
        }

        if name == "trace" {
            let what = command["what"].as_str().unwrap_or("");
            let on = command["on"].as_bool().unwrap_or(true);
            if what == "opcodes" || what == "avm1" {
                if on {
                    logger::avm1_opcodes_enable();
                } else {
                    logger::avm1_opcodes_disable();
                }
            } else if what == "display" {
                if on {
                    logger::display_place_enable();
                } else {
                    // This checkout only opened the display-place gate, so an off step is
                    // recorded instead of enforced; the probe's log stays comparable.
                    eprintln!("[ruffle.route] display gate has no off verb in this checkout");
                }
            }

            println!("{}", json!({"type":"traced", "what":what, "on":on}));
            continue;
        }

        if name == "input" {
            let event = command["event"].as_str().unwrap_or("");
            let x = command["x"].as_f64().unwrap_or(0.0);
            let y = command["y"].as_f64().unwrap_or(0.0);
            let pressed = command["pressed"].as_bool().unwrap_or(false);
            if event == "mousemove" {
                player.handle_event(PlayerEvent::MouseMove { x, y });
                continue;
            }

            if event == "mouse" {
                if pressed {
                    player.handle_event(PlayerEvent::MouseDown { x, y, button: MouseButton::Left, index: None });
                } else {
                    player.handle_event(PlayerEvent::MouseUp { x, y, button: MouseButton::Left });
                }

                // Adobe runs a button transition's actions after the state change.
                player.tick(FloatDuration::from_secs(0.0));
                println!("{}", json!({"type":"input-accepted"}));
                continue;
            }

            if event.starts_with("key:") {
                let (descriptor, text) = probe_key_descriptor(&event[4..]);
                if pressed {
                    player.handle_event(PlayerEvent::KeyDown { key: descriptor });
                } else {
                    player.handle_event(PlayerEvent::KeyUp { key: descriptor });
                }

                // A printable host key also produces text input, which is how the
                // reference derives the case-sensitive ASCII `keyPress` code
                // (`ButtonKeyCode::from_input_event`, core/src/events.rs:822).
                if let Some(codepoint) = text {
                    player.handle_event(PlayerEvent::TextInput { codepoint });
                }

                // Adobe runs a keyPress handler's action list after the state change.
                player.tick(FloatDuration::from_secs(0.0));
                println!("{}", json!({"type":"input-accepted"}));
                continue;
            }

            println!("{}", json!({"type":"error", "message":"unsupported input event"}));
            continue;
        }

        println!("{}", json!({"type":"error", "message":"unknown command"}));
    }

    Ok(())
}

