use crate::events::{
    GamepadButton, ImeEvent, KeyCode, KeyDescriptor, KeyLocation, LogicalKey, MouseButton,
    MouseWheelDelta, NamedKey, PhysicalKey, PlayerEvent, TextControlCode,
};
use chrono::{DateTime, TimeDelta, Utc};
use enumset::EnumSet;
use std::collections::{HashMap, HashSet};

pub enum KeyCodeMappingType {
    // TODO Make this configurable, it's not
    //   yet possible to use this mapping type.
    Physical,
    Logical,
}

/// An event describing input in general.
///
/// It's usually a processed [`PlayerEvent`].
#[derive(Debug, Clone)]
pub enum InputEvent {
    KeyDown {
        key_code: KeyCode,
        key_char: Option<char>,
        key_location: KeyLocation,
    },
    KeyUp {
        key_code: KeyCode,
        key_char: Option<char>,
        key_location: KeyLocation,
    },
    MouseMove {
        x: f64,
        y: f64,
    },
    MouseUp {
        x: f64,
        y: f64,
        button: MouseButton,
    },
    MouseDown {
        x: f64,
        y: f64,
        button: MouseButton,
        index: usize,
    },
    MouseLeave,
    MouseWheel {
        delta: MouseWheelDelta,
    },
    TextInput {
        codepoint: char,
    },
    TextControl {
        code: TextControlCode,
    },
    Ime(ImeEvent),
}

struct ClickEventData {
    x: f64,
    y: f64,
    time: DateTime<Utc>,
    index: usize,
}

impl ClickEventData {
    fn distance_squared_to(&self, x: f64, y: f64) -> f64 {
        let dx = x - self.x;
        let dy = y - self.y;
        dx * dx + dy * dy
    }
}

pub struct InputManager {
    /// Tracks which physical keys are currently pressed, identified by (physical key, location).
    ///
    /// We use physical keys rather than logical keys because the logical key can change
    /// between key-down and key-up events. For example, if you press 'w', then press Shift,
    /// then release 'w', the key-up event will report 'W' (uppercase) even though 'w'
    /// (lowercase) was pressed. By tracking physical keys, we correctly match key-up
    /// events to their corresponding key-down events regardless of modifier state changes.
    keys_down_phys_loc: HashSet<(PhysicalKey, KeyLocation)>,

    keys_down: HashSet<KeyCode>,
    keys_toggled: HashSet<KeyCode>,
    last_key: KeyCode,
    last_char: Option<char>,
    last_click: Option<ClickEventData>,

    /// A map from gamepad buttons to key codes.
    gamepad_button_mapping: HashMap<GamepadButton, KeyCode>,

    key_code_mapping_type: KeyCodeMappingType,
}

/// Lossless checkpoint state for the input manager's future event behavior.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct InputManagerSnapshot {
    keys_down_phys_loc: Vec<(u8, u8)>,
    keys_down: Vec<u32>,
    keys_toggled: Vec<u32>,
    last_key: u32,
    last_char: Option<char>,
    last_click: Option<InputClickSnapshot>,
    gamepad_button_mapping: Vec<(u8, u32)>,
    key_code_mapping_type: u8,
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct InputClickSnapshot {
    x: f64,
    y: f64,
    timestamp_micros: i64,
    index: u64,
}

impl InputManagerSnapshot {
    pub(crate) fn is_valid(&self) -> bool {
        let physical_keys_valid = self.keys_down_phys_loc.iter().all(|(key, location)| {
            <PhysicalKey as num_traits::FromPrimitive>::from_u8(*key).is_some()
                && <KeyLocation as num_traits::FromPrimitive>::from_u8(*location).is_some()
        });
        let key_codes_valid = |values: &[u32]| {
            values
                .iter()
                .all(|value| KeyCode::from_snapshot_value(*value).is_some())
                && values.iter().copied().collect::<HashSet<_>>().len() == values.len()
        };
        let mut gamepad_buttons = HashSet::new();
        let gamepad_mapping_valid = self.gamepad_button_mapping.iter().all(|(button, key)| {
            <GamepadButton as num_traits::FromPrimitive>::from_u8(*button).is_some()
                && KeyCode::from_snapshot_value(*key).is_some()
                && gamepad_buttons.insert(*button)
        });
        physical_keys_valid
            && key_codes_valid(&self.keys_down)
            && key_codes_valid(&self.keys_toggled)
            && KeyCode::from_snapshot_value(self.last_key).is_some()
            && self.key_code_mapping_type <= 1
            && gamepad_mapping_valid
            && self.last_click.is_none_or(|click| {
                click.x.is_finite()
                    && click.y.is_finite()
                    && DateTime::<Utc>::from_timestamp_micros(click.timestamp_micros).is_some()
                    && usize::try_from(click.index).is_ok()
            })
            && self
                .keys_down_phys_loc
                .iter()
                .copied()
                .collect::<HashSet<_>>()
                .len()
                == self.keys_down_phys_loc.len()
    }

    fn configured_gamepad_mapping(manager: &InputManager) -> Vec<(u8, u32)> {
        let mut mapping = manager
            .gamepad_button_mapping
            .iter()
            .map(|(button, key)| (*button as u8, key.snapshot_value()))
            .collect::<Vec<_>>();
        mapping.sort_unstable();
        mapping
    }

    pub(crate) fn can_restore_into(&self, manager: &InputManager) -> bool {
        if !self.is_valid() {
            return false;
        }
        let mut archived_mapping = self.gamepad_button_mapping.clone();
        archived_mapping.sort_unstable();
        archived_mapping == Self::configured_gamepad_mapping(manager)
    }

    pub(crate) fn restore_into(&self, manager: &mut InputManager) -> bool {
        if !self.can_restore_into(manager) {
            return false;
        }
        let Some(keys_down_phys_loc) = self
            .keys_down_phys_loc
            .iter()
            .map(|(key, location)| {
                Some((
                    <PhysicalKey as num_traits::FromPrimitive>::from_u8(*key)?,
                    <KeyLocation as num_traits::FromPrimitive>::from_u8(*location)?,
                ))
            })
            .collect::<Option<HashSet<_>>>()
        else {
            return false;
        };
        let Some(keys_down) = self
            .keys_down
            .iter()
            .map(|key| KeyCode::from_snapshot_value(*key))
            .collect::<Option<HashSet<_>>>()
        else {
            return false;
        };
        let Some(keys_toggled) = self
            .keys_toggled
            .iter()
            .map(|key| KeyCode::from_snapshot_value(*key))
            .collect::<Option<HashSet<_>>>()
        else {
            return false;
        };
        let Some(last_key) = KeyCode::from_snapshot_value(self.last_key) else {
            return false;
        };
        manager.keys_down_phys_loc = keys_down_phys_loc;
        manager.keys_down = keys_down;
        manager.keys_toggled = keys_toggled;
        manager.last_key = last_key;
        manager.last_char = self.last_char;
        manager.last_click = self.last_click.map(|click| ClickEventData {
            x: click.x,
            y: click.y,
            time: DateTime::<Utc>::from_timestamp_micros(click.timestamp_micros)
                .expect("validated click timestamp"),
            index: usize::try_from(click.index).expect("validated click index"),
        });
        manager.key_code_mapping_type = if self.key_code_mapping_type == 0 {
            KeyCodeMappingType::Physical
        } else {
            KeyCodeMappingType::Logical
        };
        true
    }
}

impl InputManager {
    pub fn new(gamepad_button_mapping: HashMap<GamepadButton, KeyCode>) -> Self {
        Self {
            keys_down_phys_loc: HashSet::new(),
            keys_down: HashSet::new(),
            keys_toggled: HashSet::new(),
            last_key: KeyCode::UNKNOWN,
            last_char: None,
            last_click: None,
            gamepad_button_mapping,
            key_code_mapping_type: KeyCodeMappingType::Logical,
        }
    }

    pub(crate) fn snapshot_state(&self) -> InputManagerSnapshot {
        let mut keys_down_phys_loc = self
            .keys_down_phys_loc
            .iter()
            .map(|(key, location)| (*key as u8, *location as u8))
            .collect::<Vec<_>>();
        keys_down_phys_loc.sort_unstable();
        let mut keys_down = self
            .keys_down
            .iter()
            .map(|key| key.snapshot_value())
            .collect::<Vec<_>>();
        keys_down.sort_unstable();
        let mut keys_toggled = self
            .keys_toggled
            .iter()
            .map(|key| key.snapshot_value())
            .collect::<Vec<_>>();
        keys_toggled.sort_unstable();
        let mut gamepad_button_mapping = InputManagerSnapshot::configured_gamepad_mapping(self);
        gamepad_button_mapping.sort_unstable();
        InputManagerSnapshot {
            keys_down_phys_loc,
            keys_down,
            keys_toggled,
            last_key: self.last_key.snapshot_value(),
            last_char: self.last_char,
            last_click: self.last_click.as_ref().map(|click| InputClickSnapshot {
                x: click.x,
                y: click.y,
                timestamp_micros: click.time.timestamp_micros(),
                index: click.index as u64,
            }),
            gamepad_button_mapping,
            key_code_mapping_type: match self.key_code_mapping_type {
                KeyCodeMappingType::Physical => 0,
                KeyCodeMappingType::Logical => 1,
            },
        }
    }

    fn add_key(&mut self, key_code: KeyCode) {
        self.last_key = key_code;
        if key_code != KeyCode::UNKNOWN {
            self.keys_down.insert(key_code);
        }
    }

    fn toggle_key(&mut self, key_code: KeyCode) {
        if key_code == KeyCode::UNKNOWN || self.keys_down.contains(&key_code) {
            return;
        }
        if self.keys_toggled.contains(&key_code) {
            self.keys_toggled.remove(&key_code);
        } else {
            self.keys_toggled.insert(key_code);
        }
    }

    fn remove_key(&mut self, key_code: KeyCode) {
        self.last_key = key_code;
        if key_code != KeyCode::UNKNOWN {
            self.keys_down.remove(&key_code);
        }
    }

    pub fn process_event(&mut self, event: PlayerEvent) -> Option<InputEvent> {
        let event = match event {
            // Optionally transform gamepad button events into key events.
            PlayerEvent::GamepadButtonDown { button } => {
                #[allow(clippy::question_mark)]
                if let Some(key_code) = self.gamepad_button_mapping.get(&button) {
                    InputEvent::KeyDown {
                        key_code: *key_code,
                        key_char: None,
                        // TODO what location should we use here?
                        key_location: KeyLocation::Standard,
                    }
                } else {
                    // Just ignore this event.
                    return None;
                }
            }
            PlayerEvent::GamepadButtonUp { button } => {
                #[allow(clippy::question_mark)]
                if let Some(key_code) = self.gamepad_button_mapping.get(&button) {
                    InputEvent::KeyUp {
                        key_code: *key_code,
                        key_char: None,
                        // TODO what location should we use here?
                        key_location: KeyLocation::Standard,
                    }
                } else {
                    // Just ignore this event.
                    return None;
                }
            }

            PlayerEvent::KeyDown { key } => {
                self.keys_down_phys_loc
                    .insert((key.physical_key, key.key_location));

                let key_code = self.map_to_key_code(key)?;
                let key_char = self.map_to_key_char(key);
                let key_location = self.map_to_key_location(key);

                InputEvent::KeyDown {
                    key_code,
                    key_char,
                    key_location,
                }
            }
            PlayerEvent::KeyUp { key } => {
                if !self
                    .keys_down_phys_loc
                    .remove(&(key.physical_key, key.key_location))
                {
                    // Ignore spurious KeyUp events that may happen e.g. during IME.
                    // We assume that in order for a key to generate KeyUp, it had to
                    // generate KeyDown for the same physical key and location.

                    // TODO Apparently this behavior is platform-dependent and
                    //   doesn't happen on Windows. We cannot remove it fully
                    //   though, so the only option is to skip keyUp when there
                    //   has been an IME event and no focus event in between.
                    return None;
                }

                let key_code = self.map_to_key_code(key)?;
                let key_char = self.map_to_key_char(key);
                let key_location = self.map_to_key_location(key);

                InputEvent::KeyUp {
                    key_code,
                    key_char,
                    key_location,
                }
            }

            PlayerEvent::MouseMove { x, y } => InputEvent::MouseMove { x, y },
            PlayerEvent::MouseUp { x, y, button } => InputEvent::MouseUp { x, y, button },
            PlayerEvent::MouseDown {
                x,
                y,
                button,
                index,
            } => InputEvent::MouseDown {
                x,
                y,
                button,
                index: self.update_last_click(x, y, index),
            },
            PlayerEvent::MouseLeave => InputEvent::MouseLeave,
            PlayerEvent::MouseWheel { delta } => InputEvent::MouseWheel { delta },

            PlayerEvent::TextInput { codepoint } => InputEvent::TextInput { codepoint },
            PlayerEvent::TextControl { code } => InputEvent::TextControl { code },
            PlayerEvent::Ime(ime) => InputEvent::Ime(ime),

            // The following are not input events.
            PlayerEvent::FocusGained | PlayerEvent::FocusLost => return None,
        };

        self.handle_event(&event);

        Some(event)
    }

    fn map_to_key_code(&self, descriptor: KeyDescriptor) -> Option<KeyCode> {
        match self.key_code_mapping_type {
            KeyCodeMappingType::Physical => map_to_key_code_physical(descriptor.physical_key),
            KeyCodeMappingType::Logical => {
                map_to_key_code_logical(descriptor.logical_key, descriptor.key_location)
            }
        }
    }

    fn map_to_key_char(&self, descriptor: KeyDescriptor) -> Option<char> {
        descriptor.logical_key.character()
    }

    fn map_to_key_location(&self, descriptor: KeyDescriptor) -> KeyLocation {
        match descriptor.logical_key {
            // NumLock in FP reports Standard location, not Numpad
            LogicalKey::Named(NamedKey::NumLock) => KeyLocation::Standard,
            _ => descriptor.key_location,
        }
    }

    fn handle_event(&mut self, event: &InputEvent) {
        match *event {
            InputEvent::KeyDown {
                key_code, key_char, ..
            } => {
                self.last_char = key_char;
                self.toggle_key(key_code);
                self.add_key(key_code);
            }
            InputEvent::KeyUp {
                key_code, key_char, ..
            } => {
                self.last_char = key_char;
                self.remove_key(key_code);
            }
            InputEvent::MouseDown { button, .. } => {
                self.toggle_key(button.into());
                self.add_key(button.into());
            }
            InputEvent::MouseUp { button, .. } => self.remove_key(button.into()),
            _ => {}
        }
    }

    fn update_last_click(&mut self, x: f64, y: f64, index: Option<usize>) -> usize {
        let time = Utc::now();
        let index = index.unwrap_or_else(|| {
            let Some(last_click) = self.last_click.as_ref() else {
                return 0;
            };

            // TODO Make this configurable as "double click delay" and "double click distance"
            if (time - last_click.time).abs() < TimeDelta::milliseconds(500)
                && last_click.distance_squared_to(x, y) < 4.0
            {
                last_click.index + 1
            } else {
                0
            }
        });
        self.last_click = Some(ClickEventData { x, y, time, index });
        index
    }

    pub fn is_key_down(&self, key: KeyCode) -> bool {
        self.keys_down.contains(&key)
    }

    pub fn is_key_toggled(&self, key: KeyCode) -> bool {
        self.keys_toggled.contains(&key)
    }

    pub fn last_key_code(&self) -> KeyCode {
        self.last_key
    }

    pub fn last_key_char(&self) -> Option<char> {
        self.last_char
    }

    pub fn last_click_index(&self) -> usize {
        self.last_click
            .as_ref()
            .map(|lc| lc.index)
            .unwrap_or_default()
    }

    pub fn is_mouse_down(&self, button: MouseButton) -> bool {
        self.is_key_down(button.into())
    }

    pub fn get_mouse_down_buttons(&self) -> EnumSet<MouseButton> {
        let mut buttons = EnumSet::new();
        if self.is_mouse_down(MouseButton::Left) {
            buttons.insert(MouseButton::Left);
        }
        if self.is_mouse_down(MouseButton::Middle) {
            buttons.insert(MouseButton::Middle);
        }
        if self.is_mouse_down(MouseButton::Right) {
            buttons.insert(MouseButton::Right);
        }
        buttons
    }
}

fn map_to_key_code_physical(key: PhysicalKey) -> Option<KeyCode> {
    Some(match key {
        PhysicalKey::Unknown => KeyCode::UNKNOWN,
        PhysicalKey::Backquote => KeyCode::BACKQUOTE,
        PhysicalKey::Digit0 => KeyCode::NUMBER_0,
        PhysicalKey::Digit1 => KeyCode::NUMBER_1,
        PhysicalKey::Digit2 => KeyCode::NUMBER_2,
        PhysicalKey::Digit3 => KeyCode::NUMBER_3,
        PhysicalKey::Digit4 => KeyCode::NUMBER_4,
        PhysicalKey::Digit5 => KeyCode::NUMBER_5,
        PhysicalKey::Digit6 => KeyCode::NUMBER_6,
        PhysicalKey::Digit7 => KeyCode::NUMBER_7,
        PhysicalKey::Digit8 => KeyCode::NUMBER_8,
        PhysicalKey::Digit9 => KeyCode::NUMBER_9,
        PhysicalKey::Minus => KeyCode::MINUS,
        PhysicalKey::Equal => KeyCode::EQUAL,
        PhysicalKey::KeyA => KeyCode::A,
        PhysicalKey::KeyB => KeyCode::B,
        PhysicalKey::KeyC => KeyCode::C,
        PhysicalKey::KeyD => KeyCode::D,
        PhysicalKey::KeyE => KeyCode::E,
        PhysicalKey::KeyF => KeyCode::F,
        PhysicalKey::KeyG => KeyCode::G,
        PhysicalKey::KeyH => KeyCode::H,
        PhysicalKey::KeyI => KeyCode::I,
        PhysicalKey::KeyJ => KeyCode::J,
        PhysicalKey::KeyK => KeyCode::K,
        PhysicalKey::KeyL => KeyCode::L,
        PhysicalKey::KeyM => KeyCode::M,
        PhysicalKey::KeyN => KeyCode::N,
        PhysicalKey::KeyO => KeyCode::O,
        PhysicalKey::KeyP => KeyCode::P,
        PhysicalKey::KeyQ => KeyCode::Q,
        PhysicalKey::KeyR => KeyCode::R,
        PhysicalKey::KeyS => KeyCode::S,
        PhysicalKey::KeyT => KeyCode::T,
        PhysicalKey::KeyU => KeyCode::U,
        PhysicalKey::KeyV => KeyCode::V,
        PhysicalKey::KeyW => KeyCode::W,
        PhysicalKey::KeyX => KeyCode::X,
        PhysicalKey::KeyY => KeyCode::Y,
        PhysicalKey::KeyZ => KeyCode::Z,
        PhysicalKey::BracketLeft => KeyCode::LEFTBRACKET,
        PhysicalKey::BracketRight => KeyCode::RIGHTBRACKET,
        PhysicalKey::Backslash => KeyCode::BACKSLASH,
        PhysicalKey::Semicolon => KeyCode::SEMICOLON,
        PhysicalKey::Quote => KeyCode::QUOTE,
        PhysicalKey::Comma => KeyCode::COMMA,
        PhysicalKey::Period => KeyCode::PERIOD,
        PhysicalKey::Slash => KeyCode::SLASH,
        PhysicalKey::Backspace => KeyCode::BACKSPACE,
        PhysicalKey::Tab => KeyCode::TAB,
        PhysicalKey::CapsLock => KeyCode::CAPS_LOCK,
        PhysicalKey::Enter => KeyCode::ENTER,
        PhysicalKey::Space => KeyCode::SPACE,
        PhysicalKey::AltLeft => KeyCode::ALT,
        PhysicalKey::AltRight => return None,
        PhysicalKey::SuperLeft | PhysicalKey::SuperRight => return None,
        PhysicalKey::ContextMenu => return None,
        PhysicalKey::ShiftLeft | PhysicalKey::ShiftRight => KeyCode::SHIFT,
        PhysicalKey::ControlRight | PhysicalKey::ControlLeft => KeyCode::CONTROL,
        PhysicalKey::Insert => KeyCode::INSERT,
        PhysicalKey::Delete => KeyCode::DELETE,
        PhysicalKey::Home => KeyCode::HOME,
        PhysicalKey::End => KeyCode::END,
        PhysicalKey::PageUp => KeyCode::PAGE_UP,
        PhysicalKey::PageDown => KeyCode::PAGE_DOWN,
        PhysicalKey::ArrowUp => KeyCode::UP,
        PhysicalKey::ArrowLeft => KeyCode::LEFT,
        PhysicalKey::ArrowDown => KeyCode::DOWN,
        PhysicalKey::ArrowRight => KeyCode::RIGHT,
        PhysicalKey::NumLock => KeyCode::NUM_LOCK,
        PhysicalKey::NumpadDivide => KeyCode::NUMPAD_DIVIDE,
        PhysicalKey::NumpadMultiply => KeyCode::NUMPAD_MULTIPLY,
        PhysicalKey::NumpadSubtract => KeyCode::NUMPAD_SUBTRACT,
        PhysicalKey::Numpad1 => KeyCode::NUMPAD_1,
        PhysicalKey::Numpad2 => KeyCode::NUMPAD_2,
        PhysicalKey::Numpad3 => KeyCode::NUMPAD_3,
        PhysicalKey::Numpad4 => KeyCode::NUMPAD_4,
        PhysicalKey::Numpad5 => KeyCode::NUMPAD_5,
        PhysicalKey::Numpad6 => KeyCode::NUMPAD_6,
        PhysicalKey::Numpad7 => KeyCode::NUMPAD_7,
        PhysicalKey::Numpad8 => KeyCode::NUMPAD_8,
        PhysicalKey::Numpad9 => KeyCode::NUMPAD_9,
        PhysicalKey::Numpad0 => KeyCode::NUMPAD_0,
        PhysicalKey::NumpadAdd => KeyCode::NUMPAD_ADD,
        PhysicalKey::NumpadEnter => KeyCode::NUMPAD_ENTER,
        PhysicalKey::NumpadDecimal => KeyCode::NUMPAD_DECIMAL,
        PhysicalKey::Escape => KeyCode::ESCAPE,
        PhysicalKey::F1 => KeyCode::F1,
        PhysicalKey::F2 => KeyCode::F2,
        PhysicalKey::F3 => KeyCode::F3,
        PhysicalKey::F4 => KeyCode::F4,
        PhysicalKey::F5 => KeyCode::F5,
        PhysicalKey::F6 => KeyCode::F6,
        PhysicalKey::F7 => KeyCode::F7,
        PhysicalKey::F8 => KeyCode::F8,
        PhysicalKey::F9 => KeyCode::F9,
        PhysicalKey::F10 => KeyCode::F10,
        PhysicalKey::F11 => KeyCode::F11,
        PhysicalKey::F12 => KeyCode::F12,
        PhysicalKey::F13 => KeyCode::F13,
        PhysicalKey::F14 => KeyCode::F14,
        PhysicalKey::F15 => KeyCode::F15,
        PhysicalKey::F16 => KeyCode::F16,
        PhysicalKey::F17 => KeyCode::F17,
        PhysicalKey::F18 => KeyCode::F18,
        PhysicalKey::F19 => KeyCode::F19,
        PhysicalKey::F20 => KeyCode::F20,
        PhysicalKey::F21 => KeyCode::F21,
        PhysicalKey::F22 => KeyCode::F22,
        PhysicalKey::F23 => KeyCode::F23,
        PhysicalKey::F24 => KeyCode::F24,
        PhysicalKey::Fn => return None,
        PhysicalKey::FnLock => return None,
        // TODO FP returns -1 for PrintScreen?
        PhysicalKey::PrintScreen => KeyCode::UNKNOWN,
        PhysicalKey::ScrollLock => KeyCode::SCROLL_LOCK,
        PhysicalKey::Pause => KeyCode::PAUSE,
        _ => return None,
    })
}

fn map_to_key_code_logical(key: LogicalKey, location: KeyLocation) -> Option<KeyCode> {
    let is_numpad = matches!(location, KeyLocation::Numpad);
    Some(match key {
        LogicalKey::Named(NamedKey::Backspace) => KeyCode::BACKSPACE,
        LogicalKey::Named(NamedKey::Tab) => KeyCode::TAB,
        LogicalKey::Named(NamedKey::Enter) => KeyCode::ENTER,
        LogicalKey::Named(NamedKey::Shift) => KeyCode::SHIFT,
        LogicalKey::Named(NamedKey::Control) => KeyCode::CONTROL,
        LogicalKey::Named(NamedKey::Alt) => KeyCode::ALT,
        LogicalKey::Named(NamedKey::AltGraph) => return None,
        LogicalKey::Named(NamedKey::ContextMenu) => return None,
        LogicalKey::Named(NamedKey::CapsLock) => KeyCode::CAPS_LOCK,
        LogicalKey::Named(NamedKey::Escape) => KeyCode::ESCAPE,
        LogicalKey::Character(' ') => KeyCode::SPACE,
        LogicalKey::Character('0') if is_numpad => KeyCode::NUMPAD_0,
        LogicalKey::Character('1') if is_numpad => KeyCode::NUMPAD_1,
        LogicalKey::Character('2') if is_numpad => KeyCode::NUMPAD_2,
        LogicalKey::Character('3') if is_numpad => KeyCode::NUMPAD_3,
        LogicalKey::Character('4') if is_numpad => KeyCode::NUMPAD_4,
        LogicalKey::Character('5') if is_numpad => KeyCode::NUMPAD_5,
        LogicalKey::Character('6') if is_numpad => KeyCode::NUMPAD_6,
        LogicalKey::Character('7') if is_numpad => KeyCode::NUMPAD_7,
        LogicalKey::Character('8') if is_numpad => KeyCode::NUMPAD_8,
        LogicalKey::Character('9') if is_numpad => KeyCode::NUMPAD_9,
        LogicalKey::Character('*') if is_numpad => KeyCode::NUMPAD_MULTIPLY,
        LogicalKey::Character('+') if is_numpad => KeyCode::NUMPAD_ADD,
        LogicalKey::Character('-') if is_numpad => KeyCode::NUMPAD_SUBTRACT,
        LogicalKey::Character('.' | ',') if is_numpad => KeyCode::NUMPAD_DECIMAL,
        LogicalKey::Character('/') if is_numpad => KeyCode::NUMPAD_DIVIDE,
        LogicalKey::Character('0' | ')') => KeyCode::NUMBER_0,
        LogicalKey::Character('1' | '!') => KeyCode::NUMBER_1,
        LogicalKey::Character('2' | '@') => KeyCode::NUMBER_2,
        LogicalKey::Character('3' | '#') => KeyCode::NUMBER_3,
        LogicalKey::Character('4' | '$') => KeyCode::NUMBER_4,
        LogicalKey::Character('5' | '%') => KeyCode::NUMBER_5,
        LogicalKey::Character('6' | '^') => KeyCode::NUMBER_6,
        LogicalKey::Character('7' | '&') => KeyCode::NUMBER_7,
        LogicalKey::Character('8' | '*') => KeyCode::NUMBER_8,
        LogicalKey::Character('9' | '(') => KeyCode::NUMBER_9,
        LogicalKey::Character(';' | ':') => KeyCode::SEMICOLON,
        LogicalKey::Character('=' | '+') => KeyCode::EQUAL,
        LogicalKey::Character(',' | '<') => KeyCode::COMMA,
        LogicalKey::Character('-' | '_') => KeyCode::MINUS,
        LogicalKey::Character('.' | '>') => KeyCode::PERIOD,
        LogicalKey::Character('/' | '?') => KeyCode::SLASH,
        LogicalKey::Character('`' | '~') => KeyCode::BACKQUOTE,
        LogicalKey::Character('[' | '{') => KeyCode::LEFTBRACKET,
        LogicalKey::Character('\\' | '|') => KeyCode::BACKSLASH,
        LogicalKey::Character(']' | '}') => KeyCode::RIGHTBRACKET,
        LogicalKey::Character('\'' | '"') => KeyCode::QUOTE,
        LogicalKey::Named(NamedKey::PageUp) => KeyCode::PAGE_UP,
        LogicalKey::Named(NamedKey::PageDown) => KeyCode::PAGE_DOWN,
        LogicalKey::Named(NamedKey::End) => KeyCode::END,
        LogicalKey::Named(NamedKey::Home) => KeyCode::HOME,
        LogicalKey::Named(NamedKey::ArrowLeft) => KeyCode::LEFT,
        LogicalKey::Named(NamedKey::ArrowUp) => KeyCode::UP,
        LogicalKey::Named(NamedKey::ArrowRight) => KeyCode::RIGHT,
        LogicalKey::Named(NamedKey::ArrowDown) => KeyCode::DOWN,
        LogicalKey::Named(NamedKey::Insert) => KeyCode::INSERT,
        LogicalKey::Named(NamedKey::Delete) => KeyCode::DELETE,
        LogicalKey::Named(NamedKey::Pause) => KeyCode::PAUSE,
        LogicalKey::Named(NamedKey::NumLock) => KeyCode::NUM_LOCK,
        LogicalKey::Named(NamedKey::ScrollLock) => KeyCode::SCROLL_LOCK,
        LogicalKey::Named(NamedKey::F1) => KeyCode::F1,
        LogicalKey::Named(NamedKey::F2) => KeyCode::F2,
        LogicalKey::Named(NamedKey::F3) => KeyCode::F3,
        LogicalKey::Named(NamedKey::F4) => KeyCode::F4,
        LogicalKey::Named(NamedKey::F5) => KeyCode::F5,
        LogicalKey::Named(NamedKey::F6) => KeyCode::F6,
        LogicalKey::Named(NamedKey::F7) => KeyCode::F7,
        LogicalKey::Named(NamedKey::F8) => KeyCode::F8,
        LogicalKey::Named(NamedKey::F9) => KeyCode::F9,
        LogicalKey::Named(NamedKey::F10) => KeyCode::F10,
        LogicalKey::Named(NamedKey::F11) => KeyCode::F11,
        LogicalKey::Named(NamedKey::F12) => KeyCode::F12,
        LogicalKey::Named(NamedKey::F13) => KeyCode::F13,
        LogicalKey::Named(NamedKey::F14) => KeyCode::F14,
        LogicalKey::Named(NamedKey::F15) => KeyCode::F15,
        LogicalKey::Named(NamedKey::F16) => KeyCode::F16,
        LogicalKey::Named(NamedKey::F17) => KeyCode::F17,
        LogicalKey::Named(NamedKey::F18) => KeyCode::F18,
        LogicalKey::Named(NamedKey::F19) => KeyCode::F19,
        LogicalKey::Named(NamedKey::F20) => KeyCode::F20,
        LogicalKey::Named(NamedKey::F21) => KeyCode::F21,
        LogicalKey::Named(NamedKey::F22) => KeyCode::F22,
        LogicalKey::Named(NamedKey::F23) => KeyCode::F23,
        LogicalKey::Named(NamedKey::F24) => KeyCode::F24,
        LogicalKey::Character(char) => {
            // Handle alphabetic characters
            map_character_to_key_code(char).unwrap_or(KeyCode::UNKNOWN)
        }
        _ => return None,
    })
}

fn map_character_to_key_code(char: char) -> Option<KeyCode> {
    if char.is_ascii_alphabetic() {
        // ASCII alphabetic characters are all mapped to
        // their respective KeyCodes, which happen to have
        // the same numerical value as uppercase characters.
        return Some(KeyCode::from_code(char.to_ascii_uppercase() as u32));
    }

    if !char.is_ascii() {
        // Non-ASCII inputs have codes equal to their Unicode codes and yes,
        // they overlap with other codes, so that typing '½' and '-' both produce 189.
        return Some(KeyCode::from_code(char as u32));
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(char: char, physical: PhysicalKey) -> KeyDescriptor {
        KeyDescriptor {
            logical_key: LogicalKey::Character(char),
            physical_key: physical,
            key_location: KeyLocation::Standard,
        }
    }

    #[test]
    fn spurious_key_up_ignored() {
        let mut input = InputManager::new(HashMap::new());

        // Spurious KeyUp for 'a' - no preceding KeyDown
        assert!(
            input
                .process_event(PlayerEvent::KeyUp {
                    key: key('a', PhysicalKey::KeyA)
                })
                .is_none()
        );

        // Normal KeyDown 'w'
        assert!(
            input
                .process_event(PlayerEvent::KeyDown {
                    key: key('w', PhysicalKey::KeyW)
                })
                .is_some()
        );

        // Spurious KeyUp for 'b' - different key, never pressed
        assert!(
            input
                .process_event(PlayerEvent::KeyUp {
                    key: key('b', PhysicalKey::KeyB)
                })
                .is_none()
        );

        // Valid KeyUp for 'w'
        assert!(
            input
                .process_event(PlayerEvent::KeyUp {
                    key: key('w', PhysicalKey::KeyW)
                })
                .is_some()
        );

        // Duplicate KeyUp for 'w' - already released
        assert!(
            input
                .process_event(PlayerEvent::KeyUp {
                    key: key('w', PhysicalKey::KeyW)
                })
                .is_none()
        );
    }

    #[test]
    fn input_checkpoint_restores_held_keys_toggle_and_double_click_history() {
        let mapping = HashMap::from([(GamepadButton::South, KeyCode::A)]);
        let mut source = InputManager::new(mapping.clone());
        source.process_event(PlayerEvent::KeyDown {
            key: key('a', PhysicalKey::KeyA),
        });
        source.process_event(PlayerEvent::MouseDown {
            x: 18.0,
            y: 27.0,
            button: MouseButton::Left,
            index: None,
        });

        let snapshot = source.snapshot_state();
        assert!(snapshot.is_valid());
        let mut invalid = snapshot.clone();
        invalid.keys_down.push(u32::MAX);
        assert!(!invalid.is_valid());
        let mut restored = InputManager::new(mapping);
        assert!(snapshot.can_restore_into(&restored));
        assert!(snapshot.restore_into(&mut restored));

        assert!(restored.is_key_down(KeyCode::A));
        assert!(restored.is_key_toggled(KeyCode::A));
        assert!(restored.is_mouse_down(MouseButton::Left));
        assert_eq!(restored.last_key_code(), KeyCode::MOUSE_LEFT);
        assert_eq!(restored.last_key_char(), Some('a'));
        assert!(matches!(
            restored.process_event(PlayerEvent::KeyUp {
                key: key('a', PhysicalKey::KeyA),
            }),
            Some(InputEvent::KeyUp {
                key_code: KeyCode::A,
                ..
            })
        ));
        assert!(!restored.is_key_down(KeyCode::A));
        assert!(matches!(
            restored.process_event(PlayerEvent::MouseDown {
                x: 18.0,
                y: 27.0,
                button: MouseButton::Left,
                index: None,
            }),
            Some(InputEvent::MouseDown { index: 1, .. })
        ));

        let incompatible = InputManager::new(HashMap::new());
        assert!(!snapshot.can_restore_into(&incompatible));
    }
}
