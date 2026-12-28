//! Headless AVM1 route runner for this instrumented checkout.
//!
//! It reads the SAME worker.json / route.json pair that the native debug worker
//! reads, so one authored route replays on both engines. Run it from the NativeSwfRunner
//! repo root so the route data, the trace log and the swf path all resolve:
//!
//!   RUFFLE_TRACE_DISPLAY=1 \
//!   ../../RuffleTrace/target/debug/examples/avm1_route_runner .
//!
//! worker.json keys: "tag" (log tag), "route" (route json under debug-tmp/json),
//! "swf" (path under the run root). Route json keys: "points" (name -> [x, y]),
//! "waits" (name -> {"fallback_ticks": n}), "route" (list of steps).
//! Step kinds: {"tick": n} advances n frames; {"click": [x, y]} presses and
//! releases; {"solve": "NAME"} hovers, presses, releases at that named point with
//! the click cadence the worker probe uses, and flips the AVM1 opcode gate first
//! when the step carries "trace_start"; {"wait": "name"} uses the bounded
//! fallback_ticks (headless has no debug state to poll); {"show": "name"} only
//! logs a marker because a headless run renders nothing.
use ruffle_core::config::NetworkingAccessMode;
use ruffle_core::events::{MouseButton, PlayerEvent};
use ruffle_core::logger;
use ruffle_core::tag_utils::movie_from_path;
use ruffle_core::{FloatDuration, PlayerBuilder};
use serde_json::Value;
use std::env;
use std::fs::read_to_string;
use std::path::PathBuf;

/// Milliseconds of player time per route tick (0.1 s keeps waits frame-countable).
const TICK_MS: f64 = 100.0;

/// Load one JSON file, yielding an empty object when it is missing or malformed.
fn read_json(path: PathBuf) -> Value {
    if let Ok(text) = read_to_string(path) {
        if let Ok(value) = serde_json::from_str(&text) {
            return value;
        }
    }

    return Value::Null;
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let root = args
        .next()
        .map(PathBuf::from)
        .ok_or("usage: avm1_route_runner [run-root]")?;
    // Absolute config path (see avm1_debug_worker): the optional second argument names
    // worker.json explicitly; the route json lives next to it.
    let workerPath = args
        .next()
        .map(PathBuf::from)
        .unwrap_or(root.join("debug-tmp/json/worker.json"));
    let routeDir = std::path::Path::parent(workerPath.as_path())
        .unwrap_or(workerPath.as_path())
        .to_path_buf(); // dir of the config
    let worker = read_json(workerPath);
    let tag = worker
        .get("tag")
        .unwrap_or(&Value::Null)
        .as_str()
        .unwrap_or("run?");
    let routeRel = worker
        .get("route")
        .unwrap_or(&Value::Null)
        .as_str()
        .unwrap_or("route.json");
    let swfRel = worker
        .get("swf")
        .unwrap_or(&Value::Null)
        .as_str()
        .unwrap_or("SWF GAMES/Old Swf Games(415x)/Adventure/leo56.swf");
    eprintln!(
        "[ruffle.route] tag={} route={} swf={}",
        tag, routeRel, swfRel
    );

    let movie = movie_from_path(root.join(swfRel), None)?;
    let player = PlayerBuilder::new()
        .with_movie(movie)
        .with_autoplay(true)
        .with_allow_networking(NetworkingAccessMode::None)
        .build();
    let mut player = player.lock().map_err(|_| "player lock poisoned")?;

    let route = read_json(routeDir.join(routeRel));
    let points = route.get("points").unwrap_or(&Value::Null);
    let waits = route.get("waits").unwrap_or(&Value::Null);
    if let Some(steps) = route.get("route").unwrap_or(&Value::Null).as_array() {
        for step in steps {
            // {"tick": n}: advance n frames, then move to the next step.
            let frames = step
                .get("tick")
                .unwrap_or(&Value::Null)
                .as_f64()
                .unwrap_or(-1.0);
            if frames >= 0.0 {
                for _ in 0..(frames as usize) {
                    player.tick(FloatDuration::from_millis(TICK_MS));
                }

                continue;
            }

            // {"click": [x, y]}: a plain press/release pair at the given point.
            if let Some(pair) = step.get("click").unwrap_or(&Value::Null).as_array() {
                let x = pair[0].as_f64().unwrap_or(0.0);
                let y = pair[1].as_f64().unwrap_or(0.0);
                player.handle_event(PlayerEvent::MouseDown {
                    x,
                    y,
                    button: MouseButton::Left,
                    index: None,
                });
                player.handle_event(PlayerEvent::MouseUp {
                    x,
                    y,
                    button: MouseButton::Left,
                });
                continue;
            }

            // {"solve": "NAME"}: the probe's hover/press/release cadence, with the
            // opcode gate opened just before the completing mouse-up when asked.
            if let Some(name) = step.get("solve").unwrap_or(&Value::Null).as_str() {
                if let Some(pair) = points.get(name).unwrap_or(&Value::Null).as_array() {
                    let x = pair[0].as_f64().unwrap_or(0.0);
                    let y = pair[1].as_f64().unwrap_or(0.0);
                    if step
                        .get("trace_start")
                        .unwrap_or(&Value::Null)
                        .as_str()
                        .is_some()
                    {
                        logger::avm1_opcodes_enable();
                        logger::display_place_enable();
                        eprintln!(
                            "[ruffle.route] TRACE-MARKER {}",
                            step.get("trace_start")
                                .unwrap_or(&Value::Null)
                                .as_str()
                                .unwrap_or("")
                        );
                    }

                    player.handle_event(PlayerEvent::MouseMove { x, y });
                    for _ in 0..5 {
                        player.tick(FloatDuration::from_millis(TICK_MS));
                    }

                    player.handle_event(PlayerEvent::MouseDown {
                        x,
                        y,
                        button: MouseButton::Left,
                        index: None,
                    });
                    for _ in 0..10 {
                        player.tick(FloatDuration::from_millis(TICK_MS));
                    }

                    player.handle_event(PlayerEvent::MouseUp {
                        x,
                        y,
                        button: MouseButton::Left,
                    });
                    for _ in 0..5 {
                        player.tick(FloatDuration::from_millis(TICK_MS));
                    }
                } else {
                    eprintln!("[ruffle.route] point {} unknown", name);
                }

                continue;
            }

            // {"wait": "name"}: headless has no debug state, so take the bounded
            // fallback tick count the route author wrote for exactly this case.
            if let Some(name) = step.get("wait").unwrap_or(&Value::Null).as_str() {
                let fallback = waits
                    .get(name)
                    .unwrap_or(&Value::Null)
                    .get("fallback_ticks")
                    .unwrap_or(&Value::Null)
                    .as_f64()
                    .unwrap_or(60.0);
                for _ in 0..(fallback as usize) {
                    player.tick(FloatDuration::from_millis(TICK_MS));
                }

                continue;
            }

            if let Some(name) = step.get("show").unwrap_or(&Value::Null).as_str() {
                eprintln!("[ruffle.route] show-skipped {}", name);
            }
        }
    }

    eprintln!("[ruffle.route] route replayed for tag {}", tag);
    Ok(())
}
