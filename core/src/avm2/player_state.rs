//! AVM2 value/object graph codecs for Player state.
#![allow(dead_code)] // The domain-global adapter is still being connected.

use crate::avm2::activation::Activation;
use crate::avm2::api_version::ApiVersion;
use crate::avm2::array::ArrayStorage;
use crate::avm2::bytearray::{Endian, ObjectEncoding};
use crate::avm2::class::Class;
use crate::avm2::domain::Domain;
use crate::avm2::dynamic_map::DynamicKey;
use crate::avm2::function::BoundMethod;
use crate::avm2::method::Method;
use crate::avm2::namespace::Namespace;
use crate::avm2::object::{
    ArrayObject, ByteArrayObject, ClassObject, ClassObjectData, ContentElementObject,
    Context3DObject, DateObject, DictionaryObject, DispatchObject, DispatchObjectData, ElementData,
    ElementFormatObject, FontDescriptionObject, FunctionObject, FunctionObjectData,
    LoaderInfoObject, LoaderStream, LocalConnectionObject, NamespaceObject, NetStreamObject,
    Object, RegExpObject, ScriptObject, ScriptObjectData, ScriptObjectWrapper, SharedObjectObject,
    SoundChannelObject, SoundObject, Stage3DObject, StageObject, StyleSheetObject, TObject,
    TabStopObject, TextBlockObject, TextureObject, TextureObjectDescriptor, TextureUpload,
    VectorObject,
};
use crate::avm2::scope::{Scope, ScopeChain};
use crate::avm2::script::Script;
use crate::avm2::value::Avm2ValueSnapshot;
use crate::avm2::vector::VectorStorage;
use crate::avm2::{Avm2, Avm2StrRepresentable};
use crate::avm2::{Multiname, QName};
use crate::character::Character;
use crate::context::UpdateContext;
use crate::display_object::TDisplayObjectContainer as _;
use crate::display_object::{
    Avm2Button, Bitmap, ButtonState, ButtonTracking, DisplayObject, EditText, LoaderDisplay,
    MovieClip, TDisplayObject as _, TextLine, Video,
};
use crate::fte::{
    BreakOpportunityValue, CffHintingValue, DigitCaseValue, DigitWidthValue, FontLookupValue,
    FontPostureValue, FontWeightValue, KerningValue, LigatureLevelValue, RenderingModeValue,
    TabAlignmentValue, TextBaselineValue, TextLineCreationResultValue, TextLineValidity,
    TextRotationValue, TypographicCaseValue,
};
use crate::html::{TextDisplay, TextFormat};
use crate::loader::ContentType;
use crate::player_state::{
    NodeId, PlayerStateGraphBuilder, PlayerStateGraphError, PlayerStateHeader,
    PlayerStateNodeCodec, PlayerStateRestoreError, RestoredPlayerGraph, RuntimeNodeRecord,
    SnapshotString,
};
use crate::string::{AvmString, WStr};
use crate::tag_utils::{SwfMovie, SwfMovieData};
use gc_arena::{DynamicRoot, DynamicRootSet, Gc, Mutation, Rootable};
use std::collections::{HashMap, HashSet};

const SCRIPT_OBJECT_TYPE_TAG: &str = "ruffle.avm2.script_object.v1";
pub(crate) const SHARED_OBJECT_OBJECT_TYPE_TAG: &str = "ruffle.avm2.shared_object.v1";
pub(crate) const SOUND_CHANNEL_OBJECT_TYPE_TAG: &str = "ruffle.avm2.sound_channel_object.v1";
pub(crate) const SOUND_OBJECT_TYPE_TAG: &str = "ruffle.avm2.sound_object.v1";
pub(crate) const NET_STREAM_OBJECT_TYPE_TAG: &str = "ruffle.avm2.net_stream_object.v1";
pub(crate) const LOCAL_CONNECTION_OBJECT_TYPE_TAG: &str = "ruffle.avm2.local_connection_object.v1";

pub(crate) fn resolve_sound_object_class<'gc>(
    context: &mut UpdateContext<'gc>,
) -> Result<ClassObject<'gc>, PlayerStateRestoreError> {
    let domain = context.avm2.playerglobals_domain();
    let mut activation = Activation::from_domain(context, domain);
    let package = activation
        .strings()
        .intern_static(WStr::from_units(b"flash.media"));
    let name = activation
        .strings()
        .intern_static(WStr::from_units(b"Sound"));
    let namespace = Namespace::package(package, ApiVersion::VM_INTERNAL, activation.strings());
    domain
        .get_defined_value(&mut activation, QName::new(namespace, name))
        .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?
        .as_object()
        .and_then(Object::as_class_object)
        .ok_or(PlayerStateRestoreError::InvalidNodeData)
}
const ARRAY_OBJECT_TYPE_TAG: &str = "ruffle.avm2.array_object.v1";
const EVENT_DISPATCHER_TYPE_TAG: &str = "ruffle.avm2.event_dispatcher.v1";
const DISPATCH_OBJECT_TYPE_TAG: &str = "ruffle.avm2.dispatch_object.v1";
const UNCAUGHT_ERROR_EVENTS_TYPE_TAG: &str = "ruffle.avm2.uncaught_error_events.v1";
const LOADER_INFO_OBJECT_TYPE_TAG: &str = "ruffle.avm2.loader_info_object.v1";
const LOADER_STAGE_OBJECT_TYPE_TAG: &str = "ruffle.avm2.loader_stage_object.v1";
const MOVIE_CLIP_STAGE_OBJECT_TYPE_TAG: &str = "ruffle.avm2.movie_clip_stage_object.v1";
const CHARACTER_STAGE_OBJECT_TYPE_TAG: &str = "ruffle.avm2.character_stage_object.v1";
const SIMPLE_BUTTON_STAGE_OBJECT_TYPE_TAG: &str = "ruffle.avm2.simple_button_stage_object.v1";
const FUNCTION_OBJECT_TYPE_TAG: &str = "ruffle.avm2.function_object.v1";
const CUSTOM_SCRIPT_OBJECT_TYPE_TAG: &str = "ruffle.avm2.custom_script_object.v1";
const CLASS_OBJECT_TYPE_TAG: &str = "ruffle.avm2.class_object.v1";
const SCRIPT_GLOBAL_TYPE_TAG: &str = "ruffle.avm2.script_global.v1";
const DATE_OBJECT_TYPE_TAG: &str = "ruffle.avm2.date_object.v1";
const REGEXP_OBJECT_TYPE_TAG: &str = "ruffle.avm2.regexp_object.v1";
const DICTIONARY_OBJECT_TYPE_TAG: &str = "ruffle.avm2.dictionary_object.v1";
const BYTEARRAY_OBJECT_TYPE_TAG: &str = "ruffle.avm2.bytearray_object.v1";
const NAMESPACE_OBJECT_TYPE_TAG: &str = "ruffle.avm2.namespace_object.v1";
const VECTOR_OBJECT_TYPE_TAG: &str = "ruffle.avm2.vector_object.v1";
const STYLE_SHEET_OBJECT_TYPE_TAG: &str = "ruffle.avm2.stylesheet_object.v1";
const TEXT_LINE_STAGE_OBJECT_TYPE_TAG: &str = "ruffle.avm2.text_line_stage_object.v1";
const TEXT_BLOCK_OBJECT_TYPE_TAG: &str = "ruffle.avm2.text_block_object.v1";
const CONTENT_ELEMENT_OBJECT_TYPE_TAG: &str = "ruffle.avm2.content_element_object.v1";
const FONT_DESCRIPTION_OBJECT_TYPE_TAG: &str = "ruffle.avm2.font_description_object.v1";
const ELEMENT_FORMAT_OBJECT_TYPE_TAG: &str = "ruffle.avm2.element_format_object.v1";
const TAB_STOP_OBJECT_TYPE_TAG: &str = "ruffle.avm2.tab_stop_object.v1";
const TEXT_JUSTIFIER_OBJECT_TYPE_TAG: &str = "ruffle.avm2.text_justifier_object.v1";
const STAGE3D_OBJECT_TYPE_TAG: &str = "ruffle.avm2.stage3d_object.v1";
const CONTEXT3D_OBJECT_TYPE_TAG: &str = "ruffle.avm2.context3d_object.v1";
const TEXTURE3D_OBJECT_TYPE_TAG: &str = "ruffle.avm2.texture3d_object.v1";

pub(crate) fn restored_stage_object_display<'gc>(
    graph: &RestoredPlayerGraph<'gc>,
    node_id: NodeId,
) -> Result<Option<DisplayObject<'gc>>, PlayerStateRestoreError> {
    let Some(tag) = graph.type_tag(node_id) else {
        return Err(PlayerStateRestoreError::MissingNode);
    };
    if !matches!(
        tag,
        LOADER_STAGE_OBJECT_TYPE_TAG
            | MOVIE_CLIP_STAGE_OBJECT_TYPE_TAG
            | CHARACTER_STAGE_OBJECT_TYPE_TAG
            | SIMPLE_BUTTON_STAGE_OBJECT_TYPE_TAG
            | TEXT_LINE_STAGE_OBJECT_TYPE_TAG
    ) {
        return Ok(None);
    }
    let stage_object = StageObject::from_snapshot_shell(graph, node_id, tag)?;
    Ok(Some(stage_object.display_object()))
}

fn snapshot_display_state(display: DisplayObject<'_>) -> serde_json::Value {
    let grid = display.scaling_grid();
    let scroll_rect = display.has_scroll_rect().then(|| {
        let rect = display.next_scroll_rect();
        [
            rect.x_min.get(),
            rect.y_min.get(),
            rect.x_max.get(),
            rect.y_max.get(),
        ]
    });
    let sound_transform = display.base().sound_transform();
    serde_json::json!({
        "scale9_grid": [grid.x_min.get(), grid.y_min.get(), grid.x_max.get(), grid.y_max.get()],
        "scroll_rect": scroll_rect,
        "sound_transform": [
            sound_transform.volume,
            sound_transform.left_to_left,
            sound_transform.left_to_right,
            sound_transform.right_to_left,
            sound_transform.right_to_right,
        ],
        "transformed_by_script": display.transformed_by_script(),
    })
}

fn restore_display_state(
    display: DisplayObject<'_>,
    state: &serde_json::Value,
) -> Result<(), PlayerStateRestoreError> {
    if state.is_null() {
        return Ok(());
    }
    if let Some(grid) = state.get("scale9_grid").filter(|grid| !grid.is_null()) {
        let values = grid
            .as_array()
            .filter(|values| values.len() == 4)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let value = |index: usize| {
            values[index]
                .as_i64()
                .and_then(|value| i32::try_from(value).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)
        };
        display.set_scaling_grid(swf::Rectangle {
            x_min: swf::Twips::new(value(0)?),
            y_min: swf::Twips::new(value(1)?),
            x_max: swf::Twips::new(value(2)?),
            y_max: swf::Twips::new(value(3)?),
        });
    }
    if let Some(transformed_by_script) = state.get("transformed_by_script") {
        display.set_transformed_by_script(
            transformed_by_script
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
    }
    if let Some(sound_transform) = state.get("sound_transform") {
        let values = sound_transform
            .as_array()
            .filter(|values| values.len() == 5)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let value = |index: usize| {
            values[index]
                .as_i64()
                .and_then(|value| i32::try_from(value).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)
        };
        display
            .base()
            .set_sound_transform(crate::display_object::SoundTransform {
                volume: value(0)?,
                left_to_left: value(1)?,
                left_to_right: value(2)?,
                right_to_left: value(3)?,
                right_to_right: value(4)?,
            });
    }
    if let Some(scroll_rect) = state.get("scroll_rect") {
        if scroll_rect.is_null() {
            display.set_has_scroll_rect(false);
        } else {
            let values = scroll_rect
                .as_array()
                .filter(|values| values.len() == 4)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let value = |index: usize| {
                values[index]
                    .as_i64()
                    .and_then(|value| i32::try_from(value).ok())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)
            };
            display.set_next_scroll_rect(swf::Rectangle {
                x_min: swf::Twips::new(value(0)?),
                y_min: swf::Twips::new(value(1)?),
                x_max: swf::Twips::new(value(2)?),
                y_max: swf::Twips::new(value(3)?),
            });
            display.set_has_scroll_rect(true);
        }
    }
    Ok(())
}

pub(crate) fn resolve_fte_playerglobal_class<'gc>(
    context: &mut UpdateContext<'gc>,
    local_name: &str,
) -> Result<ClassObject<'gc>, PlayerStateRestoreError> {
    let domain = context.avm2.playerglobals_domain();
    let mut activation = Activation::from_domain(context, domain);
    activation.set_outer(ScopeChain::new(domain));
    let class = match local_name {
        "ContentElement" => activation.avm2().class_defs().contentelement,
        "TextBlock" => activation.avm2().class_defs().textblock,
        "TextElement" => activation.avm2().class_defs().textelement,
        "GroupElement" => activation.avm2().class_defs().groupelement,
        "FontDescription" | "ElementFormat" | "TabStop" | "SpaceJustifier"
        | "EastAsianJustifier" | "GraphicElement" | "LocalConnection" => {
            let package = activation.strings().intern_static(WStr::from_units(
                if local_name == "LocalConnection" {
                    b"flash.net" as &'static [u8]
                } else {
                    b"flash.text.engine" as &'static [u8]
                },
            ));
            let class_name = match local_name {
                "FontDescription" => b"FontDescription" as &'static [u8],
                "ElementFormat" => b"ElementFormat" as &'static [u8],
                "TabStop" => b"TabStop" as &'static [u8],
                "SpaceJustifier" => b"SpaceJustifier" as &'static [u8],
                "EastAsianJustifier" => b"EastAsianJustifier" as &'static [u8],
                "GraphicElement" => b"GraphicElement" as &'static [u8],
                "LocalConnection" => b"LocalConnection" as &'static [u8],
                _ => unreachable!(),
            };
            let name = activation
                .strings()
                .intern_static(WStr::from_units(class_name));
            let namespace =
                Namespace::package(package, ApiVersion::VM_INTERNAL, activation.strings());
            domain
                .get_class(activation.context, &Multiname::new(namespace, name))
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?
        }
        _ => return Err(PlayerStateRestoreError::InvalidNodeData),
    };
    class_object_without_initializer(&mut activation, class, 0)
}

fn class_object_without_initializer<'gc>(
    activation: &mut Activation<'_, 'gc>,
    class: Class<'gc>,
    depth: u8,
) -> Result<ClassObject<'gc>, PlayerStateRestoreError> {
    if depth >= 64 {
        return Err(PlayerStateRestoreError::InvalidNodeData);
    }
    if let Some(class_object) = class.class_object() {
        return Ok(class_object);
    }
    let superclass_object = class
        .super_class()
        .map(|superclass| class_object_without_initializer(activation, superclass, depth + 1))
        .transpose()?;
    ClassObject::from_class_without_initializer(activation, class, superclass_object)
        .map_err(|_| PlayerStateRestoreError::InvalidNodeData)
}

fn snapshot_string_from_json(value: &serde_json::Value) -> Option<SnapshotString> {
    let wide = value["wide"].as_bool()?;
    let units = value["units"]
        .as_array()?
        .iter()
        .map(|unit| unit.as_u64().and_then(|unit| u16::try_from(unit).ok()))
        .collect::<Option<Vec<_>>>()?;
    Some(SnapshotString { wide, units })
}

/// Serializable AVM2 closure environment, including its target domain ID.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct ScopeChainSnapshot {
    pub domain_id: u32,
    pub scopes: Vec<ScopeSnapshot>,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct ScopeSnapshot {
    pub with: bool,
    pub value: Avm2ValueSnapshot,
}

impl ScopeChainSnapshot {
    pub(crate) fn root_node_ids(&self) -> Vec<NodeId> {
        self.scopes
            .iter()
            .filter_map(|scope| match scope.value {
                Avm2ValueSnapshot::Object(id) => Some(id),
                _ => None,
            })
            .collect()
    }

    fn to_json_value(&self) -> serde_json::Value {
        serde_json::json!({
            "domain_id": self.domain_id,
            "scopes": self.scopes.iter().map(|scope| serde_json::json!({
                "with": scope.with,
                "value": scope.value.to_json_value(),
            })).collect::<Vec<_>>(),
        })
    }

    fn from_json_value(value: &serde_json::Value) -> Result<Self, PlayerStateRestoreError> {
        let domain_id = value["domain_id"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let scopes = value["scopes"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?
            .iter()
            .map(|scope| {
                Ok(ScopeSnapshot {
                    with: scope["with"]
                        .as_bool()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                    value: Avm2ValueSnapshot::from_json_value(&scope["value"])?,
                })
            })
            .collect::<Result<Vec<_>, PlayerStateRestoreError>>()?;
        Ok(Self { domain_id, scopes })
    }
}

/// Capture a closure's explicit scope values and visit their object graph.
/// The owning FunctionObject codec records those values as strong edges.
pub(crate) fn snapshot_scope_chain<'gc>(
    scope_chain: ScopeChain<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<ScopeChainSnapshot, PlayerStateGraphError> {
    let domain_id = context
        .avm2
        .domain_id(context.gc_context, scope_chain.domain())
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let mut scopes = Vec::new();
    if let Some(entries) = scope_chain.scope_entries() {
        for scope in entries.iter().copied() {
            let value = Avm2ValueSnapshot::capture(scope.values(), |object| {
                snapshot_object_root(object, context, graph)
            })?;
            scopes.push(ScopeSnapshot {
                with: scope.with(),
                value,
            });
        }
    }
    Ok(ScopeChainSnapshot { domain_id, scopes })
}

/// Restore a closure environment after the object graph's shells and edges
/// are available in the target Player.
pub(crate) fn restore_scope_chain<'gc>(
    snapshot: &ScopeChainSnapshot,
    mc: &Mutation<'gc>,
    domains: &HashMap<u32, Domain<'gc>>,
    graph: &RestoredPlayerGraph<'gc>,
) -> Result<ScopeChain<'gc>, PlayerStateRestoreError> {
    let domain = domains
        .get(&snapshot.domain_id)
        .copied()
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
    let mut scopes = Vec::with_capacity(snapshot.scopes.len());
    for scope in &snapshot.scopes {
        let value = scope
            .value
            .restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?;
        if matches!(
            value,
            crate::avm2::Value::Null | crate::avm2::Value::Undefined
        ) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        scopes.push(if scope.with {
            Scope::new_with(value)
        } else {
            Scope::new(value)
        });
    }
    Ok(ScopeChain::from_scope_entries(mc, domain, &scopes))
}

fn snapshot_function_object<'gc>(
    object: Object<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let Some(function) = object.as_function_object() else {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    };
    let function_class = context.avm2.classes().function;
    if function.base().instance_class() != function_class.inner_class_definition() {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let (id, is_new) = graph.begin_node(function.gc_base(), FUNCTION_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }

    let executable = function.executable();
    let method = executable.as_method();
    let unit_id = context
        .avm2
        .translation_unit_id(context.gc_context, method.translation_unit())
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let bound_superclass = if let Some(class_object) = executable.bound_superclass() {
        let class = class_object.inner_class_definition();
        let class_index = class
            .abc_class_index()
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        let unit = class
            .translation_unit()
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        let unit_id = context
            .avm2
            .translation_unit_id(context.gc_context, unit)
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        Some(serde_json::json!({
            "unit_id":unit_id,
            "class_index":class_index,
        }))
    } else {
        None
    };
    let scope = snapshot_scope_chain(executable.scope_chain(), context, graph)?;

    let mut strong_refs = Vec::new();
    let mut properties = Vec::new();
    for (key, property) in ScriptObjectWrapper(function.gc_base()).values().iter() {
        let key = match key {
            DynamicKey::String(name) => {
                let name = SnapshotString::from_wstr(name.as_wstr());
                serde_json::json!({"kind":"string", "wide":name.wide, "units":name.units})
            }
            DynamicKey::Uint(value) => serde_json::json!({"kind":"uint", "value":value}),
            DynamicKey::Object(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let value = Avm2ValueSnapshot::capture(property.value, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        properties.push(serde_json::json!({
            "key":key,
            "value":value.to_json_value(),
            "enumerable":property.enumerable,
        }));
    }

    let source_base_prototype = function.base().proto();
    let base_prototype_is_default = source_base_prototype
        .is_some_and(|proto| Object::ptr_eq(proto, function_class.prototype()));
    let base_prototype = if base_prototype_is_default {
        None
    } else if let Some(proto) = source_base_prototype {
        let child = snapshot_object_root(proto, context, graph)?;
        strong_refs.push(child);
        Some(child)
    } else {
        None
    };

    let prototype = if let Some(prototype) = function.prototype() {
        let child = snapshot_object_root(prototype, context, graph)?;
        strong_refs.push(child);
        Some(child)
    } else {
        None
    };

    for scope in &scope.scopes {
        if let Avm2ValueSnapshot::Object(child) = scope.value {
            strong_refs.push(child);
        }
    }

    let receiver = if let Some(receiver) = executable.bound_receiver() {
        let receiver = Avm2ValueSnapshot::capture(receiver, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if matches!(
            receiver,
            Avm2ValueSnapshot::Undefined | Avm2ValueSnapshot::Null
        ) {
            return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
        }
        if let Avm2ValueSnapshot::Object(child) = receiver {
            strong_refs.push(child);
        }
        Some(receiver)
    } else {
        None
    };

    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"function",
            "method":{
                "unit_id":unit_id,
                "method_index":method.abc_method_index(),
                "is_function":method.is_function(),
            },
            "scope":scope.to_json_value(),
            "bound_receiver":receiver.map(|receiver| receiver.to_json_value()),
            "bound_superclass":bound_superclass,
            "base_prototype_is_default":base_prototype_is_default,
            "base_prototype":base_prototype.map(|prototype| prototype.get()),
            "prototype":prototype.map(|prototype| prototype.get()),
            "properties":properties,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_shared_object_object<'gc>(
    shared_object: SharedObjectObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let shared_object_class = context.avm2.classes().sharedobject;
    let base = ScriptObjectWrapper(shared_object.gc_base());
    if base.instance_class() != shared_object_class.inner_class_definition() {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let (id, is_new) = graph.begin_node(shared_object.0, SHARED_OBJECT_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }

    let data = snapshot_object_root(shared_object.data(), context, graph)?;
    let mut strong_refs = vec![data];
    let mut properties = Vec::new();
    for (key, property) in base.values().iter() {
        let key = match key {
            DynamicKey::String(name) => {
                let name = SnapshotString::from_wstr(name.as_wstr());
                serde_json::json!({"kind":"string", "wide":name.wide, "units":name.units})
            }
            DynamicKey::Uint(value) => serde_json::json!({"kind":"uint", "value":value}),
            DynamicKey::Object(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let value = Avm2ValueSnapshot::capture(property.value, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        properties.push(serde_json::json!({
            "key":key,
            "value":value.to_json_value(),
            "enumerable":property.enumerable,
        }));
    }

    let base_prototype = base.proto();
    let base_prototype_is_default = base_prototype
        .is_some_and(|prototype| Object::ptr_eq(prototype, shared_object_class.prototype()));
    let base_prototype = if base_prototype_is_default {
        None
    } else if let Some(prototype) = base_prototype {
        let child = snapshot_object_root(prototype, context, graph)?;
        strong_refs.push(child);
        Some(child)
    } else {
        None
    };

    let mut slots = Vec::new();
    for slot_id in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(slot_id), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(serde_json::json!({
            "index":slot_id,
            "value":value.to_json_value(),
        }));
    }

    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"shared_object",
            "name":shared_object.name(),
            "data":data.get(),
            "properties":properties,
            "base_prototype_is_default":base_prototype_is_default,
            "base_prototype":base_prototype.map(NodeId::get),
            "slots":slots,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_custom_script_object<'gc>(
    object: ScriptObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let base = object.base();
    let class = base.instance_class();
    let class_index = class
        .abc_class_index()
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let unit = class
        .translation_unit()
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let unit_id = context
        .avm2
        .translation_unit_id(context.gc_context, unit)
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let class_object = class
        .class_object()
        .filter(|class_object| class_object.inner_class_definition() == class)
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let (id, is_new) = graph.begin_node(object.0, CUSTOM_SCRIPT_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }

    let mut strong_refs = Vec::new();
    let mut properties = Vec::new();
    for (key, property) in ScriptObjectWrapper(object.0).values().iter() {
        let key = match key {
            DynamicKey::String(name) => {
                let name = SnapshotString::from_wstr(name.as_wstr());
                serde_json::json!({"kind":"string", "wide":name.wide, "units":name.units})
            }
            DynamicKey::Uint(value) => serde_json::json!({"kind":"uint", "value":value}),
            DynamicKey::Object(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let value = Avm2ValueSnapshot::capture(property.value, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        properties.push(serde_json::json!({
            "key":key,
            "value":value.to_json_value(),
            "enumerable":property.enumerable,
        }));
    }

    let base_prototype = object.base().proto();
    let base_prototype_is_default =
        base_prototype.is_some_and(|proto| Object::ptr_eq(proto, class_object.prototype()));
    let base_prototype = if base_prototype_is_default {
        None
    } else if let Some(proto) = base_prototype {
        let child = snapshot_object_root(proto, context, graph)?;
        strong_refs.push(child);
        Some(child)
    } else {
        None
    };

    let mut slots = Vec::new();
    for slot_id in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(slot_id), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(serde_json::json!({
            "index":slot_id,
            "value":value.to_json_value(),
        }));
    }

    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"custom_script_object",
            "class":{"unit_id":unit_id,"class_index":class_index},
            "properties":properties,
            "base_prototype_is_default":base_prototype_is_default,
            "base_prototype":base_prototype.map(|prototype| prototype.get()),
            "slots":slots,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_class_object<'gc>(
    class_object: ClassObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let class = class_object.inner_class_definition();
    if class.param().is_some() {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let class_index = class
        .abc_class_index()
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let unit = class
        .translation_unit()
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let unit_id = context
        .avm2
        .translation_unit_id(context.gc_context, unit)
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let (id, is_new) = graph.begin_node(class_object.0, CLASS_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }

    let base = ScriptObjectWrapper(class_object.gc_base());
    let mut strong_refs = Vec::new();
    let mut properties = Vec::new();
    for (key, property) in base.values().iter() {
        let key = match key {
            DynamicKey::String(name) => {
                let name = SnapshotString::from_wstr(name.as_wstr());
                serde_json::json!({"kind":"string", "wide":name.wide, "units":name.units})
            }
            DynamicKey::Uint(value) => serde_json::json!({"kind":"uint", "value":value}),
            DynamicKey::Object(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let value = Avm2ValueSnapshot::capture(property.value, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        properties.push(serde_json::json!({
            "key":key,
            "value":value.to_json_value(),
            "enumerable":property.enumerable,
        }));
    }
    let mut slots = Vec::new();
    for slot_id in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(slot_id), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(serde_json::json!({
            "index":slot_id,
            "value":value.to_json_value(),
        }));
    }
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"class_object",
            "class":{"unit_id":unit_id,"class_index":class_index},
            "properties":properties,
            "slots":slots,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_script_global<'gc>(
    script: Script<'gc>,
    unit_id: u32,
    script_index: u32,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let Object::ScriptObject(global) = script.global_object_for_snapshot() else {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    };
    let (id, is_new) = graph.begin_node(global.0, SCRIPT_GLOBAL_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }

    let base = global.base();
    let mut strong_refs = Vec::new();
    let mut properties = Vec::new();
    for (key, property) in base.values().iter() {
        let key = match key {
            DynamicKey::String(name) => {
                let name = SnapshotString::from_wstr(name.as_wstr());
                serde_json::json!({"kind":"string", "wide":name.wide, "units":name.units})
            }
            DynamicKey::Uint(value) => serde_json::json!({"kind":"uint", "value":value}),
            DynamicKey::Object(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let value = Avm2ValueSnapshot::capture(property.value, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        properties.push(serde_json::json!({
            "key":key,
            "value":value.to_json_value(),
            "enumerable":property.enumerable,
        }));
    }
    let default_prototype = context
        .avm2
        .classes()
        .object
        .proto()
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let source_prototype = base.proto();
    let base_prototype_is_default =
        source_prototype.is_some_and(|prototype| Object::ptr_eq(prototype, default_prototype));
    let base_prototype = if base_prototype_is_default {
        None
    } else if let Some(prototype) = source_prototype {
        let child = snapshot_object_root(prototype, context, graph)?;
        strong_refs.push(child);
        Some(child)
    } else {
        None
    };
    let mut slots = Vec::new();
    for slot_id in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(slot_id), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(serde_json::json!({
            "index":slot_id,
            "value":value.to_json_value(),
        }));
    }
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"script_global",
            "unit_id":unit_id,
            "script_index":script_index,
            "initialized":script.is_initialized(),
            "properties":properties,
            "base_prototype_is_default":base_prototype_is_default,
            "base_prototype":base_prototype.map(|prototype| prototype.get()),
            "slots":slots,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_date_object<'gc>(
    date: DateObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let (id, is_new) = graph.begin_node(date.0, DATE_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }
    let base = date.base();
    let mut strong_refs = Vec::new();
    let mut properties = Vec::new();
    for (key, property) in base.values().iter() {
        let key = match key {
            DynamicKey::String(name) => {
                let name = SnapshotString::from_wstr(name.as_wstr());
                serde_json::json!({"kind":"string", "wide":name.wide, "units":name.units})
            }
            DynamicKey::Uint(value) => serde_json::json!({"kind":"uint", "value":value}),
            DynamicKey::Object(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let value = Avm2ValueSnapshot::capture(property.value, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        properties.push(serde_json::json!({
            "key":key,
            "value":value.to_json_value(),
            "enumerable":property.enumerable,
        }));
    }
    let date_class = context.avm2.classes().date;
    let default_prototype = date_class.prototype();
    let source_prototype = base.proto();
    let base_prototype_is_default =
        source_prototype.is_some_and(|prototype| Object::ptr_eq(prototype, default_prototype));
    let base_prototype = if base_prototype_is_default {
        None
    } else if let Some(prototype) = source_prototype {
        let child = snapshot_object_root(prototype, context, graph)?;
        strong_refs.push(child);
        Some(child)
    } else {
        None
    };
    let mut slots = Vec::new();
    for slot_id in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(slot_id), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(serde_json::json!({
            "index":slot_id,
            "value":value.to_json_value(),
        }));
    }
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"date_object",
            "timestamp_bits":date.date().time().to_bits(),
            "properties":properties,
            "base_prototype_is_default":base_prototype_is_default,
            "base_prototype":base_prototype.map(|prototype| prototype.get()),
            "slots":slots,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_regexp_object<'gc>(
    regexp: RegExpObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let (id, is_new) = graph.begin_node(regexp.0, REGEXP_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }
    let regexp_state = regexp.regexp();
    let source = SnapshotString::from_wstr(regexp_state.source().as_wstr());
    let flags = regexp_state.flags().bits();
    let last_index = regexp_state.last_index();
    drop(regexp_state);

    let base = regexp.base();
    let mut strong_refs = Vec::new();
    let mut properties = Vec::new();
    for (key, property) in base.values().iter() {
        let key = match key {
            DynamicKey::String(name) => {
                let name = SnapshotString::from_wstr(name.as_wstr());
                serde_json::json!({"kind":"string", "wide":name.wide, "units":name.units})
            }
            DynamicKey::Uint(value) => serde_json::json!({"kind":"uint", "value":value}),
            DynamicKey::Object(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let value = Avm2ValueSnapshot::capture(property.value, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        properties.push(serde_json::json!({
            "key":key,
            "value":value.to_json_value(),
            "enumerable":property.enumerable,
        }));
    }
    let regexp_class = context.avm2.classes().regexp;
    let source_prototype = base.proto();
    let base_prototype_is_default = source_prototype
        .is_some_and(|prototype| Object::ptr_eq(prototype, regexp_class.prototype()));
    let base_prototype = if base_prototype_is_default {
        None
    } else if let Some(prototype) = source_prototype {
        let child = snapshot_object_root(prototype, context, graph)?;
        strong_refs.push(child);
        Some(child)
    } else {
        None
    };
    let mut slots = Vec::new();
    for slot_id in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(slot_id), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(serde_json::json!({
            "index":slot_id,
            "value":value.to_json_value(),
        }));
    }
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"regexp_object",
            "source":{"wide":source.wide, "units":source.units},
            "flags":flags,
            "last_index":last_index,
            "properties":properties,
            "base_prototype_is_default":base_prototype_is_default,
            "base_prototype":base_prototype.map(|prototype| prototype.get()),
            "slots":slots,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_dictionary_object<'gc>(
    dictionary: DictionaryObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let (id, is_new) = graph.begin_node(dictionary.0, DICTIONARY_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }
    let base = dictionary.base();
    let mut strong_refs = Vec::new();
    let mut properties = Vec::new();
    for (key, property) in base.values().iter() {
        let key = match key {
            DynamicKey::String(name) => {
                let name = SnapshotString::from_wstr(name.as_wstr());
                serde_json::json!({"kind":"string", "wide":name.wide, "units":name.units})
            }
            DynamicKey::Uint(value) => serde_json::json!({"kind":"uint", "value":value}),
            DynamicKey::Object(object) => {
                let child = snapshot_object_root(*object, context, graph)?;
                strong_refs.push(child);
                serde_json::json!({"kind":"object", "node":child.get()})
            }
        };
        let value = Avm2ValueSnapshot::capture(property.value, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        properties.push(serde_json::json!({
            "key":key,
            "value":value.to_json_value(),
            "enumerable":property.enumerable,
        }));
    }
    let dictionary_class = context.avm2.classes().dictionary;
    let source_prototype = base.proto();
    let base_prototype_is_default = source_prototype
        .is_some_and(|prototype| Object::ptr_eq(prototype, dictionary_class.prototype()));
    let base_prototype = if base_prototype_is_default {
        None
    } else if let Some(prototype) = source_prototype {
        let child = snapshot_object_root(prototype, context, graph)?;
        strong_refs.push(child);
        Some(child)
    } else {
        None
    };
    let mut slots = Vec::new();
    for slot_id in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(slot_id), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(serde_json::json!({
            "index":slot_id,
            "value":value.to_json_value(),
        }));
    }
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"dictionary_object",
            // Ruffle currently stubs Dictionary(weakKeys=true); supported
            // Dictionary instances therefore always use strong object keys.
            "weak_keys":false,
            "properties":properties,
            "base_prototype_is_default":base_prototype_is_default,
            "base_prototype":base_prototype.map(|prototype| prototype.get()),
            "slots":slots,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_bytearray_object<'gc>(
    bytearray: ByteArrayObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let bytearray_class = context.avm2.classes().bytearray;
    if bytearray.base().instance_class() != bytearray_class.inner_class_definition() {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let (id, is_new) = graph.begin_node(bytearray.0, BYTEARRAY_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }
    let storage = bytearray.storage();
    let bytes = storage.bytes().to_vec();
    let position = storage.position();
    let endian = match storage.endian() {
        Endian::Big => "big",
        Endian::Little => "little",
    };
    let object_encoding = match storage.object_encoding() {
        ObjectEncoding::Amf0 => 0,
        ObjectEncoding::Amf3 => 3,
    };
    drop(storage);

    let base = bytearray.base();
    let mut strong_refs = Vec::new();
    let mut properties = Vec::new();
    for (key, property) in base.values().iter() {
        let key = match key {
            DynamicKey::String(name) => {
                let name = SnapshotString::from_wstr(name.as_wstr());
                serde_json::json!({"kind":"string", "wide":name.wide, "units":name.units})
            }
            DynamicKey::Uint(value) => serde_json::json!({"kind":"uint", "value":value}),
            DynamicKey::Object(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let value = Avm2ValueSnapshot::capture(property.value, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        properties.push(serde_json::json!({
            "key":key,
            "value":value.to_json_value(),
            "enumerable":property.enumerable,
        }));
    }
    let source_prototype = base.proto();
    let base_prototype_is_default = source_prototype
        .is_some_and(|prototype| Object::ptr_eq(prototype, bytearray_class.prototype()));
    let base_prototype = if base_prototype_is_default {
        None
    } else if let Some(prototype) = source_prototype {
        let child = snapshot_object_root(prototype, context, graph)?;
        strong_refs.push(child);
        Some(child)
    } else {
        None
    };
    let mut slots = Vec::new();
    for slot_id in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(slot_id), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(serde_json::json!({
            "index":slot_id,
            "value":value.to_json_value(),
        }));
    }
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"bytearray_object",
            "bytes":bytes,
            "position":position,
            "endian":endian,
            "object_encoding":object_encoding,
            "properties":properties,
            "base_prototype_is_default":base_prototype_is_default,
            "base_prototype":base_prototype.map(|prototype| prototype.get()),
            "slots":slots,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_namespace_object<'gc>(
    namespace_object: NamespaceObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let namespace_class = context.avm2.classes().namespace;
    if namespace_object.base().instance_class() != namespace_class.inner_class_definition() {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let (id, is_new) = graph.begin_node(namespace_object.0, NAMESPACE_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }
    let Some((namespace_kind, namespace_version, namespace_uri)) = namespace_object
        .namespace()
        .snapshot_parts(&mut context.strings)
    else {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    };
    let namespace_uri = SnapshotString::from_wstr(namespace_uri.as_wstr());
    let prefix = namespace_object
        .prefix()
        .map(|prefix| SnapshotString::from_wstr(prefix.as_wstr()));

    let base = namespace_object.base();
    let mut strong_refs = Vec::new();
    let mut properties = Vec::new();
    for (key, property) in base.values().iter() {
        let key = match key {
            DynamicKey::String(name) => {
                let name = SnapshotString::from_wstr(name.as_wstr());
                serde_json::json!({"kind":"string", "wide":name.wide, "units":name.units})
            }
            DynamicKey::Uint(value) => serde_json::json!({"kind":"uint", "value":value}),
            DynamicKey::Object(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let value = Avm2ValueSnapshot::capture(property.value, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        properties.push(serde_json::json!({
            "key":key,
            "value":value.to_json_value(),
            "enumerable":property.enumerable,
        }));
    }
    let source_prototype = base.proto();
    let base_prototype_is_default = source_prototype
        .is_some_and(|prototype| Object::ptr_eq(prototype, namespace_class.prototype()));
    let base_prototype = if base_prototype_is_default {
        None
    } else if let Some(prototype) = source_prototype {
        let child = snapshot_object_root(prototype, context, graph)?;
        strong_refs.push(child);
        Some(child)
    } else {
        None
    };
    let mut slots = Vec::new();
    for slot_id in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(slot_id), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(serde_json::json!({
            "index":slot_id,
            "value":value.to_json_value(),
        }));
    }
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"namespace_object",
            "namespace_kind":namespace_kind,
            "namespace_version":namespace_version,
            "namespace_uri":{
                "wide":namespace_uri.wide,
                "units":namespace_uri.units,
            },
            "prefix":prefix.map(|prefix| serde_json::json!({
                "wide":prefix.wide,
                "units":prefix.units,
            })),
            "properties":properties,
            "base_prototype_is_default":base_prototype_is_default,
            "base_prototype":base_prototype.map(|prototype| prototype.get()),
            "slots":slots,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_vector_type<'gc>(
    class: Class<'gc>,
    context: &UpdateContext<'gc>,
    depth: u8,
) -> Result<serde_json::Value, PlayerStateGraphError> {
    if depth >= 32 {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    if let Some(parameter) = class.param() {
        let parameter = parameter
            .map(|class| snapshot_vector_type(class, context, depth + 1))
            .transpose()?;
        return Ok(serde_json::json!({
            "kind":"vector",
            "parameter":parameter,
        }));
    }
    let definitions = context.avm2.class_defs();
    for (name, builtin) in [
        ("object", definitions.object),
        ("boolean", definitions.boolean),
        ("int", definitions.int),
        ("uint", definitions.uint),
        ("number", definitions.number),
        ("string", definitions.string),
    ] {
        if class == builtin {
            return Ok(serde_json::json!({"kind":"builtin", "name":name}));
        }
    }
    if let (Some(class_index), Some(unit)) = (class.abc_class_index(), class.translation_unit()) {
        let unit_id = context
            .avm2
            .translation_unit_id(context.gc_context, unit)
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        return Ok(serde_json::json!({
            "kind":"abc",
            "unit_id":unit_id,
            "class_index":class_index,
        }));
    }
    Err(PlayerStateGraphError::UnsupportedRuntimeNode)
}

fn snapshot_vector_object<'gc>(
    vector: VectorObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let (fixed, value_type, values) = {
        let storage = vector.storage();
        let values = (0..storage.length())
            .map(|index| storage.get_optional(index))
            .collect::<Option<Vec<_>>>()
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        (storage.is_fixed(), storage.value_type(), values)
    };
    let vector_class = vector.base().instance_class();
    if vector_class.param() != Some(value_type) {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let value_type = value_type
        .map(|class| snapshot_vector_type(class, context, 0))
        .transpose()?;
    let (id, is_new) = graph.begin_node(vector.0, VECTOR_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }

    let mut strong_refs = Vec::new();
    let mut saved_values = Vec::with_capacity(values.len());
    for value in values {
        let value =
            Avm2ValueSnapshot::capture(value, |child| snapshot_object_root(child, context, graph))?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        saved_values.push(value.to_json_value());
    }
    let base = vector.base();
    let mut properties = Vec::new();
    for (key, property) in base.values().iter() {
        let key = match key {
            DynamicKey::String(name) => {
                let name = SnapshotString::from_wstr(name.as_wstr());
                serde_json::json!({"kind":"string", "wide":name.wide, "units":name.units})
            }
            DynamicKey::Uint(value) => serde_json::json!({"kind":"uint", "value":value}),
            DynamicKey::Object(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let value = Avm2ValueSnapshot::capture(property.value, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        properties.push(serde_json::json!({
            "key":key,
            "value":value.to_json_value(),
            "enumerable":property.enumerable,
        }));
    }
    let source_prototype = base.proto();
    let default_prototype = vector_class.class_object().map(|class| class.prototype());
    let base_prototype_is_default = source_prototype
        .zip(default_prototype)
        .is_some_and(|(source, default)| Object::ptr_eq(source, default));
    let base_prototype = if base_prototype_is_default {
        None
    } else if let Some(prototype) = source_prototype {
        let child = snapshot_object_root(prototype, context, graph)?;
        strong_refs.push(child);
        Some(child)
    } else {
        None
    };
    let mut slots = Vec::new();
    for slot_id in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(slot_id), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(serde_json::json!({
            "index":slot_id,
            "value":value.to_json_value(),
        }));
    }
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"vector_object",
            "value_type":value_type,
            "fixed":fixed,
            "values":saved_values,
            "properties":properties,
            "base_prototype_is_default":base_prototype_is_default,
            "base_prototype":base_prototype.map(|prototype| prototype.get()),
            "slots":slots,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

pub(crate) fn snapshot_loaded_script_globals<'gc>(
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
    header: &PlayerStateHeader,
) -> Result<Vec<NodeId>, PlayerStateGraphError> {
    let units = context
        .avm2
        .snapshot_translation_unit_registry(context.gc_context);
    let mut roots = Vec::new();
    for unit_record in units.iter().filter(|unit| unit.live) {
        let Some(unit) = context
            .avm2
            .translation_unit_by_id(context.gc_context, unit_record.id)
        else {
            return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
        };
        for script_index in 0..unit.abc().scripts.len() as u32 {
            if let Some(script) = unit.get_script(script_index as usize) {
                if script.domain().is_playerglobals_domain(&context.avm2) {
                    continue;
                }
                let can_snapshot = {
                    let mut preflight =
                        PlayerStateGraphBuilder::new("avm2-global-preflight", header.clone());
                    snapshot_script_global(
                        script,
                        unit_record.id,
                        script_index,
                        context,
                        &mut preflight,
                    )
                    .is_ok()
                };
                if !can_snapshot {
                    continue;
                }
                roots.push(snapshot_script_global(
                    script,
                    unit_record.id,
                    script_index,
                    context,
                    graph,
                )?);
            }
        }
    }
    Ok(roots)
}

fn loaded_script_global_identity<'gc>(
    context: &UpdateContext<'gc>,
    object: Object<'gc>,
) -> Option<(Script<'gc>, u32, u32)> {
    let units = context
        .avm2
        .snapshot_translation_unit_registry(context.gc_context);
    for unit_record in units.iter().filter(|unit| unit.live) {
        let Some(unit) = context
            .avm2
            .translation_unit_by_id(context.gc_context, unit_record.id)
        else {
            continue;
        };
        for script_index in 0..unit.abc().scripts.len() {
            let Some(script) = unit.get_script(script_index) else {
                continue;
            };
            if script.domain().is_playerglobals_domain(&context.avm2) {
                continue;
            }
            if Object::ptr_eq(script.global_object_for_snapshot(), object) {
                return Some((script, unit_record.id, script_index as u32));
            }
        }
    }
    None
}

#[derive(Clone)]
pub(crate) struct Avm2ObjectHandle {
    root: DynamicRoot<Rootable![ScriptObjectData<'_>]>,
    array: bool,
    function: bool,
}

impl Avm2ObjectHandle {
    pub(crate) fn stash<'gc>(context: &UpdateContext<'gc>, object: Object<'gc>) -> Self {
        let (base, array, function) = match object {
            Object::ScriptObject(object) => (object.0, false, false),
            Object::ArrayObject(object) => (object.gc_base(), true, false),
            Object::FunctionObject(function) => (function.gc_base(), false, true),
            _ => panic!("AVM2 ObjectHandle only supports script, array, and function objects"),
        };
        Self {
            root: context.dynamic_root.stash(context.gc_context, base),
            array,
            function,
        }
    }

    pub(crate) fn fetch<'gc>(&self, context: &UpdateContext<'gc>) -> Object<'gc> {
        Self::fetch_from_root_set(&self.root, self.array, self.function, &context.dynamic_root)
    }

    fn fetch_from_root_set<'gc>(
        root: &DynamicRoot<Rootable![ScriptObjectData<'_>]>,
        array: bool,
        function: bool,
        roots: &DynamicRootSet<'gc>,
    ) -> Object<'gc> {
        let base = roots.fetch(root);
        if array {
            Object::ArrayObject(ArrayObject::from_snapshot_shell(Gc::erase(base)))
        } else if function {
            Object::FunctionObject(FunctionObject(unsafe { Gc::cast(base) }))
        } else {
            Object::ScriptObject(ScriptObject(base))
        }
    }

    pub(crate) fn stash_in_root_set<'gc>(
        mc: &Mutation<'gc>,
        roots: &DynamicRootSet<'gc>,
        object: Object<'gc>,
    ) -> Self {
        let (base, array, function) = match object {
            Object::ScriptObject(object) => (object.0, false, false),
            Object::ArrayObject(object) => (object.gc_base(), true, false),
            Object::FunctionObject(function) => (function.gc_base(), false, true),
            _ => panic!("AVM2 ObjectHandle only supports script, array, and function objects"),
        };
        Self {
            root: roots.stash(mc, base),
            array,
            function,
        }
    }
}

/// Codec for plain AVM2 Object and Array instances, including custom prototype
/// edges while retaining their standard target-Player instance classes.
pub(crate) struct Avm2ObjectNodeCodec<'gc> {
    object_class: ClassObject<'gc>,
    array_class: ClassObject<'gc>,
    array: bool,
    event_dispatcher: bool,
    uncaught_error_events: bool,
}

impl<'gc> Avm2ObjectNodeCodec<'gc> {
    fn tag(&self) -> &'static str {
        if self.event_dispatcher {
            EVENT_DISPATCHER_TYPE_TAG
        } else if self.uncaught_error_events {
            UNCAUGHT_ERROR_EVENTS_TYPE_TAG
        } else if self.array {
            ARRAY_OBJECT_TYPE_TAG
        } else {
            SCRIPT_OBJECT_TYPE_TAG
        }
    }

    fn object_node(
        &self,
        object: Object<'gc>,
        context: &mut UpdateContext<'gc>,
        graph: &mut PlayerStateGraphBuilder,
    ) -> Result<NodeId, PlayerStateGraphError> {
        let (base, storage, base_prototype, default_prototype) = match (self.array, object) {
            (false, Object::ScriptObject(object))
                if object.base().instance_class() == self.object_class.inner_class_definition() =>
            {
                (
                    object.0,
                    None,
                    object.base().proto(),
                    Some(self.object_class.prototype()),
                )
            }
            (true, Object::ArrayObject(object))
                if object.base().instance_class() == self.array_class.inner_class_definition() =>
            {
                (
                    object.gc_base(),
                    Some(object.storage().clone()),
                    object.base().proto(),
                    Some(self.array_class.prototype()),
                )
            }
            _ => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let (id, is_new) = graph.begin_node(base, self.tag())?;
        if !is_new {
            return Ok(id);
        }

        let wrapper = ScriptObjectWrapper(base);
        let mut strong_refs = Vec::new();
        let mut properties = Vec::new();
        for (key, property) in wrapper.values().iter() {
            let key = match key {
                DynamicKey::String(name) => {
                    let name = SnapshotString::from_wstr(name.as_wstr());
                    serde_json::json!({"kind":"string", "wide":name.wide, "units":name.units})
                }
                DynamicKey::Uint(value) => serde_json::json!({"kind":"uint", "value":value}),
                DynamicKey::Object(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
            };
            let value = Avm2ValueSnapshot::capture(property.value, |child| {
                snapshot_object_root(child, context, graph)
            })?;
            if let Avm2ValueSnapshot::Object(id) = value {
                strong_refs.push(id);
            }
            properties.push(serde_json::json!({
                "key":key,
                "value":value.to_json_value(),
                "enumerable":property.enumerable,
            }));
        }

        let base_prototype_is_default = base_prototype.is_some_and(|proto| {
            default_prototype.is_some_and(|default| Object::ptr_eq(proto, default))
        });
        let base_prototype = if base_prototype_is_default {
            None
        } else if let Some(proto) = base_prototype {
            let child = snapshot_object_root(proto, context, graph)?;
            strong_refs.push(child);
            Some(child)
        } else {
            None
        };

        let snapshot_slots = self.event_dispatcher || self.uncaught_error_events;
        let mut slots = Vec::new();
        if snapshot_slots {
            slots.reserve(wrapper.vtable().slot_count());
            for index in 0..wrapper.vtable().slot_count() {
                let value = Avm2ValueSnapshot::capture(wrapper.get_slot(index), |child| {
                    snapshot_object_root(child, context, graph)
                })?;
                if let Avm2ValueSnapshot::Object(child) = value {
                    strong_refs.push(child);
                }
                slots.push(serde_json::json!({
                    "index":index,
                    "value":value.to_json_value(),
                }));
            }
        }

        let mut elements = Vec::new();
        let mut array_length = None;
        if let Some(storage) = storage {
            array_length = Some(storage.length());
            let mut cursor = 0;
            while let Some(next) = storage.get_next_enumerant(cursor) {
                let index = next - 1;
                let value = storage
                    .get(index)
                    .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
                let value = Avm2ValueSnapshot::capture(value, |child| {
                    snapshot_object_root(child, context, graph)
                })?;
                if let Avm2ValueSnapshot::Object(id) = value {
                    strong_refs.push(id);
                }
                elements.push(serde_json::json!({
                    "index":index,
                    "value":value.to_json_value(),
                }));
                cursor = next;
            }
        }

        graph.complete_node(
            id,
            serde_json::json!({
                "kind": if self.event_dispatcher {
                    "event_dispatcher"
                } else if self.uncaught_error_events {
                    "uncaught_error_events"
                } else if self.array {
                    "array"
                } else {
                    "object"
                },
                "properties":properties,
                "base_prototype_is_default":base_prototype_is_default,
                "base_prototype":base_prototype.map(|prototype| prototype.get()),
                "slots":if snapshot_slots { serde_json::json!(slots) } else { serde_json::Value::Null },
                "array_length":array_length,
                "elements":elements,
            }),
            strong_refs,
            Vec::new(),
        )?;
        Ok(id)
    }

    fn object_from_graph(
        graph: &RestoredPlayerGraph<'gc>,
        id: NodeId,
    ) -> Result<Object<'gc>, PlayerStateRestoreError> {
        match graph.type_tag(id) {
            Some(SOUND_CHANNEL_OBJECT_TYPE_TAG) => Ok(Object::SoundChannelObject(
                // SAFETY: the SoundChannel tag is allocated by its node codec.
                SoundChannelObject(unsafe { Gc::cast(graph.get_erased(id)?) }),
            )),
            Some(SOUND_OBJECT_TYPE_TAG) => Ok(Object::SoundObject(
                // SAFETY: the Sound tag is allocated by its node codec.
                SoundObject(unsafe { Gc::cast(graph.get_erased(id)?) }),
            )),
            Some(NET_STREAM_OBJECT_TYPE_TAG) => Ok(Object::NetStreamObject(
                // SAFETY: this tag is allocated by NetStreamObjectNodeCodec.
                NetStreamObject(unsafe { Gc::cast(graph.get_erased(id)?) }),
            )),
            Some(LOCAL_CONNECTION_OBJECT_TYPE_TAG) => Ok(Object::LocalConnectionObject(
                LocalConnectionObject::from_snapshot_erased(graph.get_erased(id)?),
            )),
            Some(STAGE3D_OBJECT_TYPE_TAG) => Ok(Object::Stage3DObject(unsafe {
                Stage3DObject(Gc::cast(graph.get_erased(id)?))
            })),
            Some(CONTEXT3D_OBJECT_TYPE_TAG) => Ok(Object::Context3DObject(unsafe {
                Context3DObject(Gc::cast(graph.get_erased(id)?))
            })),
            Some(TEXTURE3D_OBJECT_TYPE_TAG) => Ok(Object::TextureObject(unsafe {
                TextureObject(Gc::cast(graph.get_erased(id)?))
            })),
            Some(SCRIPT_OBJECT_TYPE_TAG) => {
                // SAFETY: the graph tag identifies a ScriptObjectData allocation.
                let object =
                    unsafe { graph.resolve_typed::<ScriptObjectData>(id, SCRIPT_OBJECT_TYPE_TAG)? };
                Ok(Object::ScriptObject(ScriptObject(object)))
            }
            Some(EVENT_DISPATCHER_TYPE_TAG) => {
                // SAFETY: the EventDispatcher tag aliases a ScriptObjectData shell.
                let object = unsafe {
                    graph.resolve_typed::<ScriptObjectData>(id, EVENT_DISPATCHER_TYPE_TAG)?
                };
                Ok(Object::ScriptObject(ScriptObject(object)))
            }
            Some(DISPATCH_OBJECT_TYPE_TAG) => {
                // SAFETY: the dispatch-object tag identifies a DispatchObjectData shell.
                let object = unsafe {
                    graph.resolve_typed::<DispatchObjectData>(id, DISPATCH_OBJECT_TYPE_TAG)?
                };
                Ok(Object::DispatchObject(DispatchObject(object)))
            }
            Some(UNCAUGHT_ERROR_EVENTS_TYPE_TAG) => {
                // SAFETY: this tag aliases an UncaughtErrorEvents ScriptObjectData shell.
                let object = unsafe {
                    graph.resolve_typed::<ScriptObjectData>(id, UNCAUGHT_ERROR_EVENTS_TYPE_TAG)?
                };
                Ok(Object::ScriptObject(ScriptObject(object)))
            }
            Some(LOADER_INFO_OBJECT_TYPE_TAG) => {
                // SAFETY: the LoaderInfo tag is allocated by LoaderInfoNodeCodec.
                let loader_info =
                    unsafe { LoaderInfoObject::from_snapshot_shell(graph.get_erased(id)?) };
                Ok(Object::LoaderInfoObject(loader_info))
            }
            Some(SHARED_OBJECT_OBJECT_TYPE_TAG) => Ok(Object::SharedObjectObject(
                SharedObjectObject::from_snapshot_shell(graph.get_erased(id)?),
            )),
            Some(LOADER_STAGE_OBJECT_TYPE_TAG) => {
                // SAFETY: the Loader StageObject tag is allocated by its node codec.
                Ok(Object::StageObject(unsafe {
                    StageObject(Gc::cast(graph.get_erased(id)?))
                }))
            }
            Some(MOVIE_CLIP_STAGE_OBJECT_TYPE_TAG) => {
                // SAFETY: the MovieClip StageObject tag is allocated by its node codec.
                Ok(Object::StageObject(unsafe {
                    StageObject(Gc::cast(graph.get_erased(id)?))
                }))
            }
            Some(CHARACTER_STAGE_OBJECT_TYPE_TAG) => {
                // SAFETY: the character StageObject tag is allocated by its node codec.
                Ok(Object::StageObject(unsafe {
                    StageObject(Gc::cast(graph.get_erased(id)?))
                }))
            }
            Some(SIMPLE_BUTTON_STAGE_OBJECT_TYPE_TAG) => {
                // SAFETY: the SimpleButton StageObject tag is allocated by its node codec.
                Ok(Object::StageObject(unsafe {
                    StageObject(Gc::cast(graph.get_erased(id)?))
                }))
            }
            Some(CUSTOM_SCRIPT_OBJECT_TYPE_TAG) => {
                // SAFETY: the custom-object tag also allocates ScriptObjectData.
                let object = unsafe {
                    graph.resolve_typed::<ScriptObjectData>(id, CUSTOM_SCRIPT_OBJECT_TYPE_TAG)?
                };
                Ok(Object::ScriptObject(ScriptObject(object)))
            }
            Some(CLASS_OBJECT_TYPE_TAG) => {
                // SAFETY: the class-object tag aliases a target ClassObject shell.
                let class_object =
                    unsafe { graph.resolve_typed::<ClassObjectData>(id, CLASS_OBJECT_TYPE_TAG)? };
                Ok(Object::ClassObject(ClassObject(class_object)))
            }
            Some(SCRIPT_GLOBAL_TYPE_TAG) => {
                // SAFETY: a script-global node aliases ScriptObjectData.
                let global =
                    unsafe { graph.resolve_typed::<ScriptObjectData>(id, SCRIPT_GLOBAL_TYPE_TAG)? };
                Ok(Object::ScriptObject(ScriptObject(global)))
            }
            Some(ARRAY_OBJECT_TYPE_TAG) => Ok(Object::ArrayObject(
                ArrayObject::from_snapshot_shell(graph.get_erased(id)?),
            )),
            Some(FUNCTION_OBJECT_TYPE_TAG) => {
                // SAFETY: this tag is allocated by FunctionObjectNodeCodec.
                let function = unsafe {
                    graph.resolve_typed::<FunctionObjectData>(id, FUNCTION_OBJECT_TYPE_TAG)?
                };
                Ok(Object::FunctionObject(FunctionObject(function)))
            }
            Some(DATE_OBJECT_TYPE_TAG) => Ok(Object::DateObject(DateObject::from_snapshot_shell(
                graph.get_erased(id)?,
            ))),
            Some(REGEXP_OBJECT_TYPE_TAG) => Ok(Object::RegExpObject(
                RegExpObject::from_snapshot_shell(graph.get_erased(id)?),
            )),
            Some(DICTIONARY_OBJECT_TYPE_TAG) => Ok(Object::DictionaryObject(
                DictionaryObject::from_snapshot_shell(graph.get_erased(id)?),
            )),
            Some(BYTEARRAY_OBJECT_TYPE_TAG) => Ok(Object::ByteArrayObject(
                ByteArrayObject::from_snapshot_shell(graph.get_erased(id)?),
            )),
            Some(NAMESPACE_OBJECT_TYPE_TAG) => Ok(Object::NamespaceObject(
                NamespaceObject::from_snapshot_shell(graph.get_erased(id)?),
            )),
            Some(VECTOR_OBJECT_TYPE_TAG) => Ok(Object::VectorObject(
                VectorObject::from_snapshot_shell(graph.get_erased(id)?),
            )),
            Some(STYLE_SHEET_OBJECT_TYPE_TAG) => {
                // SAFETY: the StyleSheet node codec allocates this exact shell type.
                Ok(Object::StyleSheetObject(unsafe {
                    StyleSheetObject::from_snapshot_shell(graph.get_erased(id)?)
                }))
            }
            Some(TEXT_LINE_STAGE_OBJECT_TYPE_TAG) => {
                let stage = unsafe { StageObject(Gc::cast(graph.get_erased(id)?)) };
                if !matches!(stage.display_object(), DisplayObject::TextLine(_)) {
                    return Err(PlayerStateRestoreError::NodeTypeMismatch);
                }
                Ok(Object::StageObject(stage))
            }
            Some(TEXT_BLOCK_OBJECT_TYPE_TAG) => Ok(Object::TextBlockObject(unsafe {
                TextBlockObject(Gc::cast(graph.get_erased(id)?))
            })),
            Some(CONTENT_ELEMENT_OBJECT_TYPE_TAG) => Ok(Object::ContentElementObject(unsafe {
                ContentElementObject(Gc::cast(graph.get_erased(id)?))
            })),
            Some(FONT_DESCRIPTION_OBJECT_TYPE_TAG) => Ok(Object::FontDescriptionObject(unsafe {
                FontDescriptionObject(Gc::cast(graph.get_erased(id)?))
            })),
            Some(ELEMENT_FORMAT_OBJECT_TYPE_TAG) => Ok(Object::ElementFormatObject(unsafe {
                ElementFormatObject(Gc::cast(graph.get_erased(id)?))
            })),
            Some(TAB_STOP_OBJECT_TYPE_TAG) => Ok(Object::TabStopObject(unsafe {
                TabStopObject(Gc::cast(graph.get_erased(id)?))
            })),
            Some(TEXT_JUSTIFIER_OBJECT_TYPE_TAG) => Ok(Object::ScriptObject(unsafe {
                ScriptObject(Gc::cast(graph.get_erased(id)?))
            })),
            _ => Err(PlayerStateRestoreError::NodeTypeMismatch),
        }
    }
}

struct LoaderInfoNodeCodec<'gc> {
    class: ClassObject<'gc>,
    movies: Vec<SwfMovie<'gc>>,
    stage: DisplayObject<'gc>,
}

struct MovieClipStageObjectNodeCodec<'gc> {
    class: ClassObject<'gc>,
    classes: HashMap<ClassSnapshotKey, ClassObject<'gc>>,
    movies: Vec<SwfMovie<'gc>>,
    character_movie_clips: HashMap<(usize, u16), MovieClip<'gc>>,
    schema_version: u16,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum CharacterStageKind {
    Bitmap,
    Graphic,
    MorphShape,
    Text,
    EditText,
    Video,
}

impl CharacterStageKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Bitmap => "bitmap",
            Self::Graphic => "graphic",
            Self::MorphShape => "morph_shape",
            Self::Text => "text",
            Self::EditText => "edit_text",
            Self::Video => "video",
        }
    }

    fn from_str(value: &str) -> Option<Self> {
        match value {
            "bitmap" => Some(Self::Bitmap),
            "graphic" => Some(Self::Graphic),
            "morph_shape" => Some(Self::MorphShape),
            "text" => Some(Self::Text),
            "edit_text" => Some(Self::EditText),
            "video" => Some(Self::Video),
            _ => None,
        }
    }
}

fn bitmap_snapshot_is_supported(
    bitmap: Bitmap<'_>,
    character: &crate::character::BitmapCharacter<'_>,
    renderer: &mut dyn ruffle_render::backend::RenderBackend,
) -> bool {
    let bitmap_data = bitmap.bitmap_data();
    if bitmap_data.disposed() {
        return false;
    }
    let Ok(source_bitmap) = character.compressed().decode() else {
        return false;
    };
    if bitmap_data.width() != source_bitmap.width()
        || bitmap_data.height() != source_bitmap.height()
        || bitmap_data.transparency()
            != matches!(
                source_bitmap.format(),
                ruffle_render::bitmap::BitmapFormat::Rgba
            )
    {
        return false;
    }
    bitmap_data
        .read_area(
            ruffle_render::bitmap::PixelRegion::for_whole_size(
                bitmap_data.width(),
                bitmap_data.height(),
            ),
            renderer,
        )
        .pixels()
        .iter()
        .copied()
        .eq(source_bitmap
            .as_colors()
            .map(crate::bitmap::bitmap_data::Color::from))
}

fn snapshot_bitmap_runtime_state(bitmap: Bitmap<'_>) -> serde_json::Value {
    let pixel_snapping = match bitmap.pixel_snapping() {
        ruffle_render::bitmap::PixelSnapping::Always => "always",
        ruffle_render::bitmap::PixelSnapping::Auto => "auto",
        ruffle_render::bitmap::PixelSnapping::Never => "never",
    };
    serde_json::json!({
        "smoothing":bitmap.smoothing(),
        "pixel_snapping":pixel_snapping,
    })
}

fn restore_bitmap_runtime_state(
    value: &serde_json::Value,
) -> Option<(bool, ruffle_render::bitmap::PixelSnapping)> {
    Some((
        value["smoothing"].as_bool()?,
        match value["pixel_snapping"].as_str()? {
            "always" => ruffle_render::bitmap::PixelSnapping::Always,
            "auto" => ruffle_render::bitmap::PixelSnapping::Auto,
            "never" => ruffle_render::bitmap::PixelSnapping::Never,
            _ => return None,
        },
    ))
}

pub(crate) fn validate_bitmap_runtime_state(value: &serde_json::Value) -> bool {
    value.is_object() && restore_bitmap_runtime_state(value).is_some()
}

pub(crate) fn validate_video_runtime_state(value: &serde_json::Value) -> bool {
    let stream_node_is_valid = value["net_stream_node"].is_null()
        || value["net_stream_node"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
            .is_some();
    let source_kind = match value.get("source_kind") {
        Some(source_kind) if !source_kind.is_null() => source_kind.as_str(),
        _ => Some(if value["net_stream_node"].is_null() {
            "unconnected"
        } else {
            "net_stream"
        }),
    };
    let frame_is_valid = value["swf_frame"].is_null()
        || value["swf_frame"]
            .as_u64()
            .and_then(|frame| u32::try_from(frame).ok())
            .is_some();
    stream_node_is_valid
        && frame_is_valid
        && matches!(source_kind, Some("unconnected" | "net_stream" | "swf"))
        && ((source_kind == Some("net_stream")) == !value["net_stream_node"].is_null())
        && (source_kind == Some("swf") || value["swf_frame"].is_null())
        && value["width"]
            .as_i64()
            .and_then(|width| i32::try_from(width).ok())
            .is_some_and(|width| width > 0)
        && value["height"]
            .as_i64()
            .and_then(|height| i32::try_from(height).ok())
            .is_some_and(|height| height > 0)
}

fn snapshot_text_format(format: &TextFormat) -> serde_json::Value {
    let string = |value: &Option<crate::string::WString>| {
        value
            .as_ref()
            .map(|value| SnapshotString::from_wstr(value.as_wstr()).to_json_value())
    };
    let color = |value: Option<swf::Color>| {
        value.map(|value| serde_json::json!([value.r, value.g, value.b, value.a]))
    };
    serde_json::json!({
        "font":string(&format.font),
        "size":format.size,
        "color":color(format.color),
        "align":format.align.map(|align| align as u8),
        "bold":format.bold,
        "italic":format.italic,
        "underline":format.underline,
        "left_margin":format.left_margin,
        "right_margin":format.right_margin,
        "indent":format.indent,
        "block_indent":format.block_indent,
        "kerning":format.kerning,
        "leading":format.leading,
        "letter_spacing":format.letter_spacing,
        "tab_stops":format.tab_stops,
        "bullet":format.bullet,
        "url":string(&format.url),
        "target":string(&format.target),
        "display":format.display.map(|display| match display {
            TextDisplay::Block => "block",
            TextDisplay::Inline => "inline",
            TextDisplay::None => "none",
        }),
    })
}

fn restore_text_format(value: &serde_json::Value) -> Option<TextFormat> {
    if !value.is_object()
        || [
            "font",
            "size",
            "color",
            "align",
            "bold",
            "italic",
            "underline",
            "left_margin",
            "right_margin",
            "indent",
            "block_indent",
            "kerning",
            "leading",
            "letter_spacing",
            "tab_stops",
            "bullet",
            "url",
            "target",
            "display",
        ]
        .iter()
        .any(|key| value.get(*key).is_none())
    {
        return None;
    }
    let optional_number = |key: &str| {
        value[key].is_null().then_some(None).or_else(|| {
            value[key]
                .as_f64()
                .filter(|number| number.is_finite())
                .map(Some)
        })
    };
    let optional_bool = |key: &str| {
        value[key]
            .is_null()
            .then_some(None)
            .or_else(|| value[key].as_bool().map(Some))
    };
    let optional_string = |key: &str| {
        if value[key].is_null() {
            Some(None)
        } else {
            SnapshotString::from_json_value(&value[key])
                .and_then(|snapshot| snapshot.to_wstring())
                .map(Some)
        }
    };
    let optional_color = || {
        if value["color"].is_null() {
            return Some(None);
        }
        let components = value["color"].as_array().filter(|items| items.len() == 4)?;
        let component = |index: usize| u8::try_from(components[index].as_u64()?).ok();
        Some(Some(swf::Color {
            r: component(0)?,
            g: component(1)?,
            b: component(2)?,
            a: component(3)?,
        }))
    };
    let align = if value["align"].is_null() {
        Some(None)
    } else {
        Some(Some(swf::TextAlign::from_u8(
            u8::try_from(value["align"].as_u64()?).ok()?,
        )?))
    };
    let tab_stops = if value["tab_stops"].is_null() {
        Some(None)
    } else {
        Some(Some(
            value["tab_stops"]
                .as_array()?
                .iter()
                .map(|number| number.as_f64().filter(|number| number.is_finite()))
                .collect::<Option<Vec<_>>>()?,
        ))
    };
    let display = if value["display"].is_null() {
        Some(None)
    } else {
        Some(Some(match value["display"].as_str()? {
            "block" => TextDisplay::Block,
            "inline" => TextDisplay::Inline,
            "none" => TextDisplay::None,
            _ => return None,
        }))
    };
    Some(TextFormat {
        font: optional_string("font")?,
        size: optional_number("size")?,
        color: optional_color()?,
        align: align?,
        bold: optional_bool("bold")?,
        italic: optional_bool("italic")?,
        underline: optional_bool("underline")?,
        left_margin: optional_number("left_margin")?,
        right_margin: optional_number("right_margin")?,
        indent: optional_number("indent")?,
        block_indent: optional_number("block_indent")?,
        kerning: optional_bool("kerning")?,
        leading: optional_number("leading")?,
        letter_spacing: optional_number("letter_spacing")?,
        tab_stops: tab_stops?,
        bullet: optional_bool("bullet")?,
        url: optional_string("url")?,
        target: optional_string("target")?,
        display: display?,
    })
}

fn text_format_is_valid(value: &serde_json::Value) -> bool {
    restore_text_format(value).is_some()
}

fn text_format_is_finite(format: &TextFormat) -> bool {
    [
        format.size,
        format.left_margin,
        format.right_margin,
        format.indent,
        format.block_indent,
        format.leading,
        format.letter_spacing,
    ]
    .into_iter()
    .flatten()
    .all(f64::is_finite)
        && format
            .tab_stops
            .as_ref()
            .is_none_or(|tab_stops| tab_stops.iter().all(|value| value.is_finite()))
}

fn edit_text_snapshot_is_supported(instance: EditText<'_>) -> bool {
    instance.style_sheet_avm1().is_none()
        && !instance.is_fte()
        && text_format_is_finite(&instance.new_text_format())
        && instance
            .spans()
            .iter_spans()
            .all(|span| span.3.image.is_none() && text_format_is_finite(&span.3.get_text_format()))
}

fn snapshot_edit_text_runtime_state(
    edit_text: EditText<'_>,
    style_sheet: Option<NodeId>,
) -> serde_json::Value {
    let restrict = edit_text
        .restrict()
        .map(|value| SnapshotString::from_wstr(value.as_wstr()).to_json_value());
    let background = edit_text.background_color();
    let border = edit_text.border_color();
    let autosize = match edit_text.autosize() {
        crate::display_object::AutoSizeMode::None => "none",
        crate::display_object::AutoSizeMode::Left => "left",
        crate::display_object::AutoSizeMode::Center => "center",
        crate::display_object::AutoSizeMode::Right => "right",
    };
    let span_formats = edit_text
        .spans()
        .iter_spans()
        .map(|(start, end, _, span)| {
            serde_json::json!({
                "start":start,
                "end":end,
                "format":snapshot_text_format(&span.get_text_format()),
            })
        })
        .collect::<Vec<_>>();
    let variable = edit_text
        .variable()
        .map(|value| SnapshotString::from_wstr(value.as_wstr()).to_json_value());
    serde_json::json!({
        "text":SnapshotString::from_wstr(edit_text.text().as_wstr()).to_json_value(),
        "html_text":SnapshotString::from_wstr(edit_text.html_text().as_wstr()).to_json_value(),
        "is_html":edit_text.is_html(),
        "editable":edit_text.is_editable(),
        "mouse_wheel":edit_text.is_mouse_wheel_enabled(),
        "multiline":edit_text.is_multiline(),
        "password":edit_text.is_password(),
        "restrict":restrict,
        "selectable":edit_text.is_selectable(),
        "word_wrap":edit_text.is_word_wrap(),
        "autosize":autosize,
        "has_background":edit_text.has_background(),
        "background":[background.r,background.g,background.b,background.a],
        "has_border":edit_text.has_border(),
        "border":[border.r,border.g,border.b,border.a],
        "condense_white":edit_text.condense_white(),
        "always_show_selection":edit_text.always_show_selection(),
        "device_font":edit_text.is_device_font(),
        "max_chars":edit_text.max_chars(),
        "width":edit_text.width(),
        "height":edit_text.height(),
        "scroll":edit_text.scroll(),
        "hscroll":edit_text.hscroll(),
        "selection":edit_text.selection().map(|selection| {
            serde_json::json!({"from":selection.from(),"to":selection.to()})
        }),
        "new_text_format":snapshot_text_format(&edit_text.new_text_format()),
        "span_formats":span_formats,
        "variable":variable,
        "style_sheet":style_sheet.map(NodeId::get),
    })
}

fn snapshot_style_sheet_object<'gc>(
    style_sheet: StyleSheetObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let class = context.avm2.classes().stylesheet;
    let base = ScriptObjectWrapper(style_sheet.gc_base());
    let class_matches = base.instance_class() == class.inner_class_definition();
    let prototype_matches = base
        .proto()
        .is_some_and(|prototype| Object::ptr_eq(prototype, class.prototype()));
    let has_properties = base.values().iter().next().is_some();
    if !class_matches || !prototype_matches || has_properties {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let (id, is_new) = graph.begin_node(style_sheet.0, STYLE_SHEET_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }

    let mut selectors = style_sheet.style_sheet().selectors();
    selectors.sort_by(|left, right| left.as_wstr().cmp(right.as_wstr()));
    let mut rules = Vec::with_capacity(selectors.len());
    for selector in selectors {
        let format = style_sheet
            .style_sheet()
            .get_style(selector.as_wstr())
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        if !text_format_is_finite(&format) {
            return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
        }
        rules.push(serde_json::json!({
            "selector":SnapshotString::from_wstr(selector.as_wstr()).to_json_value(),
            "format":snapshot_text_format(&format),
        }));
    }
    let mut strong_refs = Vec::new();
    let mut slots = Vec::with_capacity(base.vtable().slot_count());
    for index in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(index), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(id) = value {
            strong_refs.push(id);
        }
        slots.push(serde_json::json!({
            "index":index,
            "value":value.to_json_value(),
        }));
    }
    graph.complete_node(
        id,
        serde_json::json!({"kind":"stylesheet_object","rules":rules,"slots":slots}),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

pub(crate) fn validate_style_sheet_object_state(payload: &serde_json::Value) -> bool {
    if payload["kind"].as_str() != Some("stylesheet_object") {
        return false;
    }
    let (Some(rules), Some(slots)) = (payload["rules"].as_array(), payload["slots"].as_array())
    else {
        return false;
    };
    let mut selectors = Vec::with_capacity(rules.len());
    for rule in rules {
        let Some(selector) =
            SnapshotString::from_json_value(&rule["selector"]).and_then(|value| value.to_wstring())
        else {
            return false;
        };
        let Some(format) = restore_text_format(&rule["format"]) else {
            return false;
        };
        if !text_format_is_finite(&format) || selectors.contains(&selector) {
            return false;
        }
        selectors.push(selector);
    }
    slots.iter().enumerate().all(|(index, slot)| {
        slot["index"].as_u64() == Some(index as u64)
            && Avm2ValueSnapshot::from_json_value(&slot["value"]).is_ok()
    })
}

pub(crate) fn validate_style_sheet_object_edges(
    payload: &serde_json::Value,
    strong_refs: &[NodeId],
    weak_refs: &[NodeId],
) -> bool {
    if !weak_refs.is_empty() || !validate_style_sheet_object_state(payload) {
        return false;
    }
    let expected_refs = payload["slots"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|slot| Avm2ValueSnapshot::from_json_value(&slot["value"]).ok())
        .filter_map(|value| match value {
            Avm2ValueSnapshot::Object(id) => Some(id),
            _ => None,
        })
        .collect::<Vec<_>>();
    expected_refs == strong_refs
}

pub(crate) fn validate_text_line_stage_object_state(payload: &serde_json::Value) -> bool {
    let optional_node_id_is_valid = |key: &str| {
        payload.get(key).is_none_or(|value| {
            value.is_null() || value.as_u64().is_some_and(|id| u32::try_from(id).is_ok())
        })
    };
    let validity = match payload["validity"]["kind"].as_str() {
        Some("valid" | "invalid" | "static" | "possibly_invalid") => true,
        Some("user_invalid") => {
            SnapshotString::from_json_value(&payload["validity"]["value"]).is_some()
        }
        _ => false,
    };
    payload["kind"].as_str() == Some("text_line_stage_object")
        && payload["movie_data"].as_u64().is_some()
        && ["text_block", "previous_line", "next_line"]
            .iter()
            .all(|key| optional_node_id_is_valid(key))
        && validity
        && payload["hide_block_from_script"].as_bool().is_some()
        && payload["specified_width"]
            .as_f64()
            .is_some_and(|width| width.is_finite() && width >= 0.0)
        && ["raw_text_length", "begin_index", "end_index", "line_index"]
            .iter()
            .all(|key| {
                payload[*key]
                    .as_u64()
                    .is_some_and(|value| value <= u32::MAX as u64)
            })
        && payload["begin_index"].as_u64() <= payload["end_index"].as_u64()
        && SnapshotString::from_json_value(&payload["fallback_text"]).is_some()
        && restore_text_format(&payload["fallback_format"])
            .is_some_and(|format| text_format_is_finite(&format))
        && payload.get("fallback_span_formats").is_none_or(|span_formats| {
            let Some(text_len) = SnapshotString::from_json_value(&payload["fallback_text"])
                .map(|text| text.units.len())
            else {
                return false;
            };
            span_formats.as_array().is_some_and(|spans| {
                spans.iter().all(|span| {
                    let start = span["start"].as_u64().and_then(|value| usize::try_from(value).ok());
                    let end = span["end"].as_u64().and_then(|value| usize::try_from(value).ok());
                    matches!((start, end), (Some(start), Some(end)) if start <= end && end <= text_len)
                        && restore_text_format(&span["format"])
                            .is_some_and(|format| text_format_is_finite(&format))
                })
            })
        })
        && ["fallback_width", "fallback_height"].iter().all(|key| {
            payload[*key]
                .as_f64()
                .is_some_and(|value| value.is_finite() && value >= 0.0)
        })
        && payload["slots"].as_array().is_some_and(|slots| {
            slots.iter().enumerate().all(|(index, slot)| {
                slot["index"].as_u64() == Some(index as u64)
                    && Avm2ValueSnapshot::from_json_value(&slot["value"]).is_ok()
            })
        })
}

pub(crate) fn validate_text_line_stage_object_edges(
    payload: &serde_json::Value,
    strong_refs: &[NodeId],
    weak_refs: &[NodeId],
) -> bool {
    if !weak_refs.is_empty() || !validate_text_line_stage_object_state(payload) {
        return false;
    }
    let mut expected_refs = ["text_block", "previous_line", "next_line"]
        .iter()
        .filter_map(|key| {
            payload[*key]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
        })
        .collect::<Vec<_>>();
    expected_refs.extend(
        payload["slots"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|slot| Avm2ValueSnapshot::from_json_value(&slot["value"]).ok())
            .filter_map(|value| match value {
                Avm2ValueSnapshot::Object(id) => Some(id),
                _ => None,
            })
            .collect::<Vec<_>>(),
    );
    expected_refs == strong_refs
}

pub(crate) fn validate_content_element_object_state(payload: &serde_json::Value) -> bool {
    let event_mirror_valid = payload.get("event_mirror").is_none_or(|event_mirror| {
        event_mirror.is_null()
            || event_mirror
                .as_u64()
                .is_some_and(|id| u32::try_from(id).is_ok())
    });
    let element_format_valid = payload.get("element_format").is_none_or(|format| {
        format.is_null() || format.as_u64().is_some_and(|id| u32::try_from(id).is_ok())
    });
    let text_valid =
        payload["text"].is_null() || SnapshotString::from_json_value(&payload["text"]).is_some();
    let graphic_valid = payload.get("graphic").is_none_or(|graphic| {
        graphic.is_null() || graphic.as_u64().is_some_and(|id| u32::try_from(id).is_ok())
    });
    let dimensions_valid = if payload["element_kind"].as_str() == Some("graphic") {
        ["element_width", "element_height"]
            .iter()
            .all(|key| payload[*key].as_f64().is_some_and(f64::is_finite))
    } else {
        ["element_width", "element_height"]
            .iter()
            .all(|key| payload.get(*key).is_none_or(serde_json::Value::is_null))
    };
    let children_valid = payload["children"].as_array().is_some_and(|children| {
        children
            .iter()
            .all(|child| child.as_u64().is_some_and(|id| id <= u32::MAX as u64))
    });
    let valid = payload["kind"].as_str() == Some("content_element_object")
        && ["element_kind", "text", "children", "text_rotation"]
            .iter()
            .all(|key| payload.get(*key).is_some())
        && payload
            .get("slots")
            .is_none_or(|_| validate_avm2_slots(payload))
        && matches!(
            payload["element_kind"].as_str(),
            Some("text" | "group" | "graphic")
        )
        && text_valid
        && graphic_valid
        && dimensions_valid
        && element_format_valid
        && event_mirror_valid
        && children_valid
        && parse_text_rotation(payload["text_rotation"].as_str().unwrap_or_default()).is_some()
        && (payload["element_kind"].as_str() != Some("text")
            || payload["children"].as_array().is_some_and(Vec::is_empty))
        && (payload["element_kind"].as_str() != Some("group") || payload["text"].is_null())
        && (payload["element_kind"].as_str() != Some("graphic")
            || (payload["text"].is_null()
                && payload["children"].as_array().is_some_and(Vec::is_empty)))
        && (payload["element_kind"].as_str() == Some("graphic")
            || payload
                .get("graphic")
                .is_none_or(serde_json::Value::is_null));
    valid
}

fn validate_dispatch_object_state(payload: &serde_json::Value) -> bool {
    payload["kind"].as_str() == Some("dispatch_object")
        && payload["entries"].as_array().is_some_and(|entries| {
            let mut seen = HashSet::with_capacity(entries.len());
            entries.iter().all(|entry| {
                let Some(event) = entry.get("event").and_then(SnapshotString::from_json_value)
                else {
                    return false;
                };
                if !entry["priority"]
                    .as_i64()
                    .is_some_and(|value| i32::try_from(value).is_ok())
                {
                    return false;
                }
                let Some(handler) = entry["handler"]
                    .as_u64()
                    .and_then(|id| u32::try_from(id).ok())
                    .and_then(NodeId::from_u32)
                else {
                    return false;
                };
                let Some(use_capture) = entry["use_capture"].as_bool() else {
                    return false;
                };
                let key = (event.units, handler, use_capture);
                if !seen.insert(key) {
                    return false;
                }
                true
            })
        })
}

fn validate_dispatch_object_edges(
    payload: &serde_json::Value,
    strong_refs: &[NodeId],
    weak_refs: &[NodeId],
) -> bool {
    if !weak_refs.is_empty() || !validate_dispatch_object_state(payload) {
        return false;
    }
    payload["entries"].as_array().is_some_and(|entries| {
        let expected_refs = entries
            .iter()
            .map(|entry| {
                entry["handler"]
                    .as_u64()
                    .and_then(|id| u32::try_from(id).ok())
                    .and_then(NodeId::from_u32)
            })
            .collect::<Option<Vec<_>>>();
        expected_refs.is_some_and(|expected_refs| expected_refs == strong_refs)
    })
}

struct SoundChannelObjectNodeCodec<'gc> {
    class: ClassObject<'gc>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for SoundChannelObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        SOUND_CHANNEL_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        let position = payload["position_ms"]
            .as_f64()
            .filter(|position| position.is_finite() && *position >= 0.0)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if payload["kind"] != "sound_channel"
            || !payload["properties"].is_array()
            || !payload["slots"].is_array()
            || payload["base_prototype_is_default"].as_bool().is_none()
            || (payload["base_prototype_is_default"] == true
                && !payload["base_prototype"].is_null())
            || !(payload["base_prototype"].is_null()
                || payload["base_prototype"].as_u64().is_some())
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let channel = SoundChannelObject::from_snapshot_shell(mc, self.class);
        channel.set_position(position);
        Ok(Gc::erase(channel.0))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        // SAFETY: this codec allocates SoundChannelObjectData for this tag.
        let channel = SoundChannelObject(unsafe { Gc::cast(shell) });
        let base = channel.gc_base();
        let mut expected_refs = Vec::new();
        restore_script_properties(
            mc,
            base,
            &record.payload["properties"],
            graph,
            &mut expected_refs,
        )?;
        let wrapper = ScriptObjectWrapper(base);
        if record.payload["base_prototype_is_default"].as_bool() == Some(false) {
            let proto = if record.payload["base_prototype"].is_null() {
                None
            } else {
                let id = record.payload["base_prototype"]
                    .as_u64()
                    .and_then(|id| u32::try_from(id).ok())
                    .and_then(NodeId::from_u32)
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                expected_refs.push(id);
                Some(Avm2ObjectNodeCodec::object_from_graph(graph, id)?)
            };
            wrapper.set_proto_option(mc, proto);
        }
        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if slots.len() != wrapper.vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        for (index, slot) in slots.iter().enumerate() {
            let value = Avm2ValueSnapshot::from_json_value(slot)?;
            if let Avm2ValueSnapshot::Object(id) = &value {
                expected_refs.push(*id);
            }
            wrapper.set_slot(
                index,
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?,
                mc,
            );
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

struct SoundObjectNodeCodec<'gc> {
    classes: HashMap<ClassSnapshotKey, ClassObject<'gc>>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for SoundObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        SOUND_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["kind"] != "loaded_sound"
            || !payload["properties"].is_array()
            || !payload["slots"].is_array()
            || !(payload["base_prototype"].is_null()
                || payload["base_prototype"].as_u64().is_some())
            || payload["base_prototype_is_default"].as_bool().is_none()
            || (payload["base_prototype_is_default"] == true
                && !payload["base_prototype"].is_null())
            || crate::player_state::SoundAssetSnapshot::from_json_value(&payload["asset"])
                .is_none_or(|asset| !asset.is_valid())
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let class_key = class_key_from_json(&payload["class"])?;
        let class = self
            .classes
            .get(&class_key)
            .copied()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        Ok(Gc::erase(SoundObject::from_snapshot_shell(mc, class).0))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        // SAFETY: this codec allocates SoundObjectData for this tag.
        let sound = SoundObject(unsafe { Gc::cast(shell) });
        let base = sound.gc_base();
        let mut expected_refs = Vec::new();
        restore_script_properties(
            mc,
            base,
            &record.payload["properties"],
            graph,
            &mut expected_refs,
        )?;
        let wrapper = ScriptObjectWrapper(base);
        if record.payload["base_prototype_is_default"].as_bool() == Some(false) {
            let proto = if record.payload["base_prototype"].is_null() {
                None
            } else {
                let id = record.payload["base_prototype"]
                    .as_u64()
                    .and_then(|id| u32::try_from(id).ok())
                    .and_then(NodeId::from_u32)
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                expected_refs.push(id);
                Some(Avm2ObjectNodeCodec::object_from_graph(graph, id)?)
            };
            wrapper.set_proto_option(mc, proto);
        }
        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if slots.len() != wrapper.vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        for (index, slot) in slots.iter().enumerate() {
            let value = Avm2ValueSnapshot::from_json_value(slot)?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            wrapper.set_slot(
                index,
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?,
                mc,
            );
        }
        let id3 = if record.payload["id3_node"].is_null() {
            None
        } else {
            let id = record.payload["id3_node"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            expected_refs.push(id);
            Some(Avm2ObjectNodeCodec::object_from_graph(graph, id)?)
        };
        sound.set_id3(mc, id3);
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

struct LocalConnectionObjectNodeCodec<'gc> {
    classes: HashMap<ClassSnapshotKey, ClassObject<'gc>>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for LocalConnectionObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        LOCAL_CONNECTION_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["kind"] != "local_connection"
            || !payload["properties"].is_array()
            || !payload["slots"].is_array()
            || payload["client"].as_u64().is_none()
            || payload["base_prototype_is_default"].as_bool().is_none()
            || !(payload["base_prototype"].is_null()
                || payload["base_prototype"].as_u64().is_some())
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let key = class_key_from_json(&payload["class"])?;
        let class = self
            .classes
            .get(&key)
            .copied()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        Ok(Gc::erase(
            LocalConnectionObject::from_snapshot_shell(mc, class).0,
        ))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !record.weak_refs.is_empty() || record.payload["kind"] != "local_connection" {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let key = class_key_from_json(&record.payload["class"])?;
        let class = self
            .classes
            .get(&key)
            .copied()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let local_connection = LocalConnectionObject::from_snapshot_erased(shell);
        let base = local_connection.gc_base();
        if local_connection.instance_class() != class.inner_class_definition() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let mut expected_refs = Vec::new();
        restore_script_properties(
            mc,
            base,
            &record.payload["properties"],
            graph,
            &mut expected_refs,
        )?;
        let wrapper = ScriptObjectWrapper(base);
        let base_prototype_is_default = record.payload["base_prototype_is_default"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let base_prototype = if record.payload["base_prototype"].is_null() {
            None
        } else {
            let id = record.payload["base_prototype"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            expected_refs.push(id);
            Some(Avm2ObjectNodeCodec::object_from_graph(graph, id)?)
        };
        if base_prototype_is_default {
            if base_prototype.is_some()
                || !wrapper
                    .proto()
                    .is_some_and(|prototype| Object::ptr_eq(prototype, class.prototype()))
            {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
        } else {
            wrapper.set_proto_option(mc, base_prototype);
        }
        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if slots.len() != wrapper.vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        for (slot_id, slot) in slots.iter().enumerate() {
            let value = Avm2ValueSnapshot::from_json_value(slot)?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            wrapper.set_slot(
                slot_id,
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?,
                mc,
            );
        }
        let client_id = record.payload["client"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        expected_refs.push(client_id);
        local_connection.set_client(
            mc,
            Avm2ObjectNodeCodec::object_from_graph(graph, client_id)?,
        );
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

struct NetStreamObjectNodeCodec<'gc> {
    classes: HashMap<ClassSnapshotKey, ClassObject<'gc>>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for NetStreamObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        NET_STREAM_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["kind"] != "net_stream"
            || !payload["properties"].is_array()
            || !payload["slots"].is_array()
            || !(payload["base_prototype"].is_null()
                || payload["base_prototype"].as_u64().is_some())
            || payload["base_prototype_is_default"].as_bool().is_none()
            || (payload["base_prototype_is_default"] == true
                && !payload["base_prototype"].is_null())
            || crate::streams::NetStreamArchiveState::from_json_value(&payload["stream_state"])
                .is_none()
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let class_key = class_key_from_json(&payload["class"])?;
        let class = self
            .classes
            .get(&class_key)
            .copied()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        Ok(Gc::erase(NetStreamObject::from_snapshot_shell(mc, class).0))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        // SAFETY: this codec allocates NetStreamObjectData for this tag.
        let net_stream = unsafe { NetStreamObject(Gc::cast(shell)) };
        let base = net_stream.gc_base();
        let mut expected_refs = Vec::new();
        restore_script_properties(
            mc,
            base,
            &record.payload["properties"],
            graph,
            &mut expected_refs,
        )?;
        let wrapper = ScriptObjectWrapper(base);
        if record.payload["base_prototype_is_default"].as_bool() == Some(false) {
            let proto = if record.payload["base_prototype"].is_null() {
                None
            } else {
                let id = record.payload["base_prototype"]
                    .as_u64()
                    .and_then(|id| u32::try_from(id).ok())
                    .and_then(NodeId::from_u32)
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                expected_refs.push(id);
                Some(Avm2ObjectNodeCodec::object_from_graph(graph, id)?)
            };
            wrapper.set_proto_option(mc, proto);
        }
        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if slots.len() != wrapper.vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        for (index, slot) in slots.iter().enumerate() {
            let value = Avm2ValueSnapshot::from_json_value(slot)?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            wrapper.set_slot(
                index,
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?,
                mc,
            );
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let stream_state =
            crate::streams::NetStreamArchiveState::from_json_value(&record.payload["stream_state"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        net_stream
            .netstream()
            .restore_cold_archive_state(mc, stream_state);
        Ok(())
    }
}

struct DispatchObjectNodeCodec<'gc> {
    object_class: ClassObject<'gc>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for DispatchObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        DISPATCH_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if !validate_dispatch_object_state(payload) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(
            DispatchObject::snapshot_shell(mc, self.object_class).0,
        ))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !validate_dispatch_object_edges(&record.payload, &record.strong_refs, &record.weak_refs)
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        // SAFETY: the codec's shell allocator creates a DispatchObjectData shell.
        let dispatch = unsafe { DispatchObject(Gc::cast(shell)) };
        for entry in record.payload["entries"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?
        {
            let event = snapshot_string_from_json(&entry["event"])
                .and_then(|event| event.to_wstring())
                .map(|event| AvmString::new(mc, event))
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let priority = entry["priority"]
                .as_i64()
                .and_then(|value| i32::try_from(value).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let handler_id = entry["handler"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let handler = Avm2ObjectNodeCodec::object_from_graph(graph, handler_id)?
                .as_function_object()
                .ok_or(PlayerStateRestoreError::NodeTypeMismatch)?;
            let use_capture = entry["use_capture"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            dispatch
                .dispatch_mut(mc)
                .add_event_listener(event, priority, handler, use_capture);
        }
        Ok(())
    }
}

pub(crate) fn validate_content_element_object_edges(
    payload: &serde_json::Value,
    strong_refs: &[NodeId],
    weak_refs: &[NodeId],
) -> bool {
    if !weak_refs.is_empty() || !validate_content_element_object_state(payload) {
        return false;
    }
    let mut expected_refs = payload["element_format"]
        .as_u64()
        .and_then(|id| u32::try_from(id).ok())
        .and_then(NodeId::from_u32)
        .into_iter()
        .collect::<Vec<_>>();
    expected_refs.extend(
        payload["event_mirror"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32),
    );
    expected_refs.extend(
        payload["graphic"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32),
    );
    expected_refs.extend(
        payload["children"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|id| id.as_u64().and_then(|id| u32::try_from(id).ok()))
            .filter_map(NodeId::from_u32)
            .collect::<Vec<_>>(),
    );
    expected_refs.extend(slots_strong_refs(payload).unwrap_or_default());
    expected_refs == strong_refs
}

pub(crate) fn validate_text_block_object_state(payload: &serde_json::Value) -> bool {
    let content_valid = payload["content"].is_null()
        || payload["content"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
            .is_some();
    let creation_result_valid = payload["text_line_creation_result"].is_null()
        || payload["text_line_creation_result"]
            .as_str()
            .and_then(parse_text_line_creation_result)
            .is_some();
    let first_line_valid = payload.get("first_line").is_none_or(|first_line| {
        first_line.is_null()
            || first_line
                .as_u64()
                .is_some_and(|id| u32::try_from(id).is_ok())
    });
    let baseline_font_description_valid =
        payload
            .get("baseline_font_description")
            .is_none_or(|font_description| {
                font_description.is_null()
                    || font_description
                        .as_u64()
                        .is_some_and(|id| u32::try_from(id).is_ok())
            });
    let optional_graph_refs_valid = ["tab_stops", "text_justifier"].iter().all(|key| {
        payload.get(*key).is_none_or(|value| {
            value.is_null() || value.as_u64().is_some_and(|id| u32::try_from(id).is_ok())
        })
    });
    payload["kind"].as_str() == Some("text_block_object")
        && [
            "apply_non_linear_font_scaling",
            "baseline_font_size",
            "baseline_zero",
            "bidi_level",
            "line_rotation",
            "text_line_creation_result",
            "content",
        ]
        .iter()
        .all(|key| payload.get(*key).is_some())
        && payload["apply_non_linear_font_scaling"].as_bool().is_some()
        && payload["baseline_font_size"]
            .as_f64()
            .is_some_and(f64::is_finite)
        && payload["baseline_zero"]
            .as_str()
            .and_then(parse_text_baseline)
            .is_some()
        && payload["bidi_level"]
            .as_i64()
            .is_some_and(|value| i32::try_from(value).is_ok())
        && payload["line_rotation"]
            .as_str()
            .and_then(parse_text_rotation)
            .is_some()
        && content_valid
        && first_line_valid
        && baseline_font_description_valid
        && optional_graph_refs_valid
        && creation_result_valid
}

pub(crate) fn validate_text_block_object_edges(
    payload: &serde_json::Value,
    strong_refs: &[NodeId],
    weak_refs: &[NodeId],
) -> bool {
    if !weak_refs.is_empty() || !validate_text_block_object_state(payload) {
        return false;
    }
    let mut expected_refs = payload["content"]
        .as_u64()
        .and_then(|id| u32::try_from(id).ok())
        .and_then(NodeId::from_u32)
        .into_iter()
        .collect::<Vec<_>>();
    expected_refs.extend(
        payload["first_line"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32),
    );
    expected_refs.extend(
        payload["baseline_font_description"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32),
    );
    expected_refs.extend(
        payload["tab_stops"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32),
    );
    expected_refs.extend(
        payload["text_justifier"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32),
    );
    expected_refs == strong_refs
}

fn validate_avm2_slots(payload: &serde_json::Value) -> bool {
    payload["slots"].as_array().is_some_and(|slots| {
        slots.iter().enumerate().all(|(index, slot)| {
            slot["index"].as_u64() == Some(index as u64)
                && Avm2ValueSnapshot::from_json_value(&slot["value"]).is_ok()
        })
    })
}

pub(crate) fn validate_tab_stop_object_edges(
    payload: &serde_json::Value,
    strong_refs: &[NodeId],
    weak_refs: &[NodeId],
) -> bool {
    weak_refs.is_empty()
        && validate_tab_stop_object_state(payload)
        && slots_strong_refs(payload).is_some_and(|refs| refs.as_slice() == strong_refs)
}

fn validate_tab_stop_object_state(payload: &serde_json::Value) -> bool {
    payload["kind"].as_str() == Some("tab_stop_object")
        && parse_avm2_enum::<TabAlignmentValue>(&payload["alignment"]).is_some()
        && payload["position"]
            .as_f64()
            .is_some_and(|position| position.is_finite() && position >= 0.0)
        && SnapshotString::from_json_value(&payload["decimal_alignment_token"]).is_some()
        && validate_avm2_slots(payload)
}

pub(crate) fn validate_text_justifier_object_edges(
    payload: &serde_json::Value,
    strong_refs: &[NodeId],
    weak_refs: &[NodeId],
) -> bool {
    weak_refs.is_empty()
        && validate_text_justifier_object_state(payload)
        && slots_strong_refs(payload).is_some_and(|refs| refs.as_slice() == strong_refs)
}

fn validate_text_justifier_object_state(payload: &serde_json::Value) -> bool {
    payload["kind"].as_str() == Some("text_justifier_object")
        && matches!(
            payload["class_name"].as_str(),
            Some("SpaceJustifier" | "EastAsianJustifier")
        )
        && validate_avm2_slots(payload)
}

fn slots_strong_refs(payload: &serde_json::Value) -> Option<Vec<NodeId>> {
    Some(
        payload["slots"]
            .as_array()?
            .iter()
            .map(|slot| Avm2ValueSnapshot::from_json_value(&slot["value"]).ok())
            .collect::<Option<Vec<_>>>()?
            .into_iter()
            .filter_map(|value| match value {
                Avm2ValueSnapshot::Object(id) => Some(id),
                _ => None,
            })
            .collect(),
    )
}

pub(crate) fn validate_font_description_object_state(payload: &serde_json::Value) -> bool {
    payload["kind"].as_str() == Some("font_description_object")
        && SnapshotString::from_json_value(&payload["font_name"]).is_some()
        && parse_avm2_enum::<FontWeightValue>(&payload["font_weight"]).is_some()
        && parse_avm2_enum::<FontPostureValue>(&payload["font_posture"]).is_some()
        && parse_avm2_enum::<FontLookupValue>(&payload["font_lookup"]).is_some()
        && parse_avm2_enum::<RenderingModeValue>(&payload["rendering_mode"]).is_some()
        && parse_avm2_enum::<CffHintingValue>(&payload["cff_hinting"]).is_some()
        && payload["locked"].as_bool().is_some()
        && validate_avm2_slots(payload)
}

pub(crate) fn validate_element_format_object_state(payload: &serde_json::Value) -> bool {
    let color_valid = payload["color"].as_array().is_some_and(|color| {
        color.len() == 4
            && color
                .iter()
                .all(|component| component.as_u64().is_some_and(|v| v <= 255))
    });
    payload["kind"].as_str() == Some("element_format_object")
        && payload["font_description"]
            .as_u64()
            .is_some_and(|id| u32::try_from(id).is_ok())
        && parse_avm2_enum::<TextBaselineValue>(&payload["alignment_baseline"]).is_some()
        && payload["alpha"]
            .as_f64()
            .is_some_and(|value| value.is_finite() && (0.0..=1.0).contains(&value))
        && payload["baseline_shift"]
            .as_f64()
            .is_some_and(f64::is_finite)
        && parse_avm2_enum::<BreakOpportunityValue>(&payload["break_opportunity"]).is_some()
        && color_valid
        && parse_avm2_enum::<DigitCaseValue>(&payload["digit_case"]).is_some()
        && parse_avm2_enum::<DigitWidthValue>(&payload["digit_width"]).is_some()
        && parse_avm2_enum::<TextBaselineValue>(&payload["dominant_baseline"]).is_some()
        && payload["font_size"].as_f64().is_some_and(f64::is_finite)
        && parse_avm2_enum::<KerningValue>(&payload["kerning"]).is_some()
        && parse_avm2_enum::<LigatureLevelValue>(&payload["ligature_level"]).is_some()
        && SnapshotString::from_json_value(&payload["locale"]).is_some()
        && parse_avm2_enum::<TextRotationValue>(&payload["text_rotation"]).is_some()
        && payload["tracking_left"]
            .as_f64()
            .is_some_and(f64::is_finite)
        && payload["tracking_right"]
            .as_f64()
            .is_some_and(f64::is_finite)
        && parse_avm2_enum::<TypographicCaseValue>(&payload["typographic_case"]).is_some()
        && payload["locked"].as_bool().is_some()
        && validate_avm2_slots(payload)
}

pub(crate) fn validate_font_description_object_edges(
    payload: &serde_json::Value,
    strong_refs: &[NodeId],
    weak_refs: &[NodeId],
) -> bool {
    validate_font_description_object_state(payload)
        && validate_avm2_slot_edges(payload, strong_refs, weak_refs)
}

pub(crate) fn validate_element_format_object_edges(
    payload: &serde_json::Value,
    strong_refs: &[NodeId],
    weak_refs: &[NodeId],
) -> bool {
    validate_element_format_object_state(payload)
        && validate_avm2_slot_edges_with_first_ref(
            payload,
            strong_refs,
            weak_refs,
            payload["font_description"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32),
        )
}

fn validate_avm2_slot_edges(
    payload: &serde_json::Value,
    strong_refs: &[NodeId],
    weak_refs: &[NodeId],
) -> bool {
    validate_avm2_slot_edges_with_first_ref(payload, strong_refs, weak_refs, None)
}

fn validate_avm2_slot_edges_with_first_ref(
    payload: &serde_json::Value,
    strong_refs: &[NodeId],
    weak_refs: &[NodeId],
    first_ref: Option<NodeId>,
) -> bool {
    if !weak_refs.is_empty() || !validate_avm2_slots(payload) {
        return false;
    }
    let mut expected_refs = first_ref.into_iter().collect::<Vec<_>>();
    expected_refs.extend(
        payload["slots"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|slot| Avm2ValueSnapshot::from_json_value(&slot["value"]).ok())
            .filter_map(|value| match value {
                Avm2ValueSnapshot::Object(id) => Some(id),
                _ => None,
            }),
    );
    expected_refs == strong_refs
}

fn parse_avm2_enum<T: Avm2StrRepresentable>(value: &serde_json::Value) -> Option<T> {
    let string = SnapshotString::from_json_value(value)?.to_wstring()?;
    T::from_avm2_str(string.as_wstr())
}

pub(crate) fn validate_edit_text_runtime_state(value: &serde_json::Value) -> bool {
    let finite_number = |key: &str| value[key].as_f64().is_some_and(f64::is_finite);
    let valid_color = |key: &str| {
        value[key].as_array().is_some_and(|components| {
            components.len() == 4
                && components
                    .iter()
                    .all(|component| component.as_u64().is_some_and(|value| value <= 255))
        })
    };
    let valid_restrict = value["restrict"].is_null()
        || SnapshotString::from_json_value(&value["restrict"]).is_some();
    let valid_variable = value.get("variable").is_none_or(|variable| {
        variable.is_null() || SnapshotString::from_json_value(variable).is_some()
    });
    let valid_style_sheet = value.get("style_sheet").is_none_or(|style_sheet| {
        style_sheet.is_null()
            || style_sheet
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .is_some()
    });
    let valid_selection = value["selection"].is_null()
        || (value["selection"]["from"]
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .is_some()
            && value["selection"]["to"]
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .is_some());
    let format_state_valid =
        if value["new_text_format"].is_null() && value["span_formats"].is_null() {
            true // Schema 16 stored only fields guaranteed to match the character template.
        } else {
            let text_length =
                SnapshotString::from_json_value(&value["text"]).map(|text| text.units.len());
            text_length.is_some()
                && text_format_is_valid(&value["new_text_format"])
                && value["span_formats"].as_array().is_some_and(|spans| {
                    let mut previous_end = 0;
                    spans.iter().all(|span| {
                        let start = span["start"].as_u64().and_then(|n| usize::try_from(n).ok());
                        let end = span["end"].as_u64().and_then(|n| usize::try_from(n).ok());
                        let valid = start.zip(end).is_some_and(|(start, end)| {
                            start >= previous_end
                                && start <= end
                                && end <= text_length.unwrap_or_default()
                                && text_format_is_valid(&span["format"])
                        });
                        if let Some(end) = end {
                            previous_end = end;
                        }
                        valid
                    })
                })
        };
    SnapshotString::from_json_value(&value["text"]).is_some()
        && SnapshotString::from_json_value(&value["html_text"]).is_some()
        && value["is_html"].as_bool().is_some()
        && [
            "editable",
            "mouse_wheel",
            "multiline",
            "password",
            "selectable",
            "word_wrap",
            "has_background",
            "has_border",
            "condense_white",
            "always_show_selection",
            "device_font",
        ]
        .iter()
        .all(|key| value[*key].as_bool().is_some())
        && valid_restrict
        && valid_variable
        && valid_style_sheet
        && matches!(
            value["autosize"].as_str(),
            Some("none" | "left" | "center" | "right")
        )
        && valid_color("background")
        && valid_color("border")
        && value["max_chars"]
            .as_i64()
            .and_then(|value| i32::try_from(value).ok())
            .is_some()
        && finite_number("width")
        && finite_number("height")
        && value["scroll"]
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .is_some()
        && finite_number("hscroll")
        && valid_selection
        && format_state_valid
}

#[derive(Clone, Copy)]
enum CharacterStageTemplate<'gc> {
    Display(DisplayObject<'gc>),
    Bitmap(Gc<'gc, crate::character::BitmapCharacter<'gc>>),
}

struct CharacterStageObjectNodeCodec<'gc> {
    classes: HashMap<ClassSnapshotKey, ClassObject<'gc>>,
    movies: Vec<SwfMovie<'gc>>,
    characters: HashMap<(usize, u16, CharacterStageKind), CharacterStageTemplate<'gc>>,
    bitmap_class: ClassObject<'gc>,
    shape_class: ClassObject<'gc>,
    morph_shape_class: ClassObject<'gc>,
    textfield_class: ClassObject<'gc>,
    video_class: ClassObject<'gc>,
}

struct SimpleButtonStageObjectNodeCodec<'gc> {
    class: ClassObject<'gc>,
    classes: HashMap<ClassSnapshotKey, ClassObject<'gc>>,
    movies: Vec<SwfMovie<'gc>>,
    buttons: HashMap<(usize, u16), Avm2Button<'gc>>,
}

fn button_state_name(state: ButtonState) -> &'static str {
    match state {
        ButtonState::Up => "up",
        ButtonState::Over => "over",
        ButtonState::Down => "down",
    }
}

fn button_state_from_payload(value: &serde_json::Value) -> Option<ButtonState> {
    match value.as_str()? {
        "up" => Some(ButtonState::Up),
        "over" => Some(ButtonState::Over),
        "down" => Some(ButtonState::Down),
        _ => None,
    }
}

fn button_tracking_name(tracking: ButtonTracking) -> &'static str {
    match tracking {
        ButtonTracking::Push => "push",
        ButtonTracking::Menu => "menu",
    }
}

fn button_tracking_from_payload(value: &serde_json::Value) -> Option<ButtonTracking> {
    match value.as_str()? {
        "push" => Some(ButtonTracking::Push),
        "menu" => Some(ButtonTracking::Menu),
        _ => None,
    }
}

pub(crate) fn validate_simple_button_stage_object_state(payload: &serde_json::Value) -> bool {
    let class_valid = match payload["class"]["kind"].as_str() {
        Some("builtin") => payload["class"]["node_id"].is_null(),
        Some("abc") => {
            class_key_from_json(&payload["class"]).is_ok()
                && payload["class"]["node_id"]
                    .as_u64()
                    .and_then(|id| u32::try_from(id).ok())
                    .and_then(NodeId::from_u32)
                    .is_some()
        }
        _ => false,
    };
    payload["kind"].as_str() == Some("simple_button_stage_object")
        && class_valid
        && payload["character_id"]
            .as_u64()
            .is_some_and(|id| id > 0 && id <= u16::MAX as u64)
        && button_state_from_payload(&payload["state"]).is_some()
        && button_tracking_from_payload(&payload["tracking"]).is_some()
        && payload["enabled"].as_bool().is_some()
        && payload["use_hand_cursor"].as_bool().is_some()
        && payload["skip_current_frame"].as_bool().is_some()
        && payload["weird_framescript_order"].as_bool().is_some()
        && payload["states"].is_object()
        && ["up", "over", "down", "hit_test"].iter().all(|field| {
            payload["states"].get(*field).is_some_and(|child| {
                child.is_null()
                    || child.is_object()
                        && child["node_id"]
                            .as_u64()
                            .is_some_and(|id| u32::try_from(id).is_ok())
                        && validate_display_child_records(std::slice::from_ref(child)).is_ok()
            })
        })
        && payload["properties"].as_array().is_some_and(|properties| {
            properties.iter().all(|property| {
                let key_valid = match property["key"]["kind"].as_str() {
                    Some("string") => SnapshotString::from_json_value(&property["key"]).is_some(),
                    Some("uint") => property["key"]["value"].as_u64().is_some(),
                    _ => false,
                };
                key_valid
                    && Avm2ValueSnapshot::from_json_value(&property["value"]).is_ok()
                    && property["enumerable"].as_bool().is_some()
            })
        })
        && validate_avm2_slots(payload)
}

pub(crate) fn validate_simple_button_stage_object_edges(
    payload: &serde_json::Value,
    strong_refs: &[NodeId],
    weak_refs: &[NodeId],
) -> bool {
    if !weak_refs.is_empty() || !validate_simple_button_stage_object_state(payload) {
        return false;
    }
    let mut expected_refs = Vec::new();
    if payload["class"]["kind"] == "abc" {
        let Some(class_node) = payload["class"]["node_id"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
        else {
            return false;
        };
        expected_refs.push(class_node);
    }
    for field in ["up", "over", "down", "hit_test"] {
        if let Some(id) = payload["states"][field]["node_id"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
        {
            expected_refs.push(id);
        }
    }
    for property in payload["properties"].as_array().into_iter().flatten() {
        if let Ok(Avm2ValueSnapshot::Object(id)) =
            Avm2ValueSnapshot::from_json_value(&property["value"])
        {
            expected_refs.push(id);
        }
    }
    expected_refs.extend(slots_strong_refs(payload).unwrap_or_default());
    expected_refs.as_slice() == strong_refs
}

fn snapshot_simple_button_stage_object<'gc>(
    stage_object: StageObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let DisplayObject::Avm2Button(button) = stage_object.display_object() else {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    };
    let builtin_class = context.avm2.classes().simplebutton;
    let base = ScriptObjectWrapper(stage_object.gc_base());
    let character_id = button.id();
    let instance_class = base.instance_class();
    let is_builtin_class = instance_class == builtin_class.inner_class_definition();
    if !button.is_restorable_state()
        || character_id == 0
        || !instance_class.has_class_in_chain(builtin_class.inner_class_definition())
        || !instance_class.class_object().is_some_and(|class_object| {
            base.proto()
                .is_some_and(|prototype| Object::ptr_eq(prototype, class_object.prototype()))
        })
        || !context
            .library
            .library_for_movie(button.movie())
            .and_then(|library| library.character_by_id(character_id))
            .is_some_and(|character| matches!(character, Character::Avm2Button(_)))
    {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let movie_data = graph.add_swf_movie_data(
        button
            .movie()
            .snapshot()
            .map_err(|_| PlayerStateGraphError::UnsupportedRuntimeNode)?,
    )?;
    let (id, is_new) = graph.begin_node(stage_object.0, SIMPLE_BUTTON_STAGE_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }

    let mut strong_refs = Vec::new();
    let class_descriptor = if is_builtin_class {
        serde_json::json!({"kind":"builtin"})
    } else {
        let class_object = instance_class
            .class_object()
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        let class_index = instance_class
            .abc_class_index()
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        let unit = instance_class
            .translation_unit()
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        let unit_id = context
            .avm2
            .translation_unit_id(context.gc_context, unit)
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        let class_node = snapshot_object_root(class_object.into(), context, graph)?;
        strong_refs.push(class_node);
        serde_json::json!({
            "kind":"abc",
            "unit_id":unit_id,
            "class_index":class_index,
            "node_id":class_node.get(),
        })
    };
    let mut states = serde_json::Map::new();
    for (field, swf_state) in [
        ("up", swf::ButtonState::UP),
        ("over", swf::ButtonState::OVER),
        ("down", swf::ButtonState::DOWN),
        ("hit_test", swf::ButtonState::HIT_TEST),
    ] {
        let state = if let Some(child) = button.get_state_child(swf_state) {
            let display_kind = match child {
                DisplayObject::LoaderDisplay(_) => "loader_display",
                DisplayObject::MovieClip(_) => "movie_clip",
                DisplayObject::Bitmap(_) => "bitmap",
                DisplayObject::Graphic(_) => "graphic",
                DisplayObject::MorphShape(_) => "morph_shape",
                DisplayObject::Text(_) => "text",
                DisplayObject::EditText(_) => "edit_text",
                DisplayObject::Video(_) => "video",
                DisplayObject::Avm2Button(_) => "simple_button",
                _ => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
            };
            let child_stage = child
                .object2()
                .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
            let child_node = snapshot_object_root(child_stage.into(), context, graph)?;
            strong_refs.push(child_node);
            let matrix = child.base().matrix();
            let color = child.base().color_transform();
            serde_json::json!({
                "node_id":child_node.get(),
                "display_kind":display_kind,
                "depth":child.depth(),
                "name":child.name().map(|name| SnapshotString::from_wstr(name.as_wstr()).to_json_value()),
                "visible":child.visible(),
                "matrix":[matrix.a,matrix.b,matrix.c,matrix.d,matrix.tx.get(),matrix.ty.get()],
                "color_transform":[color.r_multiply.get(),color.g_multiply.get(),color.b_multiply.get(),color.a_multiply.get(),color.r_add,color.g_add,color.b_add,color.a_add],
                "display_state":snapshot_display_state(child),
            })
        } else {
            serde_json::Value::Null
        };
        states.insert(field.to_owned(), state);
    }

    let mut properties = Vec::new();
    for (key, property) in base.values().iter() {
        let key = match key {
            DynamicKey::String(name) => {
                let name = SnapshotString::from_wstr(name.as_wstr());
                serde_json::json!({"kind":"string","wide":name.wide,"units":name.units})
            }
            DynamicKey::Uint(value) => serde_json::json!({"kind":"uint","value":value}),
            DynamicKey::Object(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let value = Avm2ValueSnapshot::capture(property.value, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        properties.push(serde_json::json!({
            "key":key,
            "value":value.to_json_value(),
            "enumerable":property.enumerable,
        }));
    }
    let mut slots = Vec::new();
    for index in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(index), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(serde_json::json!({"index":index,"value":value.to_json_value()}));
    }
    let (skip_current_frame, weird_framescript_order) = button.checkpoint_frame_flags();

    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"simple_button_stage_object",
            "class":class_descriptor,
            "movie_data":movie_data.get(),
            "character_id":character_id,
            "state":button_state_name(button.state()),
            "tracking":button_tracking_name(button.button_tracking()),
            "enabled":button.enabled(),
            "use_hand_cursor":button.use_hand_cursor(),
            "skip_current_frame":skip_current_frame,
            "weird_framescript_order":weird_framescript_order,
            "display_state":snapshot_display_state(stage_object.display_object()),
            "states":states,
            "properties":properties,
            "slots":slots,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_movie_clip_stage_object<'gc>(
    stage_object: StageObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let DisplayObject::MovieClip(movie_clip) = stage_object.display_object() else {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    };
    let builtin_class = context.avm2.classes().movieclip;
    let base = stage_object.base();
    let character_id = movie_clip.id();
    let instance_class = base.instance_class();
    let is_builtin_class = instance_class == builtin_class.inner_class_definition();
    if !instance_class.has_class_in_chain(context.avm2.classes().movieclip.inner_class_definition())
        || !instance_class.class_object().is_some_and(|class_object| {
            base.proto()
                .is_some_and(|prototype| Object::ptr_eq(prototype, class_object.prototype()))
        })
        || (character_id != 0
            && !context
                .library
                .library_for_movie(movie_clip.movie())
                .and_then(|library| library.character_by_id(character_id))
                .is_some_and(|character| matches!(character, Character::MovieClip(_))))
    {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let movie_data = graph.add_swf_movie_data(
        movie_clip
            .movie()
            .snapshot()
            .map_err(|_| PlayerStateGraphError::UnsupportedRuntimeNode)?,
    )?;
    let (id, is_new) = graph.begin_node(stage_object.0, MOVIE_CLIP_STAGE_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }

    let mut strong_refs = Vec::new();
    let class_descriptor = if is_builtin_class {
        serde_json::json!({"kind":"builtin"})
    } else {
        let class_object = instance_class
            .class_object()
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        let class_index = instance_class
            .abc_class_index()
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        let unit = instance_class
            .translation_unit()
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        let unit_id = context
            .avm2
            .translation_unit_id(context.gc_context, unit)
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        let class_node = snapshot_object_root(class_object.into(), context, graph)?;
        strong_refs.push(class_node);
        serde_json::json!({
            "kind":"abc",
            "unit_id":unit_id,
            "class_index":class_index,
            "node_id":class_node.get(),
        })
    };
    let mut properties = Vec::new();
    for (key, property) in ScriptObjectWrapper(stage_object.gc_base()).values().iter() {
        let key = match key {
            DynamicKey::String(name) => {
                let name = SnapshotString::from_wstr(name.as_wstr());
                serde_json::json!({"kind":"string","wide":name.wide,"units":name.units})
            }
            DynamicKey::Uint(value) => serde_json::json!({"kind":"uint","value":value}),
            DynamicKey::Object(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let value = Avm2ValueSnapshot::capture(property.value, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        properties.push(serde_json::json!({
            "key":key,
            "value":value.to_json_value(),
            "enumerable":property.enumerable,
        }));
    }

    let base = ScriptObjectWrapper(stage_object.gc_base());
    let mut slots = Vec::new();
    for slot_id in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(slot_id), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(serde_json::json!({
            "index":slot_id,
            "value":value.to_json_value(),
        }));
    }

    let mut children = Vec::new();
    for child in movie_clip.iter_render_list() {
        let display_kind = match child {
            DisplayObject::LoaderDisplay(_) => "loader_display",
            DisplayObject::MovieClip(_) => "movie_clip",
            DisplayObject::Bitmap(_) => "bitmap",
            DisplayObject::Graphic(_) => "graphic",
            DisplayObject::MorphShape(_) => "morph_shape",
            DisplayObject::Text(_) => "text",
            DisplayObject::EditText(_) => "edit_text",
            DisplayObject::Video(_) => "video",
            DisplayObject::Avm2Button(_) => "simple_button",
            _ => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let child_stage = child
            .object2()
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        let child_node = snapshot_object_root(child_stage.into(), context, graph)?;
        strong_refs.push(child_node);
        let matrix = child.base().matrix();
        let color = child.base().color_transform();
        children.push(serde_json::json!({
            "node_id":child_node.get(),
            "display_kind":display_kind,
            "depth":child.depth(),
            "name":child.name().map(|name| SnapshotString::from_wstr(name.as_wstr()).to_json_value()),
            "visible":child.visible(),
            "matrix":[matrix.a,matrix.b,matrix.c,matrix.d,matrix.tx.get(),matrix.ty.get()],
            "color_transform":[color.r_multiply.get(),color.g_multiply.get(),color.b_multiply.get(),color.a_multiply.get(),color.r_add,color.g_add,color.b_add,color.a_add],
            "display_state":snapshot_display_state(child),
        }));
    }

    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"movie_clip_stage_object",
            "class":class_descriptor,
            "movie_data":movie_data.get(),
            "character_id":character_id,
            "current_frame":movie_clip.current_frame(),
            "tag_stream_position":movie_clip.tag_stream_position(),
            "playing":movie_clip.playing(),
            "display_state":snapshot_display_state(stage_object.display_object()),
            "properties":properties,
            "slots":slots,
            "children":children,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_character_stage_object<'gc>(
    stage_object: StageObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let display = stage_object.display_object();
    let (kind, character_id, builtin_class, is_supported_character) = match display {
        DisplayObject::Bitmap(bitmap) => (
            CharacterStageKind::Bitmap,
            bitmap.id(),
            context.avm2.classes().bitmap,
            true,
        ),
        DisplayObject::Graphic(graphic) => (
            CharacterStageKind::Graphic,
            graphic.id(),
            context.avm2.classes().shape,
            graphic.dynamic_drawing_is_empty(),
        ),
        DisplayObject::MorphShape(morph_shape) => (
            CharacterStageKind::MorphShape,
            morph_shape.id(),
            context.avm2.classes().morphshape,
            true,
        ),
        DisplayObject::Text(text) => (
            CharacterStageKind::Text,
            text.id(),
            context.avm2.classes().textfield,
            true,
        ),
        DisplayObject::EditText(edit_text) => (
            CharacterStageKind::EditText,
            edit_text.id(),
            context.avm2.classes().textfield,
            true,
        ),
        DisplayObject::Video(video) => (
            CharacterStageKind::Video,
            0,
            context.avm2.classes().video,
            video.snapshot_archive_state().is_some(),
        ),
        _ => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
    };
    if (character_id == 0 && kind != CharacterStageKind::Video) || !is_supported_character {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let mut video_net_stream_node = None;
    let (edit_text_state, bitmap_state, edit_text_style_sheet, video_state) = match display {
        DisplayObject::Video(video) => {
            let video_state = video
                .snapshot_archive_state()
                .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
            let width = video_state.width;
            let height = video_state.height;
            if width <= 0
                || height <= 0
                || !crate::bitmap::is_size_valid(
                    display.movie().version(),
                    width as u32,
                    height as u32,
                )
            {
                return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
            }
            let source_kind = match &video_state.source {
                crate::display_object::VideoArchiveSource::Unconnected => "unconnected",
                crate::display_object::VideoArchiveSource::NetStream(stream) => {
                    let Some(crate::streams::NetStreamArchiveRoot::Avm2(stream_object)) =
                        stream.cold_archive_root()
                    else {
                        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
                    };
                    video_net_stream_node = Some(snapshot_object_root(
                        Object::NetStreamObject(stream_object),
                        context,
                        graph,
                    )?);
                    "net_stream"
                }
                crate::display_object::VideoArchiveSource::Swf { .. } => "swf",
            };
            let swf_frame = match &video_state.source {
                crate::display_object::VideoArchiveSource::Swf { decoded_frame } => *decoded_frame,
                _ => None,
            };
            (
                serde_json::Value::Null,
                serde_json::Value::Null,
                None,
                serde_json::json!({
                    "width":width,
                    "height":height,
                    "net_stream_node":video_net_stream_node.map(NodeId::get),
                    "source_kind":source_kind,
                    "swf_frame":swf_frame,
                }),
            )
        }
        display => {
            let character = context
                .library
                .library_for_movie(display.movie())
                .and_then(|library| library.character_by_id(character_id))
                .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
            let (edit_text_state, bitmap_state, edit_text_style_sheet) =
                match (kind, display, character) {
                    (CharacterStageKind::Graphic, _, Character::Graphic(_))
                    | (CharacterStageKind::MorphShape, _, Character::MorphShape(_))
                    | (CharacterStageKind::Text, _, Character::Text(_)) => {
                        (serde_json::Value::Null, serde_json::Value::Null, None)
                    }
                    (
                        CharacterStageKind::Bitmap,
                        DisplayObject::Bitmap(bitmap),
                        Character::Bitmap(bitmap_character),
                    ) if bitmap_snapshot_is_supported(
                        bitmap,
                        &bitmap_character,
                        context.renderer,
                    ) =>
                    {
                        (
                            serde_json::Value::Null,
                            snapshot_bitmap_runtime_state(bitmap),
                            None,
                        )
                    }
                    (
                        CharacterStageKind::EditText,
                        DisplayObject::EditText(edit_text),
                        Character::EditText(_),
                    ) if edit_text_snapshot_is_supported(edit_text) => {
                        let style_sheet = edit_text
                            .style_sheet_avm2()
                            .map(|style_sheet| {
                                snapshot_style_sheet_object(style_sheet, context, graph)
                            })
                            .transpose()?;
                        (
                            snapshot_edit_text_runtime_state(edit_text, style_sheet),
                            serde_json::Value::Null,
                            style_sheet,
                        )
                    }
                    _ => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
                };
            (
                edit_text_state,
                bitmap_state,
                edit_text_style_sheet,
                serde_json::Value::Null,
            )
        }
    };
    let base = stage_object.base();
    let instance_class = base.instance_class();
    if kind == CharacterStageKind::Video {
        let DisplayObject::Video(video) = display else {
            return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
        };
        let Some(video_stage_object) = video.object2() else {
            return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
        };
        if instance_class != builtin_class.inner_class_definition()
            || !Object::ptr_eq(stage_object, video_stage_object)
        {
            return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
        }
    }
    if !instance_class.has_class_in_chain(builtin_class.inner_class_definition())
        || !instance_class.class_object().is_some_and(|class_object| {
            base.proto()
                .is_some_and(|prototype| Object::ptr_eq(prototype, class_object.prototype()))
        })
    {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let movie_data = graph.add_swf_movie_data(
        display
            .movie()
            .snapshot()
            .map_err(|_| PlayerStateGraphError::UnsupportedRuntimeNode)?,
    )?;
    let (id, is_new) = graph.begin_node(stage_object.0, CHARACTER_STAGE_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }

    let mut strong_refs = video_net_stream_node.into_iter().collect::<Vec<_>>();
    let is_builtin_class = instance_class == builtin_class.inner_class_definition();
    let class_descriptor = if is_builtin_class {
        serde_json::json!({"kind":"builtin"})
    } else {
        let class_object = instance_class
            .class_object()
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        let class_index = instance_class
            .abc_class_index()
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        let unit = instance_class
            .translation_unit()
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        let unit_id = context
            .avm2
            .translation_unit_id(context.gc_context, unit)
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        let class_node = snapshot_object_root(class_object.into(), context, graph)?;
        strong_refs.push(class_node);
        serde_json::json!({
            "kind":"abc",
            "unit_id":unit_id,
            "class_index":class_index,
            "node_id":class_node.get(),
        })
    };
    if let Some(style_sheet) = edit_text_style_sheet {
        strong_refs.push(style_sheet);
    }

    let mut properties = Vec::new();
    for (key, property) in ScriptObjectWrapper(stage_object.gc_base()).values().iter() {
        let key = match key {
            DynamicKey::String(name) => {
                let name = SnapshotString::from_wstr(name.as_wstr());
                serde_json::json!({"kind":"string","wide":name.wide,"units":name.units})
            }
            DynamicKey::Uint(value) => serde_json::json!({"kind":"uint","value":value}),
            DynamicKey::Object(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let value = Avm2ValueSnapshot::capture(property.value, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        properties.push(serde_json::json!({
            "key":key,
            "value":value.to_json_value(),
            "enumerable":property.enumerable,
        }));
    }
    let base = ScriptObjectWrapper(stage_object.gc_base());
    let mut slots = Vec::new();
    for slot_id in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(slot_id), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(serde_json::json!({
            "index":slot_id,
            "value":value.to_json_value(),
        }));
    }
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"character_stage_object",
            "display_kind":kind.as_str(),
            "movie_data":movie_data.get(),
            "character_id":character_id,
            "class":class_descriptor,
            "display_state":snapshot_display_state(display),
            "edit_text_state":edit_text_state,
            "bitmap_state":bitmap_state,
            "video_state":video_state,
            "properties":properties,
            "slots":slots,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

pub(crate) fn restore_character_stage_object_runtime_state<'gc>(
    context: &mut UpdateContext<'gc>,
    stage_object: StageObject<'gc>,
    payload: &serde_json::Value,
    graph: &RestoredPlayerGraph<'gc>,
) -> Result<(), PlayerStateRestoreError> {
    if payload["kind"].as_str() != Some("character_stage_object") {
        return Err(PlayerStateRestoreError::InvalidNodeData);
    }
    restore_display_state(stage_object.display_object(), &payload["display_state"])?;
    if payload["display_kind"].as_str() == Some("bitmap") {
        let DisplayObject::Bitmap(bitmap) = stage_object.display_object() else {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        };
        let (smoothing, pixel_snapping) = restore_bitmap_runtime_state(&payload["bitmap_state"])
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        bitmap.set_smoothing(smoothing);
        bitmap.set_pixel_snapping(pixel_snapping);
        return Ok(());
    }
    if payload["display_kind"].as_str() == Some("video") {
        let DisplayObject::Video(video) = stage_object.display_object() else {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        };
        let video_state = video
            .snapshot_archive_state()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if payload["video_state"]["width"].as_i64() != Some(video_state.width as i64)
            || payload["video_state"]["height"].as_i64() != Some(video_state.height as i64)
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let target_source_kind = match video_state.source {
            crate::display_object::VideoArchiveSource::Unconnected => "unconnected",
            crate::display_object::VideoArchiveSource::NetStream(_) => "net_stream",
            crate::display_object::VideoArchiveSource::Swf { .. } => "swf",
        };
        let saved_source_kind = match payload["video_state"].get("source_kind") {
            Some(source_kind) if !source_kind.is_null() => source_kind.as_str(),
            _ => Some(if payload["video_state"]["net_stream_node"].is_null() {
                "unconnected"
            } else {
                "net_stream"
            }),
        };
        if saved_source_kind != Some(target_source_kind)
            && !(saved_source_kind == Some("net_stream") && target_source_kind == "unconnected")
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        if !payload["video_state"]["net_stream_node"].is_null() {
            let node_id = payload["video_state"]["net_stream_node"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let Object::NetStreamObject(net_stream) =
                Avm2ObjectNodeCodec::object_from_graph(graph, node_id)?
            else {
                return Err(PlayerStateRestoreError::NodeTypeMismatch);
            };
            video.attach_netstream(context, net_stream.netstream());
        }
        if !payload["video_state"]["swf_frame"].is_null() {
            let frame = payload["video_state"]["swf_frame"]
                .as_u64()
                .and_then(|frame| u32::try_from(frame).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            video.seek(context, frame);
        }
        return Ok(());
    }
    if payload["display_kind"].as_str() != Some("edit_text") {
        return Err(PlayerStateRestoreError::InvalidNodeData);
    }
    let DisplayObject::EditText(edit_text) = stage_object.display_object() else {
        return Err(PlayerStateRestoreError::InvalidNodeData);
    };
    if let Some(saved_variable) = payload["edit_text_state"].get("variable") {
        let saved_variable = if saved_variable.is_null() {
            None
        } else {
            Some(
                SnapshotString::from_json_value(saved_variable)
                    .and_then(|value| value.to_wstring())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            )
        };
        edit_text.restore_variable_path(
            saved_variable.map(|variable| AvmString::new(context.gc_context, variable)),
            context.gc_context,
        );
    }
    let style_sheet = match payload["edit_text_state"].get("style_sheet") {
        None | Some(serde_json::Value::Null) => None,
        Some(style_sheet) => {
            let id = style_sheet
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let object = Avm2ObjectNodeCodec::object_from_graph(graph, id)?;
            Some(
                object
                    .as_style_sheet()
                    .ok_or(PlayerStateRestoreError::NodeTypeMismatch)?,
            )
        }
    };
    let text = SnapshotString::from_json_value(&payload["edit_text_state"]["text"])
        .and_then(|snapshot| snapshot.to_wstring())
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
    let html_text = SnapshotString::from_json_value(&payload["edit_text_state"]["html_text"])
        .and_then(|snapshot| snapshot.to_wstring())
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
    let bool_field = |key: &str| {
        payload["edit_text_state"][key]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)
    };
    let number_field = |key: &str| {
        payload["edit_text_state"][key]
            .as_f64()
            .filter(|value| value.is_finite())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)
    };
    let parse_color = |key: &str| {
        let values = payload["edit_text_state"][key]
            .as_array()
            .filter(|values| values.len() == 4)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let component = |index: usize| {
            values[index]
                .as_u64()
                .and_then(|value| u8::try_from(value).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)
        };
        Ok::<_, PlayerStateRestoreError>(swf::Color {
            r: component(0)?,
            g: component(1)?,
            b: component(2)?,
            a: component(3)?,
        })
    };
    let restrict = if payload["edit_text_state"]["restrict"].is_null() {
        None
    } else {
        Some(
            SnapshotString::from_json_value(&payload["edit_text_state"]["restrict"])
                .and_then(|snapshot| snapshot.to_wstring())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        )
    };
    let autosize = match payload["edit_text_state"]["autosize"].as_str() {
        Some("none") => crate::display_object::AutoSizeMode::None,
        Some("left") => crate::display_object::AutoSizeMode::Left,
        Some("center") => crate::display_object::AutoSizeMode::Center,
        Some("right") => crate::display_object::AutoSizeMode::Right,
        _ => return Err(PlayerStateRestoreError::InvalidNodeData),
    };
    let scroll = payload["edit_text_state"]["scroll"]
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
    let max_chars = payload["edit_text_state"]["max_chars"]
        .as_i64()
        .and_then(|value| i32::try_from(value).ok())
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
    let selection = if payload["edit_text_state"]["selection"].is_null() {
        None
    } else {
        let selection = &payload["edit_text_state"]["selection"];
        let from = selection["from"]
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let to = selection["to"]
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        Some(crate::display_object::TextSelection::for_range(from, to))
    };
    let format_state = if payload["edit_text_state"]["new_text_format"].is_null()
        && payload["edit_text_state"]["span_formats"].is_null()
    {
        None
    } else {
        let new_text_format = restore_text_format(&payload["edit_text_state"]["new_text_format"])
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let span_formats = payload["edit_text_state"]["span_formats"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?
            .iter()
            .map(|span| {
                let start = span["start"]
                    .as_u64()
                    .and_then(|value| usize::try_from(value).ok())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let end = span["end"]
                    .as_u64()
                    .and_then(|value| usize::try_from(value).ok())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let format = restore_text_format(&span["format"])
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                Ok((start, end, format))
            })
            .collect::<Result<Vec<_>, PlayerStateRestoreError>>()?;
        Some((new_text_format, span_formats))
    };
    let is_html = bool_field("is_html")?;
    if let Some(style_sheet) = style_sheet {
        edit_text.set_style_sheet_avm2(context, Some(style_sheet));
    }
    edit_text.set_is_html(is_html);
    if is_html {
        edit_text.set_html_text(html_text.as_wstr(), context);
    } else {
        edit_text.set_text(text.as_wstr(), context);
    }
    if let Some((new_text_format, span_formats)) = format_state {
        edit_text.set_new_text_format(new_text_format);
        for (start, end, format) in span_formats {
            edit_text.set_text_format(start, end, format, context);
        }
    }
    edit_text.set_editable(bool_field("editable")?);
    edit_text.set_mouse_wheel_enabled(bool_field("mouse_wheel")?);
    edit_text.set_multiline(bool_field("multiline")?, context);
    edit_text.set_password(bool_field("password")?, context);
    edit_text.set_restrict(restrict.as_ref().map(|value| value.as_wstr()));
    edit_text.set_selectable(bool_field("selectable")?);
    edit_text.set_word_wrap(bool_field("word_wrap")?, context);
    edit_text.set_autosize(autosize, context);
    edit_text.set_has_background(bool_field("has_background")?);
    edit_text.set_background_color(parse_color("background")?);
    edit_text.set_has_border(bool_field("has_border")?);
    edit_text.set_border_color(parse_color("border")?);
    edit_text.set_condense_white(bool_field("condense_white")?);
    edit_text.set_always_show_selection(bool_field("always_show_selection")?);
    edit_text.set_is_device_font(context, bool_field("device_font")?);
    edit_text.set_max_chars(max_chars);
    edit_text.set_width(context, number_field("width")?);
    edit_text.set_height(context, number_field("height")?);
    edit_text.restore_checkpoint_scroll_state(scroll, number_field("hscroll")?);
    edit_text.set_selection(selection);
    Ok(())
}

pub(crate) fn restore_simple_button_stage_object_runtime_state<'gc>(
    context: &mut UpdateContext<'gc>,
    stage_object: StageObject<'gc>,
    payload: &serde_json::Value,
    graph: &RestoredPlayerGraph<'gc>,
) -> Result<(), PlayerStateRestoreError> {
    if !validate_simple_button_stage_object_state(payload) {
        return Err(PlayerStateRestoreError::InvalidNodeData);
    }
    let DisplayObject::Avm2Button(button) = stage_object.display_object() else {
        return Err(PlayerStateRestoreError::NodeTypeMismatch);
    };
    restore_display_state(stage_object.display_object(), &payload["display_state"])?;
    for field in ["up", "over", "down", "hit_test"] {
        let Some(child_id) = payload["states"][field]["node_id"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
        else {
            continue;
        };
        let child_stage = Avm2ObjectNodeCodec::object_from_graph(graph, child_id)?
            .as_stage_object()
            .ok_or(PlayerStateRestoreError::NodeTypeMismatch)?;
        let child = child_stage.display_object();
        restore_display_state(child, &payload["states"][field]["display_state"])?;
        child.set_visible(
            context,
            payload["states"][field]["visible"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        let name = if payload["states"][field]["name"].is_null() {
            None
        } else {
            Some(
                SnapshotString::from_json_value(&payload["states"][field]["name"])
                    .and_then(|value| value.to_wstring())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            )
        };
        if let Some(name) = name {
            child.set_name(context.gc_context, AvmString::new(context.gc_context, name));
        }
        match child {
            DisplayObject::LoaderDisplay(loader) => {
                loader.restore_avm2_object(context.gc_context, child_stage);
            }
            DisplayObject::MovieClip(movie_clip) => movie_clip.set_object2(context, child_stage),
            DisplayObject::Bitmap(bitmap) => bitmap.set_object2(context, child_stage),
            DisplayObject::Graphic(graphic) => graphic.set_object2(context, child_stage),
            DisplayObject::MorphShape(morph_shape) => morph_shape.set_object2(context, child_stage),
            DisplayObject::Text(text) => text.set_object2(context, child_stage),
            DisplayObject::EditText(edit_text) => edit_text.set_object2(context, child_stage),
            DisplayObject::Video(video) => {
                video.restore_avm2_stage_object(child_stage, context.gc_context)
            }
            DisplayObject::TextLine(text_line) => text_line.set_object2(context, child_stage),
            DisplayObject::Avm2Button(_) => {}
            _ => return Err(PlayerStateRestoreError::UnsupportedRuntimeNode),
        }
    }
    button.restore_state_child_parents(context);
    Ok(())
}

pub(crate) fn restore_text_line_stage_object_runtime_state<'gc>(
    context: &mut UpdateContext<'gc>,
    stage_object: StageObject<'gc>,
    payload: &serde_json::Value,
) -> Result<(), PlayerStateRestoreError> {
    if !validate_text_line_stage_object_state(payload) {
        return Err(PlayerStateRestoreError::InvalidNodeData);
    }
    let DisplayObject::TextLine(text_line) = stage_object.display_object() else {
        return Err(PlayerStateRestoreError::NodeTypeMismatch);
    };
    let text = SnapshotString::from_json_value(&payload["fallback_text"])
        .and_then(|value| value.to_wstring())
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
    let format = restore_text_format(&payload["fallback_format"])
        .filter(text_format_is_finite)
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
    text_line.fallback().set_new_text_format(format);
    text_line.fallback().set_text(text.as_wstr(), context);
    if let Some(span_formats) = payload["fallback_span_formats"].as_array() {
        for span in span_formats {
            let start = span["start"]
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let end = span["end"]
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let format = restore_text_format(&span["format"])
                .filter(text_format_is_finite)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            text_line
                .fallback()
                .set_text_format(start, end, format, context);
        }
    } else if !payload["fallback_span_formats"].is_null() {
        return Err(PlayerStateRestoreError::InvalidNodeData);
    }
    text_line.fallback().set_width(
        context,
        payload["fallback_width"]
            .as_f64()
            .filter(|width| width.is_finite() && *width >= 0.0)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
    );
    text_line.fallback().set_height(
        context,
        payload["fallback_height"]
            .as_f64()
            .filter(|height| height.is_finite() && *height >= 0.0)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
    );
    Ok(())
}

struct LoaderStageObjectNodeCodec<'gc> {
    class: ClassObject<'gc>,
    movies: Vec<SwfMovie<'gc>>,
}

fn loader_info_content_type(value: ContentType) -> &'static str {
    match value {
        ContentType::Swf => "swf",
        ContentType::Jpeg => "jpeg",
        ContentType::JpegXr => "jpeg_xr",
        ContentType::Png => "png",
        ContentType::Gif => "gif",
        ContentType::Unknown => "unknown",
    }
}

fn restore_loader_info_content_type(
    value: &serde_json::Value,
) -> Result<ContentType, PlayerStateRestoreError> {
    match value.as_str() {
        Some("swf") => Ok(ContentType::Swf),
        Some("jpeg") => Ok(ContentType::Jpeg),
        Some("jpeg_xr") => Ok(ContentType::JpegXr),
        Some("png") => Ok(ContentType::Png),
        Some("gif") => Ok(ContentType::Gif),
        Some("unknown") => Ok(ContentType::Unknown),
        _ => Err(PlayerStateRestoreError::InvalidNodeData),
    }
}

/// Validate the frame state captured for a LoaderDisplay's MovieClip content.
/// Older LoaderStageObject archives omit this optional payload.
pub(crate) fn validate_loader_content_root_payload(
    payload: &serde_json::Value,
) -> Result<(), PlayerStateRestoreError> {
    let state = &payload["content_root_state"];
    if state.is_null() {
        return Ok(());
    }
    let frame = state["current_frame"]
        .as_u64()
        .and_then(|frame| u16::try_from(frame).ok());
    let child_count = state["child_count"].as_u64();
    let child_records = state["children"].as_array();
    if state["kind"].as_str() != Some("movie_clip")
        || frame.is_none()
        || state["playing"].as_bool().is_none()
        || (!state["tag_stream_position"].is_null()
            && state["tag_stream_position"].as_u64().is_none())
        || (!state["child_count"].is_null() && state["child_count"].as_u64().is_none())
        || (!state["children"].is_null() && child_records.is_none())
        || payload["has_load_bytes_content"].as_bool() == Some(false)
    {
        return Err(PlayerStateRestoreError::InvalidNodeData);
    }
    if let Some(child_count) = child_count {
        if let Some(children) = child_records {
            if children.len() != child_count as usize {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
        } else if child_count != 0 {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
    }
    if let Some(children) = child_records {
        validate_display_child_records(children)?;
    }
    Ok(())
}

pub(crate) fn validate_display_child_records(
    children: &[serde_json::Value],
) -> Result<(), PlayerStateRestoreError> {
    let mut depths = HashSet::with_capacity(children.len());
    for child in children {
        let node_id = child["node_id"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32);
        let matrix = child["matrix"].as_array();
        let color = child["color_transform"].as_array();
        let depth = child["depth"]
            .as_i64()
            .and_then(|depth| i32::try_from(depth).ok());
        if node_id.is_none()
            || !matches!(
                child["display_kind"].as_str().or(Some("loader_display")),
                Some(
                    "loader_display"
                        | "movie_clip"
                        | "bitmap"
                        | "graphic"
                        | "morph_shape"
                        | "text"
                        | "edit_text"
                        | "video"
                        | "simple_button"
                )
            )
            || depth.is_none_or(|depth| !depths.insert(depth))
            || child["visible"].as_bool().is_none()
            || (!child["name"].is_null()
                && SnapshotString::from_json_value(&child["name"]).is_none())
            || matrix.is_none_or(|matrix| {
                matrix.len() != 6
                    || matrix[..4]
                        .iter()
                        .any(|value| value.as_f64().is_none_or(|value| !value.is_finite()))
                    || matrix[4..].iter().any(|value| {
                        value
                            .as_i64()
                            .is_none_or(|value| i32::try_from(value).is_err())
                    })
            })
            || color.is_none_or(|color| {
                color.len() != 8
                    || color.iter().any(|value| {
                        value
                            .as_i64()
                            .is_none_or(|value| i16::try_from(value).is_err())
                    })
            })
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
    }
    Ok(())
}

fn validate_loader_stage_display_path(
    payload: &serde_json::Value,
) -> Result<(), PlayerStateRestoreError> {
    if !payload["display_path"].is_null()
        && crate::player_state::DisplayObjectPathSnapshot::from_json_value(&payload["display_path"])
            .is_none()
    {
        return Err(PlayerStateRestoreError::InvalidNodeData);
    }
    Ok(())
}

fn loader_content_child_node_ids(
    payload: &serde_json::Value,
) -> Result<Vec<NodeId>, PlayerStateRestoreError> {
    let Some(children) = payload["content_root_state"]["children"].as_array() else {
        return Ok(Vec::new());
    };
    children
        .iter()
        .map(|child| {
            child["node_id"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)
        })
        .collect()
}

fn snapshot_loader_stage_object<'gc>(
    loader: StageObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let loader_class = context.avm2.classes().loader;
    if loader.base().instance_class() != loader_class.inner_class_definition()
        || !loader.base().values().is_empty()
        || !loader
            .base()
            .proto()
            .is_some_and(|proto| Object::ptr_eq(proto, loader_class.prototype()))
    {
        eprintln!(
            "Loader StageObject rejected class/values/prototype: class={} values={}",
            loader.base().instance_class() == loader_class.inner_class_definition(),
            loader.base().values().len()
        );
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let loader_display = match loader.display_object() {
        DisplayObject::LoaderDisplay(loader_display) => loader_display,
        _ => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
    };
    let loader_info = loader
        .get_slot(crate::avm2::globals::slots::flash_display_loader::_CONTENT_LOADER_INFO)
        .as_object()
        .and_then(Object::as_loader_info_object)
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    if !loader_info
        .loader()
        .is_some_and(|owner| Gc::ptr_eq(owner.0, loader.0))
    {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let children = loader_display.iter_render_list().collect::<Vec<_>>();
    let content_root = match loader_info.loader_stream() {
        LoaderStream::NotYetLoaded(_, root, _) => root,
        LoaderStream::Swf(_, root) => Some(root),
    };
    let has_load_bytes_content = match children.as_slice() {
        [] => false,
        [child] if content_root.is_some_and(|root| DisplayObject::ptr_eq(*child, root)) => true,
        _ => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
    };
    let content_root = has_load_bytes_content
        .then(|| content_root.and_then(DisplayObject::as_movie_clip))
        .flatten();

    let (id, is_new) = graph.begin_node(loader.0, LOADER_STAGE_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }
    let loader_info_id = snapshot_object_root(loader_info.into(), context, graph)?;
    let movie_data = graph.add_swf_movie_data(
        loader_display
            .movie()
            .snapshot()
            .map_err(|_| PlayerStateGraphError::UnsupportedRuntimeNode)?,
    )?;
    #[cfg(feature = "serde")]
    let display_path: Option<crate::player_state::DisplayObjectPathSnapshot> = Some(
        crate::loader::snapshot_display_object_path(DisplayObject::LoaderDisplay(loader_display)),
    );
    #[cfg(not(feature = "serde"))]
    let display_path: Option<crate::player_state::DisplayObjectPathSnapshot> = None;
    let mut strong_refs = vec![loader_info_id];
    let content_root_state = if let Some(root) = content_root {
        let mut child_records = Vec::new();
        for child in root.iter_render_list() {
            let display_kind = match child {
                DisplayObject::LoaderDisplay(_) => "loader_display",
                DisplayObject::MovieClip(_) => "movie_clip",
                DisplayObject::Bitmap(_) => "bitmap",
                DisplayObject::Video(_) => "video",
                DisplayObject::Avm2Button(_) => "simple_button",
                _ => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
            };
            let child_stage_object = child
                .object2()
                .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
            let child_node = snapshot_object_root(child_stage_object.into(), context, graph)?;
            strong_refs.push(child_node);
            let matrix = child.base().matrix();
            let color = child.base().color_transform();
            child_records.push(serde_json::json!({
                "node_id":child_node.get(),
                "display_kind":display_kind,
                "depth":child.depth(),
                "name":child.name().map(|name| SnapshotString::from_wstr(name.as_wstr()).to_json_value()),
                "visible":child.visible(),
                "matrix":[matrix.a, matrix.b, matrix.c, matrix.d, matrix.tx.get(), matrix.ty.get()],
                "color_transform":[
                    color.r_multiply.get(), color.g_multiply.get(),
                    color.b_multiply.get(), color.a_multiply.get(),
                    color.r_add, color.g_add, color.b_add, color.a_add,
                ],
                "display_state":snapshot_display_state(child),
            }));
        }
        Some(serde_json::json!({
            "kind":"movie_clip",
            "current_frame":root.current_frame(),
            "playing":root.playing(),
            "tag_stream_position":root.tag_stream_position(),
            "child_count":root.iter_render_list().count(),
            "children":child_records,
        }))
    } else {
        None
    };
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"loader_stage_object",
            "display_state":snapshot_display_state(DisplayObject::LoaderDisplay(loader_display)),
            "movie_data":movie_data.get(),
            "loader_info":loader_info_id.get(),
            "display_path":display_path.map(|path| path.to_json_value()),
            "has_load_bytes_content":has_load_bytes_content,
            "content_root_state":content_root_state,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_loader_info<'gc>(
    info: LoaderInfoObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let owner_loader_handle = context
        .load_manager
        .handle_for_loader_info(info)
        .or_else(|| info.owner_loader_handle());
    if info.loader().is_some() && owner_loader_handle.is_none() {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let (movie, root, is_stage, stream_kind) = match info.loader_stream() {
        LoaderStream::NotYetLoaded(movie, root, is_stage) => {
            (movie, root, is_stage, "not_yet_loaded")
        }
        LoaderStream::Swf(movie, root) => (movie, Some(root), false, "swf"),
    };
    #[cfg(feature = "serde")]
    let target_display_path: Option<crate::player_state::DisplayObjectPathSnapshot> =
        root.map(crate::loader::snapshot_display_object_path);
    #[cfg(not(feature = "serde"))]
    let target_display_path: Option<crate::player_state::DisplayObjectPathSnapshot> = {
        if root.is_some() {
            return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
        }
        None
    };
    #[cfg(feature = "serde")]
    let target_display_path_json = serde_json::to_value(&target_display_path)
        .map_err(|_| PlayerStateGraphError::UnsupportedRuntimeNode)?;
    #[cfg(not(feature = "serde"))]
    let target_display_path_json = serde_json::Value::Null;
    let (id, is_new) = graph.begin_node(info.0, LOADER_INFO_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }
    let movie_data = graph.add_swf_movie_data(
        movie
            .snapshot()
            .map_err(|_| PlayerStateGraphError::UnsupportedRuntimeNode)?,
    )?;
    let base = info.gc_base();
    let loader_node = if let Some(loader) = info.loader() {
        Some(snapshot_object_root(loader.into(), context, graph)?)
    } else {
        None
    };
    let mut strong_refs = loader_node.into_iter().collect::<Vec<_>>();
    let mut properties = Vec::new();
    for (key, property) in ScriptObjectWrapper(base).values().iter() {
        let key = match key {
            DynamicKey::String(name) => {
                let name = SnapshotString::from_wstr(name.as_wstr());
                serde_json::json!({"kind":"string", "wide":name.wide, "units":name.units})
            }
            DynamicKey::Uint(value) => serde_json::json!({"kind":"uint", "value":value}),
            DynamicKey::Object(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let value = Avm2ValueSnapshot::capture(property.value, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        properties.push(serde_json::json!({
            "key":key,
            "value":value.to_json_value(),
            "enumerable":property.enumerable,
        }));
    }
    let default_prototype = context.avm2.classes().loaderinfo.prototype();
    let prototype = info.base().proto();
    let base_prototype_is_default =
        prototype.is_some_and(|prototype| Object::ptr_eq(prototype, default_prototype));
    let base_prototype = if base_prototype_is_default {
        None
    } else if let Some(prototype) = prototype {
        let child = snapshot_object_root(prototype, context, graph)?;
        strong_refs.push(child);
        Some(child)
    } else {
        None
    };
    let shared_events = snapshot_object_root(info.shared_events(), context, graph)?;
    strong_refs.push(shared_events);
    let uncaught_error_events = snapshot_object_root(info.uncaught_error_events(), context, graph)?;
    strong_refs.push(uncaught_error_events);
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"loader_info",
            "movie_data":movie_data.get(),
            "is_stage":is_stage,
            "owner_loader_handle":owner_loader_handle,
            "stream_kind":stream_kind,
            "has_display_root":target_display_path.is_some(),
            "target_display_path":target_display_path_json,
            "has_loader":loader_node.is_some(),
            "loader_node":loader_node.map(NodeId::get),
            "init_event_fired":info.init_event_fired(),
            "complete_event_fired":info.complete_event_fired(),
            "content_type":loader_info_content_type(info.content_type_for_snapshot()),
            "expose_content":info.expose_content(),
            "errored":info.errored(),
            "properties":properties,
            "base_prototype_is_default":base_prototype_is_default,
            "base_prototype":base_prototype.map(NodeId::get),
            "shared_events":shared_events.get(),
            "uncaught_error_events":uncaught_error_events.get(),
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

impl<'gc> PlayerStateNodeCodec<'gc> for LoaderStageObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        LOADER_STAGE_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        validate_loader_content_root_payload(payload)?;
        if payload["kind"].as_str() != Some("loader_stage_object")
            || payload["loader_info"].as_u64().is_none()
            || (!payload["has_load_bytes_content"].is_null()
                && payload["has_load_bytes_content"].as_bool().is_none())
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let movie_id = payload["movie_data"]
            .as_u64()
            .and_then(|id| usize::try_from(id).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let movie = *self
            .movies
            .get(movie_id)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let display = LoaderDisplay::snapshot_shell(mc, movie);
        let loader = StageObject::for_display_object(mc, display.into(), self.class);
        display.restore_avm2_object(mc, loader);
        Ok(Gc::erase(loader.0))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        validate_loader_content_root_payload(&record.payload)?;
        validate_loader_stage_display_path(&record.payload)?;
        if !record.weak_refs.is_empty()
            || record.payload["kind"].as_str() != Some("loader_stage_object")
            || (!record.payload["has_load_bytes_content"].is_null()
                && record.payload["has_load_bytes_content"].as_bool().is_none())
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let loader_info_id = record.payload["loader_info"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let child_node_ids = loader_content_child_node_ids(&record.payload)?;
        let mut expected_refs = vec![loader_info_id];
        expected_refs.extend(child_node_ids.iter().copied());
        if record.strong_refs != expected_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let movie_id = record.payload["movie_data"]
            .as_u64()
            .and_then(|id| usize::try_from(id).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if self.movies.get(movie_id).is_none() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        // SAFETY: the Loader StageObject tag is allocated by this codec's shell allocator.
        let loader = unsafe { StageObject(Gc::cast(shell)) };
        if loader.base().instance_class() != self.class.inner_class_definition() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let display = match loader.display_object() {
            DisplayObject::LoaderDisplay(display) => display,
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        };
        let loader_info = Avm2ObjectNodeCodec::object_from_graph(graph, loader_info_id)?
            .as_loader_info_object()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if let Some(children) = record.payload["content_root_state"]["children"].as_array() {
            for child_record in children {
                let child_id = child_record["node_id"]
                    .as_u64()
                    .and_then(|id| u32::try_from(id).ok())
                    .and_then(NodeId::from_u32)
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let child = Avm2ObjectNodeCodec::object_from_graph(graph, child_id)?
                    .as_stage_object()
                    .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
                let kind_matches = match child_record["display_kind"]
                    .as_str()
                    .or(Some("loader_display"))
                {
                    Some("loader_display") => {
                        matches!(child.display_object(), DisplayObject::LoaderDisplay(_))
                    }
                    Some("movie_clip") => {
                        matches!(child.display_object(), DisplayObject::MovieClip(_))
                    }
                    Some("bitmap") => {
                        matches!(child.display_object(), DisplayObject::Bitmap(_))
                    }
                    Some("simple_button") => {
                        matches!(child.display_object(), DisplayObject::Avm2Button(_))
                    }
                    _ => false,
                };
                if !kind_matches {
                    return Err(PlayerStateRestoreError::UnsupportedRuntimeNode);
                }
                restore_display_state(child.display_object(), &child_record["display_state"])?;
            }
        } else if !child_node_ids.is_empty() {
            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode);
        }
        loader.set_slot_no_coerce(
            crate::avm2::globals::slots::flash_display_loader::_CONTENT_LOADER_INFO,
            loader_info.into(),
            mc,
        );
        restore_display_state(
            DisplayObject::LoaderDisplay(display),
            &record.payload["display_state"],
        )?;
        display.restore_avm2_object(mc, loader);
        Ok(())
    }
}

impl<'gc> PlayerStateNodeCodec<'gc> for MovieClipStageObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        MOVIE_CLIP_STAGE_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["kind"].as_str() != Some("movie_clip_stage_object") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let movie_id = payload["movie_data"]
            .as_u64()
            .and_then(|id| usize::try_from(id).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let movie = *self
            .movies
            .get(movie_id)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let class = match payload["class"]["kind"].as_str() {
            None | Some("builtin") if self.schema_version < 14 => self.class,
            Some("builtin") => self.class,
            Some("abc") => *self
                .classes
                .get(&class_key_from_json(&payload["class"])?)
                .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?,
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        };
        let character_id = payload["character_id"]
            .as_u64()
            .and_then(|id| u16::try_from(id).ok())
            .unwrap_or(0);
        let display = if character_id == 0 {
            MovieClip::new(movie, mc)
        } else {
            self.character_movie_clips
                .get(&(movie_id, character_id))
                .copied()
                .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?
                .instantiate(mc)
        };
        if class != self.class {
            display.set_avm2_class(mc, Some(class));
        }
        let stage_object = StageObject::for_display_object(mc, display.into(), class);
        Ok(Gc::erase(stage_object.0))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !record.weak_refs.is_empty()
            || record.payload["kind"].as_str() != Some("movie_clip_stage_object")
            || record.payload["playing"].as_bool().is_none()
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        // SAFETY: this codec allocates StageObject shells for MovieClip children.
        let stage_object = unsafe { StageObject(Gc::cast(shell)) };
        if !matches!(stage_object.display_object(), DisplayObject::MovieClip(_)) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let DisplayObject::MovieClip(movie_clip) = stage_object.display_object() else {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        };
        let mut expected_refs = Vec::new();
        let base_class = if self.schema_version >= 14 {
            match record.payload["class"]["kind"].as_str() {
                Some("builtin") => self.class,
                Some("abc") => {
                    let key = class_key_from_json(&record.payload["class"])?;
                    let node_id = record.payload["class"]["node_id"]
                        .as_u64()
                        .and_then(|id| u32::try_from(id).ok())
                        .and_then(NodeId::from_u32)
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                    expected_refs.push(node_id);
                    let class_object = Avm2ObjectNodeCodec::object_from_graph(graph, node_id)?
                        .as_class_object()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                    if self.classes.get(&key) != Some(&class_object) {
                        return Err(PlayerStateRestoreError::InvalidNodeData);
                    }
                    class_object
                }
                _ => return Err(PlayerStateRestoreError::InvalidNodeData),
            }
        } else {
            self.class
        };
        if stage_object.base().instance_class() != base_class.inner_class_definition() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        restore_display_state(
            stage_object.display_object(),
            &record.payload["display_state"],
        )?;
        movie_clip.restore_playing_state(
            record.payload["playing"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        let current_frame = record.payload["current_frame"]
            .as_u64()
            .and_then(|frame| u16::try_from(frame).ok())
            .unwrap_or(0);
        let tag_stream_position = record.payload["tag_stream_position"].as_u64().unwrap_or(0);
        movie_clip.set_current_frame(current_frame);
        movie_clip.set_tag_stream_position(tag_stream_position);
        let base = stage_object.gc_base();
        restore_script_properties(
            mc,
            base,
            &record.payload["properties"],
            graph,
            &mut expected_refs,
        )?;
        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let object = ScriptObjectWrapper(base);
        if slots.len() != object.vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        for (slot_id, slot) in slots.iter().enumerate() {
            if slot["index"].as_u64() != Some(slot_id as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            object.set_slot(
                slot_id,
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?,
                mc,
            );
        }
        let children = record.payload["children"].as_array();
        if self.schema_version >= 14 && children.is_none() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let children = children.map_or(&[][..], Vec::as_slice);
        if children
            .iter()
            .any(|child| child["display_kind"].as_str().is_none())
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        validate_display_child_records(children)?;
        for child in children {
            let child_id = child["node_id"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let child_stage = Avm2ObjectNodeCodec::object_from_graph(graph, child_id)?
                .as_stage_object()
                .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
            let kind_matches = match child["display_kind"].as_str().or(Some("loader_display")) {
                Some("loader_display") => {
                    matches!(
                        child_stage.display_object(),
                        DisplayObject::LoaderDisplay(_)
                    )
                }
                Some("movie_clip") => {
                    matches!(child_stage.display_object(), DisplayObject::MovieClip(_))
                }
                Some("bitmap") => {
                    matches!(child_stage.display_object(), DisplayObject::Bitmap(_))
                }
                Some("graphic") => {
                    matches!(child_stage.display_object(), DisplayObject::Graphic(_))
                }
                Some("morph_shape") => {
                    matches!(child_stage.display_object(), DisplayObject::MorphShape(_))
                }
                Some("text") => {
                    matches!(child_stage.display_object(), DisplayObject::Text(_))
                }
                Some("edit_text") => {
                    matches!(child_stage.display_object(), DisplayObject::EditText(_))
                }
                Some("video") => {
                    matches!(child_stage.display_object(), DisplayObject::Video(_))
                }
                Some("simple_button") => {
                    matches!(child_stage.display_object(), DisplayObject::Avm2Button(_))
                }
                _ => false,
            };
            if !kind_matches {
                return Err(PlayerStateRestoreError::UnsupportedRuntimeNode);
            }
            restore_display_state(child_stage.display_object(), &child["display_state"])?;
            expected_refs.push(child_id);
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

impl<'gc> PlayerStateNodeCodec<'gc> for CharacterStageObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        CHARACTER_STAGE_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["kind"].as_str() != Some("character_stage_object") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let kind = CharacterStageKind::from_str(
            payload["display_kind"]
                .as_str()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        )
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if (kind == CharacterStageKind::EditText
            && !validate_edit_text_runtime_state(&payload["edit_text_state"]))
            || (kind != CharacterStageKind::EditText && !payload["edit_text_state"].is_null())
            || (kind == CharacterStageKind::Bitmap
                && !validate_bitmap_runtime_state(&payload["bitmap_state"]))
            || (kind != CharacterStageKind::Bitmap && !payload["bitmap_state"].is_null())
            || (kind == CharacterStageKind::Video
                && !validate_video_runtime_state(&payload["video_state"]))
            || (kind != CharacterStageKind::Video && !payload["video_state"].is_null())
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let movie_id = payload["movie_data"]
            .as_u64()
            .and_then(|id| usize::try_from(id).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let character_id = payload["character_id"]
            .as_u64()
            .and_then(|id| u16::try_from(id).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if (kind == CharacterStageKind::Video && character_id != 0)
            || (kind != CharacterStageKind::Video && character_id == 0)
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let builtin_class = match kind {
            CharacterStageKind::Bitmap => self.bitmap_class,
            CharacterStageKind::Graphic => self.shape_class,
            CharacterStageKind::MorphShape => self.morph_shape_class,
            CharacterStageKind::Text | CharacterStageKind::EditText => self.textfield_class,
            CharacterStageKind::Video => self.video_class,
        };
        if kind == CharacterStageKind::Video && payload["class"]["kind"].as_str() != Some("builtin")
        {
            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode);
        }
        let class = match payload["class"]["kind"].as_str() {
            Some("builtin") => builtin_class,
            Some("abc") => *self
                .classes
                .get(&class_key_from_json(&payload["class"])?)
                .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?,
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        };
        let movie = *self
            .movies
            .get(movie_id)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let display = if kind == CharacterStageKind::Video {
            let width = payload["video_state"]["width"]
                .as_i64()
                .and_then(|width| i32::try_from(width).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let height = payload["video_state"]["height"]
                .as_i64()
                .and_then(|height| i32::try_from(height).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            if !crate::bitmap::is_size_valid(movie.version(), width as u32, height as u32) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            DisplayObject::Video(Video::new(mc, movie, width, height, None))
        } else {
            let template = *self
                .characters
                .get(&(movie_id, character_id, kind))
                .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
            match template {
                CharacterStageTemplate::Bitmap(bitmap_character) => {
                    let decoded = bitmap_character
                        .compressed()
                        .decode()
                        .map_err(|_| PlayerStateRestoreError::UnsupportedRuntimeNode)?;
                    let bitmap = Bitmap::new(mc, character_id, decoded, movie);
                    bitmap.set_avm2_bitmapdata_class(mc, bitmap_character.avm2_class());
                    DisplayObject::Bitmap(bitmap)
                }
                CharacterStageTemplate::Display(DisplayObject::Graphic(graphic)) => {
                    graphic.instantiate(mc).into()
                }
                CharacterStageTemplate::Display(DisplayObject::MorphShape(morph_shape)) => {
                    morph_shape.instantiate(mc).into()
                }
                CharacterStageTemplate::Display(DisplayObject::Text(text)) => {
                    text.instantiate(mc).into()
                }
                CharacterStageTemplate::Display(DisplayObject::EditText(edit_text)) => {
                    edit_text.instantiate(mc).into()
                }
                _ => return Err(PlayerStateRestoreError::InvalidNodeData),
            }
        };
        if let DisplayObject::Graphic(graphic) = display {
            if class != self.shape_class {
                graphic.set_avm2_class(mc, class);
            }
        }
        let stage_object = StageObject::for_display_object(mc, display, class);
        if let DisplayObject::Video(video) = display {
            video.restore_avm2_stage_object(stage_object, mc);
        }
        Ok(Gc::erase(stage_object.0))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !record.weak_refs.is_empty()
            || record.payload["kind"].as_str() != Some("character_stage_object")
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let kind = CharacterStageKind::from_str(
            record.payload["display_kind"]
                .as_str()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        )
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        // SAFETY: this codec allocates StageObject shells for static character nodes.
        let stage_object = unsafe { StageObject(Gc::cast(shell)) };
        let display_matches = matches!(
            (kind, stage_object.display_object()),
            (CharacterStageKind::Bitmap, DisplayObject::Bitmap(_))
                | (CharacterStageKind::Graphic, DisplayObject::Graphic(_))
                | (CharacterStageKind::MorphShape, DisplayObject::MorphShape(_))
                | (CharacterStageKind::Text, DisplayObject::Text(_))
                | (CharacterStageKind::EditText, DisplayObject::EditText(_))
                | (CharacterStageKind::Video, DisplayObject::Video(_))
        );
        if !display_matches {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let builtin_class = match kind {
            CharacterStageKind::Bitmap => self.bitmap_class,
            CharacterStageKind::Graphic => self.shape_class,
            CharacterStageKind::MorphShape => self.morph_shape_class,
            CharacterStageKind::Text | CharacterStageKind::EditText => self.textfield_class,
            CharacterStageKind::Video => self.video_class,
        };
        let mut expected_refs = Vec::new();
        if kind == CharacterStageKind::Video
            && !record.payload["video_state"]["net_stream_node"].is_null()
        {
            let node_id = record.payload["video_state"]["net_stream_node"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            if !matches!(
                Avm2ObjectNodeCodec::object_from_graph(graph, node_id)?,
                Object::NetStreamObject(_)
            ) {
                return Err(PlayerStateRestoreError::NodeTypeMismatch);
            }
            expected_refs.push(node_id);
        }
        let class = match record.payload["class"]["kind"].as_str() {
            Some("builtin") => builtin_class,
            Some("abc") => {
                let key = class_key_from_json(&record.payload["class"])?;
                let node_id = record.payload["class"]["node_id"]
                    .as_u64()
                    .and_then(|id| u32::try_from(id).ok())
                    .and_then(NodeId::from_u32)
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                expected_refs.push(node_id);
                let class_object = Avm2ObjectNodeCodec::object_from_graph(graph, node_id)?
                    .as_class_object()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                if self.classes.get(&key) != Some(&class_object) {
                    return Err(PlayerStateRestoreError::InvalidNodeData);
                }
                class_object
            }
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        };
        if kind == CharacterStageKind::EditText
            && let Some(style_sheet) = record.payload["edit_text_state"].get("style_sheet")
            && !style_sheet.is_null()
        {
            let style_sheet_id = style_sheet
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            if Avm2ObjectNodeCodec::object_from_graph(graph, style_sheet_id)?
                .as_style_sheet()
                .is_none()
            {
                return Err(PlayerStateRestoreError::NodeTypeMismatch);
            }
            expected_refs.push(style_sheet_id);
        }
        if stage_object.base().instance_class() != class.inner_class_definition() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let base = stage_object.gc_base();
        restore_script_properties(
            mc,
            base,
            &record.payload["properties"],
            graph,
            &mut expected_refs,
        )?;
        let slots = record
            .payload
            .get("slots")
            .and_then(serde_json::Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let object = ScriptObjectWrapper(base);
        if slots.len() != object.vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        for (slot_id, slot) in slots.iter().enumerate() {
            if slot["index"].as_u64() != Some(slot_id as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            object.set_slot(
                slot_id,
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?,
                mc,
            );
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

impl<'gc> PlayerStateNodeCodec<'gc> for SimpleButtonStageObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        SIMPLE_BUTTON_STAGE_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if !validate_simple_button_stage_object_state(payload) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let movie_id = payload["movie_data"]
            .as_u64()
            .and_then(|id| usize::try_from(id).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let character_id = payload["character_id"]
            .as_u64()
            .and_then(|id| u16::try_from(id).ok())
            .filter(|id| *id != 0)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let movie = *self
            .movies
            .get(movie_id)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let class = match payload["class"]["kind"].as_str() {
            Some("builtin") => self.class,
            Some("abc") => *self
                .classes
                .get(&class_key_from_json(&payload["class"])?)
                .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?,
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        };
        let button = self
            .buttons
            .get(&(movie_id, character_id))
            .copied()
            .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?
            .instantiate(mc);
        let stage_object = StageObject::for_display_object(mc, button.into(), class);
        button.restore_player_state(
            mc,
            stage_object,
            button_state_from_payload(&payload["state"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            button_tracking_from_payload(&payload["tracking"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            payload["enabled"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            payload["use_hand_cursor"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            payload["skip_current_frame"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            payload["weird_framescript_order"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            [None; 4],
        );
        if button.movie() != movie || button.id() != character_id {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(stage_object.0))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !validate_simple_button_stage_object_edges(
            &record.payload,
            &record.strong_refs,
            &record.weak_refs,
        ) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        // SAFETY: this codec allocates StageObject shells for supported SimpleButton subclasses.
        let stage_object = unsafe { StageObject(Gc::cast(shell)) };
        let class = match record.payload["class"]["kind"].as_str() {
            Some("builtin") => self.class,
            Some("abc") => *self
                .classes
                .get(&class_key_from_json(&record.payload["class"])?)
                .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?,
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        };
        if stage_object.base().instance_class() != class.inner_class_definition() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let DisplayObject::Avm2Button(button) = stage_object.display_object() else {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        };
        let mut expected_refs = Vec::new();
        if record.payload["class"]["kind"] == "abc" {
            expected_refs.push(
                record.payload["class"]["node_id"]
                    .as_u64()
                    .and_then(|id| u32::try_from(id).ok())
                    .and_then(NodeId::from_u32)
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            );
        }
        let mut children = [None; 4];
        for (index, field) in ["up", "over", "down", "hit_test"].into_iter().enumerate() {
            let Some(child_id) = record.payload["states"][field]["node_id"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
            else {
                continue;
            };
            let child_stage = Avm2ObjectNodeCodec::object_from_graph(graph, child_id)?
                .as_stage_object()
                .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
            let child_record = &record.payload["states"][field];
            let child_display = child_stage.display_object();
            let display_kind_matches = match child_record["display_kind"].as_str() {
                Some("loader_display") => matches!(child_display, DisplayObject::LoaderDisplay(_)),
                Some("movie_clip") => matches!(child_display, DisplayObject::MovieClip(_)),
                Some("bitmap") => matches!(child_display, DisplayObject::Bitmap(_)),
                Some("graphic") => matches!(child_display, DisplayObject::Graphic(_)),
                Some("morph_shape") => matches!(child_display, DisplayObject::MorphShape(_)),
                Some("text") => matches!(child_display, DisplayObject::Text(_)),
                Some("edit_text") => matches!(child_display, DisplayObject::EditText(_)),
                Some("video") => matches!(child_display, DisplayObject::Video(_)),
                Some("simple_button") => matches!(child_display, DisplayObject::Avm2Button(_)),
                _ => false,
            };
            if !display_kind_matches {
                return Err(PlayerStateRestoreError::NodeTypeMismatch);
            }
            let matrix = child_record["matrix"]
                .as_array()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let translation = |index: usize| {
                matrix[index]
                    .as_i64()
                    .and_then(|value| i32::try_from(value).ok())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)
            };
            child_display.set_depth(
                child_record["depth"]
                    .as_i64()
                    .and_then(|value| i32::try_from(value).ok())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                    .into(),
            );
            child_display.set_matrix(ruffle_render::matrix::Matrix {
                a: matrix[0]
                    .as_f64()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)? as f32,
                b: matrix[1]
                    .as_f64()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)? as f32,
                c: matrix[2]
                    .as_f64()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)? as f32,
                d: matrix[3]
                    .as_f64()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)? as f32,
                tx: swf::Twips::new(translation(4)?),
                ty: swf::Twips::new(translation(5)?),
            });
            let color = child_record["color_transform"]
                .as_array()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let color_value = |index: usize| {
                color[index]
                    .as_i64()
                    .and_then(|value| i16::try_from(value).ok())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)
            };
            child_display.set_color_transform(swf::ColorTransform {
                r_multiply: swf::Fixed8::from_bits(color_value(0)?),
                g_multiply: swf::Fixed8::from_bits(color_value(1)?),
                b_multiply: swf::Fixed8::from_bits(color_value(2)?),
                a_multiply: swf::Fixed8::from_bits(color_value(3)?),
                r_add: color_value(4)?,
                g_add: color_value(5)?,
                b_add: color_value(6)?,
                a_add: color_value(7)?,
            });
            expected_refs.push(child_id);
            children[index] = Some(child_display);
        }
        if record.payload["character_id"].as_u64() != Some(button.id() as u64) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let base = stage_object.gc_base();
        restore_script_properties(
            mc,
            base,
            &record.payload["properties"],
            graph,
            &mut expected_refs,
        )?;
        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let object = ScriptObjectWrapper(base);
        if slots.len() != object.vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        for (slot_id, slot) in slots.iter().enumerate() {
            if slot["index"].as_u64() != Some(slot_id as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            object.set_slot(
                slot_id,
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?,
                mc,
            );
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        button.restore_player_state(
            mc,
            stage_object,
            button_state_from_payload(&record.payload["state"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            button_tracking_from_payload(&record.payload["tracking"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            record.payload["enabled"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            record.payload["use_hand_cursor"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            record.payload["skip_current_frame"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            record.payload["weird_framescript_order"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            children,
        );
        Ok(())
    }
}

fn validate_loader_info_display_path(
    payload: &serde_json::Value,
    has_display_root: bool,
) -> Result<(), PlayerStateRestoreError> {
    #[cfg(feature = "serde")]
    {
        let display_path = serde_json::from_value::<
            Option<crate::player_state::DisplayObjectPathSnapshot>,
        >(payload["target_display_path"].clone())
        .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
        if has_display_root != display_path.is_some() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
    }
    #[cfg(not(feature = "serde"))]
    if has_display_root || !payload["target_display_path"].is_null() {
        return Err(PlayerStateRestoreError::UnsupportedRuntimeNode);
    }
    Ok(())
}

impl<'gc> PlayerStateNodeCodec<'gc> for LoaderInfoNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        LOADER_INFO_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        let has_loader = payload["has_loader"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let has_display_root = payload["has_display_root"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let stream_kind = payload["stream_kind"]
            .as_str()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        validate_loader_info_display_path(payload, has_display_root)?;
        if payload["kind"].as_str() != Some("loader_info")
            || !matches!(stream_kind, "not_yet_loaded" | "swf")
            || (has_loader && payload["loader_node"].as_u64().is_none())
            || (stream_kind == "swf" && !has_display_root)
        {
            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode);
        }
        let movie_id = payload["movie_data"]
            .as_u64()
            .and_then(|id| usize::try_from(id).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let movie = *self
            .movies
            .get(movie_id)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let owner_loader_handle = serde_json::from_value(payload["owner_loader_handle"].clone())
            .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
        Ok(Gc::erase(
            LoaderInfoObject::snapshot_shell(mc, self.class, movie, owner_loader_handle).0,
        ))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        let has_loader = record.payload["has_loader"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let has_display_root = record.payload["has_display_root"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let stream_kind = record.payload["stream_kind"]
            .as_str()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        validate_loader_info_display_path(&record.payload, has_display_root)?;
        if !record.weak_refs.is_empty()
            || record.payload["kind"].as_str() != Some("loader_info")
            || !matches!(stream_kind, "not_yet_loaded" | "swf")
            || (has_loader && record.payload["loader_node"].as_u64().is_none())
            || (stream_kind == "swf" && !has_display_root)
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let movie_id = record.payload["movie_data"]
            .as_u64()
            .and_then(|id| usize::try_from(id).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let movie = *self
            .movies
            .get(movie_id)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let owner_loader_handle =
            serde_json::from_value(record.payload["owner_loader_handle"].clone())
                .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
        let is_stage = record.payload["is_stage"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        // SAFETY: the LoaderInfo tag is allocated by this codec's shell allocator.
        let info = unsafe { LoaderInfoObject::from_snapshot_shell(shell) };
        let mut expected_refs = Vec::new();
        let owner_loader = if has_loader {
            let id = record.payload["loader_node"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            expected_refs.push(id);
            Some(
                Avm2ObjectNodeCodec::object_from_graph(graph, id)?
                    .as_stage_object()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            )
        } else {
            if !record.payload["loader_node"].is_null() {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            None
        };
        restore_script_properties(
            mc,
            info.gc_base(),
            &record.payload["properties"],
            graph,
            &mut expected_refs,
        )?;
        let base_prototype_is_default = record.payload["base_prototype_is_default"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let base_prototype = if record.payload["base_prototype"].is_null() {
            None
        } else {
            let id = record.payload["base_prototype"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            expected_refs.push(id);
            Some(Avm2ObjectNodeCodec::object_from_graph(graph, id)?)
        };
        let shared_events_id = record.payload["shared_events"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        expected_refs.push(shared_events_id);
        let shared_events = Avm2ObjectNodeCodec::object_from_graph(graph, shared_events_id)?;
        let uncaught_error_events_id = record.payload["uncaught_error_events"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        expected_refs.push(uncaught_error_events_id);
        let uncaught_error_events =
            Avm2ObjectNodeCodec::object_from_graph(graph, uncaught_error_events_id)?;
        if base_prototype_is_default {
            if base_prototype.is_some()
                || !info
                    .base()
                    .proto()
                    .is_some_and(|prototype| Object::ptr_eq(prototype, self.class.prototype()))
            {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
        } else {
            info.base().set_proto_option(mc, base_prototype);
        }
        let init_event_fired = record.payload["init_event_fired"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let complete_event_fired = record.payload["complete_event_fired"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let content_type = restore_loader_info_content_type(&record.payload["content_type"])?;
        let stream = match stream_kind {
            "not_yet_loaded" => LoaderStream::NotYetLoaded(movie, None, is_stage),
            "swf" => {
                if is_stage {
                    return Err(PlayerStateRestoreError::InvalidNodeData);
                }
                #[cfg(feature = "serde")]
                {
                    let path = serde_json::from_value::<
                        crate::player_state::DisplayObjectPathSnapshot,
                    >(record.payload["target_display_path"].clone())
                    .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
                    // A completed LoadBytes root may not be attached until the
                    // Player adapter restores its LoaderDisplay child. Keep the
                    // movie and defer stream binding instead of resolving the
                    // path against the still-empty cold display tree.
                    match crate::loader::resolve_display_object_path(&path, self.stage, None) {
                        Some(root) => LoaderStream::Swf(movie, root),
                        None => LoaderStream::NotYetLoaded(movie, None, is_stage),
                    }
                }
                #[cfg(not(feature = "serde"))]
                {
                    return Err(PlayerStateRestoreError::UnsupportedRuntimeNode);
                }
            }
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        };
        let expose_content = record.payload["expose_content"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let errored = record.payload["errored"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        info.restore_snapshot_state(
            mc,
            stream,
            owner_loader,
            shared_events,
            uncaught_error_events,
            init_event_fired,
            complete_event_fired,
            content_type,
            expose_content,
            errored,
            owner_loader_handle,
        );
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

pub(crate) fn restore_object_root<'gc>(
    graph: &RestoredPlayerGraph<'gc>,
    id: NodeId,
) -> Result<Object<'gc>, PlayerStateRestoreError> {
    Avm2ObjectNodeCodec::object_from_graph(graph, id)
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct MethodSnapshotKey {
    unit_id: u32,
    method_index: u32,
    is_function: bool,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct ClassSnapshotKey {
    unit_id: u32,
    class_index: u32,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct ScriptSnapshotKey {
    unit_id: u32,
    script_index: u32,
}

/// Two-pass codec for FunctionObjects. The executable is filled only after all
/// graph shells are allocated, so constructor/prototype and closure cycles work.
struct Avm2FunctionObjectNodeCodec<'gc> {
    function_class: ClassObject<'gc>,
    methods: HashMap<MethodSnapshotKey, Method<'gc>>,
    superclasses: HashMap<u32, ClassObject<'gc>>,
    domains: HashMap<u32, Domain<'gc>>,
}

fn restore_script_properties<'gc>(
    mc: &Mutation<'gc>,
    base: Gc<'gc, ScriptObjectData<'gc>>,
    encoded_properties: &serde_json::Value,
    graph: &RestoredPlayerGraph<'gc>,
    expected_refs: &mut Vec<NodeId>,
) -> Result<(), PlayerStateRestoreError> {
    let encoded_properties = encoded_properties
        .as_array()
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
    let wrapper = ScriptObjectWrapper(base);
    let mut values = wrapper.values_mut(mc);
    for property in encoded_properties {
        let key = match property["key"]["kind"].as_str() {
            Some("string") => {
                let name = SnapshotString {
                    wide: property["key"]["wide"]
                        .as_bool()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                    units: property["key"]["units"]
                        .as_array()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                        .iter()
                        .map(|unit| {
                            unit.as_u64()
                                .and_then(|unit| u16::try_from(unit).ok())
                                .ok_or(PlayerStateRestoreError::InvalidNodeData)
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                };
                DynamicKey::String(AvmString::new(
                    mc,
                    name.to_wstring()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                ))
            }
            Some("uint") => DynamicKey::Uint(
                property["key"]["value"]
                    .as_u64()
                    .and_then(|value| u32::try_from(value).ok())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            ),
            Some("object") => {
                let id = property["key"]["node"]
                    .as_u64()
                    .and_then(|id| u32::try_from(id).ok())
                    .and_then(NodeId::from_u32)
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                expected_refs.push(id);
                DynamicKey::Object(Avm2ObjectNodeCodec::object_from_graph(graph, id)?)
            }
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        };
        let value = Avm2ValueSnapshot::from_json_value(&property["value"])?;
        if let Avm2ValueSnapshot::Object(id) = value {
            expected_refs.push(id);
        }
        let restored = value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?;
        let enumerable = property["enumerable"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        values.insert(key, restored);
        values.set_enumerable(&key, enumerable);
    }
    Ok(())
}

struct Stage3DObjectNodeCodec<'gc> {
    stage3ds: Vec<Stage3DObject<'gc>>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for Stage3DObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        STAGE3D_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        _mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["kind"].as_str() != Some("stage3d") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let stage3d_index = payload["stage3d_index"]
            .as_u64()
            .and_then(|index| usize::try_from(index).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let stage3d = self
            .stage3ds
            .get(stage3d_index)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        Ok(Gc::erase(stage3d.0))
    }

    fn restore_edges(
        &self,
        _mc: &Mutation<'gc>,
        _shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        _graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if record.payload["kind"].as_str() != Some("stage3d")
            || record.payload["stage3d_index"]
                .as_u64()
                .and_then(|index| usize::try_from(index).ok())
                .is_none_or(|index| index >= self.stage3ds.len())
            || !record.strong_refs.is_empty()
            || !record.weak_refs.is_empty()
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

struct Context3DObjectNodeCodec<'gc> {
    class: ClassObject<'gc>,
    stage3ds: Vec<Stage3DObject<'gc>>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for Context3DObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        CONTEXT3D_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["kind"].as_str() != Some("context3d") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let stage3d_index = payload["stage3d_index"]
            .as_u64()
            .and_then(|index| usize::try_from(index).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let stage3d = *self
            .stage3ds
            .get(stage3d_index)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let profile = payload["profile"]
            .as_u64()
            .and_then(|profile| u8::try_from(profile).ok())
            .and_then(Stage3DObject::context3d_profile_from_id)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        Ok(Gc::erase(
            Context3DObject::new_for_restore(mc, self.class, stage3d, profile).0,
        ))
    }

    fn restore_edges(
        &self,
        _mc: &Mutation<'gc>,
        _shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        _graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if record.payload["kind"].as_str() != Some("context3d")
            || record.payload["stage3d_index"]
                .as_u64()
                .and_then(|index| usize::try_from(index).ok())
                .is_none_or(|index| index >= self.stage3ds.len())
            || record.payload["profile"]
                .as_u64()
                .and_then(|profile| u8::try_from(profile).ok())
                .and_then(Stage3DObject::context3d_profile_from_id)
                .is_none()
            || !record.strong_refs.is_empty()
            || !record.weak_refs.is_empty()
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

struct TextureObjectNodeCodec<'gc> {
    texture_class: ClassObject<'gc>,
    rectangle_texture_class: ClassObject<'gc>,
    cube_texture_class: ClassObject<'gc>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for TextureObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        TEXTURE3D_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        let descriptor = TextureObjectDescriptor {
            width: payload["descriptor"]["width"]
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            height: payload["descriptor"]["height"]
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            format: payload["descriptor"]["format"]
                .as_u64()
                .and_then(|value| u8::try_from(value).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            is_cube: payload["descriptor"]["is_cube"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            optimize_for_render_to_texture: payload["descriptor"]["optimize_for_render_to_texture"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            streaming_levels: payload["descriptor"]["streaming_levels"]
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        };
        if payload["kind"].as_str() != Some("texture3d")
            || descriptor.width == 0
            || descriptor.height == 0
            || descriptor.parsed_format().is_none()
            || descriptor.is_cube != (payload["texture_kind"] == "cube")
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let class = match payload["texture_kind"].as_str() {
            Some("texture") if !descriptor.is_cube => self.texture_class,
            Some("rectangle") if !descriptor.is_cube => self.rectangle_texture_class,
            Some("cube") if descriptor.is_cube && descriptor.width == descriptor.height => {
                self.cube_texture_class
            }
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        };
        Ok(Gc::erase(
            TextureObject::new_for_restore(mc, class, descriptor).0,
        ))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if record.payload["kind"].as_str() != Some("texture3d") || !record.weak_refs.is_empty() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let context3d_node = record.payload["context3d_node"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if record.strong_refs.first() != Some(&context3d_node) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let Object::Context3DObject(context3d) =
            Avm2ObjectNodeCodec::object_from_graph(graph, context3d_node)?
        else {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        };
        // SAFETY: this codec allocates TextureObjectData for this tag.
        let texture = TextureObject(unsafe { Gc::cast(shell) });
        texture.attach_context3d(context3d, mc);
        let wrapper = ScriptObjectWrapper(texture.gc_base());
        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if slots.len() != wrapper.vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let mut expected_refs = vec![context3d_node];
        for (index, slot) in slots.iter().enumerate() {
            if slot["index"].as_u64() != Some(index as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            wrapper.set_slot(
                index,
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?,
                mc,
            );
        }
        if record.strong_refs != expected_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let descriptor = texture.descriptor();
        let encoded_uploads = match record.payload.get("uploads") {
            None | Some(serde_json::Value::Null) => &[][..],
            Some(value) => value
                .as_array()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        };
        let uploads = encoded_uploads
            .iter()
            .map(|upload| {
                let side = upload["side"]
                    .as_u64()
                    .and_then(|value| u32::try_from(value).ok())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let width = upload["width"]
                    .as_u64()
                    .and_then(|value| u32::try_from(value).ok())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let height = upload["height"]
                    .as_u64()
                    .and_then(|value| u32::try_from(value).ok())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let data = upload["data"]
                    .as_array()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                    .iter()
                    .map(|byte| {
                        byte.as_u64()
                            .and_then(|value| u8::try_from(value).ok())
                            .ok_or(PlayerStateRestoreError::InvalidNodeData)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                if width == 0
                    || height == 0
                    || width > descriptor.width
                    || height > descriptor.height
                    || (descriptor.is_cube && side >= 6)
                    || (!descriptor.is_cube && side != 0)
                {
                    return Err(PlayerStateRestoreError::InvalidNodeData);
                }
                Ok(TextureUpload {
                    side,
                    width,
                    height,
                    data,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        texture.restore_upload_history(uploads);
        Ok(())
    }
}

struct Avm2DateObjectNodeCodec<'gc> {
    date_class: ClassObject<'gc>,
    schema_version: u16,
}

impl<'gc> PlayerStateNodeCodec<'gc> for Avm2DateObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        DATE_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["kind"].as_str() != Some("date_object") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(
            DateObject::new_for_snapshot(mc, self.date_class).0,
        ))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !record.weak_refs.is_empty() || record.payload["kind"].as_str() != Some("date_object") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let date = DateObject::from_snapshot_shell(shell);
        if date.base().instance_class() != self.date_class.inner_class_definition() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let timestamp = if self.schema_version >= 78 {
            f64::from_bits(
                record.payload["timestamp_bits"]
                    .as_u64()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            )
        } else if record.payload["timestamp_ms"].is_null() {
            f64::NAN
        } else {
            let millis = record.payload["timestamp_ms"]
                .as_i64()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            millis as f64
        };
        date.set_date(crate::avm2::date::Date::from_millis_unclipped(timestamp));

        let mut expected_refs = Vec::new();
        restore_script_properties(
            mc,
            date.gc_base(),
            &record.payload["properties"],
            graph,
            &mut expected_refs,
        )?;
        let base_prototype_is_default = record.payload["base_prototype_is_default"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let base_prototype = if record.payload["base_prototype"].is_null() {
            None
        } else {
            let id = record.payload["base_prototype"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            expected_refs.push(id);
            Some(Avm2ObjectNodeCodec::object_from_graph(graph, id)?)
        };
        if base_prototype_is_default {
            if base_prototype.is_some()
                || !date
                    .base()
                    .proto()
                    .is_some_and(|prototype| Object::ptr_eq(prototype, self.date_class.prototype()))
            {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
        } else {
            date.base().set_proto_option(mc, base_prototype);
        }

        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if slots.len() != date.base().vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        for (index, slot) in slots.iter().enumerate() {
            if slot["index"].as_u64() != Some(index as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            let value =
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?;
            date.base().set_slot(index, value, mc);
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

struct Avm2RegExpObjectNodeCodec<'gc> {
    regexp_class: ClassObject<'gc>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for Avm2RegExpObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        REGEXP_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["kind"].as_str() != Some("regexp_object") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(
            RegExpObject::new_for_snapshot(mc, self.regexp_class).0,
        ))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !record.weak_refs.is_empty() || record.payload["kind"].as_str() != Some("regexp_object")
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let regexp = RegExpObject::from_snapshot_shell(shell);
        if regexp.base().instance_class() != self.regexp_class.inner_class_definition() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let source = SnapshotString {
            wide: record.payload["source"]["wide"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            units: record.payload["source"]["units"]
                .as_array()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                .iter()
                .map(|unit| {
                    unit.as_u64()
                        .and_then(|unit| u16::try_from(unit).ok())
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)
                })
                .collect::<Result<Vec<_>, _>>()?,
        };
        let flags = record.payload["flags"]
            .as_u64()
            .and_then(|flags| u8::try_from(flags).ok())
            .and_then(crate::avm2::object::RegExpFlags::from_bits)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let last_index = record.payload["last_index"]
            .as_u64()
            .and_then(|index| usize::try_from(index).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        {
            let mut state = regexp.regexp_mut(mc);
            state.set_source(AvmString::new(
                mc,
                source
                    .to_wstring()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            ));
            state.set_flags(flags);
            state.set_last_index(last_index);
        }

        let mut expected_refs = Vec::new();
        restore_script_properties(
            mc,
            regexp.gc_base(),
            &record.payload["properties"],
            graph,
            &mut expected_refs,
        )?;
        let base_prototype_is_default = record.payload["base_prototype_is_default"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let base_prototype = if record.payload["base_prototype"].is_null() {
            None
        } else {
            let id = record.payload["base_prototype"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            expected_refs.push(id);
            Some(Avm2ObjectNodeCodec::object_from_graph(graph, id)?)
        };
        if base_prototype_is_default {
            if base_prototype.is_some()
                || !regexp.base().proto().is_some_and(|prototype| {
                    Object::ptr_eq(prototype, self.regexp_class.prototype())
                })
            {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
        } else {
            regexp.base().set_proto_option(mc, base_prototype);
        }

        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if slots.len() != regexp.base().vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        for (index, slot) in slots.iter().enumerate() {
            if slot["index"].as_u64() != Some(index as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            let value =
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?;
            regexp.base().set_slot(index, value, mc);
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

struct Avm2DictionaryObjectNodeCodec<'gc> {
    dictionary_class: ClassObject<'gc>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for Avm2DictionaryObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        DICTIONARY_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["kind"].as_str() != Some("dictionary_object")
            || payload["weak_keys"].as_bool() != Some(false)
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(
            DictionaryObject::new_for_snapshot(mc, self.dictionary_class).0,
        ))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !record.weak_refs.is_empty()
            || record.payload["kind"].as_str() != Some("dictionary_object")
            || record.payload["weak_keys"].as_bool() != Some(false)
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let dictionary = DictionaryObject::from_snapshot_shell(shell);
        if dictionary.base().instance_class() != self.dictionary_class.inner_class_definition() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let mut expected_refs = Vec::new();
        restore_script_properties(
            mc,
            dictionary.gc_base(),
            &record.payload["properties"],
            graph,
            &mut expected_refs,
        )?;
        let base_prototype_is_default = record.payload["base_prototype_is_default"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let base_prototype = if record.payload["base_prototype"].is_null() {
            None
        } else {
            let id = record.payload["base_prototype"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            expected_refs.push(id);
            Some(Avm2ObjectNodeCodec::object_from_graph(graph, id)?)
        };
        if base_prototype_is_default {
            if base_prototype.is_some()
                || !dictionary.base().proto().is_some_and(|prototype| {
                    Object::ptr_eq(prototype, self.dictionary_class.prototype())
                })
            {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
        } else {
            dictionary.base().set_proto_option(mc, base_prototype);
        }

        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if slots.len() != dictionary.base().vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        for (index, slot) in slots.iter().enumerate() {
            if slot["index"].as_u64() != Some(index as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            let value =
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?;
            dictionary.base().set_slot(index, value, mc);
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

struct Avm2ByteArrayObjectNodeCodec<'gc> {
    bytearray_class: ClassObject<'gc>,
    default_encoding: ObjectEncoding,
}

impl<'gc> PlayerStateNodeCodec<'gc> for Avm2ByteArrayObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        BYTEARRAY_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["kind"].as_str() != Some("bytearray_object") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(
            ByteArrayObject::new_for_snapshot(mc, self.bytearray_class, self.default_encoding).0,
        ))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !record.weak_refs.is_empty()
            || record.payload["kind"].as_str() != Some("bytearray_object")
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let bytearray = ByteArrayObject::from_snapshot_shell(shell);
        if bytearray.base().instance_class() != self.bytearray_class.inner_class_definition() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let bytes = record.payload["bytes"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?
            .iter()
            .map(|byte| {
                byte.as_u64()
                    .and_then(|byte| u8::try_from(byte).ok())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let position = record.payload["position"]
            .as_u64()
            .and_then(|position| usize::try_from(position).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let endian = match record.payload["endian"].as_str() {
            Some("big") => Endian::Big,
            Some("little") => Endian::Little,
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        };
        let object_encoding = match record.payload["object_encoding"].as_u64() {
            Some(0) => ObjectEncoding::Amf0,
            Some(3) => ObjectEncoding::Amf3,
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        };
        {
            let mut storage = bytearray.storage_mut();
            let mut bytes = bytes;
            storage.swap_storage_with(&mut bytes);
            storage.set_position(position);
            storage.set_endian(endian);
            storage.set_object_encoding(object_encoding);
        }

        let mut expected_refs = Vec::new();
        restore_script_properties(
            mc,
            bytearray.gc_base(),
            &record.payload["properties"],
            graph,
            &mut expected_refs,
        )?;
        let base_prototype_is_default = record.payload["base_prototype_is_default"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let base_prototype = if record.payload["base_prototype"].is_null() {
            None
        } else {
            let id = record.payload["base_prototype"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            expected_refs.push(id);
            Some(Avm2ObjectNodeCodec::object_from_graph(graph, id)?)
        };
        if base_prototype_is_default {
            if base_prototype.is_some()
                || !bytearray.base().proto().is_some_and(|prototype| {
                    Object::ptr_eq(prototype, self.bytearray_class.prototype())
                })
            {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
        } else {
            bytearray.base().set_proto_option(mc, base_prototype);
        }

        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if slots.len() != bytearray.base().vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        for (index, slot) in slots.iter().enumerate() {
            if slot["index"].as_u64() != Some(index as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            let value =
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?;
            bytearray.base().set_slot(index, value, mc);
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

struct Avm2NamespaceObjectNodeCodec<'gc> {
    namespace_class: ClassObject<'gc>,
    namespaces_by_payload: HashMap<String, (Namespace<'gc>, Option<AvmString<'gc>>)>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for Avm2NamespaceObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        NAMESPACE_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["kind"].as_str() != Some("namespace_object") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let payload_key = payload.to_string();
        let (namespace, prefix) = self
            .namespaces_by_payload
            .get(&payload_key)
            .copied()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        Ok(Gc::erase(
            NamespaceObject::new_for_snapshot(mc, self.namespace_class, namespace, prefix).0,
        ))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !record.weak_refs.is_empty()
            || record.payload["kind"].as_str() != Some("namespace_object")
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let namespace_object = NamespaceObject::from_snapshot_shell(shell);
        if namespace_object.base().instance_class() != self.namespace_class.inner_class_definition()
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let mut expected_refs = Vec::new();
        restore_script_properties(
            mc,
            namespace_object.gc_base(),
            &record.payload["properties"],
            graph,
            &mut expected_refs,
        )?;
        let base_prototype_is_default = record.payload["base_prototype_is_default"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let base_prototype = if record.payload["base_prototype"].is_null() {
            None
        } else {
            let id = record.payload["base_prototype"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            expected_refs.push(id);
            Some(Avm2ObjectNodeCodec::object_from_graph(graph, id)?)
        };
        if base_prototype_is_default {
            if base_prototype.is_some()
                || !namespace_object.base().proto().is_some_and(|prototype| {
                    Object::ptr_eq(prototype, self.namespace_class.prototype())
                })
            {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
        } else {
            namespace_object.base().set_proto_option(mc, base_prototype);
        }
        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if slots.len() != namespace_object.base().vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        for (index, slot) in slots.iter().enumerate() {
            if slot["index"].as_u64() != Some(index as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            let value =
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?;
            namespace_object.base().set_slot(index, value, mc);
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

struct Avm2VectorObjectNodeCodec<'gc> {
    vectors_by_payload: HashMap<String, (ClassObject<'gc>, Option<Class<'gc>>)>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for Avm2VectorObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        VECTOR_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["kind"].as_str() != Some("vector_object") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let payload_key = payload.to_string();
        let (class, value_type) = self
            .vectors_by_payload
            .get(&payload_key)
            .copied()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        Ok(Gc::erase(
            VectorObject::new_for_snapshot(mc, class, value_type).0,
        ))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !record.weak_refs.is_empty() || record.payload["kind"].as_str() != Some("vector_object")
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let vector = VectorObject::from_snapshot_shell(shell);
        let (class, value_type) = self
            .vectors_by_payload
            .get(&record.payload.to_string())
            .copied()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if vector.base().instance_class() != class.inner_class_definition() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let fixed = record.payload["fixed"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let mut expected_refs = Vec::new();
        let mut values = Vec::new();
        for value in record.payload["values"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?
        {
            let value = Avm2ValueSnapshot::from_json_value(value)?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            values.push(value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?);
        }

        restore_script_properties(
            mc,
            vector.gc_base(),
            &record.payload["properties"],
            graph,
            &mut expected_refs,
        )?;
        let base_prototype_is_default = record.payload["base_prototype_is_default"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let base_prototype = if record.payload["base_prototype"].is_null() {
            None
        } else {
            let id = record.payload["base_prototype"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            expected_refs.push(id);
            Some(Avm2ObjectNodeCodec::object_from_graph(graph, id)?)
        };
        let default_prototype = Some(class.prototype());
        if base_prototype_is_default {
            if base_prototype.is_some()
                || !vector
                    .base()
                    .proto()
                    .zip(default_prototype)
                    .is_some_and(|(source, default)| Object::ptr_eq(source, default))
            {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
        } else {
            vector.base().set_proto_option(mc, base_prototype);
        }
        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if slots.len() != vector.base().vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        for (index, slot) in slots.iter().enumerate() {
            if slot["index"].as_u64() != Some(index as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            let value =
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?;
            vector.base().set_slot(index, value, mc);
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        *vector.storage_mut(mc) = VectorStorage::from_values(values, fixed, value_type);
        Ok(())
    }
}

struct StyleSheetObjectNodeCodec<'gc> {
    class: ClassObject<'gc>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for StyleSheetObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        STYLE_SHEET_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if !validate_style_sheet_object_state(payload) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(
            StyleSheetObject::snapshot_shell(mc, self.class).0,
        ))
    }

    fn restore_edges(
        &self,
        _mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        _graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !record.weak_refs.is_empty() || !validate_style_sheet_object_state(&record.payload) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let style_sheet = unsafe { StyleSheetObject::from_snapshot_shell(shell) };
        let base = ScriptObjectWrapper(style_sheet.gc_base());
        if base.instance_class() != self.class.inner_class_definition()
            || !base
                .proto()
                .is_some_and(|prototype| Object::ptr_eq(prototype, self.class.prototype()))
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let rules = record.payload["rules"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?
            .iter()
            .map(|rule| {
                let selector = SnapshotString::from_json_value(&rule["selector"])
                    .and_then(|value| value.to_wstring())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let format = restore_text_format(&rule["format"])
                    .filter(text_format_is_finite)
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                Ok((selector, format))
            })
            .collect::<Result<Vec<_>, PlayerStateRestoreError>>()?;
        style_sheet.style_sheet().clear();
        for (selector, format) in rules {
            style_sheet.set_style(selector, format);
        }
        let base = ScriptObjectWrapper(style_sheet.gc_base());
        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if slots.len() != base.vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let mut expected_refs = Vec::new();
        for (index, slot) in slots.iter().enumerate() {
            if slot["index"].as_u64() != Some(index as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            base.set_slot(
                index,
                value.restore(_mc, |id| Avm2ObjectNodeCodec::object_from_graph(_graph, id))?,
                _mc,
            );
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

struct TextLineStageObjectNodeCodec<'gc> {
    class: ClassObject<'gc>,
    movies: Vec<SwfMovie<'gc>>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for TextLineStageObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        TEXT_LINE_STAGE_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if !validate_text_line_stage_object_state(payload) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let movie_id = payload["movie_data"]
            .as_u64()
            .and_then(|id| usize::try_from(id).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let movie = *self
            .movies
            .get(movie_id)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let fallback = EditText::snapshot_fte_shell(mc, movie);
        let text_line = TextLine::snapshot_shell(mc, movie, fallback);
        let stage_object = StageObject::for_display_object(mc, text_line.into(), self.class);
        text_line.restore_avm2_object(mc, stage_object);
        Ok(Gc::erase(stage_object.0))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !validate_text_line_stage_object_edges(
            &record.payload,
            &record.strong_refs,
            &record.weak_refs,
        ) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        // SAFETY: the codec's shell allocator creates a TextLine StageObject.
        let stage_object = unsafe { StageObject(Gc::cast(shell)) };
        if stage_object.base().instance_class() != self.class.inner_class_definition() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let DisplayObject::TextLine(text_line) = stage_object.display_object() else {
            return Err(PlayerStateRestoreError::NodeTypeMismatch);
        };
        let base = ScriptObjectWrapper(stage_object.gc_base());
        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if slots.len() != base.vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let mut expected_refs = ["text_block", "previous_line", "next_line"]
            .iter()
            .filter_map(|key| {
                record.payload[*key]
                    .as_u64()
                    .and_then(|id| u32::try_from(id).ok())
                    .and_then(NodeId::from_u32)
            })
            .collect::<Vec<_>>();
        for (index, slot) in slots.iter().enumerate() {
            if slot["index"].as_u64() != Some(index as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            base.set_slot(
                index,
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?,
                mc,
            );
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let restore_optional_object = |key: &str| {
            record.payload[key]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .map(|id| Avm2ObjectNodeCodec::object_from_graph(graph, id))
                .transpose()
        };
        let text_block = restore_optional_object("text_block")?
            .map(|object| {
                object
                    .as_text_block_object()
                    .ok_or(PlayerStateRestoreError::NodeTypeMismatch)
            })
            .transpose()?;
        let previous_line = restore_optional_object("previous_line")?
            .map(|object| {
                object
                    .as_stage_object()
                    .and_then(|stage| stage.display_object().as_text_line())
                    .ok_or(PlayerStateRestoreError::NodeTypeMismatch)
            })
            .transpose()?;
        let next_line = restore_optional_object("next_line")?
            .map(|object| {
                object
                    .as_stage_object()
                    .and_then(|stage| stage.display_object().as_text_line())
                    .ok_or(PlayerStateRestoreError::NodeTypeMismatch)
            })
            .transpose()?;
        let validity = match record.payload["validity"]["kind"].as_str() {
            Some("valid") => TextLineValidity::Valid,
            Some("invalid") => TextLineValidity::Invalid,
            Some("static") => TextLineValidity::Static,
            Some("possibly_invalid") => TextLineValidity::PossiblyInvalid,
            Some("user_invalid") => TextLineValidity::UserInvalid(
                snapshot_string_from_json(&record.payload["validity"]["value"])
                    .and_then(|value| value.to_wstring())
                    .map(|value| AvmString::new(mc, value))
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            ),
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        };
        text_line.set_text_block(text_block, mc);
        text_line.set_previous_line(previous_line, mc);
        text_line.set_next_line(next_line, mc);
        text_line.set_validity(validity, mc);
        text_line.set_hide_block_from_script(
            record.payload["hide_block_from_script"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        text_line.set_specified_width(
            record.payload["specified_width"]
                .as_f64()
                .filter(|width| width.is_finite() && *width >= 0.0)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        let read_u32 = |key: &str| {
            record.payload[key]
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)
        };
        text_line.set_raw_text_length(read_u32("raw_text_length")?);
        text_line.set_begin_index(read_u32("begin_index")?);
        text_line.set_end_index(read_u32("end_index")?);
        text_line.set_line_index(read_u32("line_index")?);
        Ok(())
    }
}

struct TextBlockObjectNodeCodec<'gc> {
    class: ClassObject<'gc>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for TextBlockObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        TEXT_BLOCK_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if !validate_text_block_object_state(payload) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(TextBlockObject::snapshot_shell(mc, self.class).0))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !validate_text_block_object_edges(
            &record.payload,
            &record.strong_refs,
            &record.weak_refs,
        ) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        // SAFETY: the codec's shell allocator creates a TextBlockObject.
        let block = unsafe { TextBlockObject(Gc::cast(shell)) };
        if block.instance_class() != self.class.inner_class_definition() {
            return Err(PlayerStateRestoreError::NodeTypeMismatch);
        }
        let content = record.payload["content"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
            .map(|id| Avm2ObjectNodeCodec::object_from_graph(graph, id))
            .transpose()?
            .map(|object| {
                object
                    .as_content_element_object()
                    .ok_or(PlayerStateRestoreError::NodeTypeMismatch)
            })
            .transpose()?;
        let first_line = record.payload["first_line"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
            .map(|id| Avm2ObjectNodeCodec::object_from_graph(graph, id))
            .transpose()?
            .map(|object| {
                let stage = object
                    .as_stage_object()
                    .ok_or(PlayerStateRestoreError::NodeTypeMismatch)?;
                stage
                    .display_object()
                    .as_text_line()
                    .ok_or(PlayerStateRestoreError::NodeTypeMismatch)
            })
            .transpose()?;
        let baseline_font_description = record.payload["baseline_font_description"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
            .map(|id| Avm2ObjectNodeCodec::object_from_graph(graph, id))
            .transpose()?
            .map(|object| {
                object
                    .as_font_description_object()
                    .ok_or(PlayerStateRestoreError::NodeTypeMismatch)
            })
            .transpose()?;
        let tab_stops = record.payload["tab_stops"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
            .map(|id| Avm2ObjectNodeCodec::object_from_graph(graph, id))
            .transpose()?
            .map(|object| {
                object
                    .as_vector_object()
                    .ok_or(PlayerStateRestoreError::NodeTypeMismatch)
            })
            .transpose()?;
        let text_justifier = record.payload["text_justifier"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
            .map(|id| Avm2ObjectNodeCodec::object_from_graph(graph, id))
            .transpose()?;
        block.set_apply_non_linear_font_scaling(
            record.payload["apply_non_linear_font_scaling"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        block.set_baseline_font_size(
            record.payload["baseline_font_size"]
                .as_f64()
                .filter(|value| value.is_finite())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        block.set_baseline_zero(
            record.payload["baseline_zero"]
                .as_str()
                .and_then(parse_text_baseline)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        block.set_bidi_level(
            record.payload["bidi_level"]
                .as_i64()
                .and_then(|value| i32::try_from(value).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        block.set_line_rotation(
            record.payload["line_rotation"]
                .as_str()
                .and_then(parse_text_rotation)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        block.set_text_line_creation_result(
            record.payload["text_line_creation_result"]
                .as_str()
                .and_then(parse_text_line_creation_result),
        );
        block.set_content(content, mc);
        block.set_first_line(first_line, mc);
        block.set_baseline_font_description(baseline_font_description, mc);
        block.set_tab_stops(tab_stops, mc);
        if let Some(text_justifier) = text_justifier {
            block.set_text_justifier(text_justifier, mc);
        }
        Ok(())
    }
}

struct TabStopObjectNodeCodec<'gc> {
    class: ClassObject<'gc>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for TabStopObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        TAB_STOP_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if !validate_tab_stop_object_state(payload) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(TabStopObject::snapshot_shell(mc, self.class).0))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !validate_tab_stop_object_edges(&record.payload, &record.strong_refs, &record.weak_refs)
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        // SAFETY: this codec allocates only TabStopObject shells.
        let tab_stop = unsafe { TabStopObject(Gc::cast(shell)) };
        if tab_stop.instance_class() != self.class.inner_class_definition() {
            return Err(PlayerStateRestoreError::NodeTypeMismatch);
        }
        tab_stop.set_alignment(
            parse_avm2_enum::<TabAlignmentValue>(&record.payload["alignment"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        tab_stop.set_position(
            record.payload["position"]
                .as_f64()
                .filter(|value| value.is_finite() && *value >= 0.0)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        let decimal_alignment_token =
            SnapshotString::from_json_value(&record.payload["decimal_alignment_token"])
                .and_then(|value| value.to_wstring())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        tab_stop.set_decimal_alignment_token(AvmString::new(mc, decimal_alignment_token), mc);
        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let base = ScriptObjectWrapper(tab_stop.gc_base());
        if slots.len() != base.vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let mut expected_refs = Vec::new();
        for (index, slot) in slots.iter().enumerate() {
            if slot["index"].as_u64() != Some(index as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            base.set_slot(
                index,
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?,
                mc,
            );
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

struct TextJustifierObjectNodeCodec<'gc> {
    space_class: ClassObject<'gc>,
    east_asian_class: ClassObject<'gc>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for TextJustifierObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        TEXT_JUSTIFIER_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if !validate_text_justifier_object_state(payload) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let class = match payload["class_name"].as_str() {
            Some("SpaceJustifier") => self.space_class,
            Some("EastAsianJustifier") => self.east_asian_class,
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        };
        Ok(Gc::erase(Gc::new(mc, ScriptObjectData::new(class))))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !validate_text_justifier_object_edges(
            &record.payload,
            &record.strong_refs,
            &record.weak_refs,
        ) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let class = match record.payload["class_name"].as_str() {
            Some("SpaceJustifier") => self.space_class,
            Some("EastAsianJustifier") => self.east_asian_class,
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        };
        // SAFETY: this codec allocates ScriptObjectData shells with the selected justifier class.
        let base = ScriptObjectWrapper(unsafe { Gc::cast(shell) });
        if base.instance_class() != class.inner_class_definition()
            || !base
                .proto()
                .is_some_and(|prototype| Object::ptr_eq(prototype, class.prototype()))
        {
            return Err(PlayerStateRestoreError::NodeTypeMismatch);
        }
        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if slots.len() != base.vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let mut expected_refs = Vec::new();
        for (index, slot) in slots.iter().enumerate() {
            if slot["index"].as_u64() != Some(index as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            base.set_slot(
                index,
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?,
                mc,
            );
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

struct FontDescriptionObjectNodeCodec<'gc> {
    class: ClassObject<'gc>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for FontDescriptionObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        FONT_DESCRIPTION_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if !validate_font_description_object_state(payload) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(
            FontDescriptionObject::snapshot_shell(mc, self.class).0,
        ))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !validate_font_description_object_edges(
            &record.payload,
            &record.strong_refs,
            &record.weak_refs,
        ) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        // SAFETY: this codec allocates only FontDescriptionObject shells.
        let font_description = unsafe { FontDescriptionObject(Gc::cast(shell)) };
        if font_description.instance_class() != self.class.inner_class_definition() {
            return Err(PlayerStateRestoreError::NodeTypeMismatch);
        }
        let name = SnapshotString::from_json_value(&record.payload["font_name"])
            .and_then(|value| value.to_wstring())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        font_description.set_font_name(AvmString::new(mc, name), mc);
        font_description.set_font_weight(
            parse_avm2_enum::<FontWeightValue>(&record.payload["font_weight"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        font_description.set_font_posture(
            parse_avm2_enum::<FontPostureValue>(&record.payload["font_posture"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        font_description.set_font_lookup(
            parse_avm2_enum::<FontLookupValue>(&record.payload["font_lookup"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        font_description.set_rendering_mode(
            parse_avm2_enum::<RenderingModeValue>(&record.payload["rendering_mode"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        font_description.set_cff_hinting(
            parse_avm2_enum::<CffHintingValue>(&record.payload["cff_hinting"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        font_description.set_locked(
            record.payload["locked"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        let base = ScriptObjectWrapper(font_description.gc_base());
        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if slots.len() != base.vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let mut expected_refs = Vec::new();
        for (index, slot) in slots.iter().enumerate() {
            if slot["index"].as_u64() != Some(index as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            base.set_slot(
                index,
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?,
                mc,
            );
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

struct ElementFormatObjectNodeCodec<'gc> {
    class: ClassObject<'gc>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for ElementFormatObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        ELEMENT_FORMAT_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if !validate_element_format_object_state(payload) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(
            ElementFormatObject::snapshot_shell(mc, self.class).0,
        ))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !validate_element_format_object_edges(
            &record.payload,
            &record.strong_refs,
            &record.weak_refs,
        ) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        // SAFETY: this codec allocates only ElementFormatObject shells.
        let element_format = unsafe { ElementFormatObject(Gc::cast(shell)) };
        if element_format.instance_class() != self.class.inner_class_definition() {
            return Err(PlayerStateRestoreError::NodeTypeMismatch);
        }
        let font_description_id = record.payload["font_description"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let font_description = Avm2ObjectNodeCodec::object_from_graph(graph, font_description_id)?
            .as_font_description_object()
            .ok_or(PlayerStateRestoreError::NodeTypeMismatch)?;
        element_format.set_font_description(font_description, mc);
        element_format.set_alignment_baseline(
            parse_avm2_enum::<TextBaselineValue>(&record.payload["alignment_baseline"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        element_format.set_alpha(
            record.payload["alpha"]
                .as_f64()
                .filter(|value| value.is_finite())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        element_format.set_baseline_shift(
            record.payload["baseline_shift"]
                .as_f64()
                .filter(|value| value.is_finite())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        element_format.set_break_opportunity(
            parse_avm2_enum::<BreakOpportunityValue>(&record.payload["break_opportunity"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        let color = record.payload["color"]
            .as_array()
            .filter(|color| color.len() == 4)
            .and_then(|color| {
                Some(swf::Color {
                    r: u8::try_from(color[0].as_u64()?).ok()?,
                    g: u8::try_from(color[1].as_u64()?).ok()?,
                    b: u8::try_from(color[2].as_u64()?).ok()?,
                    a: u8::try_from(color[3].as_u64()?).ok()?,
                })
            })
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        element_format.set_color(color);
        element_format.set_digit_case(
            parse_avm2_enum::<DigitCaseValue>(&record.payload["digit_case"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        element_format.set_digit_width(
            parse_avm2_enum::<DigitWidthValue>(&record.payload["digit_width"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        element_format.set_dominant_baseline(
            parse_avm2_enum::<TextBaselineValue>(&record.payload["dominant_baseline"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        element_format.set_font_size(
            record.payload["font_size"]
                .as_f64()
                .filter(|value| value.is_finite())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        element_format.set_kerning(
            parse_avm2_enum::<KerningValue>(&record.payload["kerning"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        element_format.set_ligature_level(
            parse_avm2_enum::<LigatureLevelValue>(&record.payload["ligature_level"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        let locale = SnapshotString::from_json_value(&record.payload["locale"])
            .and_then(|value| value.to_wstring())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        element_format.set_locale(AvmString::new(mc, locale), mc);
        element_format.set_text_rotation(
            parse_avm2_enum::<TextRotationValue>(&record.payload["text_rotation"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        element_format.set_tracking_left(
            record.payload["tracking_left"]
                .as_f64()
                .filter(|value| value.is_finite())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        element_format.set_tracking_right(
            record.payload["tracking_right"]
                .as_f64()
                .filter(|value| value.is_finite())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        element_format.set_typographic_case(
            parse_avm2_enum::<TypographicCaseValue>(&record.payload["typographic_case"])
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        element_format.set_locked(
            record.payload["locked"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        let base = ScriptObjectWrapper(element_format.gc_base());
        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if slots.len() != base.vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let mut expected_refs = vec![font_description_id];
        for (index, slot) in slots.iter().enumerate() {
            if slot["index"].as_u64() != Some(index as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            base.set_slot(
                index,
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?,
                mc,
            );
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

struct ContentElementObjectNodeCodec<'gc> {
    text_class: ClassObject<'gc>,
    group_class: ClassObject<'gc>,
    graphic_class: ClassObject<'gc>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for ContentElementObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        CONTENT_ELEMENT_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if !validate_content_element_object_state(payload) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let class = match payload["element_kind"].as_str() {
            Some("text") => self.text_class,
            Some("group") => self.group_class,
            Some("graphic") => self.graphic_class,
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        };
        Ok(Gc::erase(ContentElementObject::snapshot_shell(mc, class).0))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !validate_content_element_object_edges(
            &record.payload,
            &record.strong_refs,
            &record.weak_refs,
        ) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        // SAFETY: the codec's shell allocator creates a ContentElementObject.
        let element = unsafe { ContentElementObject(Gc::cast(shell)) };
        let class = match record.payload["element_kind"].as_str() {
            Some("text") => self.text_class,
            Some("group") => self.group_class,
            Some("graphic") => self.graphic_class,
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        };
        if element.instance_class() != class.inner_class_definition() {
            return Err(PlayerStateRestoreError::NodeTypeMismatch);
        }
        element.set_text_rotation(
            record.payload["text_rotation"]
                .as_str()
                .and_then(parse_text_rotation)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        let element_format = record.payload["element_format"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
            .map(|id| Avm2ObjectNodeCodec::object_from_graph(graph, id))
            .transpose()?
            .map(|object| {
                object
                    .as_element_format_object()
                    .ok_or(PlayerStateRestoreError::NodeTypeMismatch)
            })
            .transpose()?;
        element.set_element_format(element_format, mc);
        let event_mirror = record.payload["event_mirror"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
            .map(|id| Avm2ObjectNodeCodec::object_from_graph(graph, id))
            .transpose()?;
        element.set_event_mirror(event_mirror, mc);
        match record.payload["element_kind"].as_str() {
            Some("text") => {
                let text = if record.payload["text"].is_null() {
                    None
                } else {
                    Some(
                        snapshot_string_from_json(&record.payload["text"])
                            .and_then(|value| value.to_wstring())
                            .map(|value| AvmString::new(mc, value))
                            .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                    )
                };
                element.restore_text(text, mc);
            }
            Some("group") => {
                let children = record.payload["children"]
                    .as_array()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                    .iter()
                    .map(|id| {
                        let id = id
                            .as_u64()
                            .and_then(|id| u32::try_from(id).ok())
                            .and_then(NodeId::from_u32)
                            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                        Avm2ObjectNodeCodec::object_from_graph(graph, id)?
                            .as_content_element_object()
                            .ok_or(PlayerStateRestoreError::NodeTypeMismatch)
                    })
                    .collect::<Result<Vec<_>, PlayerStateRestoreError>>()?;
                element.restore_group(children, mc);
            }
            Some("graphic") => {
                let graphic = record.payload["graphic"]
                    .as_u64()
                    .and_then(|id| u32::try_from(id).ok())
                    .and_then(NodeId::from_u32)
                    .map(|id| Avm2ObjectNodeCodec::object_from_graph(graph, id))
                    .transpose()?
                    .map(|object| {
                        object
                            .as_stage_object()
                            .map(Object::StageObject)
                            .ok_or(PlayerStateRestoreError::NodeTypeMismatch)
                    })
                    .transpose()?;
                let element_width = record.payload["element_width"]
                    .as_f64()
                    .filter(|value| value.is_finite())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let element_height = record.payload["element_height"]
                    .as_f64()
                    .filter(|value| value.is_finite())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                element.restore_graphic(graphic, element_width, element_height, mc);
            }
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        }
        let base = ScriptObjectWrapper(element.gc_base());
        let slots = record
            .payload
            .get("slots")
            .and_then(serde_json::Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        if slots.len() != base.vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        for (index, slot) in slots.iter().enumerate() {
            if slot["index"].as_u64() != Some(index as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&slot["value"])?;
            base.set_slot(
                index,
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?,
                mc,
            );
        }
        Ok(())
    }
}

fn class_key_from_json(
    value: &serde_json::Value,
) -> Result<ClassSnapshotKey, PlayerStateRestoreError> {
    Ok(ClassSnapshotKey {
        unit_id: value["unit_id"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        class_index: value["class_index"]
            .as_u64()
            .and_then(|index| u32::try_from(index).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
    })
}

fn resolve_class_snapshot_key<'gc>(
    context: &mut UpdateContext<'gc>,
    key: ClassSnapshotKey,
) -> Result<ClassObject<'gc>, PlayerStateRestoreError> {
    let unit = context
        .avm2
        .translation_unit_by_id(context.gc_context, key.unit_id)
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
    let domain = unit.domain();
    let mut activation = Activation::from_domain(context, domain);
    activation.set_outer(ScopeChain::new(domain));
    let class = unit
        .load_class(key.class_index, &mut activation)
        .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
    let class_object = if let Some(class_object) = class.class_object() {
        class_object
    } else {
        let superclass_object = match class.super_class() {
            Some(superclass) => Some(
                superclass
                    .class_object()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            ),
            None => None,
        };
        crate::avm2::object::ClassObject::from_class_without_initializer(
            &mut activation,
            class,
            superclass_object,
        )
        .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?
    };
    let class_definition = class_object.inner_class_definition();
    if class_definition.abc_class_index() != Some(key.class_index)
        || context.avm2.translation_unit_id(
            context.gc_context,
            class_definition
                .translation_unit()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        ) != Some(key.unit_id)
    {
        return Err(PlayerStateRestoreError::InvalidNodeData);
    }
    Ok(class_object)
}

fn resolve_vector_type<'gc>(
    context: &mut UpdateContext<'gc>,
    descriptor: &serde_json::Value,
    depth: u8,
) -> Result<Option<Class<'gc>>, PlayerStateRestoreError> {
    if depth >= 32 {
        return Err(PlayerStateRestoreError::InvalidNodeData);
    }
    if descriptor.is_null() {
        return Ok(None);
    }
    match descriptor["kind"].as_str() {
        Some("builtin") => {
            let definitions = context.avm2.class_defs();
            let class = match descriptor["name"].as_str() {
                Some("object") => definitions.object,
                Some("boolean") => definitions.boolean,
                Some("int") => definitions.int,
                Some("uint") => definitions.uint,
                Some("number") => definitions.number,
                Some("string") => definitions.string,
                _ => return Err(PlayerStateRestoreError::InvalidNodeData),
            };
            Ok(Some(class))
        }
        Some("abc") => {
            let key = class_key_from_json(descriptor)?;
            Ok(Some(
                resolve_class_snapshot_key(context, key)?.inner_class_definition(),
            ))
        }
        Some("vector") => {
            let parameter = resolve_vector_type(context, &descriptor["parameter"], depth + 1)?;
            let generic_vector = context.avm2.class_defs().generic_vector;
            Ok(Some(Class::with_type_param(
                context,
                generic_vector,
                parameter,
            )))
        }
        _ => Err(PlayerStateRestoreError::InvalidNodeData),
    }
}

/// Two-phase codec for instances whose ScriptObjectData layout comes from an
/// ABC class. Target classes are loaded before shells, so slot tables and
/// inherited vtables are available during allocation and edge filling.
struct SharedObjectObjectNodeCodec<'gc> {
    shared_object_class: ClassObject<'gc>,
    object_class: ClassObject<'gc>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for SharedObjectObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        SHARED_OBJECT_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["kind"].as_str() != Some("shared_object") || payload["name"].as_str().is_none() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(
            SharedObjectObject::snapshot_shell(
                mc,
                self.shared_object_class,
                self.object_class,
                payload["name"]
                    .as_str()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                    .to_string(),
            )
            .0,
        ))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !record.weak_refs.is_empty() || record.payload["kind"].as_str() != Some("shared_object")
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let shared_object = SharedObjectObject::from_snapshot_shell(shell);
        let base = ScriptObjectWrapper(shared_object.gc_base());
        if base.instance_class() != self.shared_object_class.inner_class_definition() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let data_id = record.payload["data"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let data = Avm2ObjectNodeCodec::object_from_graph(graph, data_id)?;
        let name = record.payload["name"]
            .as_str()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?
            .to_string();
        if shared_object.name() != &name {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        shared_object.restore_snapshot_state(mc, data);

        let mut expected_refs = vec![data_id];
        restore_script_properties(
            mc,
            shared_object.gc_base(),
            &record.payload["properties"],
            graph,
            &mut expected_refs,
        )?;
        let base_prototype_is_default = record.payload["base_prototype_is_default"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let base_prototype = if record.payload["base_prototype"].is_null() {
            None
        } else {
            let id = record.payload["base_prototype"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            expected_refs.push(id);
            Some(Avm2ObjectNodeCodec::object_from_graph(graph, id)?)
        };
        if base_prototype_is_default {
            if base_prototype.is_some()
                || !base.proto().is_some_and(|prototype| {
                    Object::ptr_eq(prototype, self.shared_object_class.prototype())
                })
            {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
        } else {
            base.set_proto_option(mc, base_prototype);
        }

        let encoded_slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if encoded_slots.len() != base.vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        for (slot_id, encoded_slot) in encoded_slots.iter().enumerate() {
            if encoded_slot["index"].as_u64() != Some(slot_id as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&encoded_slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            base.set_slot(
                slot_id,
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?,
                mc,
            );
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

struct Avm2CustomScriptObjectNodeCodec<'gc> {
    classes: HashMap<ClassSnapshotKey, ClassObject<'gc>>,
}

/// Class-object nodes alias the target Player's canonical class object rather
/// than allocating a second constructor. Their mutable static slots and own
/// properties are restored onto that identity.
struct Avm2ClassObjectNodeCodec<'gc> {
    classes: HashMap<ClassSnapshotKey, ClassObject<'gc>>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for Avm2ClassObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        CLASS_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        _mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["kind"].as_str() != Some("class_object") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let key = class_key_from_json(&payload["class"])?;
        let class_object = self
            .classes
            .get(&key)
            .copied()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        Ok(Gc::erase(class_object.0))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !record.weak_refs.is_empty() || record.payload["kind"].as_str() != Some("class_object") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let key = class_key_from_json(&record.payload["class"])?;
        let class_object = self
            .classes
            .get(&key)
            .copied()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        // SAFETY: allocate_shell aliases this exact target ClassObject.
        let restored_class = unsafe { ClassObject(Gc::cast::<ClassObjectData>(shell)) };
        if restored_class != class_object
            || restored_class.inner_class_definition().abc_class_index() != Some(key.class_index)
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let base = ScriptObjectWrapper(restored_class.gc_base());
        let mut expected_refs = Vec::new();
        restore_script_properties(
            mc,
            base.0,
            &record.payload["properties"],
            graph,
            &mut expected_refs,
        )?;
        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if slots.len() != base.vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        for (slot_id, slot) in slots.iter().enumerate() {
            if slot["index"].as_u64() != Some(slot_id as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            base.set_slot(
                slot_id,
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?,
                mc,
            );
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

struct Avm2ScriptGlobalNodeCodec<'gc> {
    scripts: HashMap<ScriptSnapshotKey, Script<'gc>>,
    default_prototype: Object<'gc>,
}

impl<'gc> PlayerStateNodeCodec<'gc> for Avm2ScriptGlobalNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        SCRIPT_GLOBAL_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        _mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["kind"].as_str() != Some("script_global") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let key = ScriptSnapshotKey {
            unit_id: payload["unit_id"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            script_index: payload["script_index"]
                .as_u64()
                .and_then(|index| u32::try_from(index).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        };
        let script = self
            .scripts
            .get(&key)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let Object::ScriptObject(global) = script.global_object_for_snapshot() else {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        };
        Ok(Gc::erase(global.0))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !record.weak_refs.is_empty() || record.payload["kind"].as_str() != Some("script_global")
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let key = ScriptSnapshotKey {
            unit_id: record.payload["unit_id"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            script_index: record.payload["script_index"]
                .as_u64()
                .and_then(|index| u32::try_from(index).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        };
        let script = self
            .scripts
            .get(&key)
            .copied()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let Object::ScriptObject(global) = script.global_object_for_snapshot() else {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        };
        // SAFETY: allocate_shell aliases this target Script global object.
        let base = ScriptObjectWrapper(unsafe { Gc::cast::<ScriptObjectData>(shell) });
        if !Gc::ptr_eq(base.0, global.0) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let mut expected_refs = Vec::new();
        restore_script_properties(
            mc,
            base.0,
            &record.payload["properties"],
            graph,
            &mut expected_refs,
        )?;
        let base_prototype_is_default = record.payload["base_prototype_is_default"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let base_prototype = if record.payload["base_prototype"].is_null() {
            None
        } else {
            let id = record.payload["base_prototype"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            expected_refs.push(id);
            Some(Avm2ObjectNodeCodec::object_from_graph(graph, id)?)
        };
        if base_prototype_is_default {
            if base_prototype.is_some()
                || !base
                    .proto()
                    .is_some_and(|prototype| Object::ptr_eq(prototype, self.default_prototype))
            {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
        } else {
            base.set_proto_option(mc, base_prototype);
        }
        let slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if slots.len() != base.vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        for (slot_id, slot) in slots.iter().enumerate() {
            if slot["index"].as_u64() != Some(slot_id as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            base.set_slot(
                slot_id,
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?,
                mc,
            );
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let initialized = record.payload["initialized"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        script.restore_initialized(initialized);
        Ok(())
    }
}

impl<'gc> PlayerStateNodeCodec<'gc> for Avm2CustomScriptObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        CUSTOM_SCRIPT_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["kind"].as_str() != Some("custom_script_object") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let class_key = class_key_from_json(&payload["class"])?;
        let class_object = self
            .classes
            .get(&class_key)
            .copied()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        Ok(Gc::erase(Gc::new(mc, ScriptObjectData::new(class_object))))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !record.weak_refs.is_empty()
            || record.payload["kind"].as_str() != Some("custom_script_object")
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let class_key = class_key_from_json(&record.payload["class"])?;
        let class_object = self
            .classes
            .get(&class_key)
            .copied()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        // SAFETY: this codec's tag allocates ScriptObjectData shells.
        let base = ScriptObjectWrapper(unsafe { Gc::cast(shell) });
        if base.instance_class() != class_object.inner_class_definition() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }

        let mut expected_refs = Vec::new();
        restore_script_properties(
            mc,
            base.0,
            &record.payload["properties"],
            graph,
            &mut expected_refs,
        )?;

        let base_prototype_is_default = record.payload["base_prototype_is_default"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let base_prototype = if record.payload["base_prototype"].is_null() {
            None
        } else {
            let id = record.payload["base_prototype"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            expected_refs.push(id);
            Some(Avm2ObjectNodeCodec::object_from_graph(graph, id)?)
        };
        if base_prototype_is_default {
            if base_prototype.is_some() {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
        } else {
            base.set_proto_option(mc, base_prototype);
        }

        let encoded_slots = record.payload["slots"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if encoded_slots.len() != base.vtable().slot_count() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        for (slot_id, encoded_slot) in encoded_slots.iter().enumerate() {
            if encoded_slot["index"].as_u64() != Some(slot_id as u64) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let value = Avm2ValueSnapshot::from_json_value(&encoded_slot["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            base.set_slot(
                slot_id,
                value.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?,
                mc,
            );
        }
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

impl<'gc> PlayerStateNodeCodec<'gc> for Avm2FunctionObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        FUNCTION_OBJECT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["kind"].as_str() != Some("function") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(
            FunctionObject::snapshot_shell(mc, self.function_class).0,
        ))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        _shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        let payload = &record.payload;
        if payload["kind"].as_str() != Some("function") || !record.weak_refs.is_empty() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let method_key = MethodSnapshotKey {
            unit_id: payload["method"]["unit_id"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            method_index: payload["method"]["method_index"]
                .as_u64()
                .and_then(|index| u32::try_from(index).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            is_function: payload["method"]["is_function"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        };
        let method = self
            .methods
            .get(&method_key)
            .copied()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let bound_superclass = if payload["bound_superclass"].is_null() {
            None
        } else {
            Some(
                self.superclasses
                    .get(&record.id.get())
                    .copied()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            )
        };
        let scope_snapshot = ScopeChainSnapshot::from_json_value(&payload["scope"])?;
        let scope = restore_scope_chain(&scope_snapshot, mc, &self.domains, graph)?;

        let function = FunctionObject(unsafe {
            graph.resolve_typed::<FunctionObjectData>(record.id, FUNCTION_OBJECT_TYPE_TAG)?
        });
        let mut expected_refs = Vec::new();
        restore_script_properties(
            mc,
            function.gc_base(),
            &payload["properties"],
            graph,
            &mut expected_refs,
        )?;

        let base_prototype_is_default = match payload.get("base_prototype_is_default") {
            Some(value) => value
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            None => true,
        };
        let base_prototype = if payload["base_prototype"].is_null() {
            None
        } else {
            let id = payload["base_prototype"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            expected_refs.push(id);
            Some(Avm2ObjectNodeCodec::object_from_graph(graph, id)?)
        };
        if base_prototype_is_default {
            if base_prototype.is_some() {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
        } else {
            ScriptObjectWrapper(function.gc_base()).set_proto_option(mc, base_prototype);
        }

        let prototype = if payload["prototype"].is_null() {
            None
        } else {
            let id = payload["prototype"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            expected_refs.push(id);
            Some(Avm2ObjectNodeCodec::object_from_graph(graph, id)?)
        };

        for scope in &scope_snapshot.scopes {
            if let Avm2ValueSnapshot::Object(id) = scope.value {
                expected_refs.push(id);
            }
        }

        let receiver = if payload["bound_receiver"].is_null() {
            None
        } else {
            let receiver = Avm2ValueSnapshot::from_json_value(&payload["bound_receiver"])?;
            if matches!(
                receiver,
                Avm2ValueSnapshot::Null | Avm2ValueSnapshot::Undefined
            ) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            if let Avm2ValueSnapshot::Object(id) = receiver {
                expected_refs.push(id);
            }
            Some(receiver.restore(mc, |id| Avm2ObjectNodeCodec::object_from_graph(graph, id))?)
        };

        function.set_executable(
            BoundMethod::from_method(method, scope, receiver, bound_superclass),
            mc,
        );
        function.set_prototype(prototype, mc);
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

impl<'gc> PlayerStateNodeCodec<'gc> for Avm2ObjectNodeCodec<'gc> {
    fn type_tag(&self) -> &'static str {
        self.tag()
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        let expected_kind = if self.event_dispatcher {
            "event_dispatcher"
        } else if self.uncaught_error_events {
            "uncaught_error_events"
        } else if self.array {
            "array"
        } else {
            "object"
        };
        if payload["kind"].as_str() != Some(expected_kind) {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        if self.array {
            Ok(Gc::erase(
                ArrayObject::snapshot_shell(mc, self.array_class).0,
            ))
        } else {
            Ok(Gc::erase(Gc::new(
                mc,
                ScriptObjectData::new(self.object_class),
            )))
        }
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !record.weak_refs.is_empty()
            || record.payload["kind"].as_str()
                != Some(if self.event_dispatcher {
                    "event_dispatcher"
                } else if self.uncaught_error_events {
                    "uncaught_error_events"
                } else if self.array {
                    "array"
                } else {
                    "object"
                })
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let base = if self.array {
            ArrayObject::from_snapshot_shell(shell).base()
        } else {
            // SAFETY: this codec's tag allocates ScriptObjectData shells.
            ScriptObjectWrapper(unsafe { Gc::cast(shell) })
        };
        let mut expected_refs = Vec::new();
        let encoded_properties = record.payload["properties"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let mut values = base.values_mut(mc);
        for property in encoded_properties {
            let key = match property["key"]["kind"].as_str() {
                Some("string") => {
                    let name = SnapshotString {
                        wide: property["key"]["wide"]
                            .as_bool()
                            .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                        units: property["key"]["units"]
                            .as_array()
                            .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                            .iter()
                            .map(|unit| {
                                unit.as_u64()
                                    .and_then(|unit| u16::try_from(unit).ok())
                                    .ok_or(PlayerStateRestoreError::InvalidNodeData)
                            })
                            .collect::<Result<Vec<_>, _>>()?,
                    };
                    DynamicKey::String(AvmString::new(
                        mc,
                        name.to_wstring()
                            .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                    ))
                }
                Some("uint") => DynamicKey::Uint(
                    property["key"]["value"]
                        .as_u64()
                        .and_then(|value| u32::try_from(value).ok())
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                ),
                _ => return Err(PlayerStateRestoreError::InvalidNodeData),
            };
            let value = Avm2ValueSnapshot::from_json_value(&property["value"])?;
            if let Avm2ValueSnapshot::Object(id) = value {
                expected_refs.push(id);
            }
            let restored = value.restore(mc, |id| Self::object_from_graph(graph, id))?;
            let enumerable = property["enumerable"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            values.insert(key, restored);
            values.set_enumerable(&key, enumerable);
        }
        drop(values);

        let base_prototype_is_default = match record.payload.get("base_prototype_is_default") {
            Some(value) => value
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            None => true,
        };
        let base_prototype = if record.payload["base_prototype"].is_null() {
            None
        } else {
            let id = record.payload["base_prototype"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            expected_refs.push(id);
            Some(Self::object_from_graph(graph, id)?)
        };
        if base_prototype_is_default {
            if base_prototype.is_some() {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
        } else {
            base.set_proto_option(mc, base_prototype);
        }

        if self.event_dispatcher || self.uncaught_error_events {
            if let Some(encoded_slots) = record.payload["slots"].as_array() {
                if encoded_slots.len() != base.vtable().slot_count() {
                    return Err(PlayerStateRestoreError::InvalidNodeData);
                }
                for (index, encoded_slot) in encoded_slots.iter().enumerate() {
                    if encoded_slot["index"].as_u64() != Some(index as u64) {
                        return Err(PlayerStateRestoreError::InvalidNodeData);
                    }
                    let value = Avm2ValueSnapshot::from_json_value(&encoded_slot["value"])?;
                    if let Avm2ValueSnapshot::Object(id) = value {
                        expected_refs.push(id);
                    }
                    base.set_slot(
                        index,
                        value.restore(mc, |id| Self::object_from_graph(graph, id))?,
                        mc,
                    );
                }
            } else if !record.payload["slots"].is_null() {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
        } else if !record.payload["slots"].is_null() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }

        if self.array {
            let array = ArrayObject::from_snapshot_shell(shell);
            let length = record.payload["array_length"]
                .as_u64()
                .and_then(|length| usize::try_from(length).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let elements = record.payload["elements"]
                .as_array()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let mut storage = ArrayStorage::new(0);
            storage.set_length(length);
            for element in elements {
                let index = element["index"]
                    .as_u64()
                    .and_then(|index| usize::try_from(index).ok())
                    .filter(|index| *index < length)
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let value = Avm2ValueSnapshot::from_json_value(&element["value"])?;
                if let Avm2ValueSnapshot::Object(id) = value {
                    expected_refs.push(id);
                }
                storage.set(
                    index,
                    value.restore(mc, |id| Self::object_from_graph(graph, id))?,
                );
            }
            *array.storage_mut(mc) = storage;
        } else if !record.payload["array_length"].is_null()
            || !record.payload["elements"]
                .as_array()
                .is_some_and(Vec::is_empty)
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }

        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(())
    }
}

/// Create AVM2 object codecs bound to the target Player's preloaded classes.
pub(crate) fn player_state_node_codecs<'gc>(
    context: &mut UpdateContext<'gc>,
    archive: &crate::player_state::PlayerStateArchive,
) -> Result<Vec<Box<dyn PlayerStateNodeCodec<'gc> + 'gc>>, PlayerStateRestoreError> {
    let object_class = context.avm2.classes().object;
    let array_class = context.avm2.classes().array;
    let function_class = context.avm2.classes().function;
    let loaded_movies = context.library.known_movies().collect::<Vec<_>>();
    let movies = archive
        .swf_movies
        .iter()
        .cloned()
        .map(|snapshot| {
            if let Some(movie) = loaded_movies.iter().copied().find(|movie| {
                movie
                    .snapshot()
                    .is_ok_and(|loaded_snapshot| loaded_snapshot == snapshot)
            }) {
                return Ok(movie);
            }
            let data = SwfMovieData::from_snapshot(snapshot)
                .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
            Ok(SwfMovie::new(context.gc_context, data))
        })
        .collect::<Result<Vec<_>, PlayerStateRestoreError>>()?;
    let mut methods = HashMap::new();
    let mut superclasses = HashMap::new();
    let mut custom_classes = HashMap::new();
    let mut scripts = HashMap::new();
    for record in archive
        .nodes
        .iter()
        .filter(|node| node.type_tag == FUNCTION_OBJECT_TYPE_TAG)
    {
        let method_key = MethodSnapshotKey {
            unit_id: record.payload["method"]["unit_id"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            method_index: record.payload["method"]["method_index"]
                .as_u64()
                .and_then(|index| u32::try_from(index).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            is_function: record.payload["method"]["is_function"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        };
        let method = Avm2::resolve_method_by_snapshot_id(
            context,
            method_key.unit_id,
            method_key.method_index,
            method_key.is_function,
        )
        .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        methods.insert(method_key, method);

        if !record.payload["bound_superclass"].is_null() {
            let class_key = class_key_from_json(&record.payload["bound_superclass"])?;
            superclasses.insert(
                record.id.get(),
                resolve_class_snapshot_key(context, class_key).map_err(|error| {
                    eprintln!("function superclass lookup failed: {error:?}");
                    error
                })?,
            );
        }
    }
    for record in archive.nodes.iter().filter(|node| {
        node.type_tag == CUSTOM_SCRIPT_OBJECT_TYPE_TAG
            || node.type_tag == CLASS_OBJECT_TYPE_TAG
            || node.type_tag == LOCAL_CONNECTION_OBJECT_TYPE_TAG
    }) {
        let class_key = class_key_from_json(&record.payload["class"])?;
        if !custom_classes.contains_key(&class_key) {
            custom_classes.insert(class_key, resolve_class_snapshot_key(context, class_key)?);
        }
    }

    for record in archive
        .nodes
        .iter()
        .filter(|node| node.type_tag == SCRIPT_GLOBAL_TYPE_TAG)
    {
        let key = ScriptSnapshotKey {
            unit_id: record.payload["unit_id"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            script_index: record.payload["script_index"]
                .as_u64()
                .and_then(|index| u32::try_from(index).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        };
        if !scripts.contains_key(&key) {
            let unit = context
                .avm2
                .translation_unit_by_id(context.gc_context, key.unit_id)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            if key.script_index as usize >= unit.abc().scripts.len() {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let domain = unit.domain();
            let mut activation = Activation::from_domain(context, domain);
            activation.set_outer(ScopeChain::new(domain));
            let script = unit
                .load_script(key.script_index, &mut activation)
                .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
            scripts.insert(key, script);
        }
        let script = *scripts
            .get(&key)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if let Some(backup) = context.restore_avm2_registry_backup.as_mut() {
            backup.capture_script_state(script);
        }
    }

    let mut character_movie_clips = HashMap::new();
    for record in archive
        .nodes
        .iter()
        .filter(|node| node.type_tag == MOVIE_CLIP_STAGE_OBJECT_TYPE_TAG)
    {
        let movie_id = record.payload["movie_data"]
            .as_u64()
            .and_then(|id| usize::try_from(id).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let character_id = record.payload["character_id"]
            .as_u64()
            .and_then(|id| u16::try_from(id).ok())
            .unwrap_or(0);
        if character_id == 0 {
            continue;
        }
        let movie = *movies
            .get(movie_id)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let template = context
            .library
            .library_for_movie(movie)
            .and_then(|library| library.character_by_id(character_id))
            .and_then(|character| match character {
                Character::MovieClip(movie_clip) => Some(movie_clip),
                _ => None,
            })
            .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
        character_movie_clips.insert((movie_id, character_id), template);
    }

    let mut character_stage_objects = HashMap::new();
    for record in archive
        .nodes
        .iter()
        .filter(|node| node.type_tag == CHARACTER_STAGE_OBJECT_TYPE_TAG)
    {
        let kind = CharacterStageKind::from_str(
            record.payload["display_kind"]
                .as_str()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        )
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        if kind == CharacterStageKind::Video {
            if record.payload["character_id"].as_u64() != Some(0) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            continue;
        }
        let movie_id = record.payload["movie_data"]
            .as_u64()
            .and_then(|id| usize::try_from(id).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let character_id = record.payload["character_id"]
            .as_u64()
            .and_then(|id| u16::try_from(id).ok())
            .filter(|id| *id != 0)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let movie = *movies
            .get(movie_id)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let template = context
            .library
            .library_for_movie(movie)
            .and_then(|library| library.character_by_id(character_id))
            .and_then(|character| match (kind, character) {
                (CharacterStageKind::Bitmap, Character::Bitmap(bitmap)) => {
                    Some(CharacterStageTemplate::Bitmap(bitmap))
                }
                (CharacterStageKind::Graphic, Character::Graphic(graphic)) => {
                    Some(CharacterStageTemplate::Display(graphic.into()))
                }
                (CharacterStageKind::MorphShape, Character::MorphShape(morph_shape)) => {
                    Some(CharacterStageTemplate::Display(morph_shape.into()))
                }
                (CharacterStageKind::Text, Character::Text(text)) => {
                    Some(CharacterStageTemplate::Display(text.into()))
                }
                (CharacterStageKind::EditText, Character::EditText(edit_text)) => {
                    Some(CharacterStageTemplate::Display(edit_text.into()))
                }
                _ => None,
            })
            .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
        character_stage_objects.insert((movie_id, character_id, kind), template);
    }

    let mut simple_button_templates = HashMap::new();
    for record in archive
        .nodes
        .iter()
        .filter(|node| node.type_tag == SIMPLE_BUTTON_STAGE_OBJECT_TYPE_TAG)
    {
        let movie_id = record.payload["movie_data"]
            .as_u64()
            .and_then(|id| usize::try_from(id).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let character_id = record.payload["character_id"]
            .as_u64()
            .and_then(|id| u16::try_from(id).ok())
            .filter(|id| *id != 0)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let movie = *movies
            .get(movie_id)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let template = context
            .library
            .library_for_movie(movie)
            .and_then(|library| library.character_by_id(character_id))
            .and_then(|character| match character {
                Character::Avm2Button(button) => Some(button),
                _ => None,
            })
            .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
        simple_button_templates.insert((movie_id, character_id), template);
    }

    let domain_records = context.avm2.snapshot_domain_registry(context.gc_context);
    let mut domains = HashMap::new();
    for domain in domain_records.iter().filter(|domain| domain.live) {
        let domain_object = context
            .avm2
            .domain_by_id(context.gc_context, domain.id)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        domains.insert(domain.id, domain_object);
    }

    let mut namespaces_by_payload = HashMap::new();
    for record in archive
        .nodes
        .iter()
        .filter(|node| node.type_tag == NAMESPACE_OBJECT_TYPE_TAG)
    {
        let namespace_kind = record.payload["namespace_kind"]
            .as_u64()
            .and_then(|kind| u8::try_from(kind).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let namespace_version = record.payload["namespace_version"]
            .as_u64()
            .and_then(|version| u8::try_from(version).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let uri = snapshot_string_from_json(&record.payload["namespace_uri"])
            .and_then(|uri| uri.to_wstring())
            .map(|uri| AvmString::new(context.gc_context, uri))
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let namespace = Namespace::from_snapshot_parts(
            namespace_kind,
            namespace_version,
            uri,
            &mut context.strings,
        )
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let prefix = if record.payload["prefix"].is_null() {
            None
        } else {
            Some(
                snapshot_string_from_json(&record.payload["prefix"])
                    .and_then(|prefix| prefix.to_wstring())
                    .map(|prefix| AvmString::new(context.gc_context, prefix))
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            )
        };
        namespaces_by_payload.insert(record.payload.to_string(), (namespace, prefix));
    }

    let mut vectors_by_payload = HashMap::new();
    for record in archive
        .nodes
        .iter()
        .filter(|node| node.type_tag == VECTOR_OBJECT_TYPE_TAG)
    {
        let value_type = resolve_vector_type(context, &record.payload["value_type"], 0)?;
        let generic_vector = context.avm2.class_defs().generic_vector;
        let generic_vector_class = generic_vector
            .class_object()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let domain = context.avm2.playerglobals_domain();
        let mut activation = Activation::from_domain(context, domain);
        let class_object = generic_vector_class.parametrize(&mut activation, value_type);
        drop(activation);
        vectors_by_payload.insert(record.payload.to_string(), (class_object, value_type));
    }

    let has_text_block_tab_stops = archive.nodes.iter().any(|node| {
        node.type_tag == TEXT_BLOCK_OBJECT_TYPE_TAG && node.payload["tab_stops"].as_u64().is_some()
    });
    if has_text_block_tab_stops {
        let tab_stop_class =
            resolve_fte_playerglobal_class(context, "TabStop")?.inner_class_definition();
        for text_block in archive
            .nodes
            .iter()
            .filter(|node| node.type_tag == TEXT_BLOCK_OBJECT_TYPE_TAG)
        {
            let Some(vector_id) = text_block.payload["tab_stops"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
            else {
                continue;
            };
            let vector = archive
                .nodes
                .iter()
                .find(|node| node.id == vector_id && node.type_tag == VECTOR_OBJECT_TYPE_TAG)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let (_, value_type) = vectors_by_payload
                .get(&vector.payload.to_string())
                .copied()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            if value_type != Some(tab_stop_class) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            for value in vector.payload["values"]
                .as_array()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?
            {
                match Avm2ValueSnapshot::from_json_value(value)? {
                    Avm2ValueSnapshot::Null => {}
                    Avm2ValueSnapshot::Object(id)
                        if archive.nodes.iter().any(|node| {
                            node.id == id && node.type_tag == TAB_STOP_OBJECT_TYPE_TAG
                        }) => {}
                    _ => return Err(PlayerStateRestoreError::InvalidNodeData),
                }
            }
        }
    }

    let has_fte_nodes = archive.nodes.iter().any(|node| {
        matches!(
            node.type_tag.as_str(),
            TEXT_BLOCK_OBJECT_TYPE_TAG
                | CONTENT_ELEMENT_OBJECT_TYPE_TAG
                | FONT_DESCRIPTION_OBJECT_TYPE_TAG
                | ELEMENT_FORMAT_OBJECT_TYPE_TAG
                | TAB_STOP_OBJECT_TYPE_TAG
                | TEXT_JUSTIFIER_OBJECT_TYPE_TAG
        )
    });
    let mut codecs: Vec<Box<dyn PlayerStateNodeCodec<'gc> + 'gc>> = Vec::new();
    if has_fte_nodes {
        let text_block_class = resolve_fte_playerglobal_class(context, "TextBlock")?;
        let text_element_class = resolve_fte_playerglobal_class(context, "TextElement")?;
        let group_element_class = resolve_fte_playerglobal_class(context, "GroupElement")?;
        let graphic_element_class = resolve_fte_playerglobal_class(context, "GraphicElement")?;
        let font_description_class = resolve_fte_playerglobal_class(context, "FontDescription")?;
        let element_format_class = resolve_fte_playerglobal_class(context, "ElementFormat")?;
        codecs.push(Box::new(TextBlockObjectNodeCodec {
            class: text_block_class,
        }));
        codecs.push(Box::new(ContentElementObjectNodeCodec {
            text_class: text_element_class,
            group_class: group_element_class,
            graphic_class: graphic_element_class,
        }));
        codecs.push(Box::new(FontDescriptionObjectNodeCodec {
            class: font_description_class,
        }));
        codecs.push(Box::new(ElementFormatObjectNodeCodec {
            class: element_format_class,
        }));
    }
    if archive
        .nodes
        .iter()
        .any(|node| node.type_tag == TAB_STOP_OBJECT_TYPE_TAG)
    {
        codecs.push(Box::new(TabStopObjectNodeCodec {
            class: resolve_fte_playerglobal_class(context, "TabStop")?,
        }));
    }
    if archive
        .nodes
        .iter()
        .any(|node| node.type_tag == TEXT_JUSTIFIER_OBJECT_TYPE_TAG)
    {
        codecs.push(Box::new(TextJustifierObjectNodeCodec {
            space_class: resolve_fte_playerglobal_class(context, "SpaceJustifier")?,
            east_asian_class: resolve_fte_playerglobal_class(context, "EastAsianJustifier")?,
        }));
    }
    let base_codecs: Vec<Box<dyn PlayerStateNodeCodec<'gc> + 'gc>> = vec![
        Box::new(Context3DObjectNodeCodec {
            class: context.avm2.classes().context3d,
            stage3ds: context.stage.stage3ds().iter().copied().collect(),
        }),
        Box::new(TextureObjectNodeCodec {
            texture_class: context.avm2.classes().texture,
            rectangle_texture_class: context.avm2.classes().rectangletexture,
            cube_texture_class: context.avm2.classes().cubetexture,
        }),
        Box::new(Stage3DObjectNodeCodec {
            stage3ds: context.stage.stage3ds().iter().copied().collect(),
        }),
        Box::new(SoundChannelObjectNodeCodec {
            class: context.avm2.classes().soundchannel,
        }),
        Box::new(TextLineStageObjectNodeCodec {
            class: context.avm2.classes().textline,
            movies: movies.clone(),
        }),
        Box::new(StyleSheetObjectNodeCodec {
            class: context.avm2.classes().stylesheet,
        }),
        Box::new(Avm2VectorObjectNodeCodec { vectors_by_payload }),
        Box::new(Avm2NamespaceObjectNodeCodec {
            namespace_class: context.avm2.classes().namespace,
            namespaces_by_payload,
        }),
        Box::new(Avm2ByteArrayObjectNodeCodec {
            bytearray_class: context.avm2.classes().bytearray,
            default_encoding: context.avm2.default_bytearray_encoding,
        }),
        Box::new(Avm2DictionaryObjectNodeCodec {
            dictionary_class: context.avm2.classes().dictionary,
        }),
        Box::new(Avm2RegExpObjectNodeCodec {
            regexp_class: context.avm2.classes().regexp,
        }),
        Box::new(Avm2DateObjectNodeCodec {
            date_class: context.avm2.classes().date,
            schema_version: archive.version,
        }),
        Box::new(SharedObjectObjectNodeCodec {
            shared_object_class: context.avm2.classes().sharedobject,
            object_class,
        }),
        Box::new(Avm2ObjectNodeCodec {
            object_class,
            array_class,
            array: false,
            event_dispatcher: false,
            uncaught_error_events: false,
        }),
        Box::new(DispatchObjectNodeCodec { object_class }),
        Box::new(Avm2ObjectNodeCodec {
            object_class,
            array_class,
            array: true,
            event_dispatcher: false,
            uncaught_error_events: false,
        }),
        Box::new(Avm2ObjectNodeCodec {
            object_class: context.avm2.classes().eventdispatcher,
            array_class,
            array: false,
            event_dispatcher: true,
            uncaught_error_events: false,
        }),
        Box::new(Avm2ObjectNodeCodec {
            object_class: context.avm2.classes().uncaughterrorevents,
            array_class,
            array: false,
            event_dispatcher: false,
            uncaught_error_events: true,
        }),
        Box::new(LoaderStageObjectNodeCodec {
            class: context.avm2.classes().loader,
            movies: movies.clone(),
        }),
        Box::new(MovieClipStageObjectNodeCodec {
            class: context.avm2.classes().movieclip,
            classes: custom_classes.clone(),
            movies: movies.clone(),
            character_movie_clips,
            schema_version: archive.version,
        }),
        Box::new(CharacterStageObjectNodeCodec {
            classes: custom_classes.clone(),
            movies: movies.clone(),
            characters: character_stage_objects,
            bitmap_class: context.avm2.classes().bitmap,
            shape_class: context.avm2.classes().shape,
            morph_shape_class: context.avm2.classes().morphshape,
            textfield_class: context.avm2.classes().textfield,
            video_class: context.avm2.classes().video,
        }),
        Box::new(SimpleButtonStageObjectNodeCodec {
            class: context.avm2.classes().simplebutton,
            classes: custom_classes.clone(),
            movies: movies.clone(),
            buttons: simple_button_templates,
        }),
        Box::new(LoaderInfoNodeCodec {
            class: context.avm2.classes().loaderinfo,
            movies,
            stage: DisplayObject::Stage(context.stage),
        }),
        Box::new(Avm2ClassObjectNodeCodec {
            classes: custom_classes.clone(),
        }),
        Box::new(Avm2ScriptGlobalNodeCodec {
            scripts,
            default_prototype: context
                .avm2
                .classes()
                .object
                .proto()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        }),
        Box::new(Avm2CustomScriptObjectNodeCodec {
            classes: custom_classes.clone(),
        }),
        Box::new(LocalConnectionObjectNodeCodec {
            classes: custom_classes,
        }),
        Box::new(Avm2FunctionObjectNodeCodec {
            function_class,
            methods,
            superclasses,
            domains,
        }),
    ];
    codecs.extend(base_codecs);
    if archive
        .nodes
        .iter()
        .any(|node| node.type_tag == SOUND_OBJECT_TYPE_TAG)
    {
        let mut classes = HashMap::new();
        for node in archive
            .nodes
            .iter()
            .filter(|node| node.type_tag == SOUND_OBJECT_TYPE_TAG)
        {
            let class_key = class_key_from_json(&node.payload["class"])?;
            classes.insert(class_key, resolve_class_snapshot_key(context, class_key)?);
        }
        codecs.push(Box::new(SoundObjectNodeCodec { classes }));
    }
    if archive
        .nodes
        .iter()
        .any(|node| node.type_tag == NET_STREAM_OBJECT_TYPE_TAG)
    {
        let mut classes = HashMap::new();
        for node in archive
            .nodes
            .iter()
            .filter(|node| node.type_tag == NET_STREAM_OBJECT_TYPE_TAG)
        {
            let class_key = class_key_from_json(&node.payload["class"])?;
            classes.insert(class_key, resolve_class_snapshot_key(context, class_key)?);
        }
        codecs.push(Box::new(NetStreamObjectNodeCodec { classes }));
    }
    Ok(codecs)
}

fn snapshot_sound_channel_object<'gc>(
    channel: SoundChannelObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let Some(instance) = channel.instance() else {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    };
    if !context.audio_manager.is_sound_playing(instance) {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let (id, is_new) = graph.begin_node(channel.0, SOUND_CHANNEL_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }
    let base = channel.gc_base();
    let wrapper = ScriptObjectWrapper(base);
    let mut strong_refs = Vec::new();
    let mut properties = Vec::new();
    for (key, property) in wrapper.values().iter() {
        let key = match key {
            DynamicKey::String(name) => {
                let name = SnapshotString::from_wstr(name.as_wstr());
                serde_json::json!({"kind":"string", "wide":name.wide, "units":name.units})
            }
            DynamicKey::Uint(value) => serde_json::json!({"kind":"uint", "value":value}),
            DynamicKey::Object(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let value = Avm2ValueSnapshot::capture(property.value, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        properties.push(serde_json::json!({
            "key":key,
            "value":value.to_json_value(),
            "enumerable":property.enumerable,
        }));
    }
    let default_prototype = context.avm2.classes().soundchannel.prototype();
    let proto = wrapper.proto();
    let proto_is_default = proto.is_some_and(|value| Object::ptr_eq(value, default_prototype));
    let proto_node = if proto_is_default {
        None
    } else if let Some(proto) = proto {
        let node = snapshot_object_root(proto, context, graph)?;
        strong_refs.push(node);
        Some(node)
    } else {
        None
    };
    let mut slots = Vec::new();
    for index in 0..wrapper.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(wrapper.get_slot(index), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(value.to_json_value());
    }
    let position_ms = channel.position(context);
    if !position_ms.is_finite() || position_ms < 0.0 {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"sound_channel",
            "position_ms":position_ms,
            "properties":properties,
            "slots":slots,
            "base_prototype_is_default":proto_is_default,
            "base_prototype":proto_node.map(|node| node.get()),
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_sound_object<'gc>(
    sound: SoundObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let sound_handle = sound
        .sound_handle()
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let asset = context
        .audio
        .snapshot_sound_asset(sound_handle)
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let class = sound
        .instance_class()
        .class_object()
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let class_definition = class.inner_class_definition();
    let class_index = class_definition
        .abc_class_index()
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let unit = class_definition
        .translation_unit()
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let unit_id = context
        .avm2
        .translation_unit_id(context.gc_context, unit)
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let default_prototype = class.prototype();
    let base = sound.gc_base();
    let wrapper = ScriptObjectWrapper(base);
    let (id, is_new) = graph.begin_node(sound.0, SOUND_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }

    let mut strong_refs = Vec::new();
    let mut properties = Vec::new();
    for (key, property) in wrapper.values().iter() {
        let key = match key {
            DynamicKey::String(name) => {
                let name = SnapshotString::from_wstr(name.as_wstr());
                serde_json::json!({"kind":"string", "wide":name.wide, "units":name.units})
            }
            DynamicKey::Uint(value) => serde_json::json!({"kind":"uint", "value":value}),
            DynamicKey::Object(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let value = Avm2ValueSnapshot::capture(property.value, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        properties.push(serde_json::json!({
            "key":key,
            "value":value.to_json_value(),
            "enumerable":property.enumerable,
        }));
    }

    let proto = wrapper.proto();
    let proto_is_default = proto.is_some_and(|value| Object::ptr_eq(value, default_prototype));
    let proto_node = if proto_is_default {
        None
    } else if let Some(proto) = proto {
        let node = snapshot_object_root(proto, context, graph)?;
        strong_refs.push(node);
        Some(node)
    } else {
        None
    };
    let mut slots = Vec::new();
    for index in 0..wrapper.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(wrapper.get_slot(index), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(value.to_json_value());
    }
    let id3_node = if let Some(id3) = sound.id3() {
        let node = snapshot_object_root(id3, context, graph)?;
        strong_refs.push(node);
        Some(node)
    } else {
        None
    };
    let asset = crate::player_state::SoundAssetSnapshot {
        compression: asset.format.compression as u8,
        sample_rate: asset.format.sample_rate,
        is_stereo: asset.format.is_stereo,
        is_16_bit: asset.format.is_16_bit,
        data: asset.data,
        num_sample_frames: asset.num_sample_frames,
        skip_sample_frames: asset.skip_sample_frames,
    };
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"loaded_sound",
            "class":{"unit_id":unit_id,"class_index":class_index},
            "asset":asset.to_json_value(),
            "properties":properties,
            "slots":slots,
            "base_prototype_is_default":proto_is_default,
            "base_prototype":proto_node.map(|node| node.get()),
            "id3_node":id3_node.map(|node| node.get()),
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_local_connection_object<'gc>(
    local_connection: LocalConnectionObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let class = local_connection
        .instance_class()
        .class_object()
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let class_definition = class.inner_class_definition();
    let class_index = class_definition
        .abc_class_index()
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let unit = class_definition
        .translation_unit()
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let unit_id = context
        .avm2
        .translation_unit_id(context.gc_context, unit)
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let (id, is_new) = graph.begin_node(local_connection.0, LOCAL_CONNECTION_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }

    let base = local_connection.gc_base();
    let wrapper = ScriptObjectWrapper(base);
    let mut strong_refs = Vec::new();
    let mut properties = Vec::new();
    for (key, property) in wrapper.values().iter() {
        let key = match key {
            DynamicKey::String(name) => {
                let name = SnapshotString::from_wstr(name.as_wstr());
                serde_json::json!({"kind":"string", "wide":name.wide, "units":name.units})
            }
            DynamicKey::Uint(value) => serde_json::json!({"kind":"uint", "value":value}),
            DynamicKey::Object(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let value = Avm2ValueSnapshot::capture(property.value, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        properties.push(serde_json::json!({
            "key":key,
            "value":value.to_json_value(),
            "enumerable":property.enumerable,
        }));
    }

    let prototype = wrapper.proto();
    let base_prototype_is_default =
        prototype.is_some_and(|prototype| Object::ptr_eq(prototype, class.prototype()));
    let base_prototype = if base_prototype_is_default {
        None
    } else if let Some(prototype) = prototype {
        let node = snapshot_object_root(prototype, context, graph)?;
        strong_refs.push(node);
        Some(node)
    } else {
        None
    };

    let mut slots = Vec::new();
    for slot_id in 0..wrapper.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(wrapper.get_slot(slot_id), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(value.to_json_value());
    }
    let client = snapshot_object_root(local_connection.client(), context, graph)?;
    strong_refs.push(client);
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"local_connection",
            "class":{"unit_id":unit_id,"class_index":class_index},
            "properties":properties,
            "slots":slots,
            "base_prototype_is_default":base_prototype_is_default,
            "base_prototype":base_prototype.map(NodeId::get),
            "client":client.get(),
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_net_stream_object<'gc>(
    net_stream: NetStreamObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let stream_state = net_stream
        .netstream()
        .cold_archive_state()
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let class = net_stream
        .instance_class()
        .class_object()
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let class_definition = class.inner_class_definition();
    let class_index = class_definition
        .abc_class_index()
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let unit = class_definition
        .translation_unit()
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let unit_id = context
        .avm2
        .translation_unit_id(context.gc_context, unit)
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let base = net_stream.gc_base();
    let wrapper = ScriptObjectWrapper(base);
    let (id, is_new) = graph.begin_node(net_stream.0, NET_STREAM_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }

    let mut strong_refs = Vec::new();
    let mut properties = Vec::new();
    for (key, property) in wrapper.values().iter() {
        let key = match key {
            DynamicKey::String(name) => {
                let name = SnapshotString::from_wstr(name.as_wstr());
                serde_json::json!({"kind":"string", "wide":name.wide, "units":name.units})
            }
            DynamicKey::Uint(value) => serde_json::json!({"kind":"uint", "value":value}),
            DynamicKey::Object(_) => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let value = Avm2ValueSnapshot::capture(property.value, |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        properties.push(serde_json::json!({
            "key":key,
            "value":value.to_json_value(),
            "enumerable":property.enumerable,
        }));
    }
    let default_prototype = class.prototype();
    let proto = wrapper.proto();
    let proto_is_default = proto.is_some_and(|value| Object::ptr_eq(value, default_prototype));
    let proto_node = if proto_is_default {
        None
    } else if let Some(proto) = proto {
        let node = snapshot_object_root(proto, context, graph)?;
        strong_refs.push(node);
        Some(node)
    } else {
        None
    };
    let mut slots = Vec::new();
    for index in 0..wrapper.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(wrapper.get_slot(index), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(value.to_json_value());
    }

    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"net_stream",
            "class":{"unit_id":unit_id,"class_index":class_index},
            "stream_state":stream_state.to_json_value(),
            "properties":properties,
            "slots":slots,
            "base_prototype_is_default":proto_is_default,
            "base_prototype":proto_node.map(|node| node.get()),
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_context3d_object<'gc>(
    context3d: Context3DObject<'gc>,
    context: &UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let stage3d_index = context
        .stage
        .stage3ds()
        .iter()
        .position(|candidate| Gc::ptr_eq(candidate.0, context3d.stage3d().0))
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let base = context3d.base();
    let class = context.avm2.classes().context3d;
    if context3d.has_renderer_state()
        || base.instance_class() != class.inner_class_definition()
        || !base
            .proto()
            .is_some_and(|prototype| Object::ptr_eq(prototype, class.prototype()))
        || base.values().iter().next().is_some()
    {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let (id, is_new) = graph.begin_node(context3d.0, CONTEXT3D_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"context3d",
            "stage3d_index":stage3d_index,
            "profile":context3d.profile_id(),
        }),
        Vec::new(),
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_texture_object<'gc>(
    texture: TextureObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let classes = context.avm2.classes();
    let base = texture.gc_base();
    let wrapper = ScriptObjectWrapper(base);
    let base_class = wrapper.instance_class();
    let texture_kind = if base_class == classes.texture.inner_class_definition() {
        "texture"
    } else if base_class == classes.rectangletexture.inner_class_definition() {
        "rectangle"
    } else if base_class == classes.cubetexture.inner_class_definition() {
        "cube"
    } else {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    };
    let class = match texture_kind {
        "texture" => classes.texture,
        "rectangle" => classes.rectangletexture,
        _ => classes.cubetexture,
    };
    let descriptor = texture.descriptor();
    if descriptor.width == 0
        || descriptor.height == 0
        || descriptor.parsed_format().is_none()
        || descriptor.is_cube != (texture_kind == "cube")
        || (descriptor.is_cube && descriptor.width != descriptor.height)
        || !wrapper
            .proto()
            .is_some_and(|prototype| Object::ptr_eq(prototype, class.prototype()))
        || wrapper.values().iter().next().is_some()
    {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let context3d_node =
        snapshot_object_root(Object::Context3DObject(texture.context3d()), context, graph)?;
    let mut strong_refs = vec![context3d_node];
    let mut slots = Vec::new();
    for index in 0..wrapper.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(wrapper.get_slot(index), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = &value {
            strong_refs.push(*child);
        }
        slots.push(serde_json::json!({
            "index":index,
            "value":value.to_json_value(),
        }));
    }
    let (id, is_new) = graph.begin_node(texture.0, TEXTURE3D_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"texture3d",
            "texture_kind":texture_kind,
            "descriptor":{
                "width":descriptor.width,
                "height":descriptor.height,
                "format":descriptor.format,
                "is_cube":descriptor.is_cube,
                "optimize_for_render_to_texture":descriptor.optimize_for_render_to_texture,
                "streaming_levels":descriptor.streaming_levels,
            },
            "slots":slots,
            "uploads":texture
                .upload_history()
                .into_iter()
                .map(|upload| serde_json::json!({
                    "side":upload.side,
                    "width":upload.width,
                    "height":upload.height,
                    "data":upload.data,
                }))
                .collect::<Vec<_>>(),
            "context3d_node":context3d_node.get(),
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_stage3d_object<'gc>(
    stage3d: Stage3DObject<'gc>,
    context: &UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let stage3d_index = context
        .stage
        .stage3ds()
        .iter()
        .position(|candidate| Gc::ptr_eq(candidate.0, stage3d.0))
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let (id, is_new) = graph.begin_node(stage3d.0, STAGE3D_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"stage3d",
            "stage3d_index":stage3d_index,
        }),
        Vec::new(),
        Vec::new(),
    )?;
    Ok(id)
}

/// Snapshot a supported AVM2 object root into an existing typed graph.
pub(crate) fn snapshot_object_root<'gc>(
    object: Object<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    if let Object::Context3DObject(context3d) = object {
        return snapshot_context3d_object(context3d, context, graph);
    }
    if let Object::TextureObject(texture) = object {
        return snapshot_texture_object(texture, context, graph);
    }
    if let Object::Stage3DObject(stage3d) = object {
        return snapshot_stage3d_object(stage3d, context, graph);
    }
    if let Object::NetStreamObject(net_stream) = object {
        return snapshot_net_stream_object(net_stream, context, graph);
    }
    if let Object::LocalConnectionObject(local_connection) = object {
        return snapshot_local_connection_object(local_connection, context, graph);
    }
    if let Object::SoundObject(sound) = object {
        return snapshot_sound_object(sound, context, graph);
    }
    if let Object::SoundChannelObject(channel) = object {
        return snapshot_sound_channel_object(channel, context, graph);
    }
    if let Object::DispatchObject(dispatch) = object {
        let object_class = context.avm2.classes().object;
        let base = dispatch.base();
        if base.instance_class() != object_class.inner_class_definition()
            || !base
                .proto()
                .is_some_and(|prototype| Object::ptr_eq(prototype, object_class.prototype()))
            || base.values().iter().next().is_some()
            || base.vtable().slot_count() != 0
        {
            return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
        }
        let (id, is_new) = graph.begin_node(dispatch.0, DISPATCH_OBJECT_TYPE_TAG)?;
        if !is_new {
            return Ok(id);
        }
        let mut entries = dispatch.dispatch().snapshot_entries();
        entries.sort_by(|left, right| {
            let left_event = SnapshotString::from_wstr(left.0.as_wstr());
            let right_event = SnapshotString::from_wstr(right.0.as_wstr());
            left_event
                .wide
                .cmp(&right_event.wide)
                .then_with(|| left_event.units.cmp(&right_event.units))
                .then_with(|| left.1.cmp(&right.1))
        });
        let mut strong_refs = Vec::with_capacity(entries.len());
        let mut serialized_entries = Vec::with_capacity(entries.len());
        for (event, priority, handler, use_capture) in entries {
            let handler = snapshot_object_root(Object::FunctionObject(handler), context, graph)?;
            strong_refs.push(handler);
            serialized_entries.push(serde_json::json!({
                "event":SnapshotString::from_wstr(event.as_wstr()).to_json_value(),
                "priority":priority,
                "handler":handler.get(),
                "use_capture":use_capture,
            }));
        }
        graph.complete_node(
            id,
            serde_json::json!({
                "kind":"dispatch_object",
                "entries":serialized_entries,
            }),
            strong_refs,
            Vec::new(),
        )?;
        return Ok(id);
    }
    if object.as_function_object().is_some() {
        return snapshot_function_object(object, context, graph);
    }
    if let Object::SharedObjectObject(shared_object) = object {
        return snapshot_shared_object_object(shared_object, context, graph);
    }
    if let Object::ClassObject(class_object) = object {
        return snapshot_class_object(class_object, context, graph);
    }
    if let Object::StyleSheetObject(style_sheet) = object {
        return snapshot_style_sheet_object(style_sheet, context, graph);
    }
    if let Object::TextBlockObject(text_block) = object {
        return snapshot_text_block_object(text_block, context, graph);
    }
    if let Object::ContentElementObject(content_element) = object {
        return snapshot_content_element_object(content_element, context, graph);
    }
    if let Object::ElementFormatObject(element_format) = object {
        return snapshot_element_format_object(element_format, context, graph);
    }
    if let Object::FontDescriptionObject(font_description) = object {
        return snapshot_font_description_object(font_description, context, graph);
    }
    if let Object::TabStopObject(tab_stop) = object {
        return snapshot_tab_stop_object(tab_stop, context, graph);
    }
    if let Object::StageObject(loader) = object {
        return match loader.display_object() {
            DisplayObject::LoaderDisplay(_) => snapshot_loader_stage_object(loader, context, graph),
            DisplayObject::MovieClip(_) => snapshot_movie_clip_stage_object(loader, context, graph),
            DisplayObject::TextLine(_) => snapshot_text_line_stage_object(loader, context, graph),
            DisplayObject::Bitmap(_)
            | DisplayObject::Graphic(_)
            | DisplayObject::MorphShape(_)
            | DisplayObject::Text(_)
            | DisplayObject::EditText(_)
            | DisplayObject::Video(_) => snapshot_character_stage_object(loader, context, graph),
            DisplayObject::Avm2Button(_) => {
                snapshot_simple_button_stage_object(loader, context, graph)
            }
            _ => Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
    }
    if let Object::LoaderInfoObject(loader_info) = object {
        return snapshot_loader_info(loader_info, context, graph);
    }
    if let Object::DateObject(date) = object {
        return snapshot_date_object(date, context, graph);
    }
    if let Object::RegExpObject(regexp) = object {
        return snapshot_regexp_object(regexp, context, graph);
    }
    if let Object::DictionaryObject(dictionary) = object {
        return snapshot_dictionary_object(dictionary, context, graph);
    }
    if let Object::ByteArrayObject(bytearray) = object {
        return snapshot_bytearray_object(bytearray, context, graph);
    }
    if let Object::NamespaceObject(namespace_object) = object {
        return snapshot_namespace_object(namespace_object, context, graph);
    }
    if let Object::VectorObject(vector) = object {
        return snapshot_vector_object(vector, context, graph);
    }
    if let Some((script, unit_id, script_index)) = loaded_script_global_identity(context, object) {
        return snapshot_script_global(script, unit_id, script_index, context, graph);
    }
    let classes = context.avm2.classes();
    if matches!(object, Object::ArrayObject(_)) {
        Avm2ObjectNodeCodec {
            object_class: classes.object,
            array_class: classes.array,
            array: true,
            event_dispatcher: false,
            uncaught_error_events: false,
        }
        .object_node(object, context, graph)
    } else if let Object::ScriptObject(script_object) = object {
        if script_object.base().instance_class() == classes.eventdispatcher.inner_class_definition()
        {
            Avm2ObjectNodeCodec {
                object_class: classes.eventdispatcher,
                array_class: classes.array,
                array: false,
                event_dispatcher: true,
                uncaught_error_events: false,
            }
            .object_node(object, context, graph)
        } else if script_object.base().instance_class()
            == classes.uncaughterrorevents.inner_class_definition()
        {
            Avm2ObjectNodeCodec {
                object_class: classes.uncaughterrorevents,
                array_class: classes.array,
                array: false,
                event_dispatcher: false,
                uncaught_error_events: true,
            }
            .object_node(object, context, graph)
        } else if script_object.base().instance_class() == classes.object.inner_class_definition() {
            Avm2ObjectNodeCodec {
                object_class: classes.object,
                array_class: classes.array,
                array: false,
                event_dispatcher: false,
                uncaught_error_events: false,
            }
            .object_node(object, context, graph)
        } else {
            snapshot_custom_script_object(script_object, context, graph)
        }
    } else {
        Avm2ObjectNodeCodec {
            object_class: classes.object,
            array_class: classes.array,
            array: false,
            event_dispatcher: false,
            uncaught_error_events: false,
        }
        .object_node(object, context, graph)
    }
}

fn text_rotation_name(value: TextRotationValue) -> &'static str {
    match value {
        TextRotationValue::Auto => "auto",
        TextRotationValue::Rotate0 => "rotate0",
        TextRotationValue::Rotate90 => "rotate90",
        TextRotationValue::Rotate180 => "rotate180",
        TextRotationValue::Rotate270 => "rotate270",
    }
}

fn parse_text_rotation(value: &str) -> Option<TextRotationValue> {
    match value {
        "auto" => Some(TextRotationValue::Auto),
        "rotate0" => Some(TextRotationValue::Rotate0),
        "rotate90" => Some(TextRotationValue::Rotate90),
        "rotate180" => Some(TextRotationValue::Rotate180),
        "rotate270" => Some(TextRotationValue::Rotate270),
        _ => None,
    }
}

fn text_baseline_name(value: TextBaselineValue) -> &'static str {
    match value {
        TextBaselineValue::Ascent => "ascent",
        TextBaselineValue::Descent => "descent",
        TextBaselineValue::IdeographicBottom => "ideographic_bottom",
        TextBaselineValue::IdeographicCenter => "ideographic_center",
        TextBaselineValue::IdeographicTop => "ideographic_top",
        TextBaselineValue::Roman => "roman",
        TextBaselineValue::UseDominantBaseline => "use_dominant_baseline",
    }
}

fn parse_text_baseline(value: &str) -> Option<TextBaselineValue> {
    match value {
        "ascent" => Some(TextBaselineValue::Ascent),
        "descent" => Some(TextBaselineValue::Descent),
        "ideographic_bottom" => Some(TextBaselineValue::IdeographicBottom),
        "ideographic_center" => Some(TextBaselineValue::IdeographicCenter),
        "ideographic_top" => Some(TextBaselineValue::IdeographicTop),
        "roman" => Some(TextBaselineValue::Roman),
        "use_dominant_baseline" => Some(TextBaselineValue::UseDominantBaseline),
        _ => None,
    }
}

fn text_line_creation_result_name(value: TextLineCreationResultValue) -> &'static str {
    match value {
        TextLineCreationResultValue::Complete => "complete",
        TextLineCreationResultValue::Emergency => "emergency",
        TextLineCreationResultValue::InsufficientWidth => "insufficient_width",
        TextLineCreationResultValue::Success => "success",
    }
}

fn parse_text_line_creation_result(value: &str) -> Option<TextLineCreationResultValue> {
    match value {
        "complete" => Some(TextLineCreationResultValue::Complete),
        "emergency" => Some(TextLineCreationResultValue::Emergency),
        "insufficient_width" => Some(TextLineCreationResultValue::InsufficientWidth),
        "success" => Some(TextLineCreationResultValue::Success),
        _ => None,
    }
}

fn snapshot_content_element_object<'gc>(
    content_element: ContentElementObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let (element_kind, text, children, graphic, element_width, element_height) =
        match &*content_element.element_data() {
            ElementData::Text { text } => (
                "text",
                text.map(|value| SnapshotString::from_wstr(value.as_wstr()).to_json_value())
                    .unwrap_or(serde_json::Value::Null),
                Vec::new(),
                None,
                None,
                None,
            ),
            ElementData::Group { elements } => (
                "group",
                serde_json::Value::Null,
                elements.clone(),
                None,
                None,
                None,
            ),
            ElementData::Graphic {
                graphic,
                element_width,
                element_height,
            } => (
                "graphic",
                serde_json::Value::Null,
                Vec::new(),
                *graphic,
                Some(*element_width),
                Some(*element_height),
            ),
            ElementData::Invalid => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
    let class_name = match element_kind {
        "text" => "TextElement",
        "group" => "GroupElement",
        "graphic" => "GraphicElement",
        _ => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
    };
    let class = resolve_fte_playerglobal_class(context, class_name)
        .map_err(|_| PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let base = ScriptObjectWrapper(content_element.gc_base());
    if base.instance_class() != class.inner_class_definition()
        || !base
            .proto()
            .is_some_and(|prototype| Object::ptr_eq(prototype, class.prototype()))
        || base.values().iter().next().is_some()
    {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let (id, is_new) = graph.begin_node(content_element.0, CONTENT_ELEMENT_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }
    let element_format = content_element
        .element_format()
        .map(|format| snapshot_object_root(Object::ElementFormatObject(format), context, graph))
        .transpose()?;
    let event_mirror = content_element
        .event_mirror()
        .map(|event_mirror| snapshot_object_root(event_mirror, context, graph))
        .transpose()?;
    let graphic = graphic
        .map(|graphic| {
            if graphic.as_stage_object().is_none() {
                return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
            }
            snapshot_object_root(graphic, context, graph)
        })
        .transpose()?;
    let mut strong_refs = Vec::new();
    strong_refs.extend(element_format);
    strong_refs.extend(event_mirror);
    strong_refs.extend(graphic);
    let mut child_nodes = Vec::with_capacity(children.len());
    for child in children {
        let child = snapshot_object_root(Object::ContentElementObject(child), context, graph)?;
        strong_refs.push(child);
        child_nodes.push(child.get());
    }
    let mut slots = Vec::with_capacity(base.vtable().slot_count());
    for index in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(index), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(serde_json::json!({
            "index":index,
            "value":value.to_json_value(),
        }));
    }
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"content_element_object",
            "element_kind":element_kind,
            "text":text,
            "children":child_nodes,
            "element_format":element_format.map(NodeId::get),
            "event_mirror":event_mirror.map(NodeId::get),
            "graphic":graphic.map(NodeId::get),
            "element_width":element_width,
            "element_height":element_height,
            "slots":slots,
            "text_rotation":text_rotation_name(content_element.text_rotation()),
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_text_block_object<'gc>(
    text_block: TextBlockObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    if !text_block.baseline_font_size().is_finite() {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let class = resolve_fte_playerglobal_class(context, "TextBlock")
        .map_err(|_| PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let base = ScriptObjectWrapper(text_block.gc_base());
    if base.instance_class() != class.inner_class_definition()
        || !base
            .proto()
            .is_some_and(|prototype| Object::ptr_eq(prototype, class.prototype()))
        || base.values().iter().next().is_some()
        || base.vtable().slot_count() != 0
    {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let (id, is_new) = graph.begin_node(text_block.0, TEXT_BLOCK_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }
    let content = text_block
        .content()
        .map(|content| snapshot_object_root(Object::ContentElementObject(content), context, graph))
        .transpose()?;
    let first_line = text_block
        .first_line()
        .map(|line| {
            line.object2()
                .map(Object::StageObject)
                .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)
                .and_then(|object| snapshot_object_root(object, context, graph))
        })
        .transpose()?;
    let baseline_font_description = text_block
        .baseline_font_description()
        .map(|font_description| {
            snapshot_object_root(
                Object::FontDescriptionObject(font_description),
                context,
                graph,
            )
        })
        .transpose()?;
    let tab_stops = text_block
        .tab_stops()
        .map(|tab_stops| snapshot_object_root(Object::VectorObject(tab_stops), context, graph))
        .transpose()?;
    let text_justifier = text_block
        .text_justifier()
        .map(|justifier| snapshot_text_justifier_object(justifier, context, graph))
        .transpose()?;
    let creation_result = text_block
        .text_line_creation_result()
        .map(text_line_creation_result_name);
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"text_block_object",
            "apply_non_linear_font_scaling":text_block.apply_non_linear_font_scaling(),
            "baseline_font_size":text_block.baseline_font_size(),
            "baseline_zero":text_baseline_name(text_block.baseline_zero()),
            "bidi_level":text_block.bidi_level(),
            "line_rotation":text_rotation_name(text_block.line_rotation()),
            "text_line_creation_result":creation_result,
            "content":content.map(NodeId::get),
            "first_line":first_line.map(NodeId::get),
            "baseline_font_description":baseline_font_description.map(NodeId::get),
            "tab_stops":tab_stops.map(NodeId::get),
            "text_justifier":text_justifier.map(NodeId::get),
        }),
        content
            .into_iter()
            .chain(first_line)
            .chain(baseline_font_description)
            .chain(tab_stops)
            .chain(text_justifier)
            .collect(),
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_tab_stop_object<'gc>(
    tab_stop: TabStopObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let class = resolve_fte_playerglobal_class(context, "TabStop")
        .map_err(|_| PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let base = ScriptObjectWrapper(tab_stop.gc_base());
    if base.instance_class() != class.inner_class_definition()
        || !base
            .proto()
            .is_some_and(|prototype| Object::ptr_eq(prototype, class.prototype()))
        || base.values().iter().next().is_some()
        || !tab_stop.position().is_finite()
        || tab_stop.position() < 0.0
    {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let (id, is_new) = graph.begin_node(tab_stop.0, TAB_STOP_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }
    let mut strong_refs = Vec::new();
    let mut slots = Vec::with_capacity(base.vtable().slot_count());
    for index in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(index), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(serde_json::json!({
            "index":index,
            "value":value.to_json_value(),
        }));
    }
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"tab_stop_object",
            "alignment":snapshot_avm2_enum(tab_stop.alignment(), context),
            "position":tab_stop.position(),
            "decimal_alignment_token":SnapshotString::from_wstr(tab_stop.decimal_alignment_token().as_wstr()).to_json_value(),
            "slots":slots,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_text_justifier_object<'gc>(
    justifier: Object<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let Object::ScriptObject(script_object) = justifier else {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    };
    let base = script_object.base();
    let class_name = ["SpaceJustifier", "EastAsianJustifier"]
        .into_iter()
        .find(|name| {
            resolve_fte_playerglobal_class(context, name)
                .is_ok_and(|class| base.instance_class() == class.inner_class_definition())
        })
        .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let class = resolve_fte_playerglobal_class(context, class_name)
        .map_err(|_| PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let base = ScriptObjectWrapper(script_object.0);
    if !base
        .proto()
        .is_some_and(|prototype| Object::ptr_eq(prototype, class.prototype()))
        || base.values().iter().next().is_some()
    {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let (id, is_new) = graph.begin_node(script_object.0, TEXT_JUSTIFIER_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }
    let mut strong_refs = Vec::new();
    let mut slots = Vec::with_capacity(base.vtable().slot_count());
    for index in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(index), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(serde_json::json!({
            "index":index,
            "value":value.to_json_value(),
        }));
    }
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"text_justifier_object",
            "class_name":class_name,
            "slots":slots,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_avm2_enum<'gc, T: Avm2StrRepresentable>(
    value: T,
    context: &mut UpdateContext<'gc>,
) -> serde_json::Value {
    SnapshotString::from_wstr(value.as_avm2_str(context).as_wstr()).to_json_value()
}

fn snapshot_font_description_object<'gc>(
    font_description: FontDescriptionObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let class = resolve_fte_playerglobal_class(context, "FontDescription")
        .map_err(|_| PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let base = ScriptObjectWrapper(font_description.gc_base());
    if base.instance_class() != class.inner_class_definition()
        || !base
            .proto()
            .is_some_and(|prototype| Object::ptr_eq(prototype, class.prototype()))
        || base.values().iter().next().is_some()
    {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let (id, is_new) = graph.begin_node(font_description.0, FONT_DESCRIPTION_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }
    let mut strong_refs = Vec::new();
    let mut slots = Vec::with_capacity(base.vtable().slot_count());
    for index in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(index), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(serde_json::json!({"index":index,"value":value.to_json_value()}));
    }
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"font_description_object",
            "font_name":SnapshotString::from_wstr(font_description.font_name().as_wstr()).to_json_value(),
            "font_weight":snapshot_avm2_enum(font_description.font_weight(), context),
            "font_posture":snapshot_avm2_enum(font_description.font_posture(), context),
            "font_lookup":snapshot_avm2_enum(font_description.font_lookup(), context),
            "rendering_mode":snapshot_avm2_enum(font_description.rendering_mode(), context),
            "cff_hinting":snapshot_avm2_enum(font_description.cff_hinting(), context),
            "locked":font_description.locked(),
            "slots":slots,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_element_format_object<'gc>(
    element_format: ElementFormatObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let class = resolve_fte_playerglobal_class(context, "ElementFormat")
        .map_err(|_| PlayerStateGraphError::UnsupportedRuntimeNode)?;
    let base = ScriptObjectWrapper(element_format.gc_base());
    if base.instance_class() != class.inner_class_definition()
        || !base
            .proto()
            .is_some_and(|prototype| Object::ptr_eq(prototype, class.prototype()))
        || base.values().iter().next().is_some()
    {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let (id, is_new) = graph.begin_node(element_format.0, ELEMENT_FORMAT_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }
    let font_description = snapshot_object_root(
        Object::FontDescriptionObject(element_format.font_description()),
        context,
        graph,
    )?;
    if !element_format.alpha().is_finite()
        || !element_format.baseline_shift().is_finite()
        || !element_format.font_size().is_finite()
        || !element_format.tracking_left().is_finite()
        || !element_format.tracking_right().is_finite()
    {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let color = element_format.color();
    let mut strong_refs = vec![font_description];
    let mut slots = Vec::with_capacity(base.vtable().slot_count());
    for index in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(index), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(serde_json::json!({"index":index,"value":value.to_json_value()}));
    }
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"element_format_object",
            "font_description":font_description.get(),
            "alignment_baseline":snapshot_avm2_enum(element_format.alignment_baseline(), context),
            "alpha":element_format.alpha(),
            "baseline_shift":element_format.baseline_shift(),
            "break_opportunity":snapshot_avm2_enum(element_format.break_opportunity(), context),
            "color":[color.r,color.g,color.b,color.a],
            "digit_case":snapshot_avm2_enum(element_format.digit_case(), context),
            "digit_width":snapshot_avm2_enum(element_format.digit_width(), context),
            "dominant_baseline":snapshot_avm2_enum(element_format.dominant_baseline(), context),
            "font_size":element_format.font_size(),
            "kerning":snapshot_avm2_enum(element_format.kerning(), context),
            "ligature_level":snapshot_avm2_enum(element_format.ligature_level(), context),
            "locale":SnapshotString::from_wstr(element_format.locale().as_wstr()).to_json_value(),
            "text_rotation":snapshot_avm2_enum(element_format.text_rotation(), context),
            "tracking_left":element_format.tracking_left(),
            "tracking_right":element_format.tracking_right(),
            "typographic_case":snapshot_avm2_enum(element_format.typographic_case(), context),
            "locked":element_format.locked(),
            "slots":slots,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}

fn snapshot_text_line_stage_object<'gc>(
    stage_object: StageObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let DisplayObject::TextLine(text_line) = stage_object.display_object() else {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    };
    let fallback = text_line.fallback();
    let fallback_matrix = fallback.base().matrix();
    let fallback_color = fallback.base().color_transform();
    let unsupported_links = text_line.parent().is_some();
    let unsupported_fallback = !fallback.is_fte()
        || fallback.variable().is_some()
        || fallback.style_sheet_avm1().is_some()
        || fallback.style_sheet_avm2().is_some()
        || fallback.is_html()
        || !fallback.visible()
        || fallback.name().is_some()
        || fallback_matrix.a != 1.0
        || fallback_matrix.b != 0.0
        || fallback_matrix.c != 0.0
        || fallback_matrix.d != 1.0
        || fallback_matrix.tx != swf::Twips::ZERO
        || fallback_matrix.ty != swf::Twips::ZERO
        || fallback_color.r_multiply != swf::Fixed8::ONE
        || fallback_color.g_multiply != swf::Fixed8::ONE
        || fallback_color.b_multiply != swf::Fixed8::ONE
        || fallback_color.a_multiply != swf::Fixed8::ONE
        || fallback_color.r_add != 0
        || fallback_color.g_add != 0
        || fallback_color.b_add != 0
        || fallback_color.a_add != 0
        || !text_format_is_finite(&fallback.new_text_format());
    if unsupported_links || unsupported_fallback {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let default_format = snapshot_text_format(&fallback.new_text_format());
    let fallback_spans = fallback.spans();
    let spans = fallback_spans.iter_spans().collect::<Vec<_>>();
    let unsupported_spans = spans
        .iter()
        .any(|span| span.3.image.is_some() || !text_format_is_finite(&span.3.get_text_format()));
    if unsupported_spans {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let fallback_span_formats = spans
        .into_iter()
        .map(|(start, end, _, span)| {
            serde_json::json!({
                "start":start,
                "end":end,
                "format":snapshot_text_format(&span.get_text_format()),
            })
        })
        .collect::<Vec<_>>();
    let base = ScriptObjectWrapper(stage_object.gc_base());
    let class = context.avm2.classes().textline;
    let class_matches = base.instance_class() == class.inner_class_definition();
    let prototype_matches = base
        .proto()
        .is_some_and(|prototype| Object::ptr_eq(prototype, class.prototype()));
    let has_properties = base.values().iter().next().is_some();
    if !class_matches || !prototype_matches || has_properties {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let display_base = stage_object.display_object().base();
    let matrix = display_base.matrix();
    let color = display_base.color_transform();
    let unsupported_display = !stage_object.display_object().visible()
        || stage_object.display_object().name().is_some()
        || matrix.a != 1.0
        || matrix.b != 0.0
        || matrix.c != 0.0
        || matrix.d != 1.0
        || matrix.tx != swf::Twips::ZERO
        || matrix.ty != swf::Twips::ZERO
        || color.r_multiply != swf::Fixed8::ONE
        || color.g_multiply != swf::Fixed8::ONE
        || color.b_multiply != swf::Fixed8::ONE
        || color.a_multiply != swf::Fixed8::ONE
        || color.r_add != 0
        || color.g_add != 0
        || color.b_add != 0
        || color.a_add != 0;
    if unsupported_display {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    }
    let movie_data = graph.add_swf_movie_data(
        text_line
            .movie()
            .snapshot()
            .map_err(|_| PlayerStateGraphError::UnsupportedRuntimeNode)?,
    )?;
    let (id, is_new) = graph.begin_node(stage_object.0, TEXT_LINE_STAGE_OBJECT_TYPE_TAG)?;
    if !is_new {
        return Ok(id);
    }
    let validity = match text_line.validity() {
        TextLineValidity::Valid => serde_json::json!({"kind":"valid"}),
        TextLineValidity::Invalid => serde_json::json!({"kind":"invalid"}),
        TextLineValidity::Static => serde_json::json!({"kind":"static"}),
        TextLineValidity::PossiblyInvalid => serde_json::json!({"kind":"possibly_invalid"}),
        TextLineValidity::UserInvalid(value) => serde_json::json!({
            "kind":"user_invalid",
            "value":SnapshotString::from_wstr(value.as_wstr()).to_json_value(),
        }),
    };
    let mut strong_refs = Vec::new();
    let text_block = text_line
        .text_block()
        .map(|block| snapshot_object_root(Object::TextBlockObject(block), context, graph))
        .transpose()?;
    let previous_line = text_line
        .previous_line()
        .map(|line| {
            line.object2()
                .map(Object::StageObject)
                .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)
                .and_then(|object| snapshot_object_root(object, context, graph))
        })
        .transpose()?;
    let next_line = text_line
        .next_line()
        .map(|line| {
            line.object2()
                .map(Object::StageObject)
                .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)
                .and_then(|object| snapshot_object_root(object, context, graph))
        })
        .transpose()?;
    strong_refs.extend(text_block);
    strong_refs.extend(previous_line);
    strong_refs.extend(next_line);
    let mut slots = Vec::with_capacity(base.vtable().slot_count());
    for index in 0..base.vtable().slot_count() {
        let value = Avm2ValueSnapshot::capture(base.get_slot(index), |child| {
            snapshot_object_root(child, context, graph)
        })?;
        if let Avm2ValueSnapshot::Object(child) = value {
            strong_refs.push(child);
        }
        slots.push(serde_json::json!({
            "index":index,
            "value":value.to_json_value(),
        }));
    }
    graph.complete_node(
        id,
        serde_json::json!({
            "kind":"text_line_stage_object",
            "movie_data":movie_data.get(),
            "text_block":text_block.map(NodeId::get),
            "previous_line":previous_line.map(NodeId::get),
            "next_line":next_line.map(NodeId::get),
            "validity":validity,
            "hide_block_from_script":text_line.hide_block_from_script(),
            "specified_width":text_line.specified_width(),
            "raw_text_length":text_line.raw_text_length(),
            "begin_index":text_line.begin_index(),
            "end_index":text_line.end_index(),
            "line_index":text_line.line_index(),
            "fallback_text":SnapshotString::from_wstr(fallback.text().as_wstr()).to_json_value(),
            "fallback_format":default_format,
            "fallback_span_formats":fallback_span_formats,
            "fallback_width":fallback.width(),
            "fallback_height":fallback.height(),
            "slots":slots,
        }),
        strong_refs,
        Vec::new(),
    )?;
    Ok(id)
}
