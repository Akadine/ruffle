use crate::PlayerVersion;
use crate::avm1;
use crate::avm1::function::ExecutionReason;
use crate::avm1::globals::create_globals;
use crate::avm1::globals::object::broadcast_internal;
use crate::avm1::object::{NativeObject, ObjectStateRestoreBackup, ObjectWeak, stage_object};
use crate::avm1::property::Property;
use crate::avm1::property_map::PropertyMap;
use crate::avm1::scope::Scope;
use crate::avm1::{
    Activation, ActivationIdentifier, Avm1ValueSnapshot, Error, Object, Value, scope,
};
use crate::context::{ActionQueue, ActionType, UpdateContext};
use crate::display_object::{
    BoundsMode, ButtonState, DisplayObject, DisplayObjectBase, EditText, MovieClip, TDisplayObject,
    TDisplayObjectContainer, TInteractiveObject,
};
use crate::frame_lifecycle::FramePhase;
use crate::html::{TextDisplay, TextFormat};
use crate::logger;
use crate::player_state::{
    DisplayObjectPathAnchor, DisplayObjectPathKind, DisplayObjectPathSnapshot, NodeId,
    PlayerStateGraphBuilder, PlayerStateGraphError, PlayerStateRestoreError, RestoredPlayerGraph,
    RuntimeNodeRecord, SnapshotString,
};
use crate::string::{AvmString, StringContext};
use crate::tag_utils::{SwfMovie, SwfSlice};
use crate::vminterface::Instantiator;
use gc_arena::{Collect, Gc, Mutation};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use swf::CharacterId;
use swf::avm1::read::Reader;
use tracing::instrument;

/// The global environment.
///
/// Because SWFs v6 and v7+ use different case-sensitivity rules, Flash
/// keeps two environments, one case-sensitive, the other not (for an
/// example, see the `global_swf6_7_8` test).
#[derive(Collect)]
#[collect(no_drop)]
struct GlobalEnv<'gc> {
    /// The global scope (pre-allocated so that it can be reused by fresh `Activation`s).
    global_scope: Gc<'gc, Scope<'gc>>,

    /// System built-ins that we use internally to construct new objects.
    prototypes: avm1::globals::SystemPrototypes<'gc>,

    /// The mappings between symbol names and constructors registered
    /// with `Object.registerClass()`. This is either case-sensitive or case-insensitive.
    constructor_registry: PropertyMap<'gc, Object<'gc>>,

    /// Initial own properties supplied by Playerglobal. Added variables are
    /// archived separately so native built-ins need no pointer serialization.
    baseline_properties: Vec<(AvmString<'gc>, Property<'gc>)>,
    baseline_initialized: bool,
}

impl<'gc> GlobalEnv<'gc> {
    fn create(context: &mut StringContext<'gc>) -> Self {
        let (prototypes, globals) = create_globals(context);
        Self {
            global_scope: Gc::new(context.gc(), Scope::from_global_object(globals)),
            prototypes,
            constructor_registry: PropertyMap::new(),
            baseline_properties: Vec::new(),
            baseline_initialized: false,
        }
    }

    fn initialize_baseline(&mut self) {
        if !self.baseline_initialized {
            self.baseline_properties = self.global_scope.locals_cell().snapshot_properties();
            self.baseline_initialized = true;
        }
    }

    fn same_property_value(left: &Property<'gc>, right: &Property<'gc>) -> bool {
        let same_getter = match (left.getter(), right.getter()) {
            (None, None) => true,
            (Some(a), Some(b)) => Object::ptr_eq(a, b),
            _ => false,
        };
        let same_setter = match (left.setter(), right.setter()) {
            (None, None) => true,
            (Some(a), Some(b)) => Object::ptr_eq(a, b),
            _ => false,
        };
        left.data() == right.data()
            && left.attributes().bits() == right.attributes().bits()
            && same_getter
            && same_setter
    }

    fn snapshot_user_globals(
        &self,
        mc: &Mutation<'gc>,
        graph: &mut PlayerStateGraphBuilder,
    ) -> Result<Vec<Avm1GlobalBindingSnapshot>, PlayerStateGraphError> {
        let globals = self.global_scope.locals_cell();
        let current = globals.snapshot_properties();
        let mut bindings = Vec::new();
        for (baseline_name, baseline_property) in &self.baseline_properties {
            let Some((_, property)) = current.iter().find(|(name, _)| name == baseline_name) else {
                bindings.push(Avm1GlobalBindingSnapshot::delete(*baseline_name));
                continue;
            };
            let same_value = Self::same_property_value(baseline_property, property);
            if !same_value {
                bindings.push(Avm1GlobalBindingSnapshot::set(
                    *baseline_name,
                    property,
                    mc,
                    graph,
                )?);
            } else if baseline_property.id() != property.id() {
                return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
            }
        }
        for (name, property) in current {
            if !self
                .baseline_properties
                .iter()
                .any(|(baseline_name, _)| baseline_name == &name)
            {
                bindings.push(Avm1GlobalBindingSnapshot::set(name, &property, mc, graph)?);
            }
        }
        Ok(bindings)
    }

    fn snapshot_external_callables(
        &self,
        mc: &Mutation<'gc>,
        is_case_sensitive: bool,
        graph: &mut PlayerStateGraphBuilder,
    ) -> Result<Vec<ExternalCallableBindingSnapshot>, PlayerStateGraphError> {
        let mut bindings = Vec::new();
        let mut visited = std::collections::HashSet::new();
        let mut seen_callables = std::collections::HashSet::new();
        let mut external_objects = Vec::new();
        fn visit<'gc>(
            object: Object<'gc>,
            path: &mut Vec<SnapshotString>,
            accessor: Option<ExternalCallableAccessor>,
            is_case_sensitive: bool,
            graph: &mut PlayerStateGraphBuilder,
            visited: &mut std::collections::HashSet<usize>,
            seen_callables: &mut std::collections::HashSet<NodeId>,
            bindings: &mut Vec<ExternalCallableBindingSnapshot>,
            external_objects: &mut Vec<(Object<'gc>, NodeId)>,
        ) -> Result<(), PlayerStateGraphError> {
            if !visited.insert(object.snapshot_identity()) {
                return Ok(());
            }
            if let Some((node_id, is_new)) = object.register_external_callable(graph)?
                && seen_callables.insert(node_id)
            {
                bindings.push(ExternalCallableBindingSnapshot {
                    node_id,
                    is_case_sensitive,
                    path: path.clone(),
                    accessor,
                });
                if is_new {
                    external_objects.push((object, node_id));
                }
            }
            for (name, property) in object.snapshot_properties() {
                let value = property.data();
                if let Value::Object(child) = value {
                    path.push(SnapshotString::from_wstr(name.as_wstr()));
                    visit(
                        child,
                        path,
                        None,
                        is_case_sensitive,
                        graph,
                        visited,
                        seen_callables,
                        bindings,
                        external_objects,
                    )?;
                    path.pop();
                }
                for (accessor, child) in [
                    (ExternalCallableAccessor::Getter, property.getter()),
                    (ExternalCallableAccessor::Setter, property.setter()),
                ] {
                    if let Some(child) = child {
                        path.push(SnapshotString::from_wstr(name.as_wstr()));
                        visit(
                            child,
                            path,
                            Some(accessor),
                            is_case_sensitive,
                            graph,
                            visited,
                            seen_callables,
                            bindings,
                            external_objects,
                        )?;
                        path.pop();
                    }
                }
            }
            Ok(())
        }

        let roots = if self.baseline_initialized {
            self.baseline_properties.clone()
        } else {
            self.global_scope.locals_cell().snapshot_properties()
        };
        for (name, property) in roots {
            if let Value::Object(object) = property.data() {
                let mut path = vec![SnapshotString::from_wstr(name.as_wstr())];
                visit(
                    object,
                    &mut path,
                    None,
                    is_case_sensitive,
                    graph,
                    &mut visited,
                    &mut seen_callables,
                    &mut bindings,
                    &mut external_objects,
                )?;
            }
        }
        // All native function identities are now interned, so serializing a
        // callable's own properties can safely encounter cycles or references
        // to another native function node later in the same global graph.
        for (object, node_id) in external_objects {
            object.snapshot_external_callable(mc, graph, node_id)?;
        }
        Ok(bindings)
    }

    fn restore_user_globals(
        &self,
        mc: &Mutation<'gc>,
        bindings: &[Avm1GlobalBindingSnapshot],
        is_case_sensitive: bool,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        let mut restored_bindings = Vec::with_capacity(bindings.len());
        for binding in bindings {
            let name = binding
                .name
                .to_wstring()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let name = AvmString::new(mc, name);
            let property = match binding.operation {
                GlobalBindingOperation::Delete => None,
                GlobalBindingOperation::Set => {
                    let data = binding
                        .value
                        .as_ref()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                        .restore(mc, graph)?;
                    let getter = binding
                        .getter
                        .map(|id| Object::from_snapshot_node(graph, id))
                        .transpose()?;
                    let setter = binding
                        .setter
                        .map(|id| Object::from_snapshot_node(graph, id))
                        .transpose()?;
                    let attributes = crate::avm1::Attribute::from_bits_retain(binding.attributes);
                    Some(Property::from_snapshot(data, getter, setter, attributes))
                }
            };
            restored_bindings.push((name, property));
        }
        self.global_scope.locals_cell().restore_snapshot_bindings(
            mc,
            &self.baseline_properties,
            restored_bindings,
            is_case_sensitive,
        );
        Ok(())
    }
}

/// GC-rooted checkpoint of one AVM1 global environment and its registration map.
#[derive(Collect)]
#[collect(no_drop)]
struct GlobalEnvRestoreBackup<'gc> {
    objects: Vec<ObjectStateRestoreBackup<'gc>>,
    properties: Vec<(AvmString<'gc>, Property<'gc>)>,
    baseline_properties: Vec<(AvmString<'gc>, Property<'gc>)>,
    baseline_initialized: bool,
    constructor_registry: PropertyMap<'gc, Object<'gc>>,
}

impl<'gc> GlobalEnvRestoreBackup<'gc> {
    fn capture(
        env: &GlobalEnv<'gc>,
        renderer: &mut dyn ruffle_render::backend::RenderBackend,
    ) -> Self {
        let mut roots = vec![
            env.global_scope.locals_cell(),
            env.prototypes.object,
            env.prototypes.object_constructor,
        ];
        roots.extend(
            env.constructor_registry
                .iter_in_insertion_order()
                .map(|(_, object)| *object),
        );
        Self {
            objects: ObjectStateRestoreBackup::capture_reachable(roots, renderer),
            properties: env.global_scope.locals_cell().snapshot_properties(),
            baseline_properties: env.baseline_properties.clone(),
            baseline_initialized: env.baseline_initialized,
            constructor_registry: env.constructor_registry.clone(),
        }
    }

    fn restore(self, env: &mut GlobalEnv<'gc>, mc: &Mutation<'gc>, is_case_sensitive: bool) {
        for object in self.objects {
            object.restore(mc);
        }
        env.global_scope.locals_cell().restore_snapshot_bindings(
            mc,
            &[],
            self.properties
                .into_iter()
                .map(|(name, property)| (name, Some(property)))
                .collect(),
            is_case_sensitive,
        );
        env.baseline_properties = self.baseline_properties;
        env.baseline_initialized = self.baseline_initialized;
        env.constructor_registry = self.constructor_registry;
    }
}

/// Checkpoint of both AVM1 global environments, which have different lookup rules.
#[derive(Collect)]
#[collect(no_drop)]
pub(crate) struct Avm1GlobalStateRestoreBackup<'gc> {
    case_sensitive: GlobalEnvRestoreBackup<'gc>,
    case_insensitive: GlobalEnvRestoreBackup<'gc>,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct Avm1GlobalBindingSnapshot {
    operation: GlobalBindingOperation,
    name: SnapshotString,
    value: Option<Avm1ValueSnapshot>,
    getter: Option<NodeId>,
    setter: Option<NodeId>,
    attributes: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
enum GlobalBindingOperation {
    Set,
    Delete,
}

impl Avm1GlobalBindingSnapshot {
    fn delete(name: AvmString<'_>) -> Self {
        Self {
            operation: GlobalBindingOperation::Delete,
            name: SnapshotString::from_wstr(name.as_wstr()),
            value: None,
            getter: None,
            setter: None,
            attributes: 0,
        }
    }

    fn set<'gc>(
        name: AvmString<'gc>,
        property: &Property<'gc>,
        mc: &Mutation<'gc>,
        graph: &mut PlayerStateGraphBuilder,
    ) -> Result<Self, PlayerStateGraphError> {
        let value = Avm1ValueSnapshot::capture(property.data(), mc, graph)?;
        let getter = property
            .getter()
            .map(|object| object.snapshot_node(mc, graph))
            .transpose()?;
        let setter = property
            .setter()
            .map(|object| object.snapshot_node(mc, graph))
            .transpose()?;
        Ok(Self {
            operation: GlobalBindingOperation::Set,
            name: SnapshotString::from_wstr(name.as_wstr()),
            value: Some(value),
            getter,
            setter,
            attributes: property.attributes().bits(),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct DisplayTreeNodeSnapshot {
    path: Vec<u32>,
    character_id: String,
    depth: String,
    #[cfg_attr(feature = "serde", serde(default))]
    pub(crate) avm1_object: Option<NodeId>,
    /// Graph node for a cross-VM Video display object with no SWF character
    /// definition to instantiate during cold restore.
    #[cfg_attr(feature = "serde", serde(default))]
    avm2_stage_object: Option<NodeId>,
    /// AVM1 delayed removal is still present in the render list for one frame.
    #[cfg_attr(feature = "serde", serde(default))]
    pending_removal: bool,
    /// The AVM1 object was unloaded and no longer participates in frame execution.
    #[cfg_attr(feature = "serde", serde(default))]
    avm1_removed: bool,
    name: Option<SnapshotString>,
    visible: bool,
    matrix: DisplayMatrixSnapshot,
    /// Raw twip bounds for DisplayObject.scale9Grid; None is legacy state.
    #[cfg_attr(feature = "serde", serde(default))]
    scale9_grid: Option<[i32; 4]>,
    /// Rectangle clipping state, stored as raw twips when active.
    #[cfg_attr(feature = "serde", serde(default))]
    scroll_rect: Option<[i32; 4]>,
    /// Per-display-object sound mixer transform.
    #[cfg_attr(feature = "serde", serde(default))]
    sound_transform: Option<[i32; 5]>,
    /// Prevents timeline transforms from overwriting script-set state.
    #[cfg_attr(feature = "serde", serde(default))]
    transformed_by_script: Option<bool>,
    movie_clip: Option<MovieClipTimelineSnapshot>,
    /// AVM1 Button visual state (Up/Over/Down), absent for other display nodes.
    #[cfg_attr(feature = "serde", serde(default))]
    button_state: Option<u8>,
    /// Runtime AVM1 EditText state; absent in legacy archives.
    #[cfg_attr(feature = "serde", serde(default))]
    edit_text: Option<EditTextDisplaySnapshot>,
    /// Runtime AVM1 Video dimensions; absent for other display nodes.
    #[cfg_attr(feature = "serde", serde(default))]
    video_size: Option<[i32; 2]>,
    /// Replayable embedded-SWF Video state; absent in pre-Video archives.
    #[cfg_attr(feature = "serde", serde(default))]
    video_state: Option<Avm1VideoDisplaySnapshot>,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct EditTextDisplaySnapshot {
    width_bits: u64,
    height_bits: u64,
    text: SnapshotString,
    html_text: SnapshotString,
    is_html: bool,
    editable: bool,
    multiline: bool,
    password: bool,
    selectable: bool,
    word_wrap: bool,
    condense_white: bool,
    device_font: bool,
    autosize: u8,
    has_background: bool,
    has_border: bool,
    always_show_selection: bool,
    mouse_wheel_enabled: bool,
    max_chars: i32,
    scroll: u64,
    hscroll_bits: u64,
    selection: Option<(u64, u64)>,
    /// Default format used for text inserted after this checkpoint.
    #[cfg_attr(feature = "serde", serde(default))]
    default_text_format: Option<TextFormatSnapshot>,
    /// Effective formatting spans. Inline images remain explicitly unsupported.
    #[cfg_attr(feature = "serde", serde(default))]
    text_format_spans: Vec<TextFormatSpanSnapshot>,
    /// Zero identifies legacy pre-format snapshots.
    #[cfg_attr(feature = "serde", serde(default))]
    text_format_state_version: u8,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct Avm1VideoDisplaySnapshot {
    width: i32,
    height: i32,
    decoded_frame: Option<u32>,
    #[cfg_attr(feature = "serde", serde(default))]
    net_stream_node: Option<NodeId>,
}

impl Avm1VideoDisplaySnapshot {
    fn is_valid(&self) -> bool {
        self.width >= 0
            && self.height >= 0
            && !(self.decoded_frame.is_some() && self.net_stream_node.is_some())
            && self
                .net_stream_node
                .is_none_or(|node_id| node_id.get() != 0)
    }
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct TextFormatSnapshot {
    font: Option<SnapshotString>,
    size_bits: Option<u64>,
    color: Option<[u8; 4]>,
    align: Option<u8>,
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    left_margin_bits: Option<u64>,
    right_margin_bits: Option<u64>,
    indent_bits: Option<u64>,
    block_indent_bits: Option<u64>,
    kerning: Option<bool>,
    leading_bits: Option<u64>,
    letter_spacing_bits: Option<u64>,
    tab_stops_bits: Option<Vec<u64>>,
    bullet: Option<bool>,
    url: Option<SnapshotString>,
    target: Option<SnapshotString>,
    display: Option<u8>,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct TextFormatSpanSnapshot {
    start: u64,
    end: u64,
    format: TextFormatSnapshot,
    #[cfg_attr(feature = "serde", serde(default))]
    unsupported_inline_image: bool,
}

impl TextFormatSnapshot {
    pub(crate) fn from_format(format: &TextFormat) -> Self {
        Self {
            font: format
                .font
                .as_ref()
                .map(|font| SnapshotString::from_wstr(font.as_wstr())),
            size_bits: format.size.map(f64::to_bits),
            color: format
                .color
                .map(|color| [color.r, color.g, color.b, color.a]),
            align: format.align.map(|align| align as u8),
            bold: format.bold,
            italic: format.italic,
            underline: format.underline,
            left_margin_bits: format.left_margin.map(f64::to_bits),
            right_margin_bits: format.right_margin.map(f64::to_bits),
            indent_bits: format.indent.map(f64::to_bits),
            block_indent_bits: format.block_indent.map(f64::to_bits),
            kerning: format.kerning,
            leading_bits: format.leading.map(f64::to_bits),
            letter_spacing_bits: format.letter_spacing.map(f64::to_bits),
            tab_stops_bits: format
                .tab_stops
                .as_ref()
                .map(|stops| stops.iter().map(|stop| stop.to_bits()).collect()),
            bullet: format.bullet,
            url: format
                .url
                .as_ref()
                .map(|url| SnapshotString::from_wstr(url.as_wstr())),
            target: format
                .target
                .as_ref()
                .map(|target| SnapshotString::from_wstr(target.as_wstr())),
            display: format.display.map(|display| match display {
                TextDisplay::Block => 0,
                TextDisplay::Inline => 1,
                TextDisplay::None => 2,
            }),
        }
    }

    pub(crate) fn is_valid(&self) -> bool {
        self.font
            .as_ref()
            .is_none_or(|value| value.to_wstring().is_some())
            && self
                .url
                .as_ref()
                .is_none_or(|value| value.to_wstring().is_some())
            && self
                .target
                .as_ref()
                .is_none_or(|value| value.to_wstring().is_some())
            && self.align.is_none_or(|align| align <= 3)
            && self.display.is_none_or(|display| display <= 2)
            && [
                self.size_bits,
                self.left_margin_bits,
                self.right_margin_bits,
                self.indent_bits,
                self.block_indent_bits,
                self.leading_bits,
                self.letter_spacing_bits,
            ]
            .into_iter()
            .flatten()
            .all(|bits| f64::from_bits(bits).is_finite())
            && self
                .tab_stops_bits
                .as_ref()
                .is_none_or(|stops| stops.iter().all(|bits| f64::from_bits(*bits).is_finite()))
    }

    pub(crate) fn to_format(&self) -> Option<TextFormat> {
        if !self.is_valid() {
            return None;
        }
        Some(TextFormat {
            font: self.font.as_ref().map(SnapshotString::to_wstring).flatten(),
            size: self.size_bits.map(f64::from_bits),
            color: self.color.map(|color| swf::Color {
                r: color[0],
                g: color[1],
                b: color[2],
                a: color[3],
            }),
            align: self.align.map(swf::TextAlign::from_u8).flatten(),
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            left_margin: self.left_margin_bits.map(f64::from_bits),
            right_margin: self.right_margin_bits.map(f64::from_bits),
            indent: self.indent_bits.map(f64::from_bits),
            block_indent: self.block_indent_bits.map(f64::from_bits),
            kerning: self.kerning,
            leading: self.leading_bits.map(f64::from_bits),
            letter_spacing: self.letter_spacing_bits.map(f64::from_bits),
            tab_stops: self
                .tab_stops_bits
                .as_ref()
                .map(|stops| stops.iter().map(|bits| f64::from_bits(*bits)).collect()),
            bullet: self.bullet,
            url: self.url.as_ref().map(SnapshotString::to_wstring).flatten(),
            target: self
                .target
                .as_ref()
                .map(SnapshotString::to_wstring)
                .flatten(),
            display: self.display.map(|display| match display {
                0 => TextDisplay::Block,
                1 => TextDisplay::Inline,
                _ => TextDisplay::None,
            }),
        })
    }

    pub(crate) fn to_json_value(&self) -> serde_json::Value {
        serde_json::json!({
            "font": self.font.as_ref().map(SnapshotString::to_json_value),
            "size_bits": self.size_bits,
            "color": self.color,
            "align": self.align,
            "bold": self.bold,
            "italic": self.italic,
            "underline": self.underline,
            "left_margin_bits": self.left_margin_bits,
            "right_margin_bits": self.right_margin_bits,
            "indent_bits": self.indent_bits,
            "block_indent_bits": self.block_indent_bits,
            "kerning": self.kerning,
            "leading_bits": self.leading_bits,
            "letter_spacing_bits": self.letter_spacing_bits,
            "tab_stops_bits": self.tab_stops_bits,
            "bullet": self.bullet,
            "url": self.url.as_ref().map(SnapshotString::to_json_value),
            "target": self.target.as_ref().map(SnapshotString::to_json_value),
            "display": self.display,
        })
    }

    pub(crate) fn from_json_value(value: &serde_json::Value) -> Option<Self> {
        let snapshot = Self {
            font: optional_snapshot_string(value.get("font")?)?,
            size_bits: optional_u64(value.get("size_bits")?)?,
            color: optional_color(value.get("color")?)?,
            align: optional_u8(value.get("align")?)?,
            bold: optional_bool(value.get("bold")?)?,
            italic: optional_bool(value.get("italic")?)?,
            underline: optional_bool(value.get("underline")?)?,
            left_margin_bits: optional_u64(value.get("left_margin_bits")?)?,
            right_margin_bits: optional_u64(value.get("right_margin_bits")?)?,
            indent_bits: optional_u64(value.get("indent_bits")?)?,
            block_indent_bits: optional_u64(value.get("block_indent_bits")?)?,
            kerning: optional_bool(value.get("kerning")?)?,
            leading_bits: optional_u64(value.get("leading_bits")?)?,
            letter_spacing_bits: optional_u64(value.get("letter_spacing_bits")?)?,
            tab_stops_bits: optional_u64_vec(value.get("tab_stops_bits")?)?,
            bullet: optional_bool(value.get("bullet")?)?,
            url: optional_snapshot_string(value.get("url")?)?,
            target: optional_snapshot_string(value.get("target")?)?,
            display: optional_u8(value.get("display")?)?,
        };
        snapshot.is_valid().then_some(snapshot)
    }
}

fn optional_u64(value: &serde_json::Value) -> Option<Option<u64>> {
    if value.is_null() {
        Some(None)
    } else {
        Some(Some(value.as_u64()?))
    }
}

fn optional_u8(value: &serde_json::Value) -> Option<Option<u8>> {
    match optional_u64(value)? {
        Some(value) => Some(Some(u8::try_from(value).ok()?)),
        None => Some(None),
    }
}

fn optional_bool(value: &serde_json::Value) -> Option<Option<bool>> {
    if value.is_null() {
        Some(None)
    } else {
        Some(Some(value.as_bool()?))
    }
}

fn optional_snapshot_string(value: &serde_json::Value) -> Option<Option<SnapshotString>> {
    if value.is_null() {
        Some(None)
    } else {
        Some(Some(SnapshotString::from_json_value(value)?))
    }
}

fn optional_color(value: &serde_json::Value) -> Option<Option<[u8; 4]>> {
    if value.is_null() {
        return Some(None);
    }
    let color = value.as_array()?;
    if color.len() != 4 {
        return None;
    }
    Some(Some([
        u8::try_from(color[0].as_u64()?).ok()?,
        u8::try_from(color[1].as_u64()?).ok()?,
        u8::try_from(color[2].as_u64()?).ok()?,
        u8::try_from(color[3].as_u64()?).ok()?,
    ]))
}

fn optional_u64_vec(value: &serde_json::Value) -> Option<Option<Vec<u64>>> {
    if value.is_null() {
        return Some(None);
    }
    Some(Some(
        value
            .as_array()?
            .iter()
            .map(serde_json::Value::as_u64)
            .collect::<Option<Vec<_>>>()?,
    ))
}

impl EditTextDisplaySnapshot {
    fn is_valid(&self) -> bool {
        let text_length = self.text.units.len() as u64;
        let format_spans_valid = self
            .text_format_spans
            .iter()
            .try_fold(0, |expected_start, span| {
                (span.start == expected_start
                    && span.end >= span.start
                    && span.end <= text_length
                    && !span.unsupported_inline_image
                    && span.format.is_valid())
                .then_some(span.end)
            })
            .is_some_and(|end| end == text_length);
        self.text.to_wstring().is_some()
            && self.html_text.to_wstring().is_some()
            && self
                .default_text_format
                .as_ref()
                .is_none_or(TextFormatSnapshot::is_valid)
            && match self.text_format_state_version {
                0 => self.default_text_format.is_none() && self.text_format_spans.is_empty(),
                1 => format_spans_valid,
                _ => false,
            }
            && self.autosize <= 3
            && self.scroll > 0
            && usize::try_from(self.scroll).is_ok()
            && f64::from_bits(self.width_bits).is_finite()
            && f64::from_bits(self.height_bits).is_finite()
            && f64::from_bits(self.width_bits) >= 0.0
            && f64::from_bits(self.height_bits) >= 0.0
            && self.selection.is_none_or(|(from, to)| {
                usize::try_from(from).is_ok() && usize::try_from(to).is_ok()
            })
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DisplayTreeCharacterRequirement {
    pub(crate) character_id: u16,
    pub(crate) kind: &'static str,
    pub(crate) path: Vec<u32>,
}

/// The movie owning a detached character may be live or archive-only.
#[derive(Clone, Copy)]
pub(crate) enum DetachedCharacterMovie<'gc> {
    Target(SwfMovie<'gc>),
    ArchivedLoadBytes(usize),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct DisplayMatrixSnapshot {
    a: u32,
    b: u32,
    c: u32,
    d: u32,
    tx: i32,
    ty: i32,
}

impl DisplayMatrixSnapshot {
    fn from_matrix(matrix: ruffle_render::matrix::Matrix) -> Self {
        Self {
            a: matrix.a.to_bits(),
            b: matrix.b.to_bits(),
            c: matrix.c.to_bits(),
            d: matrix.d.to_bits(),
            tx: matrix.tx.get(),
            ty: matrix.ty.get(),
        }
    }

    fn to_matrix(self) -> ruffle_render::matrix::Matrix {
        ruffle_render::matrix::Matrix {
            a: f32::from_bits(self.a),
            b: f32::from_bits(self.b),
            c: f32::from_bits(self.c),
            d: f32::from_bits(self.d),
            tx: swf::Twips::new(self.tx),
            ty: swf::Twips::new(self.ty),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct MovieClipTimelineSnapshot {
    current_frame: u16,
    frames_loaded: i32,
    playing: bool,
    #[cfg_attr(feature = "serde", serde(default))]
    tag_stream_pos: u64,
}

fn snapshot_display_tree(
    stage: DisplayObject<'_>,
) -> Result<Vec<DisplayTreeNodeSnapshot>, PlayerStateGraphError> {
    snapshot_display_tree_impl(stage, None, None)
}

pub(crate) fn snapshot_display_tree_with_avm1<'gc>(
    stage: DisplayObject<'gc>,
    mc: &Mutation<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<Vec<DisplayTreeNodeSnapshot>, PlayerStateGraphError> {
    snapshot_display_tree_impl(stage, Some(mc), Some(graph))
}

#[cfg(feature = "serde")]
pub(crate) fn display_tree_snapshot_object_ids(
    payload: &serde_json::Value,
) -> Result<Vec<NodeId>, PlayerStateRestoreError> {
    let nodes: Vec<DisplayTreeNodeSnapshot> = serde_json::from_value(payload.clone())
        .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
    if nodes.iter().any(|node| {
        node.edit_text
            .as_ref()
            .is_some_and(|edit_text| !edit_text.is_valid())
            || node
                .video_size
                .is_some_and(|[width, height]| width < 0 || height < 0)
            || node.video_state.as_ref().is_some_and(|state| {
                !state.is_valid()
                    || node
                        .video_size
                        .is_some_and(|size| size != [state.width, state.height])
            })
    }) {
        return Err(PlayerStateRestoreError::InvalidNodeData);
    }
    Ok(display_tree_node_ids(&nodes))
}

pub(crate) fn display_tree_node_ids(nodes: &[DisplayTreeNodeSnapshot]) -> Vec<NodeId> {
    nodes
        .iter()
        .flat_map(|node| {
            [
                node.video_state
                    .as_ref()
                    .and_then(|state| state.net_stream_node),
                node.avm1_object,
            ]
            .into_iter()
            .flatten()
        })
        .collect()
}

fn snapshot_display_tree_impl<'gc>(
    stage: DisplayObject<'gc>,
    mc: Option<&Mutation<'gc>>,
    mut graph: Option<&mut PlayerStateGraphBuilder>,
) -> Result<Vec<DisplayTreeNodeSnapshot>, PlayerStateGraphError> {
    fn walk<'gc>(
        display_object: DisplayObject<'gc>,
        path: &mut Vec<u32>,
        seen: &mut Vec<DisplayObject<'gc>>,
        result: &mut Vec<DisplayTreeNodeSnapshot>,
        mc: Option<&Mutation<'gc>>,
        graph: &mut Option<&mut PlayerStateGraphBuilder>,
    ) -> Result<(), PlayerStateGraphError> {
        if path.len() > 512
            || seen
                .iter()
                .any(|seen| DisplayObject::ptr_eq(*seen, display_object))
        {
            return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
        }
        seen.push(display_object);
        let movie_clip = display_object
            .as_movie_clip()
            .map(|clip| MovieClipTimelineSnapshot {
                current_frame: clip.current_frame(),
                frames_loaded: clip.frames_loaded(),
                playing: clip.playing(),
                tag_stream_pos: clip.tag_stream_position(),
            });
        let button_state = display_object
            .as_avm1_button()
            .and_then(|button| button.state())
            .map(|state| match state {
                ButtonState::Up => 0,
                ButtonState::Over => 1,
                ButtonState::Down => 2,
            });
        let edit_text = display_object.as_edit_text().map(|edit_text| {
            let text = edit_text.text();
            let html_text = edit_text.html_text();
            let text_spans = edit_text.spans();
            let default_text_format =
                Some(TextFormatSnapshot::from_format(text_spans.default_format()));
            let text_format_spans = text_spans
                .iter_spans()
                .map(|(start, end, _, span)| TextFormatSpanSnapshot {
                    start: start as u64,
                    end: end as u64,
                    format: TextFormatSnapshot::from_format(&span.get_text_format()),
                    unsupported_inline_image: span.image.is_some(),
                })
                .collect();
            let local_bounds = DisplayObject::from(edit_text).local_bounds(BoundsMode::Script);
            let autosize = match edit_text.autosize() {
                crate::display_object::AutoSizeMode::None => 0,
                crate::display_object::AutoSizeMode::Left => 1,
                crate::display_object::AutoSizeMode::Center => 2,
                crate::display_object::AutoSizeMode::Right => 3,
            };
            EditTextDisplaySnapshot {
                width_bits: local_bounds.width().to_pixels().to_bits(),
                height_bits: local_bounds.height().to_pixels().to_bits(),
                text: SnapshotString::from_wstr(text.as_wstr()),
                html_text: SnapshotString::from_wstr(html_text.as_wstr()),
                is_html: edit_text.is_html(),
                editable: edit_text.is_editable(),
                multiline: edit_text.is_multiline(),
                password: edit_text.is_password(),
                selectable: edit_text.is_selectable(),
                word_wrap: edit_text.is_word_wrap(),
                condense_white: edit_text.condense_white(),
                device_font: edit_text.is_device_font(),
                autosize,
                has_background: edit_text.has_background(),
                has_border: edit_text.has_border(),
                always_show_selection: edit_text.always_show_selection(),
                mouse_wheel_enabled: edit_text.is_mouse_wheel_enabled(),
                max_chars: edit_text.max_chars(),
                scroll: edit_text.scroll() as u64,
                hscroll_bits: edit_text.hscroll().to_bits(),
                selection: edit_text
                    .selection()
                    .map(|selection| (selection.from() as u64, selection.to() as u64)),
                default_text_format,
                text_format_spans,
                text_format_state_version: 1,
            }
        });
        let video_state = if let Some(video) = display_object
            .as_video()
            .filter(|video| video.object1().is_some())
        {
            match video.snapshot_archive_state() {
                Some(crate::display_object::VideoArchiveState {
                    width,
                    height,
                    source: crate::display_object::VideoArchiveSource::Swf { decoded_frame },
                }) => Some(Avm1VideoDisplaySnapshot {
                    width,
                    height,
                    decoded_frame,
                    net_stream_node: None,
                }),
                Some(crate::display_object::VideoArchiveState {
                    width,
                    height,
                    source: crate::display_object::VideoArchiveSource::NetStream(stream),
                }) => match (mc, graph.as_mut()) {
                    (Some(mc), Some(graph)) => {
                        let Some(crate::streams::NetStreamArchiveRoot::Avm1(object)) =
                            stream.cold_archive_root()
                        else {
                            return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
                        };
                        Some(Avm1VideoDisplaySnapshot {
                            width,
                            height,
                            decoded_frame: None,
                            net_stream_node: Some(object.snapshot_node(mc, &mut **graph)?),
                        })
                    }
                    _ => None,
                },
                Some(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
                None => Some(
                    video
                        .snapshot_idle_avm1_wrapper_size()
                        .map(|(width, height)| Avm1VideoDisplaySnapshot {
                            width,
                            height,
                            decoded_frame: None,
                            net_stream_node: None,
                        })
                        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?,
                ),
            }
        } else {
            None
        };
        let video_size = video_state
            .as_ref()
            .map(|state| [state.width, state.height]);
        let has_supported_avm1_wrapper = display_object.as_movie_clip().is_some()
            || display_object.as_avm1_button().is_some()
            || display_object.as_edit_text().is_some()
            || display_object.as_video().is_some();
        let avm1_object = match (mc, graph.as_mut(), has_supported_avm1_wrapper) {
            (Some(mc), Some(graph), true) => display_object
                .object1()
                .map(|object| object.snapshot_node(mc, &mut **graph))
                .transpose()?,
            _ => None,
        };
        result.push(DisplayTreeNodeSnapshot {
            path: path.clone(),
            character_id: display_object
                .as_video()
                .and_then(crate::display_object::Video::swf_character_id)
                .map(|id| format!("{id:?}"))
                .unwrap_or_else(|| format!("{:?}", display_object.id())),
            depth: format!("{:?}", display_object.depth()),
            avm1_object,
            avm2_stage_object: None,
            pending_removal: display_object.avm1_pending_removal(),
            avm1_removed: display_object.avm1_removed(),
            name: display_object
                .name()
                .map(|name| SnapshotString::from_wstr(name.as_wstr())),
            visible: display_object.visible(),
            matrix: DisplayMatrixSnapshot::from_matrix(display_object.base().matrix()),
            scale9_grid: {
                let grid = display_object.scaling_grid();
                Some([
                    grid.x_min.get(),
                    grid.y_min.get(),
                    grid.x_max.get(),
                    grid.y_max.get(),
                ])
            },
            scroll_rect: display_object.has_scroll_rect().then(|| {
                let rect = display_object.next_scroll_rect();
                [
                    rect.x_min.get(),
                    rect.y_min.get(),
                    rect.x_max.get(),
                    rect.y_max.get(),
                ]
            }),
            sound_transform: {
                let transform = display_object.base().sound_transform();
                Some([
                    transform.volume,
                    transform.left_to_left,
                    transform.left_to_right,
                    transform.right_to_left,
                    transform.right_to_right,
                ])
            },
            transformed_by_script: Some(display_object.transformed_by_script()),
            movie_clip,
            button_state,
            edit_text,
            video_size,
            video_state,
        });
        if let Some(container) = display_object.as_container() {
            for (index, child) in container.iter_render_list().enumerate() {
                path.push(
                    u32::try_from(index)
                        .map_err(|_| PlayerStateGraphError::UnsupportedRuntimeNode)?,
                );
                walk(child, path, seen, result, mc, graph)?;
                path.pop();
            }
        }
        seen.pop();
        Ok(())
    }

    let mut result = Vec::new();
    walk(
        stage,
        &mut Vec::new(),
        &mut Vec::new(),
        &mut result,
        mc,
        &mut graph,
    )?;
    Ok(result)
}

fn restore_display_tree<'gc>(
    stage: DisplayObject<'gc>,
    saved_nodes: &[DisplayTreeNodeSnapshot],
    context: &mut UpdateContext<'gc>,
    graph: &RestoredPlayerGraph<'gc>,
) -> Result<(), PlayerStateRestoreError> {
    let root = saved_nodes
        .iter()
        .find(|node| node.path.is_empty())
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
    if root.character_id != format!("{:?}", stage.id())
        || root.depth != format!("{:?}", stage.depth())
    {
        tracing::warn!("state display-tree root identity mismatch");
        return Err(PlayerStateRestoreError::UnsupportedRuntimeNode);
    }

    fn map_existing<'gc>(
        context: &mut UpdateContext<'gc>,
        graph: &RestoredPlayerGraph<'gc>,
        current: DisplayObject<'gc>,
        saved_parent_path: &[u32],
        saved_nodes: &[DisplayTreeNodeSnapshot],
        resolved: &mut HashMap<Vec<u32>, DisplayObject<'gc>>,
    ) -> Result<(), PlayerStateRestoreError> {
        if let Some(saved) = saved_nodes
            .iter()
            .find(|saved| saved.path == saved_parent_path)
        {
            match (current.as_avm1_button(), saved.button_state) {
                (Some(button), Some(state)) => {
                    let state = match state {
                        0 => ButtonState::Up,
                        1 => ButtonState::Over,
                        2 => ButtonState::Down,
                        _ => return Err(PlayerStateRestoreError::InvalidNodeData),
                    };
                    button.restore_state(state);
                }
                (None, Some(_)) => return Err(PlayerStateRestoreError::InvalidNodeData),
                _ => {}
            }
            if let Some(video_state) = saved.video_state.as_ref() {
                let video = current
                    .as_video()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let restored = if let Some(node_id) = video_state.net_stream_node {
                    let object = crate::avm1::Object::from_snapshot_node(graph, node_id)?;
                    let crate::avm1::NativeObject::NetStream(stream) = object.native() else {
                        return Err(PlayerStateRestoreError::InvalidNodeData);
                    };
                    let restored = video.restore_avm1_net_stream_state(
                        context,
                        video_state.width,
                        video_state.height,
                        stream,
                    );
                    restored
                } else {
                    video.restore_avm1_swf_state(
                        context,
                        video_state.width,
                        video_state.height,
                        video_state.decoded_frame,
                    )
                };
                if !restored {
                    return Err(PlayerStateRestoreError::InvalidNodeData);
                }
            } else if let Some([width, height]) = saved.video_size {
                current
                    .as_video()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                    .set_size(width, height);
            }
        }
        let Some(mut container) = current.as_container() else {
            if saved_nodes.iter().any(|saved| {
                saved.path.len() == saved_parent_path.len() + 1
                    && saved.path[..saved_parent_path.len()] == *saved_parent_path
            }) {
                tracing::warn!(path = ?saved_parent_path, "state display-tree saved children for a leaf");
                return Err(PlayerStateRestoreError::UnsupportedRuntimeNode);
            }
            return Ok(());
        };

        for (render_index, child) in container.iter_render_list().enumerate() {
            let child_id = format!("{:?}", child.id());
            let child_depth = format!("{:?}", child.depth());
            let saved_parent_children = saved_nodes.iter().filter(|saved| {
                saved.path.len() == saved_parent_path.len() + 1
                    && saved.path[..saved_parent_path.len()] == *saved_parent_path
            });
            let saved = saved_parent_children
                .clone()
                .find(|saved| saved.character_id == child_id && saved.depth == child_depth)
                .or_else(|| {
                    let child_name = child
                        .name()
                        .map(|name| SnapshotString::from_wstr(name.as_wstr()));
                    saved_parent_children.clone().find(|saved| {
                        saved.depth == child_depth
                            && saved.name == child_name
                            && saved.avm1_object.is_none()
                            && matches!(
                                child,
                                DisplayObject::LoaderDisplay(_) | DisplayObject::MovieClip(_)
                            )
                            && child.object2().is_some()
                    })
                })
                .or_else(|| {
                    let child_name = child
                        .name()
                        .map(|name| SnapshotString::from_wstr(name.as_wstr()));
                    saved_parent_children.into_iter().find(|saved| {
                        saved.character_id == child_id
                            && (saved.pending_removal || child.avm1_pending_removal())
                            && (saved.name == child_name
                                || saved.path.last().copied() == u32::try_from(render_index).ok())
                    })
                });
            let Some(saved) = saved else {
                tracing::info!(
                    parent_path = ?saved_parent_path,
                    child_id = %child_id,
                    child_depth = %child_depth,
                    "removing a live display child absent from the checkpoint"
                );
                container.remove_child(context, child);
                continue;
            };
            if resolved.insert(saved.path.clone(), child).is_some() {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            map_existing(context, graph, child, &saved.path, saved_nodes, resolved)?;
        }
        Ok(())
    }

    let mut resolved = HashMap::new();
    resolved.insert(Vec::new(), stage);
    map_existing(context, graph, stage, &[], saved_nodes, &mut resolved)?;

    for saved in saved_nodes.iter().filter(|saved| !saved.path.is_empty()) {
        if resolved.contains_key(&saved.path) {
            continue;
        }
        let parent_path = &saved.path[..saved.path.len() - 1];
        let parent = resolved.get(parent_path).copied().ok_or_else(|| {
            tracing::warn!(path = ?saved.path, "state display-tree parent was not resolved");
            PlayerStateRestoreError::UnsupportedRuntimeNode
        })?;
        let parent_container = parent.as_container().ok_or_else(|| {
            tracing::warn!(path = ?saved.path, "state display-tree parent is not a container");
            PlayerStateRestoreError::UnsupportedRuntimeNode
        })?;
        let depth = saved
            .depth
            .parse::<i32>()
            .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
        if parent_container.child_by_depth(depth).is_some() {
            tracing::warn!(path = ?saved.path, depth, "state display-tree target depth is occupied");
            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode);
        }
        let movie = parent.movie();
        let child = if let Some(node_id) = saved.avm2_stage_object {
            let stage_object = crate::avm2::player_state::restore_object_root(graph, node_id)?
                .as_stage_object()
                .ok_or(PlayerStateRestoreError::NodeTypeMismatch)?;
            let display_object = stage_object.display_object();
            if display_object.as_video().is_none() {
                return Err(PlayerStateRestoreError::NodeTypeMismatch);
            }
            display_object
        } else {
            let character_id = saved
                .character_id
                .parse::<CharacterId>()
                .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
            if character_id == 0
                && let Some(edit_text) = &saved.edit_text
            {
                DisplayObject::from(EditText::new(
                    context,
                    movie,
                    0.0,
                    0.0,
                    f64::from_bits(edit_text.width_bits),
                    f64::from_bits(edit_text.height_bits),
                ))
            } else if character_id == 0 && saved.movie_clip.is_some() {
                let clip = MovieClip::new(movie, context.gc_context);
                clip.set_placed_by_avm1_script(true);
                DisplayObject::from(clip)
            } else {
                context
                    .library
                    .library_for_movie_mut(movie)
                    .instantiate_by_id(character_id, context.gc_context)
                    .ok_or_else(|| {
                        tracing::warn!(
                            path = ?saved.path,
                            character_id,
                            "state display-tree character is unavailable in the movie library"
                        );
                        PlayerStateRestoreError::UnsupportedRuntimeNode
                    })?
            }
        };
        parent_container.replace_at_depth(context, child, depth);
        if saved.avm2_stage_object.is_none() {
            child.post_instantiation(context, None, Instantiator::Movie, false);
        }
        resolved.insert(saved.path.clone(), child);
        // Instantiating a timeline container (notably a Button) can immediately
        // materialize its own authored children. Match those against the saved
        // manifest now so the later path pass reuses them instead of treating
        // their occupied depths as an unsupported conflict.
        map_existing(
            context,
            graph,
            child,
            &saved.path,
            saved_nodes,
            &mut resolved,
        )?;
    }

    for saved in saved_nodes {
        let display_object = resolved
            .get(&saved.path)
            .copied()
            .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
        let depth = saved
            .depth
            .parse::<i32>()
            .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
        let parent_path = &saved.path[..saved.path.len().saturating_sub(1)];
        let parent_container = if saved.path.is_empty() {
            None
        } else {
            Some(
                resolved
                    .get(parent_path)
                    .and_then(|parent| parent.as_container())
                    .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?,
            )
        };
        if display_object.depth() != depth {
            let mut parent_container =
                parent_container.ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            parent_container.remove_child_from_depth_list(context, display_object);
            parent_container.replace_at_depth(context, display_object, depth);
        }
        display_object.set_avm1_pending_removal(saved.pending_removal);
        display_object.set_avm1_removed(saved.avm1_removed);
        let name = saved
            .name
            .as_ref()
            .map(|name| {
                name.to_wstring()
                    .map(|name| AvmString::new(context.gc_context, name))
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)
            })
            .transpose()?;
        let base = display_object.base();
        let base_write = Gc::write(context.gc_context, base);
        DisplayObjectBase::set_name_state(&base_write, name);
        base.set_visible_state(saved.visible);
        base.set_matrix(saved.matrix.to_matrix());
        if let Some([x_min, y_min, x_max, y_max]) = saved.scale9_grid {
            display_object.set_scaling_grid(swf::Rectangle {
                x_min: swf::Twips::new(x_min),
                y_min: swf::Twips::new(y_min),
                x_max: swf::Twips::new(x_max),
                y_max: swf::Twips::new(y_max),
            });
        }
        if let Some([x_min, y_min, x_max, y_max]) = saved.scroll_rect {
            display_object.set_next_scroll_rect(swf::Rectangle {
                x_min: swf::Twips::new(x_min),
                y_min: swf::Twips::new(y_min),
                x_max: swf::Twips::new(x_max),
                y_max: swf::Twips::new(y_max),
            });
            display_object.set_has_scroll_rect(true);
        } else {
            display_object.set_has_scroll_rect(false);
        }
        if let Some(
            [
                volume,
                left_to_left,
                left_to_right,
                right_to_left,
                right_to_right,
            ],
        ) = saved.sound_transform
        {
            base.set_sound_transform(crate::display_object::SoundTransform {
                volume,
                left_to_left,
                left_to_right,
                right_to_left,
                right_to_right,
            });
        }
        if let Some(transformed_by_script) = saved.transformed_by_script {
            display_object.set_transformed_by_script(transformed_by_script);
        }
        if let Some(timeline) = saved.movie_clip {
            let clip = display_object
                .as_movie_clip()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            clip.set_current_frame(timeline.current_frame);
            clip.set_tag_stream_position(timeline.tag_stream_pos);
            if timeline.frames_loaded >= 0 {
                clip.set_cur_preload_frame(
                    timeline
                        .frames_loaded
                        .saturating_add(1)
                        .clamp(0, i32::from(u16::MAX)) as u16,
                );
            }
            if timeline.playing {
                clip.play();
            } else {
                clip.stop(context);
            }
        } else if display_object.as_movie_clip().is_some() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        if let Some(saved_edit_text) = &saved.edit_text {
            let edit_text = display_object
                .as_edit_text()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let text = saved_edit_text
                .text
                .to_wstring()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let html_text = saved_edit_text
                .html_text
                .to_wstring()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            edit_text.set_is_html(saved_edit_text.is_html);
            if let Some(format) = saved_edit_text
                .default_text_format
                .as_ref()
                .and_then(TextFormatSnapshot::to_format)
            {
                edit_text.set_new_text_format(format);
            }
            if saved_edit_text.is_html {
                edit_text.set_html_text(html_text.as_wstr(), context);
            } else {
                edit_text.set_text(text.as_wstr(), context);
            }
            for span in &saved_edit_text.text_format_spans {
                let from = usize::try_from(span.start)
                    .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
                let to = usize::try_from(span.end)
                    .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
                let format = span
                    .format
                    .to_format()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                edit_text.set_text_format(from, to, format, context);
            }
            edit_text.set_editable(saved_edit_text.editable);
            edit_text.set_multiline(saved_edit_text.multiline, context);
            edit_text.set_password(saved_edit_text.password, context);
            edit_text.set_selectable(saved_edit_text.selectable);
            edit_text.set_word_wrap(saved_edit_text.word_wrap, context);
            edit_text.set_condense_white(saved_edit_text.condense_white);
            edit_text.set_is_device_font(context, saved_edit_text.device_font);
            edit_text.set_autosize(
                match saved_edit_text.autosize {
                    0 => crate::display_object::AutoSizeMode::None,
                    1 => crate::display_object::AutoSizeMode::Left,
                    2 => crate::display_object::AutoSizeMode::Center,
                    3 => crate::display_object::AutoSizeMode::Right,
                    _ => return Err(PlayerStateRestoreError::InvalidNodeData),
                },
                context,
            );
            edit_text.set_width(context, f64::from_bits(saved_edit_text.width_bits));
            edit_text.set_height(context, f64::from_bits(saved_edit_text.height_bits));
            edit_text.set_has_background(saved_edit_text.has_background);
            edit_text.set_has_border(saved_edit_text.has_border);
            edit_text.set_always_show_selection(saved_edit_text.always_show_selection);
            edit_text.set_mouse_wheel_enabled(saved_edit_text.mouse_wheel_enabled);
            edit_text.set_max_chars(saved_edit_text.max_chars);
            let scroll = usize::try_from(saved_edit_text.scroll)
                .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
            edit_text.restore_checkpoint_scroll_state(
                scroll,
                f64::from_bits(saved_edit_text.hscroll_bits),
            );
            let selection = saved_edit_text
                .selection
                .map(|(from, to)| -> Result<_, PlayerStateRestoreError> {
                    Ok(crate::display_object::TextSelection::for_range(
                        usize::try_from(from)
                            .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?,
                        usize::try_from(to)
                            .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?,
                    ))
                })
                .transpose()?;
            edit_text.set_selection(selection);
        } else if display_object.as_edit_text().is_some() {
            // Schema-35 and earlier snapshots retain target EditText data.
        }
        if let Some(object_id) = saved.avm1_object {
            let native = match graph.type_tag(object_id) {
                Some(crate::avm1::object::DISPLAY_OBJECT_SNAPSHOT_TYPE_TAG) => {
                    NativeObject::MovieClip(
                        display_object
                            .as_movie_clip()
                            .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                    )
                }
                Some(crate::avm1::object::BUTTON_SNAPSHOT_TYPE_TAG) => NativeObject::Button(
                    display_object
                        .as_avm1_button()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                ),
                Some(crate::avm1::object::EDIT_TEXT_SNAPSHOT_TYPE_TAG) => NativeObject::EditText(
                    display_object
                        .as_edit_text()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                ),
                Some(crate::avm1::object::VIDEO_SNAPSHOT_TYPE_TAG) => NativeObject::Video(
                    display_object
                        .as_video()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                ),
                _ => return Err(PlayerStateRestoreError::NodeTypeMismatch),
            };
            let object = Object::from_snapshot_node(graph, object_id)?;
            let current_object = display_object
                .object1()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            object.restore_display_object_prototype(context.gc_context, current_object);
            object.set_native(context.gc_context, native);
            match native {
                NativeObject::MovieClip(clip) => clip.restore_object1(context.gc_context, object),
                NativeObject::Button(button) => button.restore_object1(context.gc_context, object),
                NativeObject::EditText(edit_text) => {
                    edit_text.set_object(Some(object.into()), context.gc_context)
                }
                NativeObject::Video(video) => video.restore_object1(context, object),
                _ => return Err(PlayerStateRestoreError::NodeTypeMismatch),
            }
        }
        display_object.invalidate_cached_bitmap();
    }

    // Depth restoration can itself alter render order (pending AVM1 removals
    // live at negative depths), so apply archived paths after all state fields.
    let parent_paths = saved_nodes
        .iter()
        .filter(|parent| {
            saved_nodes.iter().any(|child| {
                child.path.len() == parent.path.len() + 1
                    && child.path[..parent.path.len()] == parent.path
            })
        })
        .map(|parent| parent.path.clone())
        .collect::<Vec<_>>();
    for parent_path in parent_paths {
        let parent = resolved
            .get(&parent_path)
            .copied()
            .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
        let mut container = parent
            .as_container()
            .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
        let mut saved_children = saved_nodes
            .iter()
            .filter(|child| {
                child.path.len() == parent_path.len() + 1
                    && child.path[..parent_path.len()] == parent_path
            })
            .collect::<Vec<_>>();
        saved_children.sort_by_key(|child| child.path[parent_path.len()]);
        if container.iter_render_list().count() != saved_children.len() {
            tracing::warn!(path = ?parent_path, "state display-tree child count did not reconcile");
            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode);
        }
        for (index, saved_child) in saved_children.into_iter().enumerate() {
            let child = resolved
                .get(&saved_child.path)
                .copied()
                .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
            let current_index = container
                .iter_render_list()
                .position(|current| DisplayObject::ptr_eq(current, child))
                .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
            if current_index != index {
                container.swap_at_index(context, current_index, index);
            }
        }
        container
            .raw_container_mut(context.gc())
            .update_pending_removals();
    }

    let restored = snapshot_display_tree(stage)
        .map_err(|_| PlayerStateRestoreError::UnsupportedRuntimeNode)?;
    if restored.len() != saved_nodes.len()
        || restored.iter().zip(saved_nodes).any(|(actual, saved)| {
            actual.path != saved.path
                || actual.character_id != saved.character_id
                || actual.depth != saved.depth
                || actual.pending_removal != saved.pending_removal
                || actual.avm1_removed != saved.avm1_removed
        })
    {
        tracing::warn!(
            saved_nodes = saved_nodes.len(),
            restored_nodes = restored.len(),
            "state display-tree reconstruction did not match the archive"
        );
        return Err(PlayerStateRestoreError::UnsupportedRuntimeNode);
    }
    Ok(())
}

#[derive(Collect)]
#[collect(no_drop)]
pub struct Avm1<'gc> {
    /// The Flash Player version we're emulating.
    player_version: PlayerVersion,

    /// The constant pool to use for new activations from code sources that
    /// don't close over the constant pool they were defined with.
    constant_pool: Gc<'gc, Vec<Value<'gc>>>,

    /// The global environment, dependent on the ambient SWF version.
    env_case_sensitive: GlobalEnv<'gc>,
    env_case_insensitive: GlobalEnv<'gc>,

    /// DisplayObject property map.
    display_properties: stage_object::DisplayPropertyMap<'gc>,

    /// The operand stack (shared across functions).
    stack: Vec<Value<'gc>>,

    /// The register slots (also shared across functions).
    /// `ActionDefineFunction2` defined functions do not use these slots.
    registers: [Value<'gc>; 4],

    /// If a serious error has occurred, or a user has requested it, the AVM may be halted.
    /// This will completely prevent any further actions from being executed.
    halted: bool,

    /// The maximum amount of functions that can be called before a `Error::FunctionRecursionLimit`
    /// is raised. This defaults to 256 but can be changed per movie.
    max_recursion_depth: u16,

    /// Whether a Mouse listener has been registered.
    /// Used to prevent scrolling on web.
    has_mouse_listener: bool,

    /// The list of all movie clips in execution order.
    clip_exec_list: Option<MovieClip<'gc>>,

    /// If getBounds / getRect is called on a MovieClip with invalid bounds and the
    /// target space is identical to the origin space, but the target is not the
    /// MovieClip itself, the call can return either the default invalid rectangle
    /// (all corners have 0x7ffffff twips) or a special invalid bounds rectangle (all
    /// corners have 0x8000000 twips).
    ///
    /// This boolean is used in this situation. If it's true, the special invalid
    /// bounds rectangle is returned instead of the default invalid rectangle.
    ///
    /// This boolean is set to true if getBounds or getRect is called on a MovieClip
    /// with activation SWF version >= 8 or root movie SWF version >= 8. It is an
    /// internal state changing irreversibly. This means that the getBounds result
    /// of a MovieClip can change by calling getBounds on a different MovieClip.
    ///
    /// More examples of this are in the movieclip_invalid_get_bounds_X tests.
    use_new_invalid_bounds_value: bool,

    /// The prototype objects that the lazily defined properties of a native
    /// class have already been defined on, see
    /// `avm1::property_decl::define_lazy_proto_properties`.
    lazy_initialized_prototypes: Vec<ObjectWeak<'gc>>,
}

/// Snapshot of AVM1 execution values, pending actions, and interpreter flags.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Avm1RuntimeSnapshot {
    stack: Vec<Avm1ValueSnapshot>,
    registers: Vec<Avm1ValueSnapshot>,
    constant_pool: Vec<Avm1ValueSnapshot>,
    global_case_sensitive: Vec<Avm1GlobalBindingSnapshot>,
    global_case_insensitive: Vec<Avm1GlobalBindingSnapshot>,
    /// Structural/timeline manifest required to safely resolve clip paths.
    display_tree: Vec<DisplayTreeNodeSnapshot>,
    /// Display-list child-index paths in AVM1 execution order.
    clip_exec_paths: Vec<Vec<u32>>,
    /// Clip execution entries that are not necessarily reachable from the
    /// current display tree.
    #[cfg_attr(feature = "serde", serde(default))]
    clip_exec_entries: Vec<ClipExecEntrySnapshot>,
    /// Detached AVM1 display roots retained by script objects or MovieClipLoader.
    #[cfg_attr(feature = "serde", serde(default))]
    detached_display_roots: Vec<DetachedDisplayRootSnapshot>,
    /// AVM1 action work waiting at the frame boundary.
    #[cfg_attr(feature = "serde", serde(default))]
    action_queue: Vec<QueuedActionSnapshot>,
    /// Bytecode-backed function objects whose global scope placeholders must be rebound.
    #[cfg_attr(feature = "serde", serde(default))]
    function_object_ids: Vec<NodeId>,
    /// Native callables referenced through global aliases; restored from the new Player's globals.
    #[cfg_attr(feature = "serde", serde(default))]
    external_callable_bindings: Vec<ExternalCallableBindingSnapshot>,
    /// Distinct runtime-created function objects and their canonical native code nodes.
    #[cfg_attr(feature = "serde", serde(default))]
    native_callable_aliases: Vec<NativeCallableAliasSnapshot>,
    halted: bool,
    max_recursion_depth: u16,
    has_mouse_listener: bool,
    use_new_invalid_bounds_value: bool,
}

impl Avm1RuntimeSnapshot {
    pub(crate) fn add_detached_display_root<'gc>(
        &mut self,
        root: DisplayObject<'gc>,
        object_id: NodeId,
        mc: &Mutation<'gc>,
        graph: &mut PlayerStateGraphBuilder,
    ) -> Result<(), PlayerStateGraphError> {
        if self.has_detached_display_root(object_id) {
            return Ok(());
        }
        let type_tag = match root {
            DisplayObject::MovieClip(_) => crate::avm1::object::DISPLAY_OBJECT_SNAPSHOT_TYPE_TAG,
            DisplayObject::Avm1Button(_) => crate::avm1::object::BUTTON_SNAPSHOT_TYPE_TAG,
            DisplayObject::EditText(_) => crate::avm1::object::EDIT_TEXT_SNAPSHOT_TYPE_TAG,
            DisplayObject::Video(_) => crate::avm1::object::VIDEO_SNAPSHOT_TYPE_TAG,
            _ => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let display_tree = snapshot_display_tree_with_avm1(root, mc, graph)?;
        let root_node = display_tree
            .iter()
            .find(|node| node.path.is_empty())
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        let root_character_id = root_node.character_id.parse::<u16>().ok();
        if root_node.avm1_object != Some(object_id)
            || root_character_id.is_none()
            || (root_character_id == Some(0)
                && !((type_tag == crate::avm1::object::EDIT_TEXT_SNAPSHOT_TYPE_TAG
                    && root_node.edit_text.is_some())
                    || (type_tag == crate::avm1::object::DISPLAY_OBJECT_SNAPSHOT_TYPE_TAG
                        && root_node.movie_clip.is_some())))
        {
            return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
        }
        self.detached_display_roots
            .push(DetachedDisplayRootSnapshot {
                object_id,
                type_tag: type_tag.to_owned(),
                display_tree,
            });
        graph.add_root(object_id);
        Ok(())
    }

    pub(crate) fn has_detached_display_root(&self, node_id: NodeId) -> bool {
        self.detached_display_roots
            .iter()
            .any(|root| root.object_id == node_id)
            || self.clip_exec_entries.iter().any(|entry| {
                let ClipExecEntrySnapshot::DetachedClip { display_tree } = entry else {
                    return false;
                };
                display_tree
                    .iter()
                    .find(|node| node.path.is_empty())
                    .is_some_and(|root| root.avm1_object == Some(node_id))
            })
    }

    fn has_clip_exec_node(&self, node_id: NodeId) -> bool {
        self.clip_exec_entries.iter().any(|entry| {
            let ClipExecEntrySnapshot::DetachedClip { display_tree } = entry else {
                return false;
            };
            display_tree
                .iter()
                .find(|node| node.path.is_empty())
                .is_some_and(|node| node.avm1_object == Some(node_id))
        })
    }

    /// Bind AVM2 display nodes captured alongside this runtime.
    pub(crate) fn bind_avm2_stage_objects(&mut self, nodes: &HashMap<Vec<u32>, NodeId>) {
        for display in &mut self.display_tree {
            display.avm2_stage_object = nodes.get(&display.path).copied();
        }
    }

    /// Include native aliases discovered by an additional caller-owned root
    /// after the ordinary Player roots have been captured.
    pub(crate) fn refresh_native_callable_aliases(
        &mut self,
        graph: &PlayerStateGraphBuilder,
    ) -> Result<(), PlayerStateGraphError> {
        self.native_callable_aliases = graph
            .node_ids_with_type_tag(crate::avm1::object::NATIVE_FUNCTION_ALIAS_SNAPSHOT_TYPE_TAG)
            .into_iter()
            .map(|node_id| {
                let code_node = graph
                    .strong_refs_for_node(node_id)
                    .and_then(|refs| refs.first())
                    .copied()
                    .ok_or(PlayerStateGraphError::UnsupportedNativeCallable)?;
                Ok(NativeCallableAliasSnapshot { node_id, code_node })
            })
            .collect::<Result<Vec<_>, PlayerStateGraphError>>()?;
        Ok(())
    }

    /// Capture AVM1 values and register any referenced nodes in the graph.
    pub fn capture<'gc>(
        avm1: &Avm1<'gc>,
        stage: DisplayObject<'gc>,
        action_queue: &ActionQueue<'gc>,
        mc: &Mutation<'gc>,
        graph: &mut PlayerStateGraphBuilder,
    ) -> Result<Self, PlayerStateGraphError> {
        let mut external_callable_bindings = avm1
            .env_case_sensitive
            .snapshot_external_callables(mc, true, graph)?;
        external_callable_bindings.extend(
            avm1.env_case_insensitive
                .snapshot_external_callables(mc, false, graph)?,
        );
        let stack = avm1
            .stack
            .iter()
            .copied()
            .map(|value| Avm1ValueSnapshot::capture(value, mc, graph))
            .collect::<Result<_, _>>()?;
        let registers = avm1
            .registers
            .iter()
            .copied()
            .map(|value| Avm1ValueSnapshot::capture(value, mc, graph))
            .collect::<Result<_, _>>()?;
        let constant_pool = avm1
            .constant_pool
            .iter()
            .copied()
            .map(|value| Avm1ValueSnapshot::capture(value, mc, graph))
            .collect::<Result<_, _>>()?;
        let global_case_sensitive = avm1.env_case_sensitive.snapshot_user_globals(mc, graph)?;
        let global_case_insensitive = avm1.env_case_insensitive.snapshot_user_globals(mc, graph)?;
        let display_tree = snapshot_display_tree_with_avm1(stage, mc, graph)?;
        let clip_exec_entries = snapshot_clip_exec_entries(avm1, stage, mc, graph)?;
        #[cfg(feature = "serde")]
        let detached_display_roots =
            snapshot_detached_display_roots(graph, &display_tree, &clip_exec_entries)?;
        #[cfg(not(feature = "serde"))]
        let detached_display_roots = Vec::new();
        let action_queue = snapshot_action_queue(avm1, action_queue, stage, mc, graph)?;
        let function_object_ids =
            graph.node_ids_with_type_tag(crate::avm1::object::FUNCTION_OBJECT_SNAPSHOT_TYPE_TAG);
        let native_callable_aliases = graph
            .node_ids_with_type_tag(crate::avm1::object::NATIVE_FUNCTION_ALIAS_SNAPSHOT_TYPE_TAG)
            .into_iter()
            .map(|node_id| {
                let code_node = graph
                    .strong_refs_for_node(node_id)
                    .and_then(|refs| refs.first())
                    .copied()
                    .ok_or(PlayerStateGraphError::UnsupportedNativeCallable)?;
                Ok(NativeCallableAliasSnapshot { node_id, code_node })
            })
            .collect::<Result<Vec<_>, PlayerStateGraphError>>()?;
        Ok(Self {
            stack,
            registers,
            constant_pool,
            global_case_sensitive,
            global_case_insensitive,
            display_tree,
            detached_display_roots,
            function_object_ids,
            external_callable_bindings,
            native_callable_aliases,
            clip_exec_paths: Vec::new(),
            clip_exec_entries,
            action_queue,
            halted: avm1.halted,
            max_recursion_depth: avm1.max_recursion_depth,
            has_mouse_listener: avm1.has_mouse_listener,
            use_new_invalid_bounds_value: avm1.use_new_invalid_bounds_value,
        })
    }

    /// Strong graph edges owned directly by the interpreter values.
    pub fn root_node_ids(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.stack
            .iter()
            .chain(self.registers.iter())
            .chain(self.constant_pool.iter())
            .filter_map(Avm1ValueSnapshot::strong_node_id)
            .chain(self.display_tree.iter().filter_map(|node| node.avm1_object))
            .chain(self.display_tree.iter().filter_map(|node| {
                node.video_state
                    .as_ref()
                    .and_then(|state| state.net_stream_node)
            }))
            .chain(self.clip_exec_entries.iter().flat_map(|entry| {
                match entry {
                    ClipExecEntrySnapshot::DetachedClip { display_tree } => display_tree
                        .iter()
                        .flat_map(|node| {
                            [
                                node.video_state
                                    .as_ref()
                                    .and_then(|state| state.net_stream_node),
                                node.avm1_object,
                            ]
                            .into_iter()
                            .flatten()
                        })
                        .collect::<Vec<_>>(),
                    _ => Vec::new(),
                }
            }))
            .chain(self.detached_display_roots.iter().flat_map(|root| {
                std::iter::once(root.object_id).chain(root.display_tree.iter().flat_map(|node| {
                    [
                        node.video_state
                            .as_ref()
                            .and_then(|state| state.net_stream_node),
                        node.avm1_object,
                    ]
                    .into_iter()
                    .flatten()
                }))
            }))
            .chain(self.function_object_ids.iter().copied())
            .chain(
                self.action_queue
                    .iter()
                    .flat_map(QueuedActionSnapshot::root_node_ids),
            )
            .chain(
                self.external_callable_bindings
                    .iter()
                    .map(|binding| binding.node_id),
            )
            .chain(
                self.native_callable_aliases
                    .iter()
                    .map(|alias| alias.node_id),
            )
            .chain(
                self.global_case_sensitive
                    .iter()
                    .chain(self.global_case_insensitive.iter())
                    .flat_map(|binding| {
                        binding
                            .value
                            .as_ref()
                            .and_then(Avm1ValueSnapshot::strong_node_id)
                            .into_iter()
                            .chain(binding.getter)
                            .chain(binding.setter)
                    }),
            )
    }

    /// Ensure AVM1 runtime roots use AVM1-owned shells and linked Video nodes
    /// are rooted as AVM2 StageObjects. Missing IDs are rejected by archive validation.
    pub(crate) fn validate_root_node_types(
        &self,
        node_types: &HashMap<NodeId, &str>,
        graph_roots: &[NodeId],
    ) -> bool {
        self.root_node_ids().all(|id| {
            node_types
                .get(&id)
                .is_none_or(|tag| tag.starts_with("avm1."))
        }) && self.function_object_ids.iter().all(|id| {
            node_types.get(id).copied()
                == Some(crate::avm1::object::FUNCTION_OBJECT_SNAPSHOT_TYPE_TAG)
        }) && self.external_callable_bindings.iter().all(|binding| {
            node_types.get(&binding.node_id).copied()
                == Some(crate::avm1::object::EXTERNAL_FUNCTION_SNAPSHOT_TYPE_TAG)
        }) && self.native_callable_aliases.iter().all(|alias| {
            node_types.get(&alias.node_id).copied()
                == Some(crate::avm1::object::NATIVE_FUNCTION_ALIAS_SNAPSHOT_TYPE_TAG)
                && node_types.get(&alias.code_node).copied()
                    == Some(crate::avm1::object::EXTERNAL_FUNCTION_SNAPSHOT_TYPE_TAG)
        }) && self
            .detached_display_roots
            .iter()
            .all(|root| node_types.get(&root.object_id).copied() == Some(root.type_tag.as_str()))
            && self
                .display_tree
                .iter()
                .chain(
                    self.detached_display_roots
                        .iter()
                        .flat_map(|root| root.display_tree.iter()),
                )
                .all(|node| {
                    node.avm2_stage_object.is_none_or(|id| {
                        graph_roots.contains(&id)
                            && node_types.get(&id).copied()
                                == Some("ruffle.avm2.character_stage_object.v1")
                    }) && node.edit_text.as_ref().is_none_or(|_| {
                        node.avm1_object.is_some_and(|id| {
                            node_types.get(&id).copied()
                                == Some(crate::avm1::object::EDIT_TEXT_SNAPSHOT_TYPE_TAG)
                        })
                    }) && node.video_state.as_ref().is_none_or(|state| {
                        state.net_stream_node.is_none_or(|id| {
                            graph_roots.contains(&id)
                                && node_types.get(&id).copied()
                                    == Some(crate::avm1::object::OBJECT_SNAPSHOT_TYPE_TAG)
                        })
                    })
                })
    }

    /// Validate every on-tree clip/action path against the archived display
    /// manifest before restore mutates the target tree or runtime queues.
    pub(crate) fn validate_display_path_dependencies(&self) -> bool {
        let manifest_paths = self
            .display_tree
            .iter()
            .map(|node| node.path.clone())
            .collect::<HashSet<_>>();
        if manifest_paths.len() != self.display_tree.len() || !manifest_paths.contains(&Vec::new())
        {
            return false;
        }
        let mut child_indices = HashMap::<Vec<u32>, HashSet<u32>>::new();
        let mut child_depths = HashMap::<Vec<u32>, HashSet<i32>>::new();
        if self.display_tree.iter().any(|node| {
            node.path.len() > 512
                || node.depth.parse::<i32>().is_err()
                || node.button_state.is_some_and(|state| state > 2)
                || node
                    .edit_text
                    .as_ref()
                    .is_some_and(|edit_text| !edit_text.is_valid())
                || node
                    .video_size
                    .is_some_and(|[width, height]| width < 0 || height < 0)
                || node.video_state.as_ref().is_some_and(|state| {
                    !state.is_valid()
                        || node
                            .video_size
                            .is_some_and(|size| size != [state.width, state.height])
                })
                || node
                    .name
                    .as_ref()
                    .is_some_and(|name| name.to_wstring().is_none())
                || (!node.path.is_empty()
                    && (!manifest_paths.contains(&node.path[..node.path.len() - 1])
                        || !child_indices
                            .entry(node.path[..node.path.len() - 1].to_vec())
                            .or_default()
                            .insert(*node.path.last().unwrap())
                        || !child_depths
                            .entry(node.path[..node.path.len() - 1].to_vec())
                            .or_default()
                            .insert(node.depth.parse::<i32>().unwrap())))
        }) {
            return false;
        }
        if child_indices.values().any(|indices| {
            indices.iter().max().is_some_and(|max_index| {
                u64::try_from(indices.len()).ok() != Some(u64::from(*max_index) + 1)
            })
        }) {
            return false;
        }

        let movie_clip_paths = self
            .display_tree
            .iter()
            .filter(|node| node.movie_clip.is_some())
            .map(|node| node.path.clone())
            .collect::<HashSet<_>>();
        if self
            .clip_exec_paths
            .iter()
            .any(|path| !movie_clip_paths.contains(path))
            || self.clip_exec_entries.iter().any(|entry| {
                matches!(entry, ClipExecEntrySnapshot::DisplayPath(path) if !movie_clip_paths.contains(path))
            })
        {
            return false;
        }

        fn valid_detached_display_tree(nodes: &[DisplayTreeNodeSnapshot]) -> bool {
            let paths = nodes
                .iter()
                .map(|node| node.path.clone())
                .collect::<HashSet<_>>();
            if paths.len() != nodes.len() || !paths.contains(&Vec::new()) {
                return false;
            }
            let mut child_indices = HashMap::<Vec<u32>, HashSet<u32>>::new();
            let mut child_depths = HashMap::<Vec<u32>, HashSet<i32>>::new();
            for node in nodes {
                let Some(depth) = node.depth.parse::<i32>().ok() else {
                    return false;
                };
                if node.path.len() > 512
                    || node.character_id.parse::<u16>().is_err()
                    || node.button_state.is_some_and(|state| state > 2)
                    || node
                        .edit_text
                        .as_ref()
                        .is_some_and(|edit_text| !edit_text.is_valid())
                    || node
                        .video_size
                        .is_some_and(|[width, height]| width < 0 || height < 0)
                    || node.video_state.as_ref().is_some_and(|state| {
                        !state.is_valid()
                            || node
                                .video_size
                                .is_some_and(|size| size != [state.width, state.height])
                    })
                    || node
                        .name
                        .as_ref()
                        .is_some_and(|name| name.to_wstring().is_none())
                {
                    return false;
                }
                if !node.path.is_empty() {
                    let parent = &node.path[..node.path.len() - 1];
                    if !paths.contains(parent)
                        || !child_indices
                            .entry(parent.to_vec())
                            .or_default()
                            .insert(*node.path.last().unwrap())
                        || !child_depths
                            .entry(parent.to_vec())
                            .or_default()
                            .insert(depth)
                    {
                        return false;
                    }
                }
            }
            !child_indices.values().any(|indices| {
                indices.iter().max().is_some_and(|max_index| {
                    u64::try_from(indices.len()).ok() != Some(u64::from(*max_index) + 1)
                })
            })
        }

        let clip_exec_count = if self.clip_exec_entries.is_empty() {
            self.clip_exec_paths.len()
        } else {
            self.clip_exec_entries.len()
        };
        if self.clip_exec_entries.iter().any(|entry| {
            matches!(entry, ClipExecEntrySnapshot::DetachedClip { display_tree } if !valid_detached_display_tree(display_tree))
        }) || self.detached_display_roots.iter().any(|root| {
            !matches!(
                root.type_tag.as_str(),
                crate::avm1::object::DISPLAY_OBJECT_SNAPSHOT_TYPE_TAG
                    | crate::avm1::object::BUTTON_SNAPSHOT_TYPE_TAG
                    | crate::avm1::object::EDIT_TEXT_SNAPSHOT_TYPE_TAG
                    | crate::avm1::object::VIDEO_SNAPSHOT_TYPE_TAG
            ) || root
                .display_tree
                .iter()
                .find(|node| node.path.is_empty())
                .is_none_or(|node| node.avm1_object != Some(root.object_id))
                || !valid_detached_display_tree(&root.display_tree)
        }) || self.action_queue.iter().any(|action| {
            matches!(
                action.clip_target,
                ActionTargetSnapshot::ClipExecIndex(index)
                    if usize::try_from(index).ok().is_none_or(|index| index >= clip_exec_count)
            )
        }) {
            return false;
        }

        self.action_queue
            .iter()
            .all(|action| match &action.clip_target {
                ActionTargetSnapshot::DisplayPath(path) => manifest_paths.contains(path),
                ActionTargetSnapshot::ClipExecIndex(_) => true,
            })
    }

    /// Preflight detached clip-execution roots that may need to be instantiated
    /// from the target root movie after graph restoration.
    pub(crate) fn preflight_detached_clip_exec_roots<'gc>(
        &self,
        stage: DisplayObject<'gc>,
        mut target_clip_exec_list: Option<MovieClip<'gc>>,
        mut can_instantiate: impl FnMut(CharacterId) -> bool,
    ) -> bool {
        let mut target_detached = Vec::new();
        let mut target_seen = Vec::new();
        while let Some(clip) = target_clip_exec_list {
            let display_object = DisplayObject::from(clip);
            if target_seen
                .iter()
                .any(|seen| DisplayObject::ptr_eq(*seen, display_object))
            {
                return false;
            }
            target_seen.push(display_object);
            let mut path = Vec::new();
            if !find_display_path(stage, display_object, &mut path) {
                target_detached.push(clip);
            }
            target_clip_exec_list = clip.next_avm1_clip();
        }

        let mut used_target_clips = Vec::new();
        self.clip_exec_entries.iter().all(|entry| {
            let ClipExecEntrySnapshot::DetachedClip { display_tree } = entry else {
                return true;
            };
            let mut roots = display_tree.iter().filter(|node| node.path.is_empty());
            let Some(root) = roots.next() else {
                return false;
            };
            if roots.next().is_some()
                || root.depth.parse::<i32>().is_err()
                || root
                    .name
                    .as_ref()
                    .is_some_and(|name| name.to_wstring().is_none())
            {
                return false;
            }
            let mut matching_targets = target_detached.iter().copied().filter(|clip| {
                !used_target_clips.iter().any(|used: &MovieClip<'gc>| {
                    DisplayObject::ptr_eq(DisplayObject::from(*used), DisplayObject::from(*clip))
                }) && detached_clip_identity_matches(root, *clip)
            });
            if let Some(target_clip) = matching_targets.next() {
                if matching_targets.next().is_none() {
                    used_target_clips.push(target_clip);
                    return true;
                }
            }
            root.character_id
                .parse::<CharacterId>()
                .ok()
                .filter(|character_id| *character_id != 0)
                .is_some_and(&mut can_instantiate)
        })
    }

    /// Preflight standalone AVM1 display roots against the cold
    /// Player's root movie before any display or graph state is restored.
    pub(crate) fn preflight_detached_display_roots(
        &self,
        node_types: &HashMap<NodeId, &str>,
        mut has_character: impl FnMut(CharacterId, &'static str) -> bool,
    ) -> bool {
        fn node_kind(
            node: &DisplayTreeNodeSnapshot,
            node_types: &HashMap<NodeId, &str>,
            root_kind: Option<&'static str>,
        ) -> Option<&'static str> {
            if node.path.is_empty() {
                return root_kind;
            }
            match node.avm1_object {
                Some(id) => match node_types.get(&id).copied()? {
                    crate::avm1::object::DISPLAY_OBJECT_SNAPSHOT_TYPE_TAG
                        if node.movie_clip.is_some() =>
                    {
                        Some("movie_clip")
                    }
                    crate::avm1::object::VIDEO_SNAPSHOT_TYPE_TAG if node.movie_clip.is_none() => {
                        Some("video")
                    }
                    crate::avm1::object::BUTTON_SNAPSHOT_TYPE_TAG if node.movie_clip.is_none() => {
                        Some("button")
                    }
                    crate::avm1::object::EDIT_TEXT_SNAPSHOT_TYPE_TAG
                        if node.movie_clip.is_none() =>
                    {
                        Some("edit_text")
                    }
                    _ => None,
                },
                None if node.movie_clip.is_some() => Some("movie_clip"),
                None => Some("any"),
            }
        }

        self.detached_display_roots.iter().all(|root| {
            let root_kind = match root.type_tag.as_str() {
                crate::avm1::object::DISPLAY_OBJECT_SNAPSHOT_TYPE_TAG => "movie_clip",
                crate::avm1::object::BUTTON_SNAPSHOT_TYPE_TAG => "button",
                crate::avm1::object::EDIT_TEXT_SNAPSHOT_TYPE_TAG => "edit_text",
                crate::avm1::object::VIDEO_SNAPSHOT_TYPE_TAG => "video",
                _ => return false,
            };
            if node_types.get(&root.object_id).copied() != Some(root.type_tag.as_str()) {
                return false;
            }
            root.display_tree.iter().all(|node| {
                let Some(character_id) = node.character_id.parse::<CharacterId>().ok() else {
                    return false;
                };
                let Some(kind) = node_kind(node, node_types, Some(root_kind)) else {
                    return false;
                };
                if character_id == 0 {
                    (kind == "edit_text" && node.edit_text.is_some())
                        || (kind == "movie_clip" && node.movie_clip.is_some())
                } else {
                    has_character(character_id, kind)
                }
            })
        })
    }

    /// Validate detached subtree character references against the movie that
    /// owns each saved parent. Existing target Loaders supply their loaded
    /// movie; newly materialized ordinary clips inherit their parent's movie.
    /// An absent nested LoaderDisplay can switch ownership only through one
    /// exact, strongly reachable detached-root path in the archive.
    pub(crate) fn preflight_detached_clip_exec_character_templates<'gc>(
        &self,
        stage: DisplayObject<'gc>,
        mut target_clip_exec_list: Option<MovieClip<'gc>>,
        node_types: &HashMap<NodeId, &str>,
        archived_detached_loader_movies: &[(DisplayObjectPathSnapshot, usize)],
        mut archived_movie_for_root: impl FnMut(CharacterId) -> Option<usize>,
        mut has_character: impl FnMut(DetachedCharacterMovie<'gc>, CharacterId, &'static str) -> bool,
    ) -> bool {
        let mut target_detached = Vec::new();
        let mut target_seen = Vec::new();
        while let Some(clip) = target_clip_exec_list {
            let display_object = DisplayObject::from(clip);
            if target_seen
                .iter()
                .any(|seen| DisplayObject::ptr_eq(*seen, display_object))
            {
                return false;
            }
            target_seen.push(display_object);
            let mut path = Vec::new();
            if !find_display_path(stage, display_object, &mut path) {
                target_detached.push(clip);
            }
            target_clip_exec_list = clip.next_avm1_clip();
        }

        fn character_kind(
            node: &DisplayTreeNodeSnapshot,
            node_types: &HashMap<NodeId, &str>,
        ) -> Option<&'static str> {
            match node.avm1_object {
                Some(id) => match node_types.get(&id).copied()? {
                    crate::avm1::object::DISPLAY_OBJECT_SNAPSHOT_TYPE_TAG
                        if node.movie_clip.is_some() =>
                    {
                        Some("movie_clip")
                    }
                    crate::avm1::object::VIDEO_SNAPSHOT_TYPE_TAG if node.movie_clip.is_none() => {
                        Some("video")
                    }
                    crate::avm1::object::BUTTON_SNAPSHOT_TYPE_TAG if node.movie_clip.is_none() => {
                        Some("button")
                    }
                    crate::avm1::object::EDIT_TEXT_SNAPSHOT_TYPE_TAG
                        if node.movie_clip.is_none() =>
                    {
                        Some("edit_text")
                    }
                    _ => None,
                },
                None if node.movie_clip.is_some() => Some("movie_clip"),
                None => Some("any"),
            }
        }

        fn detached_loader_path_matches(
            display_tree: &[DisplayTreeNodeSnapshot],
            loader_path: &DisplayObjectPathSnapshot,
            loader_node_path: &[u32],
            node_types: &HashMap<NodeId, &str>,
        ) -> bool {
            if loader_path.anchor != DisplayObjectPathAnchor::DetachedRoot
                || loader_path.segments.len() != loader_node_path.len() + 1
                || loader_path
                    .segments
                    .last()
                    .is_none_or(|segment| segment.kind != DisplayObjectPathKind::LoaderDisplay)
            {
                return false;
            }
            loader_path
                .segments
                .iter()
                .enumerate()
                .all(|(index, segment)| {
                    let path = &loader_node_path[..index];
                    let Some(saved) = display_tree.iter().find(|node| node.path == path) else {
                        return false;
                    };
                    let has_children = display_tree.iter().any(|child| {
                        child.path.len() == saved.path.len() + 1
                            && child.path[..saved.path.len()] == saved.path
                    });
                    let kind_matches = match character_kind(saved, node_types) {
                        Some("movie_clip") => segment.kind == DisplayObjectPathKind::MovieClip,
                        Some("button") => segment.kind == DisplayObjectPathKind::Button,
                        Some("edit_text") => segment.kind == DisplayObjectPathKind::Text,
                        Some("any") if saved.character_id == "0" && has_children => {
                            segment.kind == DisplayObjectPathKind::LoaderDisplay
                        }
                        _ => false,
                    };
                    kind_matches
                        && saved.depth.parse::<i32>().ok() == Some(segment.depth)
                        && saved.name == segment.name
                })
        }

        let mut used_target_clips = Vec::new();
        for entry in &self.clip_exec_entries {
            let ClipExecEntrySnapshot::DetachedClip { display_tree } = entry else {
                continue;
            };
            let Some(root) = display_tree.iter().find(|node| node.path.is_empty()) else {
                return false;
            };
            let mut matching_targets = target_detached.iter().copied().filter(|clip| {
                !used_target_clips.iter().any(|used: &MovieClip<'gc>| {
                    DisplayObject::ptr_eq(DisplayObject::from(*used), DisplayObject::from(*clip))
                }) && detached_clip_identity_matches(root, *clip)
            });
            let target_clip = matching_targets
                .next()
                .filter(|_| matching_targets.next().is_none());
            if let Some(target_clip) = target_clip {
                used_target_clips.push(target_clip);
            }
            let root_object = target_clip.map(DisplayObject::from);
            let root_character_id = match root.character_id.parse::<CharacterId>() {
                Ok(character_id) => character_id,
                Err(_) => return false,
            };
            let root_movie = if let Some(root_object) = root_object {
                DetachedCharacterMovie::Target(root_object.movie())
            } else {
                let target_movie = DetachedCharacterMovie::Target(stage.movie());
                if root_character_id != 0
                    && has_character(target_movie, root_character_id, "movie_clip")
                {
                    target_movie
                } else {
                    let Some(movie_data) = archived_movie_for_root(root_character_id) else {
                        return false;
                    };
                    DetachedCharacterMovie::ArchivedLoadBytes(movie_data)
                }
            };
            let mut owners = HashMap::<
                Vec<u32>,
                (DetachedCharacterMovie<'gc>, Option<DisplayObject<'gc>>),
            >::new();
            owners.insert(Vec::new(), (root_movie, root_object));

            let mut nodes = display_tree
                .iter()
                .filter(|node| !node.path.is_empty())
                .collect::<Vec<_>>();
            nodes.sort_by_key(|node| node.path.len());
            for node in nodes {
                let Some(parent_path) = node.path.get(..node.path.len() - 1) else {
                    return false;
                };
                let Some((parent_movie, parent_object)) = owners.get(parent_path).copied() else {
                    return false;
                };
                let target_child = parent_object
                    .and_then(DisplayObject::as_container)
                    .and_then(|container| {
                        let exact = container.iter_render_list().find(|child| {
                            format!("{:?}", child.id()) == node.character_id
                                && format!("{:?}", child.depth()) == node.depth
                        });
                        exact.or_else(|| {
                            let name = node.name.as_ref()?;
                            container.iter_render_list().find(|child| {
                                format!("{:?}", child.depth()) == node.depth
                                    && child
                                        .name()
                                        .map(|name| SnapshotString::from_wstr(name.as_wstr()))
                                        .as_ref()
                                        == Some(name)
                                    && node.avm1_object.is_none()
                                    && matches!(
                                        child,
                                        DisplayObject::LoaderDisplay(_)
                                            | DisplayObject::MovieClip(_)
                                    )
                                    && child.object2().is_some()
                            })
                        })
                    });
                let Some(kind) = character_kind(node, node_types) else {
                    return false;
                };
                let Ok(character_id) = node.character_id.parse::<CharacterId>() else {
                    return false;
                };
                let target_kind_matches = target_child.is_none_or(|child| match kind {
                    "movie_clip" => child.as_movie_clip().is_some(),
                    "button" => child.as_avm1_button().is_some(),
                    "edit_text" => child.as_edit_text().is_some(),
                    "any" => true,
                    _ => false,
                });
                let has_children = display_tree.iter().any(|child| {
                    child.path.len() == node.path.len() + 1
                        && child.path[..node.path.len()] == node.path
                });
                let child_movie = if let Some(child) = target_child {
                    DetachedCharacterMovie::Target(child.movie())
                } else if character_id == 0 && kind == "any" && has_children {
                    let nested_loader_movies = archived_detached_loader_movies
                        .iter()
                        .filter(|(path, _)| {
                            if !detached_loader_path_matches(
                                display_tree,
                                path,
                                &node.path,
                                node_types,
                            ) {
                                return false;
                            }
                            self.clip_exec_entries
                                .iter()
                                .filter_map(|entry| match entry {
                                    ClipExecEntrySnapshot::DetachedClip { display_tree } => {
                                        Some(display_tree)
                                    }
                                    _ => None,
                                })
                                .filter(|other_tree| {
                                    other_tree.iter().any(|candidate| {
                                        detached_loader_path_matches(
                                            other_tree,
                                            path,
                                            &candidate.path,
                                            node_types,
                                        )
                                    })
                                })
                                .count()
                                == 1
                        })
                        .map(|(_, movie_id)| *movie_id)
                        .collect::<Vec<_>>();
                    let [movie_id] = nested_loader_movies.as_slice() else {
                        return false;
                    };
                    DetachedCharacterMovie::ArchivedLoadBytes(*movie_id)
                } else {
                    parent_movie
                };
                if !target_kind_matches
                    || (character_id == 0 && kind == "edit_text" && node.edit_text.is_none())
                    || (character_id != 0
                        && target_child.is_none()
                        && !has_character(parent_movie, character_id, kind))
                {
                    return false;
                }
                owners.insert(node.path.clone(), (child_movie, target_child));
            }
        }
        true
    }

    /// Return character templates required by saved AVM1 wrapper nodes.
    pub(crate) fn display_tree_character_requirements(
        &self,
        node_types: &HashMap<NodeId, &str>,
    ) -> Option<Vec<DisplayTreeCharacterRequirement>> {
        let mut requirements = Vec::new();
        for node in self
            .display_tree
            .iter()
            .filter(|node| !node.path.is_empty())
        {
            let kind = match node.avm1_object {
                Some(id) => match node_types.get(&id).copied() {
                    Some(crate::avm1::object::DISPLAY_OBJECT_SNAPSHOT_TYPE_TAG)
                        if node.movie_clip.is_some() =>
                    {
                        Some("movie_clip")
                    }
                    Some(crate::avm1::object::VIDEO_SNAPSHOT_TYPE_TAG)
                        if node.movie_clip.is_none() =>
                    {
                        Some("video")
                    }
                    Some(crate::avm1::object::BUTTON_SNAPSHOT_TYPE_TAG)
                        if node.movie_clip.is_none() =>
                    {
                        Some("button")
                    }
                    Some(crate::avm1::object::EDIT_TEXT_SNAPSHOT_TYPE_TAG)
                        if node.movie_clip.is_none() =>
                    {
                        Some("edit_text")
                    }
                    _ => return None,
                },
                None if node.movie_clip.is_some() => Some("movie_clip"),
                None => None,
            };
            let Some(kind) = kind else {
                continue;
            };
            let character_id = node.character_id.parse::<u16>().ok()?;
            if character_id == 0 {
                if kind == "movie_clip"
                    || kind == "video"
                    || (kind == "edit_text" && node.edit_text.is_some())
                {
                    continue;
                }
                return None;
            }
            requirements.push(DisplayTreeCharacterRequirement {
                character_id,
                kind,
                path: node.path.clone(),
            });
        }
        Some(requirements)
    }

    pub(crate) fn display_tree_avm1_object_ids(&self) -> Vec<NodeId> {
        let mut ids = self
            .display_tree
            .iter()
            .filter_map(|node| node.avm1_object)
            .collect::<Vec<_>>();
        ids.extend(
            self.detached_display_roots
                .iter()
                .flat_map(|root| root.display_tree.iter())
                .filter_map(|node| node.avm1_object),
        );
        ids.extend(self.clip_exec_entries.iter().flat_map(|entry| {
            let ClipExecEntrySnapshot::DetachedClip { display_tree } = entry else {
                return Vec::new();
            };
            display_tree
                .iter()
                .filter_map(|node| node.avm1_object)
                .collect::<Vec<_>>()
        }));
        ids
    }

    /// Ensure every saved display parent can contain children before restore
    /// removes or allocates any target display objects.
    pub(crate) fn preflight_display_tree_container_paths<'gc>(
        &self,
        stage: DisplayObject<'gc>,
        node_types: &HashMap<NodeId, &str>,
        loader_paths: &[DisplayObjectPathSnapshot],
    ) -> bool {
        fn find_target<'gc>(
            current: DisplayObject<'gc>,
            saved: &DisplayTreeNodeSnapshot,
        ) -> Option<DisplayObject<'gc>> {
            if format!("{:?}", current.id()) == saved.character_id
                && format!("{:?}", current.depth()) == saved.depth
                && current
                    .name()
                    .map(|name| SnapshotString::from_wstr(name.as_wstr()))
                    == saved.name
            {
                return Some(current);
            }
            current
                .as_container()?
                .iter_render_list()
                .find_map(|child| find_target(child, saved))
        }

        self.display_tree.iter().all(|parent| {
            let has_children = self.display_tree.iter().any(|child| {
                child.path.len() == parent.path.len() + 1
                    && child.path[..parent.path.len()] == parent.path
            });
            if !has_children || parent.path.is_empty() || parent.movie_clip.is_some() {
                return true;
            }
            if parent.avm1_object.is_some_and(|id| {
                node_types.get(&id).copied() == Some(crate::avm1::object::BUTTON_SNAPSHOT_TYPE_TAG)
            }) {
                return true;
            }
            let loader_path_matches = loader_paths.iter().any(|loader_path| {
                loader_path.anchor == DisplayObjectPathAnchor::Stage
                    && loader_path.segments.len() == parent.path.len()
                    && loader_path
                        .segments
                        .last()
                        .is_some_and(|segment| segment.kind == DisplayObjectPathKind::LoaderDisplay)
                    && loader_path
                        .segments
                        .iter()
                        .enumerate()
                        .all(|(index, segment)| {
                            self.display_tree
                                .iter()
                                .find(|node| node.path == parent.path[..=index])
                                .is_some_and(|node| {
                                    node.depth.parse::<i32>().ok() == Some(segment.depth)
                                        && node.name == segment.name
                                })
                        })
            });
            loader_path_matches
                || find_target(stage, parent).is_some_and(|target| target.as_container().is_some())
        })
    }

    /// Runtime-created MovieClips have character ID zero and cannot be
    /// instantiated from a movie library. Prove they already exist on the
    /// target tree or are represented by a parent StageObject child edge.
    pub(crate) fn preflight_zero_id_display_movie_clips<'gc>(
        &self,
        stage: DisplayObject<'gc>,
        graph_nodes: &[RuntimeNodeRecord],
        loader_paths: &[DisplayObjectPathSnapshot],
        avm1_loader_target_paths: &[DisplayObjectPathSnapshot],
    ) -> bool {
        fn target_contains<'gc>(
            current: DisplayObject<'gc>,
            saved: &DisplayTreeNodeSnapshot,
        ) -> bool {
            if current.as_movie_clip().is_some()
                && format!("{:?}", current.id()) == saved.character_id
                && format!("{:?}", current.depth()) == saved.depth
            {
                return true;
            }
            current.as_container().is_some_and(|container| {
                container
                    .iter_render_list()
                    .any(|child| target_contains(child, saved))
            })
        }

        self.display_tree
            .iter()
            .filter(|node| {
                !node.path.is_empty() && node.character_id == "0" && node.movie_clip.is_some()
            })
            .all(|saved| {
                if target_contains(stage, saved) {
                    return true;
                }
                if avm1_loader_target_paths.iter().any(|path| {
                    self.saved_display_tree_path_for_stage_path(path)
                        .is_some_and(|target_path| target_path == saved.path)
                }) {
                    return true;
                }
                let parent_path = &saved.path[..saved.path.len() - 1];
                let is_loader_display_parent = loader_paths.iter().any(|loader_path| {
                    loader_path.anchor == DisplayObjectPathAnchor::Stage
                        && loader_path.segments.len() == parent_path.len()
                        && loader_path.segments.last().is_some_and(|segment| {
                            segment.kind == DisplayObjectPathKind::LoaderDisplay
                        })
                        && loader_path
                            .segments
                            .iter()
                            .enumerate()
                            .all(|(index, segment)| {
                                self.display_tree
                                    .iter()
                                    .find(|node| node.path == parent_path[..=index])
                                    .is_some_and(|node| {
                                        node.depth.parse::<i32>().ok() == Some(segment.depth)
                                            && node.name == segment.name
                                    })
                            })
                });
                if is_loader_display_parent
                    && graph_nodes.iter().any(|node| {
                        node.type_tag == "ruffle.avm2.loader_stage_object.v1"
                            && node.payload["has_load_bytes_content"].as_bool() == Some(true)
                            && node.payload["content_root_state"]["kind"] == "movie_clip"
                    })
                {
                    return true;
                }
                let Ok(depth) = saved.depth.parse::<i32>() else {
                    return false;
                };
                let name = saved
                    .name
                    .as_ref()
                    .map(SnapshotString::to_json_value)
                    .unwrap_or(serde_json::Value::Null);
                let zero_id_stage_objects = graph_nodes
                    .iter()
                    .filter(|node| {
                        node.type_tag == "ruffle.avm2.movie_clip_stage_object.v1"
                            && node.payload["character_id"].as_u64() == Some(0)
                    })
                    .map(|node| node.id.get())
                    .collect::<Vec<_>>();
                let available = zero_id_stage_objects.iter().any(|child_node_id| {
                    graph_nodes.iter().any(|parent| {
                        let children = match parent.type_tag.as_str() {
                            "ruffle.avm2.movie_clip_stage_object.v1" => {
                                parent.payload["children"].as_array()
                            }
                            "ruffle.avm2.loader_stage_object.v1"
                                if parent.payload["content_root_state"]["kind"] == "movie_clip" =>
                            {
                                parent.payload["content_root_state"]["children"].as_array()
                            }
                            _ => None,
                        };
                        children.is_some_and(|children| {
                            children.iter().any(|child| {
                                child["node_id"].as_u64() == Some(u64::from(*child_node_id))
                                    && child["display_kind"] == "movie_clip"
                                    && child["depth"].as_i64() == Some(i64::from(depth))
                                    && child["name"] == name
                            })
                        })
                    })
                });
                available
            })
    }

    fn saved_display_tree_path_for_stage_path(
        &self,
        stage_path: &DisplayObjectPathSnapshot,
    ) -> Option<&[u32]> {
        if stage_path.anchor != DisplayObjectPathAnchor::Stage {
            return None;
        }
        self.display_tree
            .iter()
            .find(|node| {
                node.path.len() == stage_path.segments.len()
                    && stage_path
                        .segments
                        .iter()
                        .enumerate()
                        .all(|(index, segment)| {
                            self.display_tree
                                .iter()
                                .find(|candidate| candidate.path == node.path[..=index])
                                .is_some_and(|candidate| {
                                    candidate.depth.parse::<i32>().ok() == Some(segment.depth)
                                        && candidate.name == segment.name
                                })
                        })
            })
            .map(|node| node.path.as_slice())
    }

    /// Resolve the movie that owns a saved display-tree child from the target
    /// tree when its parent is already present. This mirrors restore's
    /// character/depth mapping instead of searching every loaded movie.
    pub(crate) fn target_movie_for_display_requirement<'gc>(
        &self,
        stage: DisplayObject<'gc>,
        requirement: &DisplayTreeCharacterRequirement,
    ) -> Option<SwfMovie<'gc>> {
        fn at_path<'gc>(
            current: DisplayObject<'gc>,
            path: &[u32],
            prefix: &mut Vec<u32>,
            saved_nodes: &[DisplayTreeNodeSnapshot],
        ) -> Option<DisplayObject<'gc>> {
            if prefix.len() == path.len() {
                return Some(current);
            }
            prefix.push(path[prefix.len()]);
            let saved_child = saved_nodes.iter().find(|node| node.path == *prefix)?;
            let container = current.as_container()?;
            let child = container
                .iter_render_list()
                .find(|child| {
                    format!("{:?}", child.id()) == saved_child.character_id
                        && format!("{:?}", child.depth()) == saved_child.depth
                })
                .or_else(|| {
                    let name = saved_child.name.as_ref()?;
                    container.iter_render_list().find(|child| {
                        child.depth().to_string() == saved_child.depth
                            && child
                                .name()
                                .map(|name| SnapshotString::from_wstr(name.as_wstr()))
                                .as_ref()
                                == Some(name)
                            && saved_child.avm1_object.is_none()
                            && matches!(
                                child,
                                DisplayObject::LoaderDisplay(_) | DisplayObject::MovieClip(_)
                            )
                            && child.object2().is_some()
                    })
                })?;
            at_path(child, path, prefix, saved_nodes)
        }

        let parent_path = &requirement.path[..requirement.path.len().checked_sub(1)?];
        let parent = at_path(stage, parent_path, &mut Vec::new(), &self.display_tree)?;
        Some(parent.movie())
    }

    /// Resolve the exact archived movie that owns a missing display-tree
    /// character, using the saved parent StageObject's child records.
    pub(crate) fn archived_movie_data_for_display_requirement(
        &self,
        requirement: &DisplayTreeCharacterRequirement,
        graph_nodes: &[RuntimeNodeRecord],
        movie_loaders: &[crate::player_state::MovieLoaderArchiveRecord],
    ) -> Option<usize> {
        let parent_path = &requirement.path[..requirement.path.len().checked_sub(1)?];
        let saved_parent = self
            .display_tree
            .iter()
            .find(|node| node.path == parent_path)?;
        if parent_path.is_empty() {
            return None;
        }
        let saved_child = self
            .display_tree
            .iter()
            .find(|node| node.path == requirement.path)?;
        let depth = saved_child.depth.parse::<i32>().ok()?;
        let name = saved_child
            .name
            .as_ref()
            .map(SnapshotString::to_json_value)
            .unwrap_or(serde_json::Value::Null);
        let display_kind = match requirement.kind {
            "movie_clip" => "movie_clip",
            "button" => "button",
            "edit_text" => "edit_text",
            _ => return None,
        };

        let child_edge_matches = |children: &serde_json::Value| {
            children.as_array().is_some_and(|children| {
                children.iter().any(|child| {
                    child["display_kind"] == display_kind
                        && child["depth"].as_i64() == Some(i64::from(depth))
                        && child["name"] == name
                })
            })
        };
        let mut movie_data = Vec::new();
        if saved_parent.movie_clip.is_some() {
            let parent_character_id = saved_parent.character_id.parse::<u16>().ok()?;
            let timeline = saved_parent.movie_clip?;
            for parent in graph_nodes.iter().filter(|node| {
                node.type_tag == "ruffle.avm2.movie_clip_stage_object.v1"
                    && node.payload["character_id"].as_u64() == Some(u64::from(parent_character_id))
                    && node.payload["current_frame"].as_u64()
                        == Some(u64::from(timeline.current_frame))
                    && node.payload["playing"].as_bool() == Some(timeline.playing)
                    && node.payload["tag_stream_position"].as_u64() == Some(timeline.tag_stream_pos)
                    && child_edge_matches(&node.payload["children"])
            }) {
                if let Some(id) = parent.payload["movie_data"]
                    .as_u64()
                    .and_then(|id| usize::try_from(id).ok())
                {
                    movie_data.push(id);
                }
            }
            if !parent_path.is_empty() {
                let loader_display_path = &parent_path[..parent_path.len() - 1];
                for loader in graph_nodes.iter().filter(|node| {
                    if node.type_tag != "ruffle.avm2.loader_stage_object.v1"
                        || node.payload["content_root_state"]["kind"] != "movie_clip"
                        || node.payload["content_root_state"]["current_frame"].as_u64()
                            != Some(u64::from(timeline.current_frame))
                        || node.payload["content_root_state"]["playing"].as_bool()
                            != Some(timeline.playing)
                        || node.payload["content_root_state"]["tag_stream_position"].as_u64()
                            != Some(timeline.tag_stream_pos)
                        || !child_edge_matches(&node.payload["content_root_state"]["children"])
                    {
                        return false;
                    }
                    let Some(path) =
                        DisplayObjectPathSnapshot::from_json_value(&node.payload["display_path"])
                    else {
                        return false;
                    };
                    path.anchor == DisplayObjectPathAnchor::Stage
                        && path.segments.len() == loader_display_path.len()
                        && path.segments.last().is_some_and(|segment| {
                            segment.kind == DisplayObjectPathKind::LoaderDisplay
                        })
                        && path.segments.iter().enumerate().all(|(index, segment)| {
                            self.display_tree
                                .iter()
                                .find(|node| node.path == loader_display_path[..=index])
                                .is_some_and(|node| {
                                    node.depth.parse::<i32>().ok() == Some(segment.depth)
                                        && node.name == segment.name
                                })
                        })
                }) {
                    if let Some(id) = loader.payload["movie_data"]
                        .as_u64()
                        .and_then(|id| usize::try_from(id).ok())
                    {
                        movie_data.push(id);
                    }
                }
            }
        } else {
            for parent in graph_nodes.iter().filter(|node| {
                if node.type_tag != "ruffle.avm2.loader_stage_object.v1" {
                    return false;
                }
                let Some(path) =
                    DisplayObjectPathSnapshot::from_json_value(&node.payload["display_path"])
                else {
                    return false;
                };
                path.anchor == DisplayObjectPathAnchor::Stage
                    && path.segments.len() == parent_path.len()
                    && path
                        .segments
                        .last()
                        .is_some_and(|segment| segment.kind == DisplayObjectPathKind::LoaderDisplay)
                    && path.segments.iter().enumerate().all(|(index, segment)| {
                        self.display_tree
                            .iter()
                            .find(|node| node.path == parent_path[..=index])
                            .is_some_and(|node| {
                                node.depth.parse::<i32>().ok() == Some(segment.depth)
                                    && node.name == segment.name
                            })
                    })
            }) {
                if let Some(id) = parent.payload["movie_data"]
                    .as_u64()
                    .and_then(|id| usize::try_from(id).ok())
                {
                    movie_data.push(id);
                }
            }
        }
        for loader in movie_loaders
            .iter()
            .filter(|loader| loader.vm_kind == crate::player_state::MovieLoaderVmKind::Avm1)
        {
            let (Some(target_path), Some(movie_id)) =
                (&loader.target_display_path, loader.movie_data)
            else {
                continue;
            };
            if self
                .saved_display_tree_path_for_stage_path(target_path)
                .is_some_and(|target_tree_path| requirement.path.starts_with(target_tree_path))
            {
                movie_data.push(usize::try_from(movie_id.get()).ok()?);
            }
        }
        movie_data.sort_unstable();
        movie_data.dedup();
        (movie_data.len() == 1).then(|| movie_data[0])
    }

    /// Check whether every archived external callable can be rebound through
    /// the target Player's current globals without changing them.
    pub(crate) fn preflight_external_callable_paths<'gc>(
        &self,
        context: &UpdateContext<'gc>,
    ) -> bool {
        let avm1 = &*context.avm1;
        self.external_callable_bindings.iter().all(|binding| {
            if binding.path.is_empty() {
                return false;
            }
            let mut source = if binding.is_case_sensitive {
                avm1.env_case_sensitive.global_scope.locals_cell()
            } else {
                avm1.env_case_insensitive.global_scope.locals_cell()
            };
            let Some(data_path_len) = binding
                .path
                .len()
                .checked_sub(usize::from(binding.accessor.is_some()))
            else {
                return false;
            };
            for segment in &binding.path[..data_path_len] {
                let Some(name) = segment.to_wstring() else {
                    return false;
                };
                let name = AvmString::new(context.gc_context, name);
                let Some(Value::Object(object)) = source
                    .snapshot_properties()
                    .into_iter()
                    .find(|(candidate, _)| *candidate == name)
                    .map(|(_, property)| property.data())
                else {
                    return false;
                };
                source = object;
            }
            if let Some(accessor) = binding.accessor {
                let Some(segment) = binding.path.last() else {
                    return false;
                };
                let Some(name) = segment.to_wstring() else {
                    return false;
                };
                let name = AvmString::new(context.gc_context, name);
                let Some(property) = source
                    .snapshot_properties()
                    .into_iter()
                    .find(|(candidate, _)| *candidate == name)
                    .map(|(_, property)| property)
                else {
                    return false;
                };
                let Some(accessor_object) = (match accessor {
                    ExternalCallableAccessor::Getter => property.getter(),
                    ExternalCallableAccessor::Setter => property.setter(),
                }) else {
                    return false;
                };
                source = accessor_object;
            }
            matches!(source.native(), NativeObject::Function(_))
        })
    }

    /// Reject a display-tree root identity mismatch before graph/bootstrap work.
    pub(crate) fn preflight_display_tree_root<'gc>(&self, context: &UpdateContext<'gc>) -> bool {
        let Some(root) = self.display_tree.iter().find(|node| node.path.is_empty()) else {
            return false;
        };
        let stage = DisplayObject::Stage(context.stage);
        root.character_id == format!("{:?}", stage.id())
            && root.depth == format!("{:?}", stage.depth())
    }

    /// Restore these values after all referenced graph shells have been allocated.
    pub(crate) fn restore_into<'gc>(
        &self,
        context: &mut UpdateContext<'gc>,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        restore_display_tree(
            DisplayObject::Stage(context.stage),
            &self.display_tree,
            context,
            graph,
        )?;
        let mc = context.gc_context;
        let stage = DisplayObject::Stage(context.stage);
        let avm1 = &mut *context.avm1;
        let case_sensitive_globals = avm1.env_case_sensitive.global_scope.locals_cell();
        let case_insensitive_globals = avm1.env_case_insensitive.global_scope.locals_cell();
        for binding in &self.external_callable_bindings {
            if binding.path.is_empty() {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let mut source = if binding.is_case_sensitive {
                case_sensitive_globals
            } else {
                case_insensitive_globals
            };
            let data_path_len = binding
                .path
                .len()
                .checked_sub(usize::from(binding.accessor.is_some()))
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            for segment in &binding.path[..data_path_len] {
                let name = AvmString::new(
                    mc,
                    segment
                        .to_wstring()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                );
                source = source
                    .snapshot_properties()
                    .into_iter()
                    .find(|(candidate, _)| *candidate == name)
                    .map(|(_, property)| property.data())
                    .and_then(|value| match value {
                        Value::Object(object) => Some(object),
                        _ => None,
                    })
                    .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
            }
            if let Some(accessor) = binding.accessor {
                let segment = binding
                    .path
                    .last()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let name = AvmString::new(
                    mc,
                    segment
                        .to_wstring()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                );
                let property = source
                    .snapshot_properties()
                    .into_iter()
                    .find(|(candidate, _)| *candidate == name)
                    .map(|(_, property)| property)
                    .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
                source = match accessor {
                    ExternalCallableAccessor::Getter => property.getter(),
                    ExternalCallableAccessor::Setter => property.setter(),
                }
                .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
            }
            let placeholder = Object::from_snapshot_node(graph, binding.node_id)?;
            placeholder.rebind_external_callable(mc, source);
        }
        for alias in &self.native_callable_aliases {
            if graph.type_tag(alias.code_node)
                != Some(crate::avm1::object::EXTERNAL_FUNCTION_SNAPSHOT_TYPE_TAG)
            {
                return Err(PlayerStateRestoreError::NodeTypeMismatch);
            }
            let placeholder = Object::from_snapshot_node(graph, alias.node_id)?;
            let source = Object::from_snapshot_node(graph, alias.code_node)?;
            placeholder.rebind_external_callable(mc, source);
        }
        for id in &self.function_object_ids {
            let object = Object::from_snapshot_node(graph, *id)?;
            if let NativeObject::Function(function) = object.native() {
                function.rebind_global_scopes(mc, case_sensitive_globals, case_insensitive_globals);
            } else {
                return Err(PlayerStateRestoreError::NodeTypeMismatch);
            }
        }
        let stack = self
            .stack
            .iter()
            .map(|value| value.restore(mc, graph))
            .collect::<Result<Vec<_>, _>>()?;
        let registers = self
            .registers
            .iter()
            .map(|value| value.restore(mc, graph))
            .collect::<Result<Vec<_>, _>>()?
            .try_into()
            .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
        let constant_pool = self
            .constant_pool
            .iter()
            .map(|value| value.restore(mc, graph))
            .collect::<Result<Vec<_>, _>>()?;

        avm1.stack = stack;
        avm1.registers = registers;
        avm1.constant_pool = Gc::new(mc, constant_pool);
        avm1.halted = self.halted;
        avm1.max_recursion_depth = self.max_recursion_depth;
        avm1.has_mouse_listener = self.has_mouse_listener;
        avm1.use_new_invalid_bounds_value = self.use_new_invalid_bounds_value;
        avm1.env_case_sensitive.restore_user_globals(
            mc,
            &self.global_case_sensitive,
            true,
            graph,
        )?;
        avm1.env_case_insensitive.restore_user_globals(
            mc,
            &self.global_case_insensitive,
            false,
            graph,
        )?;
        let restore_clip_exec_result = if self.clip_exec_entries.is_empty() {
            avm1.restore_clip_exec_list(mc, stage, &self.clip_exec_paths)
        } else {
            restore_clip_exec_entries(context, stage, &self.clip_exec_entries, graph)
        };
        if let Err(error) = restore_clip_exec_result {
            tracing::warn!(?error, "failed to restore AVM1 clip execution list");
            return Err(error);
        }
        for detached_root in &self.detached_display_roots {
            if graph.type_tag(detached_root.object_id) != Some(detached_root.type_tag.as_str()) {
                return Err(PlayerStateRestoreError::NodeTypeMismatch);
            }
            let display_object = instantiate_detached_display_root(context, stage, detached_root)?;
            restore_display_tree(display_object, &detached_root.display_tree, context, graph)?;
            for node in detached_root
                .display_tree
                .iter()
                .filter(|node| node.movie_clip.is_some())
            {
                if node
                    .avm1_object
                    .is_some_and(|id| self.has_clip_exec_node(id))
                {
                    continue;
                }
                let clip = resolve_display_path(display_object, &node.path)
                    .and_then(DisplayObject::as_movie_clip)
                    .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
                context.avm1.remove_from_exec_list(context.gc_context, clip);
            }
        }
        restore_action_queue(context, stage, &self.action_queue, graph)?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
enum ExternalCallableAccessor {
    Getter,
    Setter,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct ExternalCallableBindingSnapshot {
    node_id: NodeId,
    is_case_sensitive: bool,
    path: Vec<SnapshotString>,
    accessor: Option<ExternalCallableAccessor>,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct NativeCallableAliasSnapshot {
    node_id: NodeId,
    code_node: NodeId,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct DetachedDisplayRootSnapshot {
    object_id: NodeId,
    type_tag: String,
    display_tree: Vec<DisplayTreeNodeSnapshot>,
}

/// Serializable action work that was queued but had not started at checkpoint time.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct QueuedActionSnapshot {
    clip_target: ActionTargetSnapshot,
    action_type: ActionTypeSnapshot,
    is_unload: bool,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
enum ActionTargetSnapshot {
    DisplayPath(Vec<u32>),
    /// Index in the AVM1 clip execution list, used for detached unload targets.
    ClipExecIndex(u32),
}

impl QueuedActionSnapshot {
    fn root_node_ids(&self) -> Vec<NodeId> {
        self.action_type.root_node_ids()
    }
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
enum ActionNameSnapshot {
    MovieClipInitialize,
    MovieClipEvent,
    MovieClipAction,
    ButtonEvent,
}

impl ActionNameSnapshot {
    fn capture(name: &str) -> Result<Self, PlayerStateGraphError> {
        match name {
            "[MovieClip initialize]" => Ok(Self::MovieClipInitialize),
            "[MovieClip event]" => Ok(Self::MovieClipEvent),
            "[MovieClip action]" => Ok(Self::MovieClipAction),
            "[Button event]" => Ok(Self::ButtonEvent),
            _ => Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        }
    }

    fn restore(&self) -> &'static str {
        match self {
            Self::MovieClipInitialize => "[MovieClip initialize]",
            Self::MovieClipEvent => "[MovieClip event]",
            Self::MovieClipAction => "[MovieClip action]",
            Self::ButtonEvent => "[Button event]",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
enum ActionTypeSnapshot {
    Normal {
        bytecode: Vec<u8>,
        name: ActionNameSnapshot,
    },
    Initialize {
        bytecode: Vec<u8>,
        name: ActionNameSnapshot,
    },
    Construct {
        constructor: Option<Avm1ValueSnapshot>,
        events: Vec<Vec<u8>>,
    },
    Method {
        object: Avm1ValueSnapshot,
        name: SnapshotString,
        args: Vec<Avm1ValueSnapshot>,
    },
    NotifyListeners {
        listener: SnapshotString,
        method: SnapshotString,
        args: Vec<Avm1ValueSnapshot>,
    },
}

impl ActionTypeSnapshot {
    fn root_node_ids(&self) -> Vec<NodeId> {
        let mut roots = Vec::new();
        let mut add_value = |value: &Avm1ValueSnapshot| {
            if let Some(id) = value.strong_node_id() {
                roots.push(id);
            }
        };
        match self {
            Self::Normal { .. } | Self::Initialize { .. } => {}
            Self::Construct { constructor, .. } => {
                if let Some(constructor) = constructor {
                    add_value(constructor);
                }
            }
            Self::Method { object, args, .. } => {
                add_value(object);
                for arg in args {
                    add_value(arg);
                }
            }
            Self::NotifyListeners { args, .. } => {
                for arg in args {
                    add_value(arg);
                }
            }
        }
        roots
    }
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
enum ClipExecEntrySnapshot {
    DisplayPath(Vec<u32>),
    /// A detached clip's own structural identity and display subtree.
    DetachedClip {
        display_tree: Vec<DisplayTreeNodeSnapshot>,
    },
    /// Legacy schema-v5 archives used execution-list positions for detached clips.
    #[allow(dead_code)] // Read only when loading legacy schema-v5 state files.
    ExistingOrdinal(u32),
}

#[cfg(feature = "serde")]
fn snapshot_detached_display_roots(
    graph: &PlayerStateGraphBuilder,
    display_tree: &[DisplayTreeNodeSnapshot],
    clip_exec_entries: &[ClipExecEntrySnapshot],
) -> Result<Vec<DetachedDisplayRootSnapshot>, PlayerStateGraphError> {
    let mut connected_objects = display_tree
        .iter()
        .filter_map(|node| node.avm1_object)
        .collect::<HashSet<_>>();
    for entry in clip_exec_entries {
        if let ClipExecEntrySnapshot::DetachedClip { display_tree } = entry {
            connected_objects.extend(display_tree.iter().filter_map(|node| node.avm1_object));
        }
    }

    let mut candidates = Vec::new();
    for type_tag in [
        crate::avm1::object::BUTTON_SNAPSHOT_TYPE_TAG,
        crate::avm1::object::EDIT_TEXT_SNAPSHOT_TYPE_TAG,
        crate::avm1::object::VIDEO_SNAPSHOT_TYPE_TAG,
    ] {
        for object_id in graph.node_ids_with_type_tag(type_tag) {
            let payload = graph
                .node_payload(object_id)
                .ok_or(PlayerStateGraphError::UnknownNode)?;
            let tree = payload["detached_display_tree"].clone();
            if tree.is_null() {
                continue;
            }
            let display_tree: Vec<DisplayTreeNodeSnapshot> = serde_json::from_value(tree)
                .map_err(|_| PlayerStateGraphError::UnsupportedRuntimeNode)?;
            let Some(root) = display_tree.iter().find(|node| node.path.is_empty()) else {
                return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
            };
            let root_character_id = root.character_id.parse::<u16>().ok();
            if root.avm1_object != Some(object_id)
                || root_character_id.is_none()
                || (root_character_id == Some(0)
                    && (type_tag != crate::avm1::object::EDIT_TEXT_SNAPSHOT_TYPE_TAG
                        || root.edit_text.is_none()))
            {
                return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
            }
            candidates.push(DetachedDisplayRootSnapshot {
                object_id,
                type_tag: type_tag.to_owned(),
                display_tree,
            });
        }
    }
    for candidate in &candidates {
        connected_objects.extend(
            candidate
                .display_tree
                .iter()
                .filter_map(|node| node.avm1_object)
                .filter(|id| *id != candidate.object_id),
        );
    }
    Ok(candidates
        .into_iter()
        .filter(|candidate| !connected_objects.contains(&candidate.object_id))
        .collect())
}

fn find_display_path<'gc>(
    current: DisplayObject<'gc>,
    target: DisplayObject<'gc>,
    path: &mut Vec<u32>,
) -> bool {
    if DisplayObject::ptr_eq(current, target) {
        return true;
    }
    let Some(container) = current.as_container() else {
        return false;
    };
    for (index, child) in container.iter_render_list().enumerate() {
        let Ok(index) = u32::try_from(index) else {
            return false;
        };
        path.push(index);
        if find_display_path(child, target, path) {
            return true;
        }
        path.pop();
    }
    false
}

fn snapshot_action_queue<'gc>(
    avm1: &Avm1<'gc>,
    action_queue: &ActionQueue<'gc>,
    stage: DisplayObject<'gc>,
    mc: &Mutation<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<Vec<QueuedActionSnapshot>, PlayerStateGraphError> {
    action_queue
        .iter_actions()
        .map(|action| {
            let mut clip_path = Vec::new();
            let clip_target = if find_display_path(stage, action.clip, &mut clip_path) {
                ActionTargetSnapshot::DisplayPath(clip_path)
            } else {
                let mut current = avm1.clip_exec_list;
                let mut found = None;
                let mut index = 0_u32;
                while let Some(clip) = current {
                    if DisplayObject::ptr_eq(DisplayObject::from(clip), action.clip) {
                        found = Some(index);
                        break;
                    }
                    index = index
                        .checked_add(1)
                        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
                    current = clip.next_avm1_clip();
                }
                ActionTargetSnapshot::ClipExecIndex(
                    found.ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?,
                )
            };
            let action_type = match &action.action_type {
                ActionType::Normal { bytecode, name } => ActionTypeSnapshot::Normal {
                    bytecode: bytecode.as_ref().to_vec(),
                    name: ActionNameSnapshot::capture(name)?,
                },
                ActionType::Initialize { bytecode, name } => ActionTypeSnapshot::Initialize {
                    bytecode: bytecode.as_ref().to_vec(),
                    name: ActionNameSnapshot::capture(name)?,
                },
                ActionType::Construct {
                    constructor,
                    events,
                } => ActionTypeSnapshot::Construct {
                    constructor: constructor
                        .map(|object| Avm1ValueSnapshot::capture(Value::Object(object), mc, graph))
                        .transpose()?,
                    events: events.iter().map(|event| event.as_ref().to_vec()).collect(),
                },
                ActionType::Method { object, name, args } => ActionTypeSnapshot::Method {
                    object: Avm1ValueSnapshot::capture(Value::Object(*object), mc, graph)?,
                    name: SnapshotString::from_wstr(name.as_wstr()),
                    args: args
                        .iter()
                        .copied()
                        .map(|value| Avm1ValueSnapshot::capture(value, mc, graph))
                        .collect::<Result<_, _>>()?,
                },
                ActionType::NotifyListeners {
                    listener,
                    method,
                    args,
                } => ActionTypeSnapshot::NotifyListeners {
                    listener: SnapshotString::from_wstr(listener.as_wstr()),
                    method: SnapshotString::from_wstr(method.as_wstr()),
                    args: args
                        .iter()
                        .copied()
                        .map(|value| Avm1ValueSnapshot::capture(value, mc, graph))
                        .collect::<Result<_, _>>()?,
                },
            };
            Ok(QueuedActionSnapshot {
                clip_target,
                action_type,
                is_unload: action.is_unload,
            })
        })
        .collect()
}

fn restore_action_queue<'gc>(
    context: &mut UpdateContext<'gc>,
    stage: DisplayObject<'gc>,
    actions: &[QueuedActionSnapshot],
    graph: &RestoredPlayerGraph<'gc>,
) -> Result<(), PlayerStateRestoreError> {
    let mut restored = ActionQueue::new();
    for action in actions {
        let clip = match &action.clip_target {
            ActionTargetSnapshot::DisplayPath(path) => resolve_display_path(stage, path),
            ActionTargetSnapshot::ClipExecIndex(index) => {
                let mut current = context.avm1.clip_exec_list;
                for _ in 0..*index {
                    current = current.and_then(MovieClip::next_avm1_clip);
                }
                current.map(DisplayObject::from)
            }
        }
        .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
        let swf_version = clip.movie().version();
        let restore_value = |value: &Avm1ValueSnapshot| value.restore(context.gc_context, graph);
        let action_type = match &action.action_type {
            ActionTypeSnapshot::Normal { bytecode, name } => ActionType::Normal {
                bytecode: SwfSlice::from_bytes(bytecode.clone(), swf_version),
                name: name.restore(),
            },
            ActionTypeSnapshot::Initialize { bytecode, name } => ActionType::Initialize {
                bytecode: SwfSlice::from_bytes(bytecode.clone(), swf_version),
                name: name.restore(),
            },
            ActionTypeSnapshot::Construct {
                constructor,
                events,
            } => ActionType::Construct {
                constructor: constructor
                    .as_ref()
                    .map(&restore_value)
                    .transpose()?
                    .map(|value| match value {
                        Value::Object(object) => Ok(object),
                        _ => Err(PlayerStateRestoreError::InvalidNodeData),
                    })
                    .transpose()?,
                events: events
                    .iter()
                    .map(|event| SwfSlice::from_bytes(event.clone(), swf_version))
                    .collect(),
            },
            ActionTypeSnapshot::Method { object, name, args } => {
                let object = match restore_value(object)? {
                    Value::Object(object) => object,
                    _ => return Err(PlayerStateRestoreError::InvalidNodeData),
                };
                ActionType::Method {
                    object,
                    name: AvmString::new(
                        context.gc_context,
                        name.to_wstring()
                            .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                    ),
                    args: args.iter().map(&restore_value).collect::<Result<_, _>>()?,
                }
            }
            ActionTypeSnapshot::NotifyListeners {
                listener,
                method,
                args,
            } => ActionType::NotifyListeners {
                listener: AvmString::new(
                    context.gc_context,
                    listener
                        .to_wstring()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                ),
                method: AvmString::new(
                    context.gc_context,
                    method
                        .to_wstring()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                ),
                args: args.iter().map(&restore_value).collect::<Result<_, _>>()?,
            },
        };
        restored.queue_action(clip, action_type, action.is_unload);
    }
    *context.action_queue = restored;
    Ok(())
}

fn resolve_display_path<'gc>(
    mut current: DisplayObject<'gc>,
    path: &[u32],
) -> Option<DisplayObject<'gc>> {
    for index in path {
        current = current
            .as_container()?
            .iter_render_list()
            .nth(usize::try_from(*index).ok()?)?;
    }
    Some(current)
}

fn snapshot_clip_exec_entries<'gc>(
    avm1: &Avm1<'gc>,
    stage: DisplayObject<'gc>,
    mc: &Mutation<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<Vec<ClipExecEntrySnapshot>, PlayerStateGraphError> {
    let mut entries = Vec::new();
    let mut seen = Vec::new();
    let mut next = avm1.clip_exec_list;
    while let Some(clip) = next {
        let display_object = DisplayObject::from(clip);
        if seen
            .iter()
            .any(|seen_clip| DisplayObject::ptr_eq(*seen_clip, display_object))
        {
            return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
        }
        seen.push(display_object);
        let mut path = Vec::new();
        if find_display_path(stage, display_object, &mut path) {
            entries.push(ClipExecEntrySnapshot::DisplayPath(path));
        } else {
            let display_tree = snapshot_display_tree_with_avm1(display_object, mc, graph)?;
            entries.push(ClipExecEntrySnapshot::DetachedClip { display_tree });
        }
        next = clip.next_avm1_clip();
    }
    Ok(entries)
}

fn restore_clip_exec_entries<'gc>(
    context: &mut UpdateContext<'gc>,
    stage: DisplayObject<'gc>,
    entries: &[ClipExecEntrySnapshot],
    graph: &RestoredPlayerGraph<'gc>,
) -> Result<(), PlayerStateRestoreError> {
    let mut target_clips = Vec::new();
    let mut current = context.avm1.clip_exec_list;
    while let Some(clip) = current {
        let display_object = DisplayObject::from(clip);
        if target_clips.iter().any(|previous: &MovieClip<'gc>| {
            DisplayObject::ptr_eq(DisplayObject::from(*previous), display_object)
        }) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        target_clips.push(clip);
        current = clip.next_avm1_clip();
    }

    let mut clips = Vec::with_capacity(entries.len());
    let mut used_detached = Vec::new();
    for entry in entries {
        let clip = match entry {
            ClipExecEntrySnapshot::DisplayPath(path) => resolve_display_path(stage, path)
                .and_then(DisplayObject::as_movie_clip)
                .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?,
            ClipExecEntrySnapshot::ExistingOrdinal(index) => target_clips
                .get(
                    usize::try_from(*index)
                        .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?,
                )
                .copied()
                .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?,
            ClipExecEntrySnapshot::DetachedClip { display_tree } => {
                let root = display_tree
                    .iter()
                    .find(|node| node.path.is_empty())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let mut matches = target_clips.iter().copied().filter(|clip| {
                    let display_object = DisplayObject::from(*clip);
                    let mut path = Vec::new();
                    !find_display_path(stage, display_object, &mut path)
                        && !used_detached.iter().any(|used: &MovieClip<'gc>| {
                            DisplayObject::ptr_eq(DisplayObject::from(*used), display_object)
                        })
                        && detached_clip_identity_matches(root, *clip)
                });
                let first_match = matches.next();
                let second_match = matches.next();
                let clip = match (first_match, second_match) {
                    (Some(clip), None) => clip,
                    _ => instantiate_detached_clip(context, stage, root)?,
                };
                used_detached.push(clip);
                let depth = root
                    .depth
                    .parse::<i32>()
                    .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
                let display_object = DisplayObject::from(clip);
                if display_object.depth() != depth {
                    display_object.set_depth(depth);
                }
                restore_display_tree(display_object, display_tree, context, graph)?;
                clip
            }
        };
        clips.push(clip);
    }
    let gc_context = context.gc_context;
    context.avm1.restore_clip_exec_list_nodes(gc_context, clips)
}

fn detached_clip_identity_matches(root: &DisplayTreeNodeSnapshot, clip: MovieClip<'_>) -> bool {
    let display_object = DisplayObject::from(clip);
    root.character_id == format!("{:?}", display_object.id())
        && root.depth == format!("{:?}", display_object.depth())
        && root.name
            == display_object
                .name()
                .map(|name| SnapshotString::from_wstr(name.as_wstr()))
}

fn instantiate_detached_clip<'gc>(
    context: &mut UpdateContext<'gc>,
    stage: DisplayObject<'gc>,
    root: &DisplayTreeNodeSnapshot,
) -> Result<MovieClip<'gc>, PlayerStateRestoreError> {
    let character_id = root
        .character_id
        .parse::<CharacterId>()
        .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
    let movie = stage.movie();
    let depth = root
        .depth
        .parse::<i32>()
        .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
    let library = context.library.library_for_movie_mut(movie);
    let display_object = library
        .instantiate_by_id(character_id, context.gc_context)
        .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
    display_object.post_instantiation(context, None, Instantiator::Movie, false);
    display_object.set_depth(depth);
    display_object
        .as_movie_clip()
        .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)
}

fn instantiate_detached_display_root<'gc>(
    context: &mut UpdateContext<'gc>,
    stage: DisplayObject<'gc>,
    snapshot: &DetachedDisplayRootSnapshot,
) -> Result<DisplayObject<'gc>, PlayerStateRestoreError> {
    let root = snapshot
        .display_tree
        .iter()
        .find(|node| node.path.is_empty())
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
    let character_id = root
        .character_id
        .parse::<CharacterId>()
        .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
    let depth = root
        .depth
        .parse::<i32>()
        .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
    let display_object = if character_id == 0
        && snapshot.type_tag == crate::avm1::object::EDIT_TEXT_SNAPSHOT_TYPE_TAG
    {
        let edit_text = root
            .edit_text
            .as_ref()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        DisplayObject::from(EditText::new(
            context,
            stage.movie(),
            0.0,
            0.0,
            f64::from_bits(edit_text.width_bits),
            f64::from_bits(edit_text.height_bits),
        ))
    } else if character_id == 0
        && snapshot.type_tag == crate::avm1::object::DISPLAY_OBJECT_SNAPSHOT_TYPE_TAG
    {
        let clip = MovieClip::new(stage.movie(), context.gc_context);
        clip.set_placed_by_avm1_script(true);
        DisplayObject::from(clip)
    } else {
        context
            .library
            .library_for_movie_mut(stage.movie())
            .instantiate_by_id(character_id, context.gc_context)
            .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?
    };
    display_object.post_instantiation(context, None, Instantiator::Movie, false);
    display_object.set_depth(depth);
    let type_matches = match snapshot.type_tag.as_str() {
        crate::avm1::object::DISPLAY_OBJECT_SNAPSHOT_TYPE_TAG => {
            display_object.as_movie_clip().is_some()
        }
        crate::avm1::object::BUTTON_SNAPSHOT_TYPE_TAG => display_object.as_avm1_button().is_some(),
        crate::avm1::object::EDIT_TEXT_SNAPSHOT_TYPE_TAG => display_object.as_edit_text().is_some(),
        crate::avm1::object::VIDEO_SNAPSHOT_TYPE_TAG => display_object.as_video().is_some(),
        _ => false,
    };
    if !type_matches {
        return Err(PlayerStateRestoreError::NodeTypeMismatch);
    }
    Ok(display_object)
}

impl<'gc> Avm1<'gc> {
    pub(crate) fn clip_exec_list_head(&self) -> Option<MovieClip<'gc>> {
        self.clip_exec_list
    }

    pub(crate) fn global_state_restore_backup(
        &self,
        renderer: &mut dyn ruffle_render::backend::RenderBackend,
    ) -> Avm1GlobalStateRestoreBackup<'gc> {
        Avm1GlobalStateRestoreBackup {
            case_sensitive: GlobalEnvRestoreBackup::capture(&self.env_case_sensitive, renderer),
            case_insensitive: GlobalEnvRestoreBackup::capture(&self.env_case_insensitive, renderer),
        }
    }

    pub(crate) fn restore_global_state_backup(
        &mut self,
        mc: &Mutation<'gc>,
        backup: Avm1GlobalStateRestoreBackup<'gc>,
    ) {
        backup
            .case_sensitive
            .restore(&mut self.env_case_sensitive, mc, true);
        backup
            .case_insensitive
            .restore(&mut self.env_case_insensitive, mc, false);
    }

    pub fn new(context: &mut StringContext<'gc>, player_version: PlayerVersion) -> Self {
        let gc_context = context.gc();

        Self {
            player_version,
            constant_pool: Gc::new(gc_context, vec![]),
            env_case_insensitive: GlobalEnv::create(context),
            env_case_sensitive: GlobalEnv::create(context),
            display_properties: stage_object::DisplayPropertyMap::new(context),
            stack: vec![],
            registers: [Value::Undefined; 4],
            halted: false,
            max_recursion_depth: 255,
            has_mouse_listener: false,
            clip_exec_list: None,

            use_new_invalid_bounds_value: false,
            lazy_initialized_prototypes: Vec::new(),
        }
    }

    pub fn load_player_globals(context: &mut UpdateContext<'gc>) {
        avm1::globals::load_playerglobal(context);
        context.avm1.env_case_sensitive.initialize_baseline();
        context.avm1.env_case_insensitive.initialize_baseline();
    }

    /// Add a stack frame that executes code in timeline scope
    ///
    /// This creates a new frame stack.
    pub fn run_stack_frame_for_action(
        active_clip: DisplayObject<'gc>,
        name: &str,
        code: SwfSlice,
        context: &mut UpdateContext<'gc>,
    ) {
        if context.avm1.halted {
            // We've been told to ignore all future execution.
            return;
        }

        let clip_obj = active_clip.object1_or_bare(context.gc());
        let child_scope = Gc::new(
            context.gc(),
            Scope::new(
                context.avm1.global_scope(active_clip.swf_version()),
                scope::ScopeClass::Target,
                clip_obj,
            ),
        );
        let constant_pool = context.avm1.constant_pool;
        let mut child_activation = Activation::from_action(
            context,
            ActivationIdentifier::root(name),
            active_clip.swf_version(),
            child_scope,
            constant_pool,
            active_clip,
            clip_obj.into(),
            None,
            &[],
        );
        if let Err(e) = child_activation.run_actions(code) {
            Self::handle_error(&mut child_activation, e);
        }
    }

    /// Add a stack frame that executes code in globals scope
    ///
    /// This creates a new frame stack.
    pub fn run_stack_frame_for_globals(code: SwfSlice, context: &mut UpdateContext<'gc>) {
        if context.avm1.halted {
            // We've been told to ignore all future execution.
            return;
        }

        let constant_pool = context.avm1.constant_pool;
        // Initialize the playerglobal SWF in both case-sensitive and case-insensitive environments.
        for swf_version in [6, 8] {
            let mut child_activation = Activation::from_action(
                context,
                ActivationIdentifier::root("playerglobal"),
                swf_version,
                context.avm1.global_scope(swf_version),
                constant_pool,
                context.stage.as_displayobject(),
                Value::Null,
                None,
                &[],
            );
            if let Err(e) = child_activation.run_actions(code.clone()) {
                Self::handle_error(&mut child_activation, e);
            }
        }
    }

    /// Add a stack frame that executes code in initializer scope.
    ///
    /// This creates a new frame stack.
    pub fn run_with_stack_frame_for_display_object<F, R>(
        active_clip: DisplayObject<'gc>,
        action_context: &mut UpdateContext<'gc>,
        function: F,
    ) -> R
    where
        for<'b> F: FnOnce(&mut Activation<'b, 'gc>) -> R,
    {
        let clip_obj = active_clip
            .object1()
            .expect("No script object for display object");
        let child_scope = Gc::new(
            action_context.gc(),
            Scope::new(
                action_context.avm1.global_scope(active_clip.swf_version()),
                scope::ScopeClass::Target,
                clip_obj,
            ),
        );
        let constant_pool = action_context.avm1.constant_pool;
        let mut activation = Activation::from_action(
            action_context,
            ActivationIdentifier::root("[Display Object]"),
            active_clip.swf_version(),
            child_scope,
            constant_pool,
            active_clip,
            clip_obj.into(),
            None,
            &[],
        );
        function(&mut activation)
    }

    /// Add a stack frame that executes code in initializer scope.
    ///
    /// This creates a new frame stack.
    pub fn run_stack_frame_for_init_action(
        active_clip: DisplayObject<'gc>,
        code: SwfSlice,
        context: &mut UpdateContext<'gc>,
    ) {
        if context.avm1.halted {
            // We've been told to ignore all future execution.
            return;
        }

        let clip_obj = active_clip.object1_or_bare(context.gc());
        let child_scope = Gc::new(
            context.gc(),
            Scope::new(
                context.avm1.global_scope(active_clip.swf_version()),
                scope::ScopeClass::Target,
                clip_obj,
            ),
        );
        context.avm1.push(Value::Undefined);
        let constant_pool = context.avm1.constant_pool;
        let mut child_activation = Activation::from_action(
            context,
            ActivationIdentifier::root("[Init]"),
            active_clip.swf_version(),
            child_scope,
            constant_pool,
            active_clip,
            clip_obj.into(),
            None,
            &[],
        );
        if let Err(e) = child_activation.run_actions(code) {
            Self::handle_error(&mut child_activation, e);
        }
    }

    /// Add a stack frame that executes code in timeline scope for an object
    /// method, such as an event handler.
    ///
    /// This creates a new frame stack.
    pub fn run_stack_frame_for_method(
        active_clip: DisplayObject<'gc>,
        obj: Object<'gc>,
        name: AvmString<'gc>,
        args: &[Value<'gc>],
        context: &mut UpdateContext<'gc>,
    ) {
        if context.avm1.halted {
            // We've been told to ignore all future execution.
            return;
        }

        let name_utf8 = &name.to_utf8_lossy();
        let mut activation =
            Activation::from_nothing(context, ActivationIdentifier::root(name_utf8), active_clip);

        let _ = obj.call_method(name, args, &mut activation, ExecutionReason::Special);
    }

    pub fn notify_system_listeners(
        active_clip: DisplayObject<'gc>,
        broadcaster_name: AvmString<'gc>,
        method: AvmString<'gc>,
        args: &[Value<'gc>],
        context: &mut UpdateContext<'gc>,
    ) {
        let mut activation = Activation::from_nothing(
            context,
            ActivationIdentifier::root("[System Listeners]"),
            active_clip,
        );

        let broadcaster = activation
            .global_object()
            .get(broadcaster_name, &mut activation)
            .and_then(|v| v.coerce_to_object_or_bare(&mut activation))
            .unwrap();

        let has_listener =
            broadcast_internal(broadcaster, args, method, &mut activation).unwrap_or(false);

        if &broadcaster_name == b"Mouse" {
            context.avm1.has_mouse_listener = has_listener;
        }
    }

    /// Returns true if the `Mouse` object has a listener registered.
    /// Used to prevent mouse wheel scrolling on web.
    pub fn has_mouse_listener(&self) -> bool {
        self.has_mouse_listener
    }

    /// Halts the AVM, preventing execution of any further actions.
    ///
    /// If the AVM is currently evaluating an action, it will continue until it realizes that it has
    /// been halted. If an immediate stop is required, an Error must be raised inside of the execution.
    ///
    /// This is most often used when serious errors or infinite loops are encountered.
    pub fn halt(&mut self) {
        if !self.halted {
            self.halted = true;
            tracing::error!("No more actions will be executed in this movie.")
        }
    }

    pub fn stack_len(&self) -> usize {
        self.stack.len()
    }

    pub fn truncate_stack(&mut self, len: usize) {
        self.stack.truncate(len);
    }

    /// Resets the operand stack and the global registers.
    ///
    /// AVM1 bytecode may leave the stack unbalanced, or access global registers
    /// without initializing them, so this method should be called after executing
    /// bytecode to clear any left-overs.
    pub fn clear(&mut self) {
        self.stack.clear();
        self.registers = [Value::Undefined; 4];
    }

    pub fn push(&mut self, value: Value<'gc>) {
        self.stack.push(value);
    }

    pub fn pop(&mut self) -> Value<'gc> {
        self.stack.pop().unwrap_or_else(|| {
            tracing::warn!("Avm1::pop: Stack underflow");
            Value::Undefined
        })
    }

    #[inline(always)]
    pub fn is_case_sensitive(swf_version: u8) -> bool {
        swf_version >= 7
    }

    /// Obtain a reference to the global scope.
    pub fn global_scope(&self, swf_version: u8) -> Gc<'gc, Scope<'gc>> {
        if Self::is_case_sensitive(swf_version) {
            self.env_case_sensitive.global_scope
        } else {
            self.env_case_insensitive.global_scope
        }
    }

    /// Obtain system built-in prototypes for this instance.
    pub fn prototypes(&self, swf_version: u8) -> &avm1::globals::SystemPrototypes<'gc> {
        if Self::is_case_sensitive(swf_version) {
            &self.env_case_sensitive.prototypes
        } else {
            &self.env_case_insensitive.prototypes
        }
    }

    /// Obtains the constant pool to use for new activations from code sources that
    /// don't close over the constant pool they were defined with.
    pub fn constant_pool(&self) -> Gc<'gc, Vec<Value<'gc>>> {
        self.constant_pool
    }

    /// Sets the constant pool to use for new activations from code sources that
    /// don't close over the constant pool they were defined with.
    pub fn set_constant_pool(&mut self, constant_pool: Gc<'gc, Vec<Value<'gc>>>) {
        self.constant_pool = constant_pool;
    }

    /// DisplayObject property map.
    pub fn display_properties(&self) -> &stage_object::DisplayPropertyMap<'gc> {
        &self.display_properties
    }

    pub fn max_recursion_depth(&self) -> u16 {
        self.max_recursion_depth
    }

    pub fn set_max_recursion_depth(&mut self, max_recursion_depth: u16) {
        self.max_recursion_depth = max_recursion_depth
    }

    /// The Flash Player version we're emulating.
    pub fn player_version(&self) -> PlayerVersion {
        self.player_version
    }

    pub(crate) fn set_player_version(&mut self, player_version: PlayerVersion) {
        self.player_version = player_version;
    }

    pub fn get_register(&self, id: usize) -> Option<&Value<'gc>> {
        self.registers.get(id)
    }

    pub fn get_register_mut(&mut self, id: usize) -> Option<&mut Value<'gc>> {
        self.registers.get_mut(id)
    }

    /// Find all display objects with negative depth recursively
    ///
    /// If an object is pending removal due to being removed by a removeObject tag on the previous frame,
    /// while it had an unload event listener attached, avm1 requires that the object is kept around for one extra frame.
    ///
    /// This will be called at the start of each frame, to gather the objects for removal
    fn find_display_objects_pending_removal(
        obj: DisplayObject<'gc>,
        out: &mut Vec<DisplayObject<'gc>>,
    ) {
        if let Some(parent) = obj.as_container() {
            for child in parent.iter_render_list() {
                if child.avm1_pending_removal() {
                    out.push(child);
                }

                Self::find_display_objects_pending_removal(child, out);
            }
        }
    }

    /// Remove all display objects pending removal
    /// See [`find_display_objects_pending_removal`] for details
    fn remove_pending(context: &mut UpdateContext<'gc>) {
        // Storage for objects to remove
        // Have to do this in two passes to avoid borrow-mut while already borrowed
        let mut out = Vec::new();

        // Find objects to remove
        for level in context.stage.iter_render_list() {
            Self::find_display_objects_pending_removal(level, &mut out);
        }

        for &child in &out {
            // Get the parent of this object
            if let Some(parent_container) = child.parent().and_then(|p| p.as_container()) {
                // Remove it
                parent_container.remove_child_directly(context, child);

                // Update pending removal state
                parent_container
                    .raw_container_mut(context.gc())
                    .update_pending_removals();
            } else {
                // TODO Investigate it. This situation seems impossible, yet it happens.
                tracing::warn!(
                    "AVM1 object pending removal doesn't have a parent, object={:?}, pending removal={:?}",
                    child,
                    out
                );
            }
        }
    }

    // Run a single frame.
    #[instrument(level = "debug", skip_all)]
    pub fn run_frame(context: &mut UpdateContext<'gc>) {
        // Remove pending objects
        Self::remove_pending(context);

        // In AVM1, we only ever execute the idle phase, and all the work that
        // would ordinarily be phased is instead run all at once in whatever order
        // the SWF requests it.
        *context.frame_phase = FramePhase::Idle;

        // AVM1 execution order is determined by the global execution list, based on instantiation order.
        let mut prev: Option<MovieClip<'gc>> = None;
        let mut next = context.avm1.clip_exec_list;
        let mut execution_order = 0usize;
        while let Some(clip) = next {
            next = clip.next_avm1_clip();
            if clip.avm1_removed() {
                // Clean up removed clips from this frame or a previous frame.
                if let Some(prev) = prev {
                    prev.set_next_avm1_clip(context.gc(), next);
                } else {
                    context.avm1.clip_exec_list = next;
                }
                clip.set_next_avm1_clip(context.gc(), None);
            } else {
                if logger::avm1_exec_list_trace_active() {
                    let name = clip
                        .name()
                        .map(|name| name.to_string())
                        .unwrap_or_else(|| "<unnamed>".to_string());
                    if logger::avm1_exec_list_trace_matches(&name) {
                        eprintln!(
                            "[ruffle.exec] order={} id={} name={} frame={:?} entries={}",
                            execution_order,
                            clip.id(),
                            name,
                            clip.current_frame(),
                            clip.avm1_frame_entries()
                        );
                    }
                }
                execution_order += 1;
                clip.run_frame_avm1(context);
                prev = Some(clip);
            }
        }

        // Fire "onLoadInit" events and remove completed movie loaders.
        context
            .load_manager
            .movie_clip_on_load(context.action_queue, &context.strings);

        *context.frame_phase = FramePhase::Idle;

        // Looks like the stack is cleared between frames.
        context.avm1.clear();
    }

    /// Adds a movie clip to the execution list.
    ///
    /// This should be called whenever a movie clip is created, and controls the order of
    /// execution for AVM1 movies.
    pub fn add_to_exec_list(&mut self, gc_context: &Mutation<'gc>, clip: MovieClip<'gc>) {
        // Adding while iterating is safe, as this does not modify any active nodes.
        if clip.next_avm1_clip().is_none() {
            clip.set_next_avm1_clip(gc_context, self.clip_exec_list);
            self.clip_exec_list = Some(clip);
        }
    }

    pub(crate) fn remove_from_exec_list(
        &mut self,
        gc_context: &Mutation<'gc>,
        clip: MovieClip<'gc>,
    ) {
        let target = DisplayObject::from(clip);
        let mut previous: Option<MovieClip<'gc>> = None;
        let mut current = self.clip_exec_list;
        while let Some(current_clip) = current {
            let current_display_object = DisplayObject::from(current_clip);
            let next = current_clip.next_avm1_clip();
            if DisplayObject::ptr_eq(current_display_object, target) {
                if let Some(previous) = previous {
                    previous.set_next_avm1_clip(gc_context, next);
                } else {
                    self.clip_exec_list = next;
                }
                current_clip.set_next_avm1_clip(gc_context, None);
                return;
            }
            previous = Some(current_clip);
            current = next;
        }
    }

    fn restore_clip_exec_list(
        &mut self,
        mc: &Mutation<'gc>,
        stage: DisplayObject<'gc>,
        paths: &[Vec<u32>],
    ) -> Result<(), PlayerStateRestoreError> {
        let mut clips = Vec::with_capacity(paths.len());
        for path in paths {
            let clip = resolve_display_path(stage, path)
                .and_then(DisplayObject::as_movie_clip)
                .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
            clips.push(clip);
        }
        self.restore_clip_exec_list_nodes(mc, clips)
    }

    fn restore_clip_exec_list_nodes(
        &mut self,
        mc: &Mutation<'gc>,
        clips: Vec<MovieClip<'gc>>,
    ) -> Result<(), PlayerStateRestoreError> {
        for (index, clip) in clips.iter().copied().enumerate() {
            let display_object = DisplayObject::from(clip);
            if clips[..index].iter().any(|previous| {
                DisplayObject::ptr_eq(DisplayObject::from(*previous), display_object)
            }) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
        }

        let mut old_next = self.clip_exec_list;
        let mut old_clips = Vec::new();
        while let Some(clip) = old_next {
            let display_object = DisplayObject::from(clip);
            if old_clips
                .iter()
                .any(|previous| DisplayObject::ptr_eq(*previous, display_object))
            {
                break;
            }
            old_clips.push(display_object);
            old_next = clip.next_avm1_clip();
            clip.set_next_avm1_clip(mc, None);
        }

        for (index, clip) in clips.iter().copied().enumerate() {
            clip.set_next_avm1_clip(mc, clips.get(index + 1).copied());
        }
        self.clip_exec_list = clips.first().copied();
        Ok(())
    }

    pub fn get_registered_constructor(
        &self,
        swf_version: u8,
        symbol: AvmString<'gc>,
    ) -> Option<Object<'gc>> {
        let is_case_sensitive = Self::is_case_sensitive(swf_version);
        let registry = if is_case_sensitive {
            &self.env_case_sensitive.constructor_registry
        } else {
            &self.env_case_insensitive.constructor_registry
        };
        registry.get(symbol, is_case_sensitive).copied()
    }

    /// Finds the class name associated with a given constructor function.
    /// This is specifically required for AMF0 TypedObject serialization.
    pub fn get_class_name_by_constructor(
        &self,
        swf_version: u8,
        constructor: Object<'gc>,
    ) -> Option<AvmString<'gc>> {
        let is_case_sensitive = Self::is_case_sensitive(swf_version);
        let registry = if is_case_sensitive {
            &self.env_case_sensitive.constructor_registry
        } else {
            &self.env_case_insensitive.constructor_registry
        };
        // Iterate through the PropertyMap to find the matching constructor reference.
        // If multiple aliases point to the same constructor, this will grab the one
        // based on the PropertyMap's iteration order.
        for (alias, registered_constructor) in registry.iter() {
            // We compare by pointer identity because `Object.registerClass` associates
            // a string with a specific Function object reference in memory. We need to
            // verify it is the exact same object, not just an object with equal values.
            if Object::ptr_eq(*registered_constructor, constructor) {
                return Some(alias);
            }
        }
        None
    }

    pub fn register_constructor(
        &mut self,
        swf_version: u8,
        symbol: AvmString<'gc>,
        constructor: Option<Object<'gc>>,
    ) {
        let is_case_sensitive = Self::is_case_sensitive(swf_version);
        let registry = if is_case_sensitive {
            &mut self.env_case_sensitive.constructor_registry
        } else {
            &mut self.env_case_insensitive.constructor_registry
        };
        if let Some(constructor) = constructor {
            if !is_case_sensitive {
                // In case-insensitive mode, PropertyMap updates the value but preserves
                // the original casing of the key. Flash Player overwrites both.
                // We must remove it first to ensure the new casing is stored.
                // This is necessary for AMF0 serialization of TypedObjects.
                registry.remove(symbol, is_case_sensitive);
            }
            registry.insert(symbol, constructor, is_case_sensitive);
        } else {
            registry.remove(symbol, is_case_sensitive);
        }
    }

    /// Returns use_new_invalid_bounds_value.
    pub fn get_use_new_invalid_bounds_value(&self) -> bool {
        self.use_new_invalid_bounds_value
    }

    /// Sets use_new_invalid_bounds_value to true.
    pub fn activate_use_new_invalid_bounds_value(&mut self) {
        self.use_new_invalid_bounds_value = true;
    }

    /// Marks `proto` as having got the lazily defined properties of a native
    /// class, returning whether it didn't have them yet.
    pub fn mark_lazy_proto_initialized(&mut self, mc: &Mutation<'gc>, proto: Object<'gc>) -> bool {
        let initialized = &mut self.lazy_initialized_prototypes;
        initialized.retain(|p| p.upgrade(mc).is_some());
        if initialized
            .iter()
            .any(|p| p.upgrade(mc).is_some_and(|p| Object::ptr_eq(p, proto)))
        {
            return false;
        }
        initialized.push(proto.as_weak());
        true
    }

    /// Handle errors raised by deferred AMF0 Date constructors.
    ///
    /// Flash reports thrown values from these constructors as undefined and
    /// recursion-limit errors as a stack-overflow warning. Keep this behavior
    /// scoped to this path; ordinary AVM1 recursion errors use the generic
    /// error handler.
    pub fn handle_deferred_date_constructor_error(
        activation: &mut Activation<'_, 'gc>,
        error: Error<'gc>,
    ) {
        let error = match error {
            Error::ThrownValue(_) => Error::ThrownValue(Value::Undefined),
            error => error,
        };

        match error {
            Error::FunctionRecursionLimit(_) => {
                activation.context.avm_warning("Stack overflow");
                activation.context.avm1.halt();
            }
            error => Self::handle_error(activation, error),
        }
    }

    pub fn handle_error(activation: &mut Activation<'_, 'gc>, error: Error<'gc>) {
        match &error {
            Error::ThrownValue(value) => {
                tracing::warn!("Uncaught AVM1 error: {value:?}");

                let string = if let Ok(message) = value.coerce_to_string(activation) {
                    Cow::Owned(message.to_utf8_lossy().to_string())
                } else {
                    // The only Value variant that can throw an error when being stringified
                    // is Object, so just print "[type Object]".
                    Cow::Borrowed("[type Object]")
                };

                activation
                    .context
                    .avm_warning(&format!("Uncaught exception, {string}"));

                // Continue execution without halting.
                return;
            }
            Error::InvalidBytecode(swf_error) => {
                tracing::error!("{}: {}", error, swf_error);
            }
            _ => {
                tracing::error!("{}", error);
            }
        }
        activation.context.avm1.halt();
    }
}

/// Utility function used by `Avm1::action_wait_for_frame` and
/// `Avm1::action_wait_for_frame_2`.
pub fn skip_actions(reader: &mut Reader<'_>, num_actions_to_skip: u8) {
    for _ in 0..num_actions_to_skip {
        if let Err(e) = reader.read_action() {
            tracing::warn!("Couldn't skip action: {}", e);
        }
    }
}

#[cfg(test)]
mod player_state_snapshot_tests {
    use super::*;

    fn make_snapshot(button_state: Option<u8>) -> Avm1RuntimeSnapshot {
        Avm1RuntimeSnapshot {
            stack: Vec::new(),
            registers: Vec::new(),
            constant_pool: Vec::new(),
            global_case_sensitive: Vec::new(),
            global_case_insensitive: Vec::new(),
            display_tree: vec![DisplayTreeNodeSnapshot {
                path: Vec::new(),
                character_id: "0".to_owned(),
                depth: "0".to_owned(),
                avm1_object: None,
                avm2_stage_object: None,
                pending_removal: false,
                avm1_removed: false,
                name: None,
                visible: true,
                matrix: DisplayMatrixSnapshot {
                    a: 1.0_f32.to_bits(),
                    b: 0.0_f32.to_bits(),
                    c: 0.0_f32.to_bits(),
                    d: 1.0_f32.to_bits(),
                    tx: 0,
                    ty: 0,
                },
                scale9_grid: None,
                scroll_rect: None,
                sound_transform: None,
                transformed_by_script: None,
                movie_clip: None,
                button_state,
                edit_text: None,
                video_size: None,
                video_state: None,
            }],
            detached_display_roots: Vec::new(),
            clip_exec_paths: Vec::new(),
            clip_exec_entries: Vec::new(),
            action_queue: Vec::new(),
            function_object_ids: Vec::new(),
            external_callable_bindings: Vec::new(),
            native_callable_aliases: Vec::new(),
            halted: false,
            max_recursion_depth: 255,
            has_mouse_listener: false,
            use_new_invalid_bounds_value: false,
        }
    }

    #[test]
    fn display_tree_button_state_round_trips_and_rejects_invalid_codes() {
        let snapshot = make_snapshot(Some(2));
        let encoded = serde_json::to_value(&snapshot).unwrap();
        let decoded: Avm1RuntimeSnapshot = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.display_tree[0].button_state, Some(2));
        assert!(decoded.validate_display_path_dependencies());

        let invalid = make_snapshot(Some(3));
        assert!(!invalid.validate_display_path_dependencies());

        let mut legacy = serde_json::to_value(make_snapshot(None)).unwrap();
        legacy["display_tree"][0]
            .as_object_mut()
            .unwrap()
            .remove("button_state");
        legacy["display_tree"][0]
            .as_object_mut()
            .unwrap()
            .remove("edit_text");
        let legacy: Avm1RuntimeSnapshot = serde_json::from_value(legacy).unwrap();
        assert_eq!(legacy.display_tree[0].button_state, None);
        assert_eq!(legacy.display_tree[0].edit_text, None);
        assert!(legacy.validate_display_path_dependencies());
    }

    #[test]
    fn avm2_stage_object_links_bind_by_display_path() {
        let mut snapshot = make_snapshot(None);
        snapshot.display_tree[0].path = vec![1, 0];
        snapshot.display_tree[0].character_id = "1".to_owned();
        let node_id = crate::player_state::NodeId::from_u32(7).unwrap();

        snapshot.bind_avm2_stage_objects(&HashMap::from([(vec![1, 0], node_id)]));

        assert_eq!(snapshot.display_tree[0].avm2_stage_object, Some(node_id));
    }
}
