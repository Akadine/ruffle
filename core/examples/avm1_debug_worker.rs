//! Headless AVM1 debug worker for this instrumented checkout.
//!
//! It speaks the same JSON-line command protocol the native debug worker speaks
//! (`src/worker.cpp` in NativeSwfRunner), so ONE probe script drives either engine through
//! `debug-tmp/PythonTools/probe_runner.py`. Run it from the NativeSwfRunner repo root:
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
//! * `routeSlot` (slot 1–6) and `saveRoute` -> a portable probe route checkpoint in the
//!   selected slot. `--routeFile` reloads that route by replaying its command prefix;
//!   this is separate from runtime state serialization and does not modify Ruffle Desktop.
//! * `stateSlot`, `saveState`, `restore`, and startup `--stateFile` -> combined AVM1/AVM2
//!   Player archives. Phase 1 snapshots at a paused frame boundary; playback resumes before
//!   JSON encoding and disk I/O. Replies remain `partial: true` until unsupported runtime roots
//!   and target-ordinal clip fallbacks are eliminated.
//! * `callFunction` (`name`, optional scalar `args`) -> invoke a root clip's own AVM1 callable
//!   property and return a scalar result; intended for cold-restore probes.
//! * `cloneNativeCallable` (`source`, `name`, `property`, scalar `value`) -> construct a distinct
//!   runtime AVM1 function object with a known native executable and attach it to the root.
//!   Intended to verify canonical rebinding, not a shared NativeSwfRunner protocol command.
//! * `removeDisplayChild` (`target`, `child`) -> remove a named display edge for cold-restore
//!   reconciliation probes; not a shared NativeSwfRunner protocol command.
//! * `swapDisplayChildren` (`target`, `firstIndex`, `secondIndex`) -> reorder render-list siblings
//!   without changing their depths, for saved-path reconciliation probes only.
//! * `getDisplayChildren` (`target`) -> inspect debug-only names, depths, and pending-removal bits.
//! * `setOwnProperty`/`getOwnProperty` (`target`, `property`, scalar `value` for set) -> mutate
//!   or inspect an AVM1 display wrapper's own property by dotted instance path; intended for
//!   checkpoint probes, not the shared NativeSwfRunner worker protocol.
//!
//! Trace lines still honour the checkout's env gates (`RUFFLE_TRACE_AVM1`, `RUFFLE_TRACE_DISPLAY`),
//! so a run sets the env for the lines it wants and the `trace` steps for when to open the gate.
// Diagnostic worker identifiers intentionally mirror the native worker's camelCase protocol
// fields; keep them verbatim rather than renaming the keys the probes poll.
#![allow(non_snake_case)]

use ruffle_core::BoundsMode;
use ruffle_core::avm1::{Activation, ActivationIdentifier, NativeObject, Value as Avm1Value};
use ruffle_core::backend::navigator::{NullExecutor, NullNavigatorBackend};
use ruffle_core::config::NetworkingAccessMode;
use ruffle_core::events::{KeyDescriptor, KeyLocation, LogicalKey, NamedKey, PhysicalKey};
use ruffle_core::events::{MouseButton, PlayerEvent};
use ruffle_core::focus_tracker::{DisplayObject, TDisplayObject, TDisplayObjectContainer};
use ruffle_core::limits::ExecutionLimit;
use ruffle_core::logger;
use ruffle_core::player_state::PlayerStateArchive;
use ruffle_core::string::AvmString;
use ruffle_core::tag_utils::movie_from_path;
use ruffle_core::{FloatDuration, PlayerBuilder};
use ruffle_render::backend::ViewportDimensions;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::env;
use std::fs::{create_dir_all, read_to_string, write};
use std::io::{BufRead, Write, stdin};
use std::path::PathBuf;
use swf::read::Reader;
use swf::{FillStyle, Gradient as SwGradient, GradientInterpolation, GradientSpread, Shape, Tag};

// The faithful software surface is a separate module (`core/examples/swBackendRenderer.rs`),
// not a region of this file: the renderer is large and carries the rendering contract, while
// this file keeps the worker's JSON-line protocol.
mod swBackendRenderer;
use swBackendRenderer::SwBackend;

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
        // Numpad aliases: `map_to_key_code_logical` (core/src/input.rs) answers
        // Named(End/Home/PageUp/PageDown/Arrow*) with the navigation codes
        // regardless of KeyLocation, so the readable spelling of the numpad is
        // the nav key it draws. A single digit stays a typed character
        // (`key:1` is 49, not num1), and `num5` has no code of its own.
        "NUM1" => named(NamedKey::End),
        "NUM2" => named(NamedKey::ArrowDown),
        "NUM3" => named(NamedKey::PageDown),
        "NUM4" => named(NamedKey::ArrowLeft),
        "NUM6" => named(NamedKey::ArrowRight),
        "NUM7" => named(NamedKey::Home),
        "NUM8" => named(NamedKey::ArrowUp),
        "NUM9" => named(NamedKey::PageUp),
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
        _ if code >= 32 && code <= 0x7e => character_key_descriptor(char::from_u32(code).unwrap()),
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
    found.push((
        format!("{}.fillCount", prefix),
        shape.styles.fill_styles.len() as f64,
    ));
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
            FillStyle::FocalGradient {
                gradient: inner,
                focal_point: _,
            } => {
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
                found.push((
                    format!("{}.smoothed", fill),
                    if *is_smoothed { 1.0 } else { 0.0 },
                ));
                found.push((
                    format!("{}.repeating", fill),
                    if *is_repeating { 1.0 } else { 0.0 },
                ));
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
            found.push((
                format!("{}.spread", fill),
                match inner.spread {
                    GradientSpread::Pad => 0,
                    GradientSpread::Reflect => 1,
                    GradientSpread::Repeat => 2,
                } as f64,
            ));
            found.push((
                format!("{}.interpolation", fill),
                match inner.interpolation {
                    GradientInterpolation::Rgb => 0,
                    GradientInterpolation::LinearRgb => 1,
                } as f64,
            ));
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
            ("alphaAdd", ct.a_add as f64),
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
            // The loader state a loading check polls: bytes-frames parsed so far vs the
            // header frame count (core/src/display_object.rs frames_loaded, movie_clip.rs
            // header_frames). Without these a probe cannot tell _levelN apart from an
            // unloaded placeholder.
            fields.insert(2, ("framesLoaded", f64::from(clip.frames_loaded())));
            fields.insert(3, ("totalFrames", f64::from(clip.header_frames())));
            fields.insert(4, ("frameEntries", clip.avm1_frame_entries() as f64));
            // Diagnostic predicate: `playing()` at THIS clip's execution-list pass, before the
            // frame's actions (SetTarget/GotoFrame/Play) could re-arm it. NSR publishes the same
            // key, so a duel probe compares the entry gate directly instead of inferring it from
            // the final `playing` value (rabbitkiller's mask level answers `frameEntries` 8 against
            // NSR's 90 with a final `playing` 0 on both).
            fields.insert(
                5,
                (
                    "clipPlayingAtExecPass",
                    if clip.avm1_playing_at_exec_pass() {
                        1.0
                    } else {
                        0.0
                    },
                ),
            );
            // Diagnostic only: the LAST `Action::WaitForFrame` (0x8a) this clip answered, with its inputs,
            // so a duel probe compares the reference's decision instead of guessing whether the guarded
            // block ran. The reference compares `frames_loaded() >= min(exprIndex, header_frames())` and
            // discards `num_actions_to_skip` actions from the SAME stream when that is false
            // (`core/src/avm1/activation.rs:2376-2399`); `exprIndex` is the raw u16 operand, so it is 1-based
            // (`swf/src/avm1/read.rs:396-401`). `waitRan` staying 0 while the block executed means the target
            // was not a movie clip, the reference's `unwrap_or(true)` path.
            let wf = clip.avm1_wait_decision();
            fields.insert(6, ("waitRan", if wf.0 { 1.0 } else { 0.0 }));
            fields.insert(7, ("waitSatisfied", if wf.1 { 1.0 } else { 0.0 }));
            fields.insert(8, ("waitFrameArg", f64::from(wf.2)));
            fields.insert(9, ("waitFramesLoaded", f64::from(wf.3)));
            fields.insert(10, ("waitHeaderFrames", f64::from(wf.4)));
            fields.insert(11, ("waitSkipped", f64::from(wf.5)));
        }
        // The placement surface: `childCount` counts the children on the container's render
        // list and `childAt0`...`childAt15` carry each one's character id in render order. A
        // probe needs this to separate a placement that never folded into a loaded level's
        // display list from one that is placed while its bounds stamp lags: the level's forward
        // goto lands on a frame with no own placements, and the fixture answers
        // `avm1.clip._level3.width` 290 (BOTH the frame-1 and the frame-5 square) while our
        // engine answered 40 with `avm1.clip._level3.childCount` 1 and `childAt0` 1
        // (NativeSwfRunner/debug-tmp/duel-audit/level-stop/duel-c28.probe.txt).
        if let Some(container) = node.as_container() {
            let mut childCount = 0;
            let mut childIds: Vec<f64> = vec![];
            let mut childDepths: Vec<f64> = vec![];
            for child in container.iter_render_list() {
                if childIds.len() < 16 {
                    childIds.push(f64::from(child.id()));
                    childDepths.push(f64::from(child.depth()));
                }
                childCount += 1;
            }
            scalars.push((
                format!("avm1.clip.{}.{}", uniquePath, "childCount"),
                f64::from(childCount),
            ));
            for (index, value) in childIds.iter().enumerate() {
                scalars.push((format!("avm1.clip.{}.childAt{}", uniquePath, index), *value));
            }
            for (index, value) in childDepths.iter().enumerate() {
                scalars.push((
                    format!("avm1.clip.{}.childDepthAt{}", uniquePath, index),
                    *value,
                ));
            }
            if collapsed {
                scalars.push((
                    format!("avm1.clip.{}.{}", path, "childCount"),
                    f64::from(childCount),
                ));
                for (index, value) in childIds.iter().enumerate() {
                    scalars.push((format!("avm1.clip.{}.childAt{}", path, index), *value));
                }
                for (index, value) in childDepths.iter().enumerate() {
                    scalars.push((format!("avm1.clip.{}.childDepthAt{}", path, index), *value));
                }
            }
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
            let name = child
                .name()
                .map(|unit| unit.to_string())
                .unwrap_or(String::from(""));
            let childCollapsed = !name.is_empty() && !seenNames.contains(&name);
            if !name.is_empty() {
                seenNames.push(name.clone());
            }
            let child_path = if name.is_empty() {
                path.to_string()
            } else {
                format!("{}.{}", path, name)
            };
            // The widened segment: a named placement carries its name plus the placement
            // depth (unique among siblings), a nameless one carries only `@depth`, so it
            // never shares a key with the parent its path collapses onto.
            let childSegment = if name.is_empty() {
                format!("@{}", child.depth())
            } else {
                format!("{}#{}", name, child.depth())
            };
            let childUnique = format!("{}.{}", uniquePath, childSegment);
            emit_clips(
                child,
                &child_path,
                &childUnique,
                depth + 1,
                scalars,
                childCollapsed,
            );
        }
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

fn swbackendViewport(width: u32, height: u32, scaleFactor: f64) -> ViewportDimensions {
    ViewportDimensions {
        width: (f64::from(width) * scaleFactor).round().max(1.0) as u32,
        height: (f64::from(height) * scaleFactor).round().max(1.0) as u32,
        scale_factor: scaleFactor,
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    // Absolute config path: the optional second argument names worker.json explicitly, so
    // the scratch files (config + frame bitmap) always sit next to the one config every
    // probe and sweep tool reads, instead of floating on the worker's own cwd. Without the
    // argument the config still resolves absolutely as <run-root>/debug-tmp/json/.
    let root = args
        .next()
        .map(PathBuf::from)
        .ok_or("usage: avm1_debug_worker [run-root] [absolute-worker.json]")?;
    let workerPath = args
        .next()
        .map(PathBuf::from)
        .unwrap_or(root.join("debug-tmp/json/worker.json"));
    let mut routeFilePath: Option<PathBuf> = None;
    let mut routeDirectory = root.join("debug-tmp/route-checkpoints/ruffle");
    let mut stateFilePath: Option<PathBuf> = None;
    let mut stateDirectory = root.join("debug-tmp/state-checkpoints/ruffle");
    while let Some(option) = args.next() {
        if option == "--routeFile" {
            routeFilePath = Some(PathBuf::from(
                args.next().ok_or("--routeFile requires a path")?,
            ));
        } else if option == "--routeDir" {
            routeDirectory = PathBuf::from(args.next().ok_or("--routeDir requires a path")?);
        } else if option == "--stateFile" {
            stateFilePath = Some(PathBuf::from(
                args.next().ok_or("--stateFile requires a path")?,
            ));
        } else if option == "--stateDir" {
            stateDirectory = PathBuf::from(args.next().ok_or("--stateDir requires a path")?);
        } else {
            return Err(format!("unknown worker option: {}", option.to_string_lossy()).into());
        }
    }
    let scratch = std::path::Path::parent(workerPath.as_path())
        .unwrap_or(workerPath.as_path())
        .to_path_buf(); // dir of the config

    let worker = read_json(workerPath);
    let swf_rel = worker
        .get("swf")
        .unwrap_or(&Value::Null)
        .as_str()
        .unwrap_or("SWF GAMES/Old Swf Games(415x)/Adventure/leo56.swf");
    let moviePath = root.join(swf_rel);
    let movieBytes = std::fs::read(&moviePath)?;
    let swfSha256 = Sha256::digest(&movieBytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let checkpoint = if let Some(path) = &routeFilePath {
        let path = if path.is_absolute() {
            path.clone()
        } else {
            root.join(path)
        };
        if std::fs::metadata(&path)?.len() > 20 * 1024 * 1024 {
            return Err("probe route is too large".into());
        }
        let text = read_to_string(&path)?;
        let value: Value = serde_json::from_str(&text)?;
        if value["format"] != "NativeSwfRunner.probe-route"
            || value["version"].as_i64() != Some(1)
            || value["swf"].as_str() != Some(swf_rel)
            || value["swfSha256"].as_str() != Some(swfSha256.as_str())
            || !value["commands"].is_array()
            || value["commands"].as_array().unwrap().len() > 1_000_000
        {
            return Err("invalid or mismatched probe route".into());
        }
        Some(value)
    } else {
        None
    };
    // Relative GetURL level loads need a navigator with a base path: the default
    // NullNavigatorBackend has an empty relative_base_path, so a bare "level2.swf" fails
    // Url::parse and the loader errors (core/src/loader.rs:698 resolve_url -> load_error_swf).
    // Mirror the scanner (scanner/src/execute.rs:26): base at the movie's own directory,
    // keeping local loads confined to the asset root like the native runner. The executor
    // must outlive the player because tick()/update_timers never poll the spawned-future
    // pool (core/src/player.rs), so the command loop drives executor.run() after each step.
    let mut executor = NullExecutor::new();
    let movieDir = std::path::Path::parent(moviePath.as_path())
        .unwrap_or(moviePath.as_path())
        .to_path_buf();
    let movie = movie_from_path(moviePath, None)?;
    // The parsed shape-style surface is static: the tag stream never changes after load, so
    // scan it once and append the same scalars to every `debug-state` reply.
    let shapeScalars: Vec<(String, f64)> = shape_scalars(movie.data(), movie.version());
    // The virtual surface rasterizes into this file; `render` replies stream its bytes to the
    // probe after the frame JSON and the `@FRAME <bytecount>` marker.
    let framePath = scratch.join("ruffle-frame.bmp");
    // Match the desktop renderer's physical-pixel viewport so Low quality keeps
    // its one-sample edges without collapsing subpixel glyph details into a
    // logical-pixel capture. Override this for a different desktop scale.
    let swBackendScaleFactor = env::var("RUFFLE_SWBACKEND_SCALE_FACTOR")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(2.25);
    let initialViewport = swbackendViewport(550, 400, swBackendScaleFactor);
    let playerArc = PlayerBuilder::new()
        .with_movie(movie)
        .with_autoplay(true)
        .with_viewport_dimensions(
            initialViewport.width,
            initialViewport.height,
            initialViewport.scale_factor,
        )
        .with_navigator(NullNavigatorBackend::with_base_path(&movieDir, &executor).unwrap())
        .with_allow_networking(NetworkingAccessMode::None)
        .with_renderer(SwBackend::new(initialViewport, framePath.clone()))
        .build();
    let mut player = playerArc.lock().map_err(|_| "player lock poisoned")?;
    // Match the renderer's viewport to the movie size so the grab is the whole stage.
    let stageWidth = player.movie_width();
    let stageHeight = player.movie_height();
    player.set_viewport_dimensions(swbackendViewport(
        stageWidth,
        stageHeight,
        swBackendScaleFactor,
    ));
    if stateFilePath.is_some() && checkpoint.is_some() {
        return Err("--stateFile and --routeFile cannot be combined".into());
    }
    // Autoplay only sets the run state: a real player displays frame 1 at load, while an
    // unprimed headless worker runs frame 1 on the FIRST tick, trailing every playhead by
    // one frame against the native worker's warmed first frame. Run frame 1 once here —
    // exactly one frame duration, so the frame accumulator stays aligned afterwards.
    let frame_rate = player.frame_rate();
    if stateFilePath.is_none() && frame_rate > 0.0 {
        player.tick(FloatDuration::from_secs(1.0 / frame_rate));
        drop(player);
        // Loader futures take the Player lock; the worker must not hold it while
        // the executor drives them, so release, drive, and re-acquire around the run.
        executor.run();
        player = playerArc.lock().map_err(|_| "player lock poisoned")?;
    }
    if let Some(path) = &stateFilePath {
        let mut preload_passes = 0;
        loop {
            if player.preload(&mut ExecutionLimit::none()) {
                break;
            }
            preload_passes += 1;
            if preload_passes > 4096 {
                return Err("player state restore could not finish SWF preloading".into());
            }
            drop(player);
            executor.run();
            player = playerArc.lock().map_err(|_| "player lock poisoned")?;
        }
        let path = if path.is_absolute() {
            path.clone()
        } else {
            root.join(path)
        };
        if std::fs::metadata(&path)?.len() > 20 * 1024 * 1024 {
            return Err("player state archive is too large".into());
        }
        let text = read_to_string(path)?;
        let archive = PlayerStateArchive::from_json(text.as_bytes())?;
        player.set_is_playing(false);
        player.restore_runtime_archive(&archive, &swfSha256)?;
        player.render();
        // State files are taken at a paused frame boundary. The worker's CLI checkpoint
        // protocol resumes playback at that cursor after the graph and derived view are ready.
        player.set_is_playing(true);
    }
    let mut routeHistory: Vec<Value> = checkpoint
        .as_ref()
        .and_then(|state| state["commands"].as_array().cloned())
        .unwrap_or_default();
    let mut routeElapsedMs = checkpoint
        .as_ref()
        .and_then(|state| state["wallClockMs"].as_f64())
        .unwrap_or(0.0);
    let mut selectedRouteSlot = checkpoint
        .as_ref()
        .and_then(|state| state["slot"].as_i64())
        .filter(|slot| (1..=6).contains(slot))
        .unwrap_or(1);
    let mut selectedStateSlot = 1i64;
    if let Some(state) = &checkpoint {
        for command in &routeHistory {
            let name = command["command"].as_str().unwrap_or("");
            if name == "frame" {
                let rate = player.frame_rate();
                if rate > 0.0 && player.is_playing() {
                    let (accumulator_ms, _time_offset, _max_frames) =
                        player.frame_scheduler_state();
                    let step_ms = (1000.0 / rate - accumulator_ms).max(0.0);
                    player.tick(FloatDuration::from_millis(step_ms));
                    drop(player);
                    executor.run();
                    player = playerArc.lock().map_err(|_| "player lock poisoned")?;
                }
            } else if name == "tick" {
                let seconds = command["seconds"].as_f64().unwrap_or(0.0);
                player.tick(FloatDuration::from_millis(seconds * 1000.0));
                drop(player);
                executor.run();
                player = playerArc.lock().map_err(|_| "player lock poisoned")?;
            } else if name == "input" {
                let event = command["event"].as_str().unwrap_or("");
                let x = command["x"].as_f64().unwrap_or(0.0) * swBackendScaleFactor;
                let y = command["y"].as_f64().unwrap_or(0.0) * swBackendScaleFactor;
                let pressed = command["pressed"].as_bool().unwrap_or(false);
                let runs_actions = if event == "mousemove" {
                    player.handle_event(PlayerEvent::MouseMove { x, y });
                    false
                } else if event == "mouse" {
                    if pressed {
                        player.handle_event(PlayerEvent::MouseDown {
                            x,
                            y,
                            button: MouseButton::Left,
                            index: None,
                        });
                    } else {
                        player.handle_event(PlayerEvent::MouseUp {
                            x,
                            y,
                            button: MouseButton::Left,
                        });
                    }
                    true
                } else if event.starts_with("key:") {
                    let (descriptor, text) = probe_key_descriptor(&event[4..]);
                    if pressed {
                        player.handle_event(PlayerEvent::KeyDown { key: descriptor });
                    } else {
                        player.handle_event(PlayerEvent::KeyUp { key: descriptor });
                    }
                    if command["textinput"].as_bool().unwrap_or(text.is_some()) {
                        if let Some(codepoint) = text {
                            player.handle_event(PlayerEvent::TextInput { codepoint });
                        }
                    }
                    true
                } else {
                    return Err(format!("unsupported checkpoint input event: {event}").into());
                };
                if runs_actions {
                    player.tick(FloatDuration::from_secs(0.0));
                    drop(player);
                    executor.run();
                    player = playerArc.lock().map_err(|_| "player lock poisoned")?;
                }
            } else {
                return Err(format!("unsupported checkpoint command: {name}").into());
            }
        }
        let playheadFrame = state["playheadFrame"]["ruffle"]
            .as_str()
            .or_else(|| state["playheadFrame"].as_str());
        let simulationFrameSequence = state["simulationFrameSequence"]["ruffle"]
            .as_str()
            .or_else(|| state["simulationFrameSequence"].as_str());
        if playheadFrame.and_then(|value| value.parse::<u16>().ok())
            != player.current_frame().or(Some(0))
            || simulationFrameSequence.and_then(|value| value.parse::<u64>().ok())
                != Some(player.frames_advanced_total().saturating_sub(1))
        {
            return Err("probe checkpoint replay did not reach its recorded frame".into());
        }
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

        if name == "routeSlot" {
            let slot = command["slot"].as_i64().unwrap_or(0);
            if !(1..=6).contains(&slot) {
                println!(
                    "{}",
                    json!({"type":"error", "message":"route slot must be between 1 and 6"})
                );
            } else {
                selectedRouteSlot = slot;
                println!("{}", json!({"type":"route-slot", "slot":selectedRouteSlot}));
            }
            continue;
        }

        if name == "saveRoute" {
            let movie_name = PathBuf::from(swf_rel)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("movie.swf")
                .to_owned();
            let mut path = command["path"]
                .as_str()
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    routeDirectory.join(format!("{movie_name}.{selectedRouteSlot}.route.json"))
                });
            if !path.is_absolute() {
                path = root.join(path);
            }
            if let Some(parent) = path.parent() {
                create_dir_all(parent)?;
            }
            let payload = if let Some(text) = command["checkpointJson"].as_str() {
                let route: Value = serde_json::from_str(text)?;
                if route["format"] != "NativeSwfRunner.probe-route"
                    || route["version"].as_i64() != Some(1)
                    || route["swf"].as_str() != Some(swf_rel)
                    || route["swfSha256"].as_str() != Some(swfSha256.as_str())
                {
                    println!(
                        "{}",
                        json!({"type":"error", "message":"invalid portable probe route"})
                    );
                    continue;
                }
                text.to_string()
            } else {
                serde_json::to_string(&json!({
                    "format":"NativeSwfRunner.probe-route",
                    "version":1,
                    "swf":swf_rel,
                    "swfSha256":swfSha256,
                    "slot":selectedRouteSlot,
                    "frame":player.frames_advanced_total().saturating_sub(1).to_string(),
                    "playheadFrame":player.current_frame().unwrap_or(0).to_string(),
                    "simulationFrameSequence":player.frames_advanced_total().saturating_sub(1).to_string(),
                    "wallClockMs":routeElapsedMs,
                    "commands":routeHistory.clone(),
                }))? + "\n"
            };
            if payload.len() > 20 * 1024 * 1024 {
                println!(
                    "{}",
                    json!({"type":"error", "message":"probe route is too large"})
                );
                continue;
            }
            write(&path, payload.as_bytes())?;
            println!(
                "{}",
                json!({
                    "type":"route-saved",
                    "path":path.to_string_lossy(),
                    "slot":selectedRouteSlot,
                    "tick":player.current_frame(),
                    "simulationFrameSequence":player.frames_advanced_total().saturating_sub(1),
                    "wallClockMs":routeElapsedMs,
                })
            );
            continue;
        }

        if name == "stateSlot" {
            let slot = command["slot"].as_i64().unwrap_or(0);
            if !(1..=6).contains(&slot) {
                println!(
                    "{}",
                    json!({"type":"error", "message":"state slot must be between 1 and 6"})
                );
            } else {
                selectedStateSlot = slot;
                println!("{}", json!({"type":"state-slot", "slot":selectedStateSlot}));
            }
            continue;
        }

        if name == "saveState" {
            let movie_name = PathBuf::from(swf_rel)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("movie.swf")
                .to_owned();
            let mut path = command["path"]
                .as_str()
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    stateDirectory.join(format!("{movie_name}.{selectedStateSlot}.sav"))
                });
            if !path.is_absolute() {
                path = root.join(path);
            }
            if let Some(parent) = path.parent() {
                if let Err(error) = create_dir_all(parent) {
                    println!("{}", json!({"type":"error", "message":error.to_string()}));
                    continue;
                }
            }
            let previously_playing = player.is_playing();
            player.set_is_playing(false);
            // Phase 1: freeze the GC graph into an owned archive at the frame
            // boundary. Resume before JSON encoding or disk I/O (phase 2).
            let archive = player.snapshot_runtime_archive(&swfSha256);
            player.set_is_playing(previously_playing);
            let archive = match archive {
                Ok(archive) => archive,
                Err(error) => {
                    println!("{}", json!({"type":"error", "message":error.to_string()}));
                    continue;
                }
            };
            let payload = match archive.to_json() {
                Ok(payload) if payload.len() <= 20 * 1024 * 1024 => payload,
                Ok(_) => {
                    println!(
                        "{}",
                        json!({"type":"error", "message":"player state archive is too large"})
                    );
                    continue;
                }
                Err(error) => {
                    println!("{}", json!({"type":"error", "message":error.to_string()}));
                    continue;
                }
            };
            if let Err(error) = write(&path, &payload) {
                println!("{}", json!({"type":"error", "message":error.to_string()}));
                continue;
            }
            println!(
                "{}",
                json!({
                    "type":"state-saved",
                    "path":path.to_string_lossy(),
                    "slot":selectedStateSlot,
                    "tick":player.current_frame(),
                    "partial":true,
                })
            );
            continue;
        }

        if name == "restore" {
            let Some(path) = command["path"].as_str().map(PathBuf::from) else {
                println!(
                    "{}",
                    json!({"type":"error", "message":"restore requires a path"})
                );
                continue;
            };
            let path = if path.is_absolute() {
                path
            } else {
                root.join(path)
            };
            let text = match read_to_string(&path) {
                Ok(text) => text,
                Err(error) => {
                    println!("{}", json!({"type":"error", "message":error.to_string()}));
                    continue;
                }
            };
            if text.len() > 20 * 1024 * 1024 {
                println!(
                    "{}",
                    json!({"type":"error", "message":"player state archive is too large"})
                );
                continue;
            }
            let archive = match PlayerStateArchive::from_json(text.as_bytes()) {
                Ok(archive) => archive,
                Err(error) => {
                    println!("{}", json!({"type":"error", "message":error.to_string()}));
                    continue;
                }
            };
            let previously_playing = player.is_playing();
            player.set_is_playing(false);
            if let Err(error) = player.restore_runtime_archive(&archive, &swfSha256) {
                player.set_is_playing(previously_playing);
                println!("{}", json!({"type":"error", "message":error.to_string()}));
                continue;
            }
            player.render();
            println!(
                "{}",
                json!({"type":"restored", "tick":player.current_frame(), "partial":true})
            );
            println!(
                "{}",
                json!({"type":"frame", "tick":player.current_frame(), "simulationFrameSequence":player.frames_advanced_total().saturating_sub(1)})
            );
            emitFrame(&framePath);
            continue;
        }

        if name == "frame" || name == "tick" || name == "input" {
            routeHistory.push(command.clone());
            if name == "frame" && player.frame_rate() > 0.0 {
                routeElapsedMs += 1000.0 / player.frame_rate();
            } else if name == "tick" {
                routeElapsedMs += command["seconds"].as_f64().unwrap_or(0.0).max(0.0) * 1000.0;
            }
        }

        if name == "negotiate" {
            println!("{}", json!({"type":"negotiated", "frames":"png-binary"}));
            // `negotiate` warms one frame, and its bytes come first, matching the native worker.
            player.render();
            println!(
                "{}",
                json!({"type":"frame", "tick":player.current_frame(), "simulationFrameSequence":player.frames_advanced_total().saturating_sub(1)})
            );
            emitFrame(&framePath);
            continue;
        }

        if name == "tick" {
            let seconds = command["seconds"].as_f64().unwrap_or(0.0);
            // `from_secs` truncates a fractional tick (the fixture sweep's dt=0.034) to
            // zero, freezing every playhead; carry the sub-second remainder as millis so
            // one sweep tick advances exactly one frame at the fixture's frame rate.
            player.tick(FloatDuration::from_millis(seconds * 1000.0));
            drop(player);
            // Loader futures take the Player lock; the worker must not hold it while
            // the executor drives them, so release, drive, and re-acquire around the run.
            executor.run();
            player = playerArc.lock().map_err(|_| "player lock poisoned")?;
            println!(
                "{}",
                json!({"type":"advanced", "tick":player.current_frame(), "paused":!player.is_playing(), "simulationFrameSequence":player.frames_advanced_total().saturating_sub(1)})
            );
            continue;
        }

        if name == "frame" {
            // Advance by exactly the remainder of one movie frame. This uses Ruffle's
            // normal scheduler and preserves Play/Stop state changes made by the frame.
            let frame_rate = player.frame_rate();
            if frame_rate > 0.0 && player.is_playing() {
                let (accumulator_ms, _time_offset, _max_frames) = player.frame_scheduler_state();
                let frame_duration_ms = 1000.0 / frame_rate;
                let step_ms = (frame_duration_ms - accumulator_ms).max(0.0);
                player.tick(FloatDuration::from_millis(step_ms));
                drop(player);
                // Loader futures take the Player lock; release, drive, and re-acquire
                // around the run, matching the normal `tick` path.
                executor.run();
                player = playerArc.lock().map_err(|_| "player lock poisoned")?;
            }
            println!(
                "{}",
                json!({"type":"advanced", "tick":player.current_frame(), "paused":!player.is_playing(), "simulationFrameSequence":player.frames_advanced_total().saturating_sub(1)})
            );
            continue;
        }

        if name == "render" {
            // The virtual surface rasterized the stage into `framePath`; stream it back.
            player.render();
            println!(
                "{}",
                json!({"type":"frame", "tick":player.current_frame(), "simulationFrameSequence":player.frames_advanced_total().saturating_sub(1)})
            );
            emitFrame(&framePath);
            continue;
        }

        if name == "callFunction" {
            let functionName = command["name"].as_str().unwrap_or("").to_owned();
            let args_json = command["args"].as_array().cloned().unwrap_or_default();
            let result = player.mutate_with_update_context(|context| {
                let Some(root) = context.stage.root_clip() else {
                    return Err("movie has no root clip".to_owned());
                };
                let Some(object) = root.object1() else {
                    return Err("root clip has no AVM1 object".to_owned());
                };
                let property_name = AvmString::new_utf8(context.gc_context, &functionName);
                let function = object
                    .get_own_stored_property(property_name)
                    .ok_or_else(|| "named AVM1 property is missing".to_owned())?;
                let Avm1Value::Object(function) = function else {
                    return Err("named AVM1 property is not callable".to_owned());
                };
                let mut activation = Activation::from_nothing(
                    context,
                    ActivationIdentifier::root("debug-worker callFunction"),
                    root,
                );
                let args = args_json
                    .iter()
                    .map(|value| match value {
                        Value::Null => Ok(Avm1Value::Null),
                        Value::Bool(value) => Ok(Avm1Value::Bool(*value)),
                        Value::Number(value) => value
                            .as_f64()
                            .map(Avm1Value::Number)
                            .ok_or_else(|| "invalid numeric function argument".to_owned()),
                        Value::String(value) => Ok(Avm1Value::String(AvmString::new_utf8(
                            activation.gc(),
                            value,
                        ))),
                        _ => Err("function arguments must be scalar JSON values".to_owned()),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let result = function
                    .call(property_name, &mut activation, object.into(), &args)
                    .map_err(|error| format!("{error:?}"))?;
                Ok(match result {
                    Avm1Value::Undefined => json!({"kind":"undefined"}),
                    Avm1Value::Null => json!({"kind":"null"}),
                    Avm1Value::Bool(value) => json!({"kind":"boolean", "value":value}),
                    Avm1Value::Number(value) => json!({"kind":"number", "value":value}),
                    Avm1Value::String(value) => {
                        json!({"kind":"string", "value":value.to_utf8_lossy().into_owned()})
                    }
                    Avm1Value::Object(_) => json!({"kind":"object"}),
                    Avm1Value::MovieClip(_) => json!({"kind":"movieClip"}),
                })
            });
            match result {
                Ok(value) => println!(
                    "{}",
                    json!({"type":"function-result", "name":functionName, "result":value})
                ),
                Err(error) => println!("{}", json!({"type":"error", "message":error})),
            }
            continue;
        }

        if name == "cloneNativeCallable" {
            let sourcePath = command["source"].as_str().unwrap_or("").to_owned();
            let propertyName = command["property"].as_str().unwrap_or("").to_owned();
            let targetName = command["name"].as_str().unwrap_or("").to_owned();
            let result = player.mutate_with_update_context(|context| {
                let Some(root) = context.stage.root_clip() else {
                    return Err("movie has no root clip".to_owned());
                };
                let Some(root_object) = root.object1() else {
                    return Err("root clip has no AVM1 object".to_owned());
                };
                let mut activation = Activation::from_nothing(
                    context,
                    ActivationIdentifier::root("debug-worker cloneNativeCallable"),
                    root,
                );
                let mut source = activation.global_object();
                for segment in sourcePath.split('.').filter(|segment| !segment.is_empty()) {
                    let segment = AvmString::new_utf8(activation.gc(), segment);
                    let value = source
                        .get(segment, &mut activation)
                        .map_err(|error| format!("{error:?}"))?;
                    let Avm1Value::Object(next) = value else {
                        return Err("native callable source path is not an object".to_owned());
                    };
                    source = next;
                }
                let NativeObject::Function(function) = source.native() else {
                    return Err("source object is not an AVM1 function".to_owned());
                };
                let clone = (*function).build(activation.strings(), None, None);
                let property = AvmString::new_utf8(activation.gc(), &propertyName);
                let value = match &command["value"] {
                    Value::Null => Avm1Value::Null,
                    Value::Bool(value) => Avm1Value::Bool(*value),
                    Value::Number(value) => Avm1Value::Number(
                        value
                            .as_f64()
                            .ok_or_else(|| "invalid numeric property value".to_owned())?,
                    ),
                    Value::String(value) => {
                        Avm1Value::String(AvmString::new_utf8(activation.gc(), value))
                    }
                    _ => return Err("property values must be scalar JSON values".to_owned()),
                };
                clone
                    .set(property, value, &mut activation)
                    .map_err(|error| format!("{error:?}"))?;
                let target = AvmString::new_utf8(activation.gc(), &targetName);
                root_object
                    .set(target, clone, &mut activation)
                    .map_err(|error| format!("{error:?}"))?;
                Ok(json!({"kind":"cloned"}))
            });
            match result {
                Ok(value) => println!(
                    "{}",
                    json!({"type":"native-callable-result", "name":targetName,
                          "result":value})
                ),
                Err(error) => println!("{}", json!({"type":"error", "message":error})),
            }
            continue;
        }

        if name == "removeDisplayChild" {
            let targetPath = command["target"].as_str().unwrap_or("_root").to_owned();
            let childName = command["child"].as_str().unwrap_or("").to_owned();
            let result = player.mutate_with_update_context(|context| {
                let Some(root) = context.stage.root_clip() else {
                    return Err("movie has no root clip".to_owned());
                };
                let mut target = root;
                let remainder = targetPath
                    .strip_prefix("_root")
                    .unwrap_or(&targetPath)
                    .strip_prefix('.')
                    .unwrap_or_else(|| targetPath.strip_prefix("_root").unwrap_or(&targetPath));
                for segment in remainder.split('.').filter(|segment| !segment.is_empty()) {
                    let segment = AvmString::new_utf8(context.gc_context, segment);
                    let Some(child) = target
                        .as_container()
                        .and_then(|container| container.child_by_name(segment.as_wstr(), false))
                    else {
                        return Err(format!("display path segment {segment:?} was not found"));
                    };
                    target = child;
                }
                let Some(mut container) = target.as_container() else {
                    return Err("display target is not a container".to_owned());
                };
                let child_name = AvmString::new_utf8(context.gc_context, &childName);
                let Some(child) = container.child_by_name(child_name.as_wstr(), false) else {
                    return Err(format!("display child {childName:?} was not found"));
                };
                container.remove_child(context, child);
                Ok(json!({"kind":"removed"}))
            });
            match result {
                Ok(value) => println!(
                    "{}",
                    json!({"type":"display-child-result", "target":targetPath,
                          "child":childName, "result":value})
                ),
                Err(error) => println!("{}", json!({"type":"error", "message":error})),
            }
            continue;
        }

        if name == "swapDisplayChildren" {
            let targetPath = command["target"].as_str().unwrap_or("_root").to_owned();
            let firstIndex = command["firstIndex"].as_u64().unwrap_or(u64::MAX) as usize;
            let secondIndex = command["secondIndex"].as_u64().unwrap_or(u64::MAX) as usize;
            let result = player.mutate_with_update_context(|context| {
                let Some(root) = context.stage.root_clip() else {
                    return Err("movie has no root clip".to_owned());
                };
                let mut target = root;
                let remainder = targetPath
                    .strip_prefix("_root")
                    .unwrap_or(&targetPath)
                    .strip_prefix('.')
                    .unwrap_or_else(|| targetPath.strip_prefix("_root").unwrap_or(&targetPath));
                for segment in remainder.split('.').filter(|segment| !segment.is_empty()) {
                    let name = AvmString::new_utf8(context.gc_context, segment);
                    let Some(child) = target
                        .as_container()
                        .and_then(|container| container.child_by_name(name.as_wstr(), false))
                    else {
                        return Err(format!("display path segment {segment:?} was not found"));
                    };
                    target = child;
                }
                let Some(mut container) = target.as_container() else {
                    return Err("display target is not a container".to_owned());
                };
                let count = container.iter_render_list().count();
                if firstIndex >= count || secondIndex >= count {
                    return Err(format!(
                        "render-list index is out of bounds (count {count})"
                    ));
                }
                container.swap_at_index(context, firstIndex, secondIndex);
                Ok(json!({"kind":"swapped", "count":count}))
            });
            match result {
                Ok(value) => println!(
                    "{}",
                    json!({"type":"display-order-result", "target":targetPath,
                          "firstIndex":firstIndex, "secondIndex":secondIndex, "result":value})
                ),
                Err(error) => println!("{}", json!({"type":"error", "message":error})),
            }
            continue;
        }

        if name == "getDisplayChildren" {
            let targetPath = command["target"].as_str().unwrap_or("_root").to_owned();
            let result = player.mutate_with_update_context(|context| {
                let Some(root) = context.stage.root_clip() else {
                    return Err("movie has no root clip".to_owned());
                };
                let mut target = root;
                let remainder = targetPath
                    .strip_prefix("_root")
                    .unwrap_or(&targetPath)
                    .strip_prefix('.')
                    .unwrap_or_else(|| targetPath.strip_prefix("_root").unwrap_or(&targetPath));
                for segment in remainder.split('.').filter(|segment| !segment.is_empty()) {
                    let name = AvmString::new_utf8(context.gc_context, segment);
                    let Some(child) = target
                        .as_container()
                        .and_then(|container| container.child_by_name(name.as_wstr(), false))
                    else {
                        return Err(format!("display path segment {segment:?} was not found"));
                    };
                    target = child;
                }
                let Some(container) = target.as_container() else {
                    return Err("display target is not a container".to_owned());
                };
                Ok(container
                    .iter_render_list()
                    .map(|child| {
                        json!({
                            "characterId": child.id(),
                            "depth": child.depth(),
                            "name": child.name().map(|name| name.to_string()),
                            "pendingRemoval": child.avm1_pending_removal(),
                        })
                    })
                    .collect::<Vec<_>>())
            });
            match result {
                Ok(children) => println!(
                    "{}",
                    json!({"type":"display-children-result", "target":targetPath,
                          "children":children})
                ),
                Err(error) => println!("{}", json!({"type":"error", "message":error})),
            }
            continue;
        }

        if name == "setOwnProperty" || name == "getOwnProperty" {
            let targetPath = command["target"].as_str().unwrap_or("_root").to_owned();
            let propertyName = command["property"].as_str().unwrap_or("").to_owned();
            let result = player.mutate_with_update_context(|context| {
                let Some(root) = context.stage.root_clip() else {
                    return Err("movie has no root clip".to_owned());
                };
                let mut activation = Activation::from_nothing(
                    context,
                    ActivationIdentifier::root("debug-worker property probe"),
                    root,
                );
                let remainder = targetPath
                    .strip_prefix("_root")
                    .unwrap_or(&targetPath)
                    .strip_prefix('.')
                    .unwrap_or_else(|| targetPath.strip_prefix("_root").unwrap_or(&targetPath));
                let mut target = root;
                for segment in remainder.split('.').filter(|segment| !segment.is_empty()) {
                    let child_name = AvmString::new_utf8(activation.gc(), segment);
                    let Some(child) = target
                        .as_container()
                        .and_then(|container| container.child_by_name(child_name.as_wstr(), false))
                    else {
                        return Err(format!("display path segment {segment:?} was not found"));
                    };
                    target = child;
                }
                let Some(object) = target.object1() else {
                    return Err("target display object has no AVM1 wrapper".to_owned());
                };
                let property = AvmString::new_utf8(activation.gc(), &propertyName);
                if name == "getOwnProperty" {
                    return Ok(match object.get_own_stored_property(property) {
                        Some(Avm1Value::Undefined) => json!({"kind":"undefined"}),
                        Some(Avm1Value::Null) => json!({"kind":"null"}),
                        Some(Avm1Value::Bool(value)) => {
                            json!({"kind":"boolean", "value":value})
                        }
                        Some(Avm1Value::Number(value)) => {
                            json!({"kind":"number", "value":value})
                        }
                        Some(Avm1Value::String(value)) => json!({
                            "kind":"string",
                            "value":value.to_utf8_lossy().into_owned()
                        }),
                        Some(Avm1Value::Object(_)) => json!({"kind":"object"}),
                        Some(Avm1Value::MovieClip(_)) => json!({"kind":"movieClip"}),
                        None => json!({"kind":"missing"}),
                    });
                }
                let value = match &command["value"] {
                    Value::Null => Avm1Value::Null,
                    Value::Bool(value) => Avm1Value::Bool(*value),
                    Value::Number(value) => Avm1Value::Number(
                        value
                            .as_f64()
                            .ok_or_else(|| "invalid numeric property value".to_owned())?,
                    ),
                    Value::String(value) => {
                        Avm1Value::String(AvmString::new_utf8(activation.gc(), value))
                    }
                    _ => return Err("property values must be scalar JSON values".to_owned()),
                };
                object
                    .set(property, value, &mut activation)
                    .map_err(|error| format!("{error:?}"))?;
                Ok(json!({"kind":"set"}))
            });
            match result {
                Ok(value) => println!(
                    "{}",
                    json!({"type":"property-result", "target":targetPath,
                          "property":propertyName, "result":value})
                ),
                Err(error) => println!("{}", json!({"type":"error", "message":error})),
            }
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
                // External _levelN movies are stage siblings of _level0 (activation.rs
                // get_or_create_level attaches each level clip to the stage container at
                // its ID as depth), and root_clip() answers only depth 0. Enumerate the
                // other depths so a probe can poll a level's playhead and loader scalars;
                // 1024 is the reference's own level-ID clamp, so the scan is bounded.
                for levelDepth in 1..=1024 {
                    if let Some(level) = context.stage.child_by_depth(levelDepth) {
                        let levelPath = format!("_level{}", levelDepth);
                        emit_clips(level, &levelPath, &levelPath, 0usize, &mut found, true);
                    }
                }

                // NSR also publishes the root's and global's stored AVM1 variables. Use the
                // shared scalar surface so a probe key can poll a game variable on either
                // engine; clip/display fields stay under `avm1.clip.*` only.
                found.extend(ruffle_core::debug_scalars::avm1_scalars(context));
                found.push((
                    "avm1.player.quality_samples".to_string(),
                    f64::from(context.stage.quality().sample_count()),
                ));
                let (rngDrawCount, rngSeed, rngState) = context.rng.debug_state();
                found.push(("avm1.player.rng_seed".to_string(), rngSeed as f64));
                found.push((
                    "avm1.player.rng_draw_count".to_string(),
                    rngDrawCount as f64,
                ));
                if rngDrawCount > 0 {
                    found.push(("avm1.player.rng_state".to_string(), rngState as f64));
                }

                // The accumulator is the closure's value; a trailing `;` here would answer null.
                found
            });

            for pair in shapeScalars.clone() {
                scalars.push(pair);
            }

            scalars.push(("avm1.player.frame_rate".to_string(), frame_rate));
            scalars.push((
                "avm1.player.frames_advanced_total".to_string(),
                player.frames_advanced_total().saturating_sub(1) as f64,
            ));
            let (accumulator_ms, time_offset_ms, max_frames_per_tick) =
                player.frame_scheduler_state();
            scalars.push((
                "avm1.player.frame_accumulator_ms".to_string(),
                accumulator_ms,
            ));
            scalars.push((
                "avm1.player.time_offset_ms".to_string(),
                time_offset_ms as f64,
            ));
            scalars.push((
                "avm1.player.max_frames_per_tick".to_string(),
                max_frames_per_tick as f64,
            ));
            println!(
                "{}",
                json!({"type":"debug-state", "tick":player.current_frame(), "scalars":scalars})
            );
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
            let x = command["x"].as_f64().unwrap_or(0.0) * swBackendScaleFactor;
            let y = command["y"].as_f64().unwrap_or(0.0) * swBackendScaleFactor;
            let pressed = command["pressed"].as_bool().unwrap_or(false);
            if event == "mousemove" {
                player.handle_event(PlayerEvent::MouseMove { x, y });
                continue;
            }

            if event == "mouse" {
                if pressed {
                    player.handle_event(PlayerEvent::MouseDown {
                        x,
                        y,
                        button: MouseButton::Left,
                        index: None,
                    });
                } else {
                    player.handle_event(PlayerEvent::MouseUp {
                        x,
                        y,
                        button: MouseButton::Left,
                    });
                }

                // Adobe runs a button transition's actions after the state change.
                player.tick(FloatDuration::from_secs(0.0));
                drop(player);
                // Loader futures take the Player lock; the worker must not hold it while
                // the executor drives them, so release, drive, and re-acquire around the run.
                executor.run();
                player = playerArc.lock().map_err(|_| "player lock poisoned")?;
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
                if command["textinput"].as_bool().unwrap_or(text.is_some()) {
                    if let Some(codepoint) = text {
                        player.handle_event(PlayerEvent::TextInput { codepoint });
                    }
                }

                // Adobe runs a keyPress handler's action list after the state change.
                player.tick(FloatDuration::from_secs(0.0));
                drop(player);
                // Loader futures take the Player lock; the worker must not hold it while
                // the executor drives them, so release, drive, and re-acquire around the run.
                executor.run();
                player = playerArc.lock().map_err(|_| "player lock poisoned")?;
                println!("{}", json!({"type":"input-accepted"}));
                continue;
            }

            println!(
                "{}",
                json!({"type":"error", "message":"unsupported input event"})
            );
            continue;
        }

        println!("{}", json!({"type":"error", "message":"unknown command"}));
    }

    Ok(())
}
