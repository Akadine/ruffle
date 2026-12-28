use crate::custom_event::{DebugWorkerRequest, RuffleEvent};
use ruffle_core::events::{
    KeyDescriptor, KeyLocation, LogicalKey, MouseButton, NamedKey, PhysicalKey, PlayerEvent,
};
use serde_json::{Value, json};
use std::io::{self, BufRead};
use winit::event_loop::EventLoopProxy;

fn key_descriptor(name: &str) -> Option<KeyDescriptor> {
    let named = match name.to_ascii_lowercase().as_str() {
        "left" | "arrowleft" => Some((PhysicalKey::ArrowLeft, NamedKey::ArrowLeft)),
        "right" | "arrowright" => Some((PhysicalKey::ArrowRight, NamedKey::ArrowRight)),
        "up" | "arrowup" => Some((PhysicalKey::ArrowUp, NamedKey::ArrowUp)),
        "down" | "arrowdown" => Some((PhysicalKey::ArrowDown, NamedKey::ArrowDown)),
        "enter" | "return" => Some((PhysicalKey::Enter, NamedKey::Enter)),
        "escape" | "esc" => Some((PhysicalKey::Escape, NamedKey::Escape)),
        "space" => {
            return Some(KeyDescriptor {
                physical_key: PhysicalKey::Space,
                logical_key: LogicalKey::Character(' '),
                key_location: KeyLocation::Standard,
            });
        }
        _ => None,
    };
    if let Some((physical_key, logical_key)) = named {
        return Some(KeyDescriptor {
            physical_key,
            logical_key: LogicalKey::Named(logical_key),
            key_location: KeyLocation::Standard,
        });
    }
    let mut chars = name.chars();
    let ch = chars.next()?;
    if chars.next().is_some() || !ch.is_ascii_alphabetic() {
        return None;
    }
    let physical_key = match ch.to_ascii_uppercase() {
        'A' => PhysicalKey::KeyA,
        'B' => PhysicalKey::KeyB,
        'C' => PhysicalKey::KeyC,
        'D' => PhysicalKey::KeyD,
        'E' => PhysicalKey::KeyE,
        'F' => PhysicalKey::KeyF,
        'G' => PhysicalKey::KeyG,
        'H' => PhysicalKey::KeyH,
        'I' => PhysicalKey::KeyI,
        'J' => PhysicalKey::KeyJ,
        'K' => PhysicalKey::KeyK,
        'L' => PhysicalKey::KeyL,
        'M' => PhysicalKey::KeyM,
        'N' => PhysicalKey::KeyN,
        'O' => PhysicalKey::KeyO,
        'P' => PhysicalKey::KeyP,
        'Q' => PhysicalKey::KeyQ,
        'R' => PhysicalKey::KeyR,
        'S' => PhysicalKey::KeyS,
        'T' => PhysicalKey::KeyT,
        'U' => PhysicalKey::KeyU,
        'V' => PhysicalKey::KeyV,
        'W' => PhysicalKey::KeyW,
        'X' => PhysicalKey::KeyX,
        'Y' => PhysicalKey::KeyY,
        'Z' => PhysicalKey::KeyZ,
        _ => return None,
    };
    Some(KeyDescriptor {
        physical_key,
        logical_key: LogicalKey::Character(ch.to_ascii_lowercase()),
        key_location: KeyLocation::Standard,
    })
}

fn parse_request(command: &Value) -> Result<Option<DebugWorkerRequest>, String> {
    let name = command["command"].as_str().unwrap_or_default();
    let id = command.get("id").cloned().unwrap_or(Value::Null);
    match name {
        "negotiate" => {
            println!(
                "{}",
                json!({"type":"negotiated", "id":id, "frames":"metadata-only"})
            );
            Ok(None)
        }
        "debug-state" | "state" => Ok(Some(DebugWorkerRequest::State { id })),
        "focus" => Ok(Some(DebugWorkerRequest::Focus {
            id,
            focused: command["focused"].as_bool().unwrap_or(true),
        })),
        "quit" => Ok(Some(DebugWorkerRequest::Quit { id })),
        "input" => {
            let event = command["event"].as_str().unwrap_or_default();
            let x = command["x"].as_f64().unwrap_or(0.0);
            let y = command["y"].as_f64().unwrap_or(0.0);
            let pressed = command["pressed"].as_bool().unwrap_or(false);
            let player_event = match event {
                "mousemove" => PlayerEvent::MouseMove { x, y },
                "mouse" => {
                    if pressed {
                        PlayerEvent::MouseDown {
                            x,
                            y,
                            button: MouseButton::Left,
                            index: None,
                        }
                    } else {
                        PlayerEvent::MouseUp {
                            x,
                            y,
                            button: MouseButton::Left,
                        }
                    }
                }
                "keyDown" | "keyUp" | "keydown" | "keyup" => {
                    let key = key_descriptor(command["key"].as_str().unwrap_or_default())
                        .ok_or_else(|| "unsupported debug key".to_owned())?;
                    if event.eq_ignore_ascii_case("keydown") {
                        PlayerEvent::KeyDown { key }
                    } else {
                        PlayerEvent::KeyUp { key }
                    }
                }
                _ if event.starts_with("key:") => {
                    let key = key_descriptor(&event[4..])
                        .ok_or_else(|| "unsupported debug key".to_owned())?;
                    if pressed {
                        PlayerEvent::KeyDown { key }
                    } else {
                        PlayerEvent::KeyUp { key }
                    }
                }
                _ => return Err(format!("unsupported input event: {event}")),
            };
            let native_resolution_coordinates = command["space"].as_str() != Some("stage");
            Ok(Some(DebugWorkerRequest::Input {
                id,
                event: player_event,
                native_resolution_coordinates,
            }))
        }
        _ => Err(format!("unknown command: {name}")),
    }
}

pub fn spawn(proxy: EventLoopProxy<RuffleEvent>) {
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let parsed = serde_json::from_str::<Value>(&line)
                .map_err(|_| "invalid command JSON".to_owned())
                .and_then(|value| parse_request(&value));
            match parsed {
                Ok(Some(request)) => {
                    if proxy.send_event(RuffleEvent::DebugWorker(request)).is_err() {
                        break;
                    }
                }
                Ok(None) => {}
                Err(message) => println!("{}", json!({"type":"error", "message":message})),
            }
        }
    });
}
