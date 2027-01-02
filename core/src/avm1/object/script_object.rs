use crate::avm1::activation::Activation;
use crate::avm1::error::Error;
use crate::avm1::function::{ExecutionName, ExecutionReason, FunctionObject};
use crate::avm1::globals::bevel_filter::{BevelFilter, BevelFilterRestoreState, BevelFilterType};
use crate::avm1::globals::blur_filter::BlurFilter;
use crate::avm1::globals::color_matrix_filter::ColorMatrixFilter;
use crate::avm1::globals::color_transform::ColorTransformObject;
use crate::avm1::globals::convolution_filter::{
    ConvolutionFilter, ConvolutionFilterArchiveState, ConvolutionFilterRestoreState,
};
use crate::avm1::globals::date::Date;
use crate::avm1::globals::displacement_map_filter::{
    DisplacementMapFilter, DisplacementMapFilterArchiveState, DisplacementMapFilterRestoreState,
};
use crate::avm1::globals::drop_shadow_filter::{DropShadowFilter, DropShadowFilterRestoreState};
use crate::avm1::globals::file_reference::{
    FileReferenceArchiveState, FileReferenceObject, FileReferenceRestoreState,
};
use crate::avm1::globals::glow_filter::GlowFilter;
use crate::avm1::globals::gradient_filter::{
    GradientFilter, GradientFilterArchiveState, GradientFilterRestoreState,
};
use crate::avm1::globals::local_connection::{LocalConnection, LocalConnectionRestoreState};
use crate::avm1::globals::netconnection::{NetConnection, NetConnectionRestoreState};
use crate::avm1::globals::shared_object::SharedObject;
use crate::avm1::globals::sound::Sound;
use crate::avm1::globals::style_sheet::StyleSheetObject;
use crate::avm1::globals::text_snapshot::TextSnapshotObject;
use crate::avm1::globals::transform::TransformObject;
use crate::avm1::globals::xml::{Xml, XmlRestoreBackup, XmlStatus};
use crate::avm1::globals::xml_socket::{XmlSocket, XmlSocketRestoreState};
use crate::avm1::object::{BoxedF64, NativeObject, stage_object};
use crate::avm1::object_reference::MovieClipReference;
use crate::avm1::property::{Attribute, Property};
use crate::avm1::property_map::{Entry, PropertyMap};
use crate::avm1::runtime::TextFormatSnapshot;
use crate::avm1::xml::XmlNodeRestoreBackup;
use crate::avm1::{Avm1ValueSnapshot, ObjectPtr, Value};
use crate::backend::audio::{SoundHandle, SoundInstanceHandle};
use crate::bitmap::bitmap_data::{BitmapData, BitmapDataArchiveState, BitmapDataRestoreState};
use crate::context::UpdateContext;
use crate::display_object::{DisplayObject, TDisplayObject as _};
use crate::ecma_conversions::f64_to_wrapping_i32;
use crate::html::StyleSheet;
use crate::html::TextFormat;
use crate::player_state::{
    NodeId, PlayerStateGraphBuilder, PlayerStateGraphError, PlayerStateNodeCodec,
    PlayerStateRestoreError, RestoredPlayerGraph, RuntimeNodeRecord, SnapshotString,
};
use crate::streams::{NetStream, NetStreamRestoreState};
use crate::string::{AvmString, StringContext, WStr};
use core::{fmt, mem};
use fnv::FnvHashMap;
use gc_arena::lock::RefLock;
use gc_arena::{Collect, DynamicRoot, DynamicRootSet, Gc, GcWeak, Mutation, Rootable};
use ruffle_macros::istr;
use ruffle_wstr::WString;
use serde_json::json;
use std::cell::{Cell, Ref, RefCell};

use super::super_object::SuperObject;

#[derive(Clone, Collect)]
#[collect(no_drop)]
pub struct Watcher<'gc> {
    callback: Object<'gc>,
    user_data: Value<'gc>,
}

impl<'gc> Watcher<'gc> {
    fn new(callback: Object<'gc>, user_data: Value<'gc>) -> Self {
        Self {
            callback,
            user_data,
        }
    }

    fn call(
        &self,
        activation: &mut Activation<'_, 'gc>,
        property_id: u32,
        name: AvmString<'gc>,
        old_value: Value<'gc>,
        new_value: Value<'gc>,
        this: Object<'gc>,
    ) -> Result<Value<'gc>, Error<'gc>> {
        let args = [Value::String(name), old_value, new_value, self.user_data];
        let exec = self.callback.as_function().unwrap();
        exec.exec(
            ExecutionName::Dynamic(name),
            activation,
            this.into(),
            0,
            &args,
            ExecutionReason::PropertyCall { property_id },
            self.callback,
        )
    }
}

#[derive(Copy, Clone, Collect)]
#[collect(no_drop)]
pub struct Object<'gc>(Gc<'gc, RefLock<ObjectData<'gc>>>);

/// Stable snapshot tag shared by AVM1 script objects and native wrappers.
pub(crate) const OBJECT_SNAPSHOT_TYPE_TAG: &str = "avm1.object.v1";
pub(crate) const BITMAP_DATA_SNAPSHOT_TYPE_TAG: &str = "avm1.bitmap_data.v1";
/// Snapshot tag for an AVM1 MovieClip wrapper whose native side is rebound to a display clip.
pub(crate) const DISPLAY_OBJECT_SNAPSHOT_TYPE_TAG: &str = "avm1.display_object.v1";
pub(crate) const VIDEO_SNAPSHOT_TYPE_TAG: &str = "avm1.video.v1";
/// Snapshot tag for an AVM1 Button wrapper.
pub(crate) const BUTTON_SNAPSHOT_TYPE_TAG: &str = "avm1.button.v1";
/// Snapshot tag for an AVM1 EditText wrapper.
pub(crate) const EDIT_TEXT_SNAPSHOT_TYPE_TAG: &str = "avm1.edit_text.v1";
/// Snapshot tag for an AVM1 bytecode-backed function object.
pub(crate) const FUNCTION_OBJECT_SNAPSHOT_TYPE_TAG: &str = "avm1.function_object.v1";
/// Snapshot tag for a native callable resolved from a target Player's globals.
pub(crate) const EXTERNAL_FUNCTION_SNAPSHOT_TYPE_TAG: &str = "avm1.external_function.v1";
/// Snapshot tag for a distinct runtime-created wrapper around native code that
/// is rebound through a canonical external callable node.
pub(crate) const NATIVE_FUNCTION_ALIAS_SNAPSHOT_TYPE_TAG: &str = "avm1.native_function_alias.v1";

#[derive(Copy, Clone, Collect)]
#[collect(no_drop)]
pub struct ObjectWeak<'gc>(GcWeak<'gc, RefLock<ObjectData<'gc>>>);

impl<'gc> ObjectWeak<'gc> {
    pub fn upgrade(self, mc: &Mutation<'gc>) -> Option<Object<'gc>> {
        self.0.upgrade(mc).map(Object)
    }

    /// Register a live weak object edge in a snapshot graph.
    pub(crate) fn snapshot_node_id(
        self,
        mc: &Mutation<'gc>,
        graph: &mut PlayerStateGraphBuilder,
    ) -> Result<Option<NodeId>, PlayerStateGraphError> {
        if self.0.upgrade(mc).is_some() {
            graph.weak_ref(self.0)
        } else {
            Ok(None)
        }
    }
}

impl fmt::Debug for ObjectWeak<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObjectWeak")
            .field("ptr", &GcWeak::as_ptr(self.0))
            .finish()
    }
}

#[derive(Clone)]
#[expect(clippy::type_complexity)]
pub struct ObjectHandle(DynamicRoot<Rootable![RefLock<ObjectData<'_>>]>);

impl ObjectHandle {
    pub fn stash<'gc>(context: &UpdateContext<'gc>, this: Object<'gc>) -> Self {
        Self(context.dynamic_root.stash(context.gc(), this.0))
    }

    pub fn fetch<'gc>(&self, context: &UpdateContext<'gc>) -> Object<'gc> {
        Object(context.dynamic_root.fetch(&self.0))
    }

    /// Fetch through the Player-owned dynamic root set without constructing an
    /// `UpdateContext` (used by paused state-archive capture).
    pub(crate) fn fetch_from_root_set<'gc>(&self, roots: &DynamicRootSet<'gc>) -> Object<'gc> {
        Object(roots.fetch(&self.0))
    }

    /// Stash a restored object in the Player-owned dynamic root set.
    pub(crate) fn stash_in_root_set<'gc>(
        mc: &Mutation<'gc>,
        roots: &DynamicRootSet<'gc>,
        object: Object<'gc>,
    ) -> Self {
        Self(roots.stash(mc, object.0))
    }
}

#[derive(Collect)]
#[collect(no_drop)]
struct ObjectData<'gc> {
    native: NativeObject<'gc>,
    properties: PropertyMap<'gc, Property<'gc>>,
    interfaces: Option<Vec<Object<'gc>>>,
    watchers: PropertyMap<'gc, Watcher<'gc>>,
}

/// Checkpoint mutable base state for an AVM1 object reachable from a global root.
#[derive(Collect)]
#[collect(no_drop)]
struct SoundWrapperStateRestoreBackup<'gc> {
    sound: Sound<'gc>,
    position: u32,
    duration: Option<u32>,
    #[collect(require_static)]
    source: Option<SoundHandle>,
    #[collect(require_static)]
    instance: Option<SoundInstanceHandle>,
}

#[derive(Collect)]
#[collect(no_drop)]
struct BitmapDataStateRestoreBackup<'gc> {
    bitmap_data: BitmapData<'gc>,
    #[collect(require_static)]
    state: BitmapDataRestoreState,
}

#[derive(Collect)]
#[collect(no_drop)]
pub(crate) struct ObjectStateRestoreBackup<'gc> {
    object: Object<'gc>,
    native: NativeObject<'gc>,
    date_payload: Option<(Gc<'gc, Cell<Date>>, u64)>,
    bevel_filter_payload: Option<(BevelFilter<'gc>, BevelFilterRestoreState)>,
    blur_filter_payload: Option<(BlurFilter<'gc>, (u64, u64, i32))>,
    color_matrix_filter_payload: Option<(ColorMatrixFilter<'gc>, [u32; 4 * 5])>,
    glow_filter_payload: Option<(GlowFilter<'gc>, (u32, u8, i32, bool, bool, u64, u64, u16))>,
    gradient_filter_payload: Option<(GradientFilter<'gc>, GradientFilterRestoreState)>,
    bitmap_data_payload: Option<BitmapDataStateRestoreBackup<'gc>>,
    displacement_map_filter_payload: Option<(
        DisplacementMapFilter<'gc>,
        DisplacementMapFilterRestoreState<'gc>,
    )>,
    drop_shadow_filter_payload: Option<(DropShadowFilter<'gc>, DropShadowFilterRestoreState)>,
    convolution_filter_payload: Option<(ConvolutionFilter<'gc>, ConvolutionFilterRestoreState)>,
    color_transform_payload: Option<(Gc<'gc, ColorTransformObject>, [u64; 8])>,
    text_format_payload: Option<(Gc<'gc, RefCell<TextFormat>>, TextFormat)>,
    shared_object_payload: Option<(Gc<'gc, RefCell<SharedObject>>, SharedObject)>,
    sound_payload: Option<SoundWrapperStateRestoreBackup<'gc>>,
    style_sheet_payload: Option<StyleSheet<'gc>>,
    #[collect(require_static)]
    style_sheet_styles: Option<FnvHashMap<WString, TextFormat>>,
    xml_payload: Option<XmlRestoreBackup<'gc>>,
    xml_node_payload: Vec<XmlNodeRestoreBackup<'gc>>,
    xml_socket_payload: Option<(XmlSocket<'gc>, XmlSocketRestoreState)>,
    file_reference_payload: Option<(FileReferenceObject<'gc>, FileReferenceRestoreState<'gc>)>,
    net_connection_payload: Option<(NetConnection<'gc>, NetConnectionRestoreState)>,
    local_connection_payload: Option<(LocalConnection<'gc>, LocalConnectionRestoreState)>,
    net_stream_payload: Option<(NetStream<'gc>, NetStreamRestoreState<'gc>)>,
    properties: PropertyMap<'gc, Property<'gc>>,
    interfaces: Option<Vec<Object<'gc>>>,
    watchers: PropertyMap<'gc, Watcher<'gc>>,
}

impl<'gc> ObjectStateRestoreBackup<'gc> {
    pub(crate) fn capture_reachable(
        roots: impl IntoIterator<Item = Object<'gc>>,
        renderer: &mut dyn ruffle_render::backend::RenderBackend,
    ) -> Vec<Self> {
        let mut pending = roots.into_iter().collect::<Vec<_>>();
        let mut seen = std::collections::HashSet::new();
        let mut backups = Vec::new();
        while let Some(object) = pending.pop() {
            if !seen.insert(object.snapshot_identity()) {
                continue;
            }
            let data = object.0.borrow();
            for (_, property) in data.properties.iter_in_insertion_order() {
                if let Value::Object(child) = property.data() {
                    pending.push(child);
                }
                pending.extend(property.getter());
                pending.extend(property.setter());
            }
            if let Some(interfaces) = &data.interfaces {
                pending.extend(interfaces.iter().copied());
            }
            for (_, watcher) in data.watchers.iter_in_insertion_order() {
                pending.push(watcher.callback);
                if let Value::Object(child) = watcher.user_data {
                    pending.push(child);
                }
            }
            let native = data.native;
            let (xml_payload, xml_node_payload) = match native {
                NativeObject::Xml(xml) => {
                    let payload = xml.capture_restore_backup();
                    pending.extend(payload.related_objects());
                    (Some(payload), Vec::new())
                }
                NativeObject::XmlNode(node) => {
                    let payload = XmlNodeRestoreBackup::capture_component(node);
                    for node_backup in &payload {
                        pending.extend(node_backup.related_objects());
                    }
                    (None, payload)
                }
                _ => (None, Vec::new()),
            };
            backups.push(Self {
                object,
                native,
                date_payload: match native {
                    NativeObject::Date(date) => Some((date, date.get().time().to_bits())),
                    _ => None,
                },
                bevel_filter_payload: match native {
                    NativeObject::BevelFilter(filter) => Some((filter, filter.snapshot_state())),
                    _ => None,
                },
                blur_filter_payload: match native {
                    NativeObject::BlurFilter(filter) => Some((filter, filter.snapshot_state())),
                    _ => None,
                },
                color_matrix_filter_payload: match native {
                    NativeObject::ColorMatrixFilter(filter) => {
                        Some((filter, filter.snapshot_state()))
                    }
                    _ => None,
                },
                glow_filter_payload: match native {
                    NativeObject::GlowFilter(filter) => Some((filter, filter.snapshot_state())),
                    _ => None,
                },
                gradient_filter_payload: match native {
                    NativeObject::GradientBevelFilter(filter)
                    | NativeObject::GradientGlowFilter(filter) => {
                        Some((filter, filter.snapshot_state()))
                    }
                    _ => None,
                },
                bitmap_data_payload: match native {
                    NativeObject::BitmapData(bitmap_data) => Some(BitmapDataStateRestoreBackup {
                        bitmap_data,
                        state: bitmap_data.snapshot_restore_state(renderer),
                    }),
                    _ => None,
                },
                displacement_map_filter_payload: match native {
                    NativeObject::DisplacementMapFilter(filter) => {
                        Some((filter, filter.snapshot_state(renderer)))
                    }
                    _ => None,
                },
                drop_shadow_filter_payload: match native {
                    NativeObject::DropShadowFilter(filter) => {
                        Some((filter, filter.snapshot_state()))
                    }
                    _ => None,
                },
                convolution_filter_payload: match native {
                    NativeObject::ConvolutionFilter(filter) => {
                        Some((filter, filter.snapshot_state()))
                    }
                    _ => None,
                },
                color_transform_payload: match native {
                    NativeObject::ColorTransform(transform) => {
                        Some((transform, transform.snapshot_bits()))
                    }
                    _ => None,
                },
                text_format_payload: match native {
                    NativeObject::TextFormat(format) => {
                        Some((format, format.as_ref().borrow().clone()))
                    }
                    _ => None,
                },
                shared_object_payload: match native {
                    NativeObject::SharedObject(shared_object) => {
                        Some((shared_object, shared_object.as_ref().borrow().clone()))
                    }
                    _ => None,
                },
                sound_payload: match native {
                    NativeObject::Sound(sound) => Some(SoundWrapperStateRestoreBackup {
                        sound,
                        position: sound.position(),
                        duration: sound.duration(),
                        source: sound.sound(),
                        instance: sound.sound_instance(),
                    }),
                    _ => None,
                },
                style_sheet_payload: match native {
                    NativeObject::StyleSheet(style_sheet) => Some(style_sheet.style_sheet()),
                    _ => None,
                },
                style_sheet_styles: match native {
                    NativeObject::StyleSheet(style_sheet) => {
                        Some(style_sheet.style_sheet().snapshot_state())
                    }
                    _ => None,
                },
                xml_payload,
                xml_node_payload,
                xml_socket_payload: match native {
                    NativeObject::XmlSocket(socket) => Some((socket, socket.snapshot_state())),
                    _ => None,
                },
                file_reference_payload: match native {
                    NativeObject::FileReference(file_reference) => {
                        Some((file_reference, file_reference.snapshot_state()))
                    }
                    _ => None,
                },
                net_connection_payload: match native {
                    NativeObject::NetConnection(net_connection) => {
                        Some((net_connection, net_connection.snapshot_state()))
                    }
                    _ => None,
                },
                local_connection_payload: match native {
                    NativeObject::LocalConnection(local_connection) => {
                        Some((local_connection, local_connection.snapshot_state()))
                    }
                    _ => None,
                },
                net_stream_payload: match native {
                    NativeObject::NetStream(net_stream) => {
                        Some((net_stream, net_stream.snapshot_restore_state()))
                    }
                    _ => None,
                },
                properties: data.properties.clone(),
                interfaces: data.interfaces.clone(),
                watchers: data.watchers.clone(),
            });
        }
        backups
    }

    pub(crate) fn bitmap_data_archive_snapshots(&self) -> Vec<(Gc<'gc, ()>, serde_json::Value)> {
        let mut snapshots = Vec::new();
        if let Some(bitmap_data) = &self.bitmap_data_payload {
            snapshots.push((
                bitmap_data.bitmap_data.snapshot_node_pointer(),
                bitmap_data_archive_state_to_json(bitmap_data.state.clone().into()),
            ));
        }
        if let Some((_, state)) = &self.displacement_map_filter_payload
            && let Some((bitmap_data, state)) = state.map_bitmap_archive_state()
        {
            snapshots.push((
                bitmap_data.snapshot_node_pointer(),
                bitmap_data_archive_state_to_json(state),
            ));
        }
        snapshots
    }

    pub(crate) fn restore(self, mc: &Mutation<'gc>) {
        let mut data = self.object.0.borrow_mut(mc);
        data.native = self.native;
        data.properties = self.properties;
        data.interfaces = self.interfaces;
        data.watchers = self.watchers;
        drop(data);
        if let Some((date, time_bits)) = self.date_payload {
            date.set(Date::from_raw_time(f64::from_bits(time_bits)));
        }
        if let Some((filter, state)) = self.bevel_filter_payload {
            filter.restore_state(state);
        }
        if let Some((filter, state)) = self.blur_filter_payload {
            filter.restore_state(state);
        }
        if let Some((filter, state)) = self.color_matrix_filter_payload {
            filter.restore_state(state);
        }
        if let Some((filter, state)) = self.glow_filter_payload {
            filter.restore_state(state);
        }
        if let Some((filter, state)) = self.gradient_filter_payload {
            filter.restore_state(state);
        }
        if let Some(bitmap_data) = self.bitmap_data_payload {
            bitmap_data.bitmap_data.restore_state(mc, bitmap_data.state);
        }
        if let Some((filter, state)) = self.displacement_map_filter_payload {
            filter.restore_state(mc, state);
        }
        if let Some((filter, state)) = self.drop_shadow_filter_payload {
            filter.restore_state(state);
        }
        if let Some((filter, state)) = self.convolution_filter_payload {
            filter.restore_state(state);
        }
        if let Some((transform, bits)) = self.color_transform_payload {
            transform.restore_snapshot_bits(bits);
        }
        if let Some((format, snapshot)) = self.text_format_payload {
            *format.as_ref().borrow_mut() = snapshot;
        }
        if let Some((shared_object, snapshot)) = self.shared_object_payload {
            *shared_object.as_ref().borrow_mut() = snapshot;
        }
        if let Some(sound) = self.sound_payload {
            sound.sound.restore_wrapper_checkpoint_state(
                sound.position,
                sound.duration,
                sound.source,
                sound.instance,
            );
        }
        if let Some(style_sheet) = self.style_sheet_payload
            && let Some(styles) = self.style_sheet_styles
        {
            style_sheet.restore_state(styles);
        }
        if let Some(xml) = self.xml_payload {
            xml.restore(mc);
        }
        if let Some((socket, state)) = self.xml_socket_payload {
            socket.restore_state(state);
        }
        if let Some((file_reference, state)) = self.file_reference_payload {
            file_reference.restore_state(mc, state);
        }
        if let Some((net_connection, state)) = self.net_connection_payload {
            net_connection.restore_state(state);
        }
        if let Some((local_connection, state)) = self.local_connection_payload {
            local_connection.restore_state(state);
        }
        if let Some((net_stream, state)) = self.net_stream_payload {
            net_stream.restore_state(mc, state);
        }
        for node in self.xml_node_payload {
            node.restore(mc);
        }
    }
}

fn bitmap_data_archive_state_to_json(state: BitmapDataArchiveState) -> serde_json::Value {
    json!({
        "width": state.width,
        "height": state.height,
        "transparency": state.transparency,
        "disposed": state.disposed,
        "pixels": state.pixels,
    })
}

fn snapshot_bitmap_data_node<'gc>(
    bitmap_data: BitmapData<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let pointer = bitmap_data.snapshot_node_pointer();
    let (id, is_new) = graph.begin_node(pointer, BITMAP_DATA_SNAPSHOT_TYPE_TAG)?;
    if is_new {
        let payload = graph
            .bitmap_data_snapshot(pointer)
            .cloned()
            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
        graph.complete_node(id, payload, Vec::new(), Vec::new())?;
    }
    Ok(id)
}

impl fmt::Debug for Object<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Object")
            .field("ptr", &Gc::as_ptr(self.0))
            .finish()
    }
}

impl<'gc> Object<'gc> {
    /// Reserve a native callable node. Its own AVM1 properties are filled after
    /// the callable scan has reserved every native function in the global graph.
    pub(crate) fn register_external_callable(
        self,
        graph: &mut PlayerStateGraphBuilder,
    ) -> Result<Option<(NodeId, bool)>, PlayerStateGraphError> {
        let NativeObject::Function(function) = self.native_no_super() else {
            return Ok(None);
        };
        let Some(identity) = function.native_identity() else {
            return Ok(None);
        };
        let (id, is_new) = graph.begin_node(self.0, EXTERNAL_FUNCTION_SNAPSHOT_TYPE_TAG)?;
        graph.register_native_callable(identity, id);
        Ok(Some((id, is_new)))
    }

    /// Snapshot the mutable AVM1 own-property state of a reserved native
    /// callable, without attempting to serialize its Rust function pointer.
    pub(crate) fn snapshot_external_callable(
        self,
        mc: &Mutation<'gc>,
        graph: &mut PlayerStateGraphBuilder,
        id: NodeId,
    ) -> Result<(), PlayerStateGraphError> {
        let data = self.0.borrow();
        let mut strong_refs = Vec::new();
        let mut properties = Vec::new();
        for (name, property) in data.properties.iter_in_insertion_order() {
            let value = Avm1ValueSnapshot::capture(property.data(), mc, graph)?;
            if let Some(node_id) = value.strong_node_id() {
                strong_refs.push(node_id);
            }
            let getter = property
                .getter()
                .map(|object| object.snapshot_node(mc, graph))
                .transpose()?;
            if let Some(node_id) = getter {
                strong_refs.push(node_id);
            }
            let setter = property
                .setter()
                .map(|object| object.snapshot_node(mc, graph))
                .transpose()?;
            if let Some(node_id) = setter {
                strong_refs.push(node_id);
            }
            let name = SnapshotString::from_wstr(name.as_wstr());
            properties.push(json!({
                "name": {"wide": name.wide, "units": name.units},
                "value": value.to_json_value(),
                "getter": getter.map(NodeId::get),
                "setter": setter.map(NodeId::get),
                "attributes": property.attributes().bits(),
            }));
        }
        graph.complete_node(
            id,
            json!({
                "native": "external_function",
                "case_sensitive": true,
                "properties": properties,
                "interfaces": serde_json::Value::Null,
                "watchers": [],
                "function": serde_json::Value::Null,
                "function_code": serde_json::Value::Null,
            }),
            strong_refs,
            Vec::new(),
        )
    }

    pub(crate) fn snapshot_identity(self) -> usize {
        Gc::as_ptr(self.0) as usize
    }

    /// Rebind an external callable shell to the matching native implementation
    /// in the restored Player, preserving its separately restored own state.
    pub(crate) fn rebind_external_callable(self, mc: &Mutation<'gc>, source: Object<'gc>) {
        let source = source.0.borrow();
        let mut target = self.0.borrow_mut(mc);
        target.native = source.native;
    }

    /// Capture a plain AVM1 object or MovieClip/Button/EditText wrapper, recursively visiting its object edges.
    /// Other native wrappers are deliberately rejected until their native state has a codec.
    pub(crate) fn snapshot_node(
        self,
        mc: &Mutation<'gc>,
        graph: &mut PlayerStateGraphBuilder,
    ) -> Result<NodeId, PlayerStateGraphError> {
        if graph.existing_type_tag(self.0) == Some(EXTERNAL_FUNCTION_SNAPSHOT_TYPE_TAG) {
            return graph
                .existing_node_id(self.0)
                .ok_or(PlayerStateGraphError::UnknownNode);
        }
        let data = self.0.borrow();
        if let NativeObject::Super(super_object) = data.native {
            let (id, is_new) = graph.begin_node(self.0, OBJECT_SNAPSHOT_TYPE_TAG)?;
            if !is_new {
                return Ok(id);
            }
            let this_id = super_object.this().snapshot_node(mc, graph)?;
            graph.complete_node(
                id,
                json!({
                    "native": "super",
                    "case_sensitive": true,
                    "properties": [],
                    "interfaces": serde_json::Value::Null,
                    "watchers": [],
                    "function": serde_json::Value::Null,
                    "function_code": serde_json::Value::Null,
                    "super": {"this": this_id.get(), "depth": super_object.depth()},
                }),
                vec![this_id],
                Vec::new(),
            )?;
            return Ok(id);
        }
        let mut avm1_sound_source = None;
        let mut transform_reference = None;
        let mut native_refs = Vec::new();
        let mut early_node_id = None;
        let (type_tag, native_kind, case_sensitive, native_function_code, native_value) = match data
            .native
        {
            NativeObject::None => (
                OBJECT_SNAPSHOT_TYPE_TAG,
                "none",
                true,
                None,
                serde_json::Value::Null,
            ),
            NativeObject::Array(_) => (
                OBJECT_SNAPSHOT_TYPE_TAG,
                "array",
                true,
                None,
                serde_json::Value::Null,
            ),
            NativeObject::Bool(value) => {
                (OBJECT_SNAPSHOT_TYPE_TAG, "bool", true, None, json!(value))
            }
            NativeObject::Number(value) => (
                OBJECT_SNAPSHOT_TYPE_TAG,
                "number",
                true,
                None,
                json!({"bits":value.value().to_bits()}),
            ),
            NativeObject::String(value) => (
                OBJECT_SNAPSHOT_TYPE_TAG,
                "string",
                true,
                None,
                SnapshotString::from_wstr(value.as_wstr()).to_json_value(),
            ),
            NativeObject::Date(value) => (
                OBJECT_SNAPSHOT_TYPE_TAG,
                "date",
                true,
                None,
                json!({"bits":value.get().time().to_bits()}),
            ),
            NativeObject::BitmapData(bitmap_data) => {
                let bitmap_data_id = snapshot_bitmap_data_node(bitmap_data, graph)?;
                native_refs.push(bitmap_data_id);
                (
                    OBJECT_SNAPSHOT_TYPE_TAG,
                    "bitmap_data",
                    true,
                    None,
                    json!({"data": bitmap_data_id.get()}),
                )
            }
            NativeObject::ColorTransform(value) => (
                OBJECT_SNAPSHOT_TYPE_TAG,
                "color_transform",
                true,
                None,
                json!({"bits":value.snapshot_bits()}),
            ),
            NativeObject::Transform(transform) => {
                transform_reference = transform
                    .snapshot_reference()
                    .map(|reference| reference.snapshot_node(mc, graph))
                    .transpose()?;
                (
                    OBJECT_SNAPSHOT_TYPE_TAG,
                    "transform",
                    true,
                    None,
                    transform_reference
                        .map(|reference| json!({"clip_reference": reference.get()}))
                        .unwrap_or(serde_json::Value::Null),
                )
            }
            NativeObject::TextSnapshot(snapshot) => (
                OBJECT_SNAPSHOT_TYPE_TAG,
                "text_snapshot",
                true,
                None,
                json!({
                    "chunks": snapshot
                        .snapshot_chunks()
                        .iter()
                        .map(|(text, global_index)| json!({
                            "text": SnapshotString::from_wstr(text.as_wstr()).to_json_value(),
                            "global_index": global_index,
                        }))
                        .collect::<Vec<_>>(),
                }),
            ),
            NativeObject::TextFormat(format) => (
                OBJECT_SNAPSHOT_TYPE_TAG,
                "text_format",
                true,
                None,
                TextFormatSnapshot::from_format(&format.borrow()).to_json_value(),
            ),
            NativeObject::BlurFilter(filter) => {
                let (blur_x_bits, blur_y_bits, quality) = filter.snapshot_state();
                if !f64::from_bits(blur_x_bits).is_finite()
                    || !f64::from_bits(blur_y_bits).is_finite()
                    || !(0..=15).contains(&quality)
                {
                    return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
                }
                (
                    OBJECT_SNAPSHOT_TYPE_TAG,
                    "blur_filter",
                    true,
                    None,
                    json!({
                        "blur_x_bits": blur_x_bits,
                        "blur_y_bits": blur_y_bits,
                        "quality": quality,
                    }),
                )
            }
            NativeObject::ColorMatrixFilter(filter) => (
                OBJECT_SNAPSHOT_TYPE_TAG,
                "color_matrix_filter",
                true,
                None,
                json!({"matrix_bits": filter.snapshot_state()}),
            ),
            NativeObject::GlowFilter(filter) => {
                let (color, alpha, quality, inner, knockout, blur_x_bits, blur_y_bits, strength) =
                    filter.snapshot_state();
                if !f64::from_bits(blur_x_bits).is_finite()
                    || !f64::from_bits(blur_y_bits).is_finite()
                    || !(0..=15).contains(&quality)
                    || strength > 0xFF00
                {
                    return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
                }
                (
                    OBJECT_SNAPSHOT_TYPE_TAG,
                    "glow_filter",
                    true,
                    None,
                    json!({
                        "color": color,
                        "alpha": alpha,
                        "quality": quality,
                        "inner": inner,
                        "knockout": knockout,
                        "blur_x_bits": blur_x_bits,
                        "blur_y_bits": blur_y_bits,
                        "strength": strength,
                    }),
                )
            }
            NativeObject::DropShadowFilter(filter) => {
                let (
                    distance_bits,
                    angle_bits,
                    color,
                    alpha,
                    quality,
                    inner,
                    knockout,
                    blur_x_bits,
                    blur_y_bits,
                    strength,
                    hide_object,
                ) = filter.snapshot_archive_state();
                if !f64::from_bits(distance_bits).is_finite()
                    || !f64::from_bits(angle_bits).is_finite()
                    || !f64::from_bits(blur_x_bits).is_finite()
                    || !f64::from_bits(blur_y_bits).is_finite()
                    || !(0..=15).contains(&quality)
                    || strength > 0xFF00
                {
                    return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
                }
                (
                    OBJECT_SNAPSHOT_TYPE_TAG,
                    "drop_shadow_filter",
                    true,
                    None,
                    json!({
                        "distance_bits": distance_bits,
                        "angle_bits": angle_bits,
                        "color": color,
                        "alpha": alpha,
                        "quality": quality,
                        "inner": inner,
                        "knockout": knockout,
                        "blur_x_bits": blur_x_bits,
                        "blur_y_bits": blur_y_bits,
                        "strength": strength,
                        "hide_object": hide_object,
                    }),
                )
            }
            NativeObject::BevelFilter(filter) => {
                let (
                    distance_bits,
                    angle_bits,
                    highlight,
                    highlight_alpha,
                    shadow,
                    shadow_alpha,
                    quality,
                    knockout,
                    blur_x_bits,
                    blur_y_bits,
                    strength,
                    type_,
                ) = filter.snapshot_archive_state();
                if !f64::from_bits(distance_bits).is_finite()
                    || !f64::from_bits(angle_bits).is_finite()
                    || !f64::from_bits(blur_x_bits).is_finite()
                    || !f64::from_bits(blur_y_bits).is_finite()
                    || !(0..=15).contains(&quality)
                    || strength > 0xFF00
                {
                    return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
                }
                (
                    OBJECT_SNAPSHOT_TYPE_TAG,
                    "bevel_filter",
                    true,
                    None,
                    json!({
                        "distance_bits": distance_bits,
                        "angle_bits": angle_bits,
                        "highlight": highlight,
                        "highlight_alpha": highlight_alpha,
                        "shadow": shadow,
                        "shadow_alpha": shadow_alpha,
                        "quality": quality,
                        "knockout": knockout,
                        "blur_x_bits": blur_x_bits,
                        "blur_y_bits": blur_y_bits,
                        "strength": strength,
                        "type": match type_ {
                            BevelFilterType::Inner => 0,
                            BevelFilterType::Outer => 1,
                            BevelFilterType::Full => 2,
                        },
                    }),
                )
            }
            native @ (NativeObject::GradientBevelFilter(filter)
            | NativeObject::GradientGlowFilter(filter)) => {
                let state = filter.snapshot_archive_state();
                if !f64::from_bits(state.distance_bits).is_finite()
                    || !f64::from_bits(state.angle_bits).is_finite()
                    || !f64::from_bits(state.blur_x_bits).is_finite()
                    || !f64::from_bits(state.blur_y_bits).is_finite()
                    || state.colors.len() > 16
                    || !(0..=15).contains(&state.quality)
                    || state.strength > 0xFF00
                {
                    return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
                }
                (
                    OBJECT_SNAPSHOT_TYPE_TAG,
                    if matches!(native, NativeObject::GradientBevelFilter(_)) {
                        "gradient_bevel_filter"
                    } else {
                        "gradient_glow_filter"
                    },
                    true,
                    None,
                    json!({
                        "distance_bits": state.distance_bits,
                        "angle_bits": state.angle_bits,
                        "colors": state.colors.iter().map(|(color, alpha, ratio)| json!({
                            "color": color,
                            "alpha": alpha,
                            "ratio": ratio,
                        })).collect::<Vec<_>>(),
                        "blur_x_bits": state.blur_x_bits,
                        "blur_y_bits": state.blur_y_bits,
                        "strength": state.strength,
                        "quality": state.quality,
                        "type": match state.type_ {
                            BevelFilterType::Inner => 0,
                            BevelFilterType::Outer => 1,
                            BevelFilterType::Full => 2,
                        },
                        "knockout": state.knockout,
                    }),
                )
            }
            NativeObject::ConvolutionFilter(filter) => {
                let state = filter.snapshot_archive_state();
                if state.matrix_x > 15
                    || state.matrix_y > 15
                    || usize::from(state.matrix_x) * usize::from(state.matrix_y)
                        != state.matrix_bits.len()
                    || state.color > 0xFF_FFFF
                {
                    return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
                }
                (
                    OBJECT_SNAPSHOT_TYPE_TAG,
                    "convolution_filter",
                    true,
                    None,
                    json!({
                        "matrix_x": state.matrix_x,
                        "matrix_y": state.matrix_y,
                        "matrix_bits": state.matrix_bits,
                        "divisor_bits": state.divisor_bits,
                        "bias_bits": state.bias_bits,
                        "preserve_alpha": state.preserve_alpha,
                        "clamp": state.clamp,
                        "color": state.color,
                        "alpha": state.alpha,
                    }),
                )
            }
            NativeObject::DisplacementMapFilter(filter) => {
                let map_bitmap = filter.map_bitmap_data();
                let map_bitmap_id = map_bitmap
                    .map(|bitmap_data| snapshot_bitmap_data_node(bitmap_data, graph))
                    .transpose()?;
                native_refs.extend(map_bitmap_id);
                let state = filter.snapshot_archive_state();
                (
                    OBJECT_SNAPSHOT_TYPE_TAG,
                    "displacement_map_filter",
                    true,
                    None,
                    json!({
                        "map_point": state.map_point,
                        "component_x": state.component_x,
                        "component_y": state.component_y,
                        "map_bitmap": map_bitmap_id.map(NodeId::get),
                        "scale_x_bits": state.scale_x_bits,
                        "scale_y_bits": state.scale_y_bits,
                        "mode": match state.mode {
                            ruffle_render::filters::DisplacementMapFilterMode::Clamp => 0,
                            ruffle_render::filters::DisplacementMapFilterMode::Color => 1,
                            ruffle_render::filters::DisplacementMapFilterMode::Ignore => 2,
                            ruffle_render::filters::DisplacementMapFilterMode::Wrap => 3,
                        },
                        "color": state.color,
                    }),
                )
            }
            NativeObject::StyleSheet(style_sheet) => {
                let mut styles = style_sheet
                    .style_sheet()
                    .snapshot_state()
                    .into_iter()
                    .map(|(selector, format)| {
                        (
                            SnapshotString::from_wstr(selector.as_wstr()),
                            TextFormatSnapshot::from_format(&format),
                        )
                    })
                    .collect::<Vec<_>>();
                styles.sort_by(|left, right| {
                    left.0
                        .wide
                        .cmp(&right.0.wide)
                        .then_with(|| left.0.units.cmp(&right.0.units))
                });
                (
                    OBJECT_SNAPSHOT_TYPE_TAG,
                    "style_sheet",
                    true,
                    None,
                    json!({
                        "styles": styles.into_iter().map(|(selector, format)| json!({
                            "selector": selector.to_json_value(),
                            "format": format.to_json_value(),
                        })).collect::<Vec<_>>(),
                    }),
                )
            }
            NativeObject::SharedObject(shared_object) => (
                OBJECT_SNAPSHOT_TYPE_TAG,
                "shared_object",
                true,
                None,
                json!({"name":shared_object.borrow().name()}),
            ),
            NativeObject::Sound(sound) => {
                let (target, position, duration, source, has_instance, external) = sound
                    .snapshot_wrapper_state()
                    .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
                avm1_sound_source = source;
                (
                    OBJECT_SNAPSHOT_TYPE_TAG,
                    "sound",
                    true,
                    None,
                    json!({
                        "target": target.map(|target| {
                            SnapshotString::from_wstr(target.as_wstr()).to_json_value()
                        }),
                        "position": position,
                        "duration": duration,
                        "has_source": source.is_some(),
                        "has_instance": has_instance,
                        "external": external.map(|(will_autoplay, transform, load_id)| json!({
                            "will_autoplay": will_autoplay,
                            "load_id": load_id,
                            "transform": {
                                "volume": transform.volume,
                                "left_to_left": transform.left_to_left,
                                "left_to_right": transform.left_to_right,
                                "right_to_left": transform.right_to_left,
                                "right_to_right": transform.right_to_right,
                            },
                        })),
                    }),
                )
            }
            NativeObject::LocalConnection(local_connection) => (
                OBJECT_SNAPSHOT_TYPE_TAG,
                "local_connection",
                true,
                None,
                local_connection
                    .connection_name()
                    .map(|name| SnapshotString::from_wstr(name.as_wstr()).to_json_value())
                    .unwrap_or(serde_json::Value::Null),
            ),
            NativeObject::NetConnection(net_connection) => {
                if net_connection.handle().is_some() {
                    return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
                }
                (
                    OBJECT_SNAPSHOT_TYPE_TAG,
                    "net_connection",
                    true,
                    None,
                    serde_json::Value::Null,
                )
            }
            NativeObject::XmlSocket(socket) => {
                let (timeout, read_buffer) = socket
                    .cold_archive_state()
                    .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
                (
                    OBJECT_SNAPSHOT_TYPE_TAG,
                    "xml_socket",
                    true,
                    None,
                    json!({"timeout": timeout, "read_buffer": read_buffer}),
                )
            }
            NativeObject::FileReference(file_reference) => {
                let state = file_reference.archive_state();
                let creation_date = state
                    .creation_date
                    .map(|object| object.snapshot_node(mc, graph))
                    .transpose()?;
                native_refs.extend(creation_date);
                let modification_date = state
                    .modification_date
                    .map(|object| object.snapshot_node(mc, graph))
                    .transpose()?;
                native_refs.extend(modification_date);
                (
                    OBJECT_SNAPSHOT_TYPE_TAG,
                    "file_reference",
                    true,
                    None,
                    json!({
                        "is_initialised": state.is_initialised,
                        "creation_date": creation_date.map(NodeId::get),
                        "creator": state.creator.map(|value| SnapshotString::from_wstr(value.as_wstr()).to_json_value()),
                        "modification_date": modification_date.map(NodeId::get),
                        "name": state.name.map(|value| SnapshotString::from_wstr(value.as_wstr()).to_json_value()),
                        "post_data": state.post_data.map(|value| SnapshotString::from_wstr(value.as_wstr()).to_json_value()),
                        "size": state.size,
                        "file_type": state.file_type.map(|value| SnapshotString::from_wstr(value.as_wstr()).to_json_value()),
                        "data": state.data,
                    }),
                )
            }
            NativeObject::NetStream(net_stream) => (
                OBJECT_SNAPSHOT_TYPE_TAG,
                "net_stream",
                true,
                None,
                net_stream
                    .cold_archive_state()
                    .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?
                    .to_json_value(),
            ),
            NativeObject::Xml(xml) => {
                let (id, is_new) = graph.begin_node(self.0, OBJECT_SNAPSHOT_TYPE_TAG)?;
                if !is_new {
                    return Ok(id);
                }
                early_node_id = Some(id);
                let (root, xml_decl, doctype, id_map, status, loaded) =
                    xml.snapshot_archive_state();
                if root.snapshot_script_object().map(Object::snapshot_identity)
                    != Some(self.snapshot_identity())
                {
                    return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
                }
                let id_map = id_map.snapshot_node(mc, graph)?;
                native_refs.push(id_map);
                let (_, _, _, _, root_children) = root.snapshot_archive_state();
                let children = root_children
                    .into_iter()
                    .map(|child| {
                        child
                            .snapshot_script_object()
                            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?
                            .snapshot_node(mc, graph)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                native_refs.extend(children.iter().copied());
                (
                    OBJECT_SNAPSHOT_TYPE_TAG,
                    "xml",
                    true,
                    None,
                    json!({
                        "xml_decl": xml_decl.map(|value| SnapshotString::from_wstr(value.as_wstr()).to_json_value()),
                        "doctype": doctype.map(|value| SnapshotString::from_wstr(value.as_wstr()).to_json_value()),
                        "id_map": id_map.get(),
                        "children": children.iter().map(|id| id.get()).collect::<Vec<_>>(),
                        "status": status as i8,
                        "loaded": loaded,
                    }),
                )
            }
            NativeObject::XmlNode(node) => {
                let (id, is_new) = graph.begin_node(self.0, OBJECT_SNAPSHOT_TYPE_TAG)?;
                if !is_new {
                    return Ok(id);
                }
                early_node_id = Some(id);
                let Some(script_object) = node.snapshot_script_object() else {
                    return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
                };
                if script_object.snapshot_identity() != self.snapshot_identity() {
                    return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
                }
                let (node_type, node_value, attributes, cached_child_nodes, children) =
                    node.snapshot_archive_state();
                let attributes = attributes.snapshot_node(mc, graph)?;
                native_refs.push(attributes);
                let cached_child_nodes = cached_child_nodes
                    .map(|object| object.snapshot_node(mc, graph))
                    .transpose()?;
                native_refs.extend(cached_child_nodes);
                let parent = node
                    .parent()
                    .map(|node| {
                        node.snapshot_script_object()
                            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?
                            .snapshot_node(mc, graph)
                    })
                    .transpose()?;
                native_refs.extend(parent);
                let previous = node
                    .prev_sibling()
                    .map(|node| {
                        node.snapshot_script_object()
                            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?
                            .snapshot_node(mc, graph)
                    })
                    .transpose()?;
                native_refs.extend(previous);
                let next = node
                    .next_sibling()
                    .map(|node| {
                        node.snapshot_script_object()
                            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?
                            .snapshot_node(mc, graph)
                    })
                    .transpose()?;
                native_refs.extend(next);
                let children = children
                    .into_iter()
                    .map(|child| {
                        child
                            .snapshot_script_object()
                            .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?
                            .snapshot_node(mc, graph)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                native_refs.extend(children.iter().copied());
                (
                    OBJECT_SNAPSHOT_TYPE_TAG,
                    "xml_node",
                    true,
                    None,
                    json!({
                        "node_type": node_type,
                        "node_value": node_value.map(|value| SnapshotString::from_wstr(value.as_wstr()).to_json_value()),
                        "attributes": attributes.get(),
                        "cached_child_nodes": cached_child_nodes.map(NodeId::get),
                        "parent": parent.map(NodeId::get),
                        "previous": previous.map(NodeId::get),
                        "next": next.map(NodeId::get),
                        "children": children.iter().map(|id| id.get()).collect::<Vec<_>>(),
                    }),
                )
            }
            NativeObject::MovieClip(clip) => (
                DISPLAY_OBJECT_SNAPSHOT_TYPE_TAG,
                "movie_clip",
                clip.swf_version() >= 7,
                None,
                serde_json::Value::Null,
            ),
            NativeObject::Button(button) => (
                BUTTON_SNAPSHOT_TYPE_TAG,
                "button",
                button.swf_version() >= 7,
                None,
                serde_json::Value::Null,
            ),
            NativeObject::EditText(edit_text) => (
                EDIT_TEXT_SNAPSHOT_TYPE_TAG,
                "edit_text",
                edit_text.swf_version() >= 7,
                None,
                serde_json::Value::Null,
            ),
            NativeObject::Video(video) => {
                video
                    .snapshot_avm1_display_state()
                    .ok_or(PlayerStateGraphError::UnsupportedRuntimeNode)?;
                (
                    VIDEO_SNAPSHOT_TYPE_TAG,
                    "video",
                    true,
                    None,
                    serde_json::Value::Null,
                )
            }
            NativeObject::Function(function) => {
                if let Some(swf_version) = function.snapshot_swf_version() {
                    (
                        FUNCTION_OBJECT_SNAPSHOT_TYPE_TAG,
                        "function_action",
                        swf_version >= 7,
                        None,
                        serde_json::Value::Null,
                    )
                } else {
                    let identity = function
                        .native_identity()
                        .ok_or(PlayerStateGraphError::UnsupportedNativeCallable)?;
                    let code_node = graph
                        .native_callable_node(&identity)
                        .ok_or(PlayerStateGraphError::UnsupportedNativeCallable)?;
                    (
                        NATIVE_FUNCTION_ALIAS_SNAPSHOT_TYPE_TAG,
                        "function_alias",
                        true,
                        Some(code_node),
                        serde_json::Value::Null,
                    )
                }
            }
            _ => return Err(PlayerStateGraphError::UnsupportedRuntimeNode),
        };
        let (id, is_new) = match early_node_id {
            Some(id) => (id, true),
            None => graph.begin_node(self.0, type_tag)?,
        };
        if let Some(sound) = avm1_sound_source {
            graph.register_avm1_sound_source(id, sound)?;
        }
        if !is_new {
            return Ok(id);
        }

        #[cfg(feature = "serde")]
        let (detached_display_tree, detached_display_refs) = {
            let display_object = match data.native {
                NativeObject::Button(button) => Some(DisplayObject::from(button)),
                NativeObject::EditText(edit_text) => Some(DisplayObject::from(edit_text)),
                NativeObject::Video(video) => Some(DisplayObject::from(video)),
                _ => None,
            };
            if let Some(display_object) = display_object {
                let tree = crate::avm1::runtime::snapshot_display_tree_with_avm1(
                    display_object,
                    mc,
                    graph,
                )?;
                let refs = crate::avm1::runtime::display_tree_node_ids(&tree);
                let payload = serde_json::to_value(tree)
                    .map_err(|_| PlayerStateGraphError::UnsupportedRuntimeNode)?;
                (payload, refs)
            } else {
                (serde_json::Value::Null, Vec::new())
            }
        };

        #[cfg(not(feature = "serde"))]
        let (detached_display_tree, detached_display_refs) =
            (serde_json::Value::Null, Vec::<NodeId>::new());

        let mut strong_refs = Vec::new();
        strong_refs.extend(native_refs);
        strong_refs.extend(detached_display_refs);
        strong_refs.extend(transform_reference);
        if let Some(code_node) = native_function_code {
            strong_refs.push(code_node);
        }
        let mut properties = Vec::new();
        for (name, property) in data.properties.iter_in_insertion_order() {
            if matches!(native_kind, "movie_clip" | "button" | "edit_text")
                && name
                    .as_wstr()
                    .eq_ignore_case(WStr::from_units(b"__proto__"))
            {
                continue;
            }
            let value = Avm1ValueSnapshot::capture(property.data(), mc, graph)?;
            if let Some(node_id) = value.strong_node_id() {
                strong_refs.push(node_id);
            }
            let getter = property
                .getter()
                .map(|object| object.snapshot_node(mc, graph))
                .transpose()?;
            if let Some(node_id) = getter {
                strong_refs.push(node_id);
            }
            let setter = property
                .setter()
                .map(|object| object.snapshot_node(mc, graph))
                .transpose()?;
            if let Some(node_id) = setter {
                strong_refs.push(node_id);
            }
            let name = SnapshotString::from_wstr(name.as_wstr());
            properties.push(json!({
                "name": {"wide": name.wide, "units": name.units},
                "value": value.to_json_value(),
                "getter": getter.map(NodeId::get),
                "setter": setter.map(NodeId::get),
                "attributes": property.attributes().bits(),
            }));
        }

        let interfaces = data
            .interfaces
            .as_ref()
            .map(|interfaces| {
                interfaces
                    .iter()
                    .map(|object| {
                        let id = object.snapshot_node(mc, graph)?;
                        strong_refs.push(id);
                        Ok(id.get())
                    })
                    .collect::<Result<Vec<_>, PlayerStateGraphError>>()
            })
            .transpose()?;

        let mut watchers = Vec::new();
        for (name, watcher) in data.watchers.iter_in_insertion_order() {
            let callback = watcher.callback.snapshot_node(mc, graph)?;
            strong_refs.push(callback);
            let user_data = Avm1ValueSnapshot::capture(watcher.user_data, mc, graph)?;
            if let Some(node_id) = user_data.strong_node_id() {
                strong_refs.push(node_id);
            }
            let name = SnapshotString::from_wstr(name.as_wstr());
            watchers.push(json!({
                "name": {"wide": name.wide, "units": name.units},
                "callback": callback.get(),
                "user_data": user_data.to_json_value(),
            }));
        }

        let function = if let NativeObject::Function(function) = data.native
            && native_kind == "function_action"
        {
            let (payload, refs) = function.snapshot_action(mc, graph)?;
            strong_refs.extend(refs);
            payload
        } else {
            serde_json::Value::Null
        };

        graph.complete_node(
            id,
            json!({
                "native": native_kind,
                "case_sensitive": case_sensitive,
                "properties": properties,
                "interfaces": interfaces,
                "watchers": watchers,
                "function": function,
                "function_code": native_function_code.map(NodeId::get),
                "native_value": native_value,
                "detached_display_tree": detached_display_tree,
            }),
            strong_refs,
            Vec::new(),
        )?;
        Ok(id)
    }

    /// Copy all own properties in insertion order for a global-scope baseline.
    pub(crate) fn snapshot_properties(self) -> Vec<(AvmString<'gc>, Property<'gc>)> {
        self.0
            .borrow()
            .properties
            .iter_in_insertion_order()
            .map(|(name, property)| (name, property.clone()))
            .collect()
    }

    /// Reset global built-ins, then apply archived replacements/deletions/additions.
    pub(crate) fn restore_snapshot_bindings(
        self,
        mc: &Mutation<'gc>,
        baseline: &[(AvmString<'gc>, Property<'gc>)],
        bindings: Vec<(AvmString<'gc>, Option<Property<'gc>>)>,
        is_case_sensitive: bool,
    ) {
        let mut data = self.0.borrow_mut(mc);
        data.properties = PropertyMap::new();
        for (name, property) in baseline {
            data.properties
                .insert(*name, property.clone(), is_case_sensitive);
        }
        for (name, property) in bindings {
            if let Some(property) = property {
                data.properties.insert(name, property, is_case_sensitive);
            } else {
                data.properties.remove(name, is_case_sensitive);
            }
        }
    }

    /// Set a data binding directly for state restoration and snapshot tests.
    #[cfg(test)]
    pub(crate) fn set_snapshot_property(
        self,
        mc: &Mutation<'gc>,
        name: AvmString<'gc>,
        value: Value<'gc>,
        attributes: Attribute,
    ) {
        self.0.borrow_mut(mc).properties.insert(
            name,
            Property::new_stored(value, attributes),
            true,
        );
    }

    /// Read one own stored binding without invoking AVM1 accessors.
    pub fn get_own_stored_property(self, name: AvmString<'gc>) -> Option<Value<'gc>> {
        self.0
            .borrow()
            .properties
            .get(name, true)
            .map(Property::data)
    }

    /// Read one own stored binding without invoking AVM1 accessors in snapshot tests.
    #[cfg(test)]
    pub(crate) fn get_snapshot_property(self, name: AvmString<'gc>) -> Option<Value<'gc>> {
        self.get_own_stored_property(name)
    }

    /// Delete an own binding directly for snapshot tests.
    #[cfg(test)]
    pub(crate) fn delete_snapshot_property(self, mc: &Mutation<'gc>, name: AvmString<'gc>) {
        self.0.borrow_mut(mc).properties.remove(name, true);
    }

    /// Resolve a restored shell as an AVM1 object after checking its codec tag.
    pub(crate) fn from_snapshot_node(
        graph: &crate::player_state::RestoredPlayerGraph<'gc>,
        id: NodeId,
    ) -> Result<Self, crate::player_state::PlayerStateRestoreError> {
        if !matches!(
            graph.type_tag(id),
            Some(OBJECT_SNAPSHOT_TYPE_TAG)
                | Some(DISPLAY_OBJECT_SNAPSHOT_TYPE_TAG)
                | Some(VIDEO_SNAPSHOT_TYPE_TAG)
                | Some(BUTTON_SNAPSHOT_TYPE_TAG)
                | Some(EDIT_TEXT_SNAPSHOT_TYPE_TAG)
                | Some(FUNCTION_OBJECT_SNAPSHOT_TYPE_TAG)
                | Some(EXTERNAL_FUNCTION_SNAPSHOT_TYPE_TAG)
                | Some(NATIVE_FUNCTION_ALIAS_SNAPSHOT_TYPE_TAG)
        ) {
            return Err(crate::player_state::PlayerStateRestoreError::NodeTypeMismatch);
        }
        let pointer = graph.get_erased(id)?;
        // SAFETY: every checked type tag uses the same ObjectData shell layout.
        Ok(Self(unsafe { Gc::cast(pointer) }))
    }

    pub fn as_weak(self) -> ObjectWeak<'gc> {
        ObjectWeak(Gc::downgrade(self.0))
    }

    pub fn new(context: &StringContext<'gc>, proto: Option<impl Into<Value<'gc>>>) -> Self {
        Self::new_impl(context, proto.map(Into::into), NativeObject::None)
    }

    pub fn new_with_native(
        context: &StringContext<'gc>,
        proto: Option<impl Into<Value<'gc>>>,
        native: NativeObject<'gc>,
    ) -> Self {
        Self::new_impl(context, proto.map(Into::into), native)
    }

    fn new_impl(
        context: &StringContext<'gc>,
        proto: Option<Value<'gc>>,
        native: NativeObject<'gc>,
    ) -> Self {
        let object = Self(Gc::new(
            context.gc(),
            RefLock::new(ObjectData {
                native,
                properties: PropertyMap::new(),
                interfaces: None,
                watchers: PropertyMap::new(),
            }),
        ));
        if let Some(proto) = proto {
            object.define_value(
                context.gc(),
                istr!(context, "__proto__"),
                proto,
                Attribute::DONT_ENUM | Attribute::DONT_DELETE,
            );
        }
        object
    }

    // Creates a Object, without assigning any __proto__ property.
    pub fn new_without_proto(gc_context: &Mutation<'gc>) -> Self {
        Self(Gc::new(
            gc_context,
            RefLock::new(ObjectData {
                native: NativeObject::None,
                properties: PropertyMap::new(),
                interfaces: None,
                watchers: PropertyMap::new(),
            }),
        ))
    }

    /// Gets the value of a data property on this object, ignoring attributes.
    ///
    /// Doesn't look up the prototype chain and ignores virtual properties, thus cannot cause
    /// any side-effects.
    pub fn get_data(
        self,
        name: AvmString<'gc>,
        activation: &Activation<'_, 'gc>,
    ) -> Option<Value<'gc>> {
        self.0
            .borrow()
            .properties
            .get(name, activation.is_case_sensitive())
            .map(|property| property.data())
    }

    /// Sets a data property on this object, ignoring attributes.
    ///
    /// Doesn't look up the prototype chain and ignores virtual properties, but still might
    /// call to watchers.
    pub fn set_data(
        self,
        name: AvmString<'gc>,
        value: Value<'gc>,
        activation: &mut Activation<'_, 'gc>,
    ) -> Result<(), Error<'gc>> {
        // TODO: Call watchers.
        match self
            .0
            .borrow_mut(activation.gc())
            .properties
            .entry(name, activation.is_case_sensitive())
        {
            Entry::Occupied(mut entry) => entry.get_mut().set_data(value),
            Entry::Vacant(entry) => entry.insert(Property::new_stored(value, Attribute::empty())),
        }
        Ok(())
    }

    // TODO: Make an iterator?
    pub fn own_properties(self) -> Vec<(AvmString<'gc>, Value<'gc>)> {
        self.0
            .borrow()
            .properties
            .iter()
            .filter_map(|(k, p)| {
                if p.is_enumerable() {
                    Some((k, p.data()))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Retrieve a named, non-virtual property from this object exclusively, taking
    /// attributes into account.
    ///
    /// This function should not inspect prototype chains. Instead, use
    /// `get_stored` to do ordinary property look-up and resolution.
    pub fn get_local_stored(
        self,
        name: impl Into<AvmString<'gc>>,
        activation: &mut Activation<'_, 'gc>,
    ) -> Option<Value<'gc>> {
        // TODO(moulins): can this special case be removed? (as `super` never has properties)
        if self.as_super_object().is_some() {
            return None;
        }

        let name = name.into();
        let read = self.0.borrow();

        read.properties
            .get(name, activation.is_case_sensitive())
            .filter(|property| property.allow_swf_version(activation.swf_version()))
            .map(|property| property.data())
            .or_else(|| {
                read.native
                    .as_display_object()
                    .and_then(|dobj| stage_object::get_property(dobj, name, activation))
            })
    }

    /// Set a named property on the object.
    pub(super) fn set_local(
        self,
        name: AvmString<'gc>,
        value: Value<'gc>,
        activation: &mut Activation<'_, 'gc>,
        this: Object<'gc>,
    ) -> Result<(), Error<'gc>> {
        match self.native_no_super() {
            // TODO: `super` cannot have properties set on it
            // TODO: What happens if you set `super.__proto__`?
            NativeObject::Super(_) => return Ok(()),
            NativeObject::Array(_) => {
                if name == istr!("length") {
                    let new_length = value.coerce_to_i32(activation)?;
                    let old_length = self.get_data(istr!("length"), activation);
                    if let Some(Value::Number(old_length)) = old_length {
                        delete_array_elements_in_range(
                            self,
                            activation,
                            new_length.max(0),
                            f64_to_wrapping_i32(old_length),
                        );
                    }
                } else if let Some(index) = parse_array_index(name) {
                    let length = self.length(activation)?;
                    if index >= length {
                        self.set_length(activation, index.wrapping_add(1))?;
                    }
                }
            }
            native => {
                if let Some(dobj) = native.as_display_object() {
                    stage_object::notify_property_change(dobj, name, value, activation)?;
                    // 'magic' display object properties (such as _x, _y, etc) take
                    // priority over properties in prototypes.
                    if !self.has_own_property(activation, name)
                        && let Some(property) = activation
                            .context
                            .avm1
                            .display_properties()
                            .get_by_name(name)
                    {
                        return property.set(activation, dobj, value);
                    }
                }
            }
        }

        let (property_id, setter) = self
            .0
            .borrow()
            .properties
            .get(name, activation.is_case_sensitive())
            .map_or((0, None), |v| (v.id(), v.setter()));

        if let Some(setter) = setter
            && let Some(exec) = setter.as_function()
            && let Err(Error::ThrownValue(e)) = exec.exec(
                ExecutionName::Static("[Setter]"),
                activation,
                this.into(),
                1,
                &[value],
                ExecutionReason::PropertyCall { property_id },
                setter,
            )
        {
            return Err(Error::ThrownValue(e));
        }

        match self
            .0
            .borrow_mut(activation.gc())
            .properties
            .entry(name, activation.is_case_sensitive())
        {
            Entry::Occupied(mut entry) => {
                entry.get_mut().set_data(value);
            }
            Entry::Vacant(entry) => {
                entry.insert(Property::new_stored(value, Attribute::empty()));
            }
        };

        Ok(())
    }

    /// Call the underlying object.
    ///
    /// This function takes a  `this` parameter which generally
    /// refers to the object which has this property, although
    /// it can be changed by `Function.apply`/`Function.call`.
    pub fn call(
        self,
        name: impl Into<ExecutionName<'gc>>,
        activation: &mut Activation<'_, 'gc>,
        this: Value<'gc>,
        args: &[Value<'gc>],
    ) -> Result<Value<'gc>, Error<'gc>> {
        match self.native_no_super() {
            NativeObject::Super(zuper) => zuper.call(name, activation, args),
            NativeObject::Function(func) => func.call(name, activation, self, this, args),
            _ => Ok(Value::Undefined),
        }
    }

    /// Takes an already existing object and performs this constructor (if valid) on it.
    pub fn construct_on_existing(
        self,
        activation: &mut Activation<'_, 'gc>,
        this: Object<'gc>,
        args: &[Value<'gc>],
    ) -> Result<(), Error<'gc>> {
        // `super` cannot be called as a constructor with `new`.
        if let NativeObject::Function(func) = self.native_no_super() {
            func.construct_on_existing(activation, self, this, args)
        } else {
            Ok(())
        }
    }

    /// Construct the underlying object, if this is a valid constructor, and returns the result.
    /// Calling this on something other than a constructor will return a new Undefined object.
    pub fn construct(
        self,
        activation: &mut Activation<'_, 'gc>,
        args: &[Value<'gc>],
    ) -> Result<Value<'gc>, Error<'gc>> {
        // `super` cannot be called as a constructor with `new`.
        if let NativeObject::Function(func) = self.native_no_super() {
            func.construct(activation, self, args)
        } else {
            Ok(Value::Undefined)
        }
    }

    /// Call a property getter defined on this object.
    ///
    /// Returns the value returned by the getter if the getter was present and
    /// called.
    pub(super) fn call_getter(
        self,
        name: AvmString<'gc>,
        this: Value<'gc>,
        activation: &mut Activation<'_, 'gc>,
    ) -> Result<Option<Value<'gc>>, Error<'gc>> {
        // TODO(moulins): is this special case necessary?
        if let Some(zuper) = self.as_super_object() {
            return zuper.this().call_getter(name, this, activation);
        }

        let (property_id, getter) = self
            .0
            .borrow()
            .properties
            .get(name, activation.is_case_sensitive())
            .filter(|property| property.allow_swf_version(activation.swf_version()))
            .map_or((0, None), |v| (v.id(), v.getter()));

        if let Some(getter) = getter
            && let Some(exec) = getter.as_function()
        {
            Ok(Some(exec.exec(
                ExecutionName::Static("[Getter]"),
                activation,
                this,
                1,
                &[],
                ExecutionReason::PropertyCall { property_id },
                getter,
            )?))
        } else {
            Ok(None)
        }
    }

    /// Call a property setter defined on this object.
    ///
    /// Returns the value returned by the setter if the setter was present and
    /// called.
    pub(super) fn call_setter(
        self,
        name: AvmString<'gc>,
        this: Value<'gc>,
        value: Value<'gc>,
        activation: &mut Activation<'_, 'gc>,
    ) -> Result<Option<Value<'gc>>, Error<'gc>> {
        // TODO(moulins): is this special case necessary?
        if let Some(zuper) = self.as_super_object() {
            return zuper.this().call_setter(name, this, value, activation);
        }

        let (property_id, setter) = self
            .0
            .borrow()
            .properties
            .get(name, activation.is_case_sensitive())
            .filter(|property| property.allow_swf_version(activation.swf_version()))
            .map_or((0, None), |v| (v.id(), v.setter()));

        if let Some(setter) = setter
            && let Some(exec) = setter.as_function()
        {
            Ok(Some(exec.exec(
                ExecutionName::Static("[Setter]"),
                activation,
                this,
                1,
                &[value],
                ExecutionReason::PropertyCall { property_id },
                setter,
            )?))
        } else {
            Ok(None)
        }
    }

    /// Delete a named property from the object.
    ///
    /// Returns false if the property cannot be deleted.
    pub fn delete(self, activation: &mut Activation<'_, 'gc>, name: AvmString<'gc>) -> bool {
        // TODO(moulins): can this special case be removed (`super` never has properties to delete)
        if self.as_super_object().is_some() {
            // `super` cannot have properties deleted from it
            return false;
        }

        if let Entry::Occupied(mut entry) = self
            .0
            .borrow_mut(activation.gc())
            .properties
            .entry(name, activation.is_case_sensitive())
            && entry.get().can_delete()
        {
            entry.remove_entry();
            return true;
        }
        false
    }

    /// Define a virtual property onto a given object.
    ///
    /// A virtual property is a set of get/set functions that are called when a
    /// given named property is retrieved or stored on an object. These
    /// functions are then responsible for providing or accepting the value
    /// that is given to or taken from the AVM.
    ///
    /// It is not guaranteed that all objects accept virtual properties,
    /// especially if a property name conflicts with a built-in property, such
    /// as `__proto__`.
    pub fn add_property(
        self,
        gc_context: &Mutation<'gc>,
        name: AvmString<'gc>,
        getter: Object<'gc>,
        setter: Option<Object<'gc>>,
        attributes: Attribute,
    ) {
        //`super` cannot have properties defined on it
        if self.as_super_object().is_some() {
            return;
        }

        match self.0.borrow_mut(gc_context).properties.entry(name, false) {
            Entry::Occupied(mut entry) => entry.get_mut().set_virtual(getter, setter),
            Entry::Vacant(entry) => entry.insert(Property::new_virtual(getter, setter, attributes)),
        }
    }

    /// Define a virtual property onto a given object.
    ///
    /// A virtual property is a set of get/set functions that are called when a
    /// given named property is retrieved or stored on an object. These
    /// functions are then responsible for providing or accepting the value
    /// that is given to or taken from the AVM.
    ///
    /// It is not guaranteed that all objects accept virtual properties,
    /// especially if a property name conflicts with a built-in property, such
    /// as `__proto__`.
    pub fn add_property_with_case(
        self,
        activation: &mut Activation<'_, 'gc>,
        name: AvmString<'gc>,
        getter: Object<'gc>,
        setter: Option<Object<'gc>>,
        attributes: Attribute,
    ) {
        //`super` cannot have properties defined on it
        if self.as_super_object().is_some() {
            return;
        }

        match self
            .0
            .borrow_mut(activation.gc())
            .properties
            .entry(name, activation.is_case_sensitive())
        {
            Entry::Occupied(mut entry) => entry.get_mut().set_virtual(getter, setter),
            Entry::Vacant(entry) => entry.insert(Property::new_virtual(getter, setter, attributes)),
        }
    }

    /// Calls the 'watcher' of a given property, if it exists.
    pub(super) fn call_watcher(
        self,
        activation: &mut Activation<'_, 'gc>,
        name: AvmString<'gc>,
        value: &mut Value<'gc>,
        this: Object<'gc>,
    ) -> Result<(), Error<'gc>> {
        // TODO(moulins): is this special case necessary?
        if let Some(zuper) = self.as_super_object() {
            return zuper.this().call_watcher(activation, name, value, this);
        }

        let mut result = Ok(());

        // We can watch built-in properties (like tabEnabled), so property_id
        // might be 0 in that case.
        // TODO How should we handle this situation? Add some tests.
        let property_id = self
            .0
            .borrow()
            .properties
            .get(name, activation.is_case_sensitive())
            .map(|p| p.id())
            .unwrap_or_default();

        let watcher = self
            .0
            .borrow()
            .watchers
            .get(name, activation.is_case_sensitive())
            .cloned();

        if let Some(watcher) = watcher {
            let old_value = self.get_stored(name, activation)?;
            match watcher.call(activation, property_id, name, old_value, *value, this) {
                Ok(v) => *value = v,
                Err(e @ Error::ThrownValue(_)) => {
                    // The watcher sets undefined when throwing.
                    *value = Value::Undefined;
                    result = Err(e);
                }
                Err(Error::PropertyRecursionLimit) => {
                    // Just ignore the call on property recursion limit.
                }
                Err(e) => {
                    // Propagate any other errors (e.g. stack overflow).
                    result = Err(e);
                }
            };
        }

        result
    }

    /// Set the 'watcher' of a given property.
    ///
    /// The property does not need to exist at the time of this being called.
    pub fn watch(
        self,
        activation: &mut Activation<'_, 'gc>,
        name: AvmString<'gc>,
        callback: Object<'gc>,
        user_data: Value<'gc>,
    ) {
        //`super` cannot have properties defined on it
        if self.as_super_object().is_some() {
            return;
        }

        self.0.borrow_mut(activation.gc()).watchers.insert(
            name,
            Watcher::new(callback, user_data),
            activation.is_case_sensitive(),
        );
    }

    /// Removed any assigned 'watcher' from the given property.
    ///
    /// The return value will indicate if there was a watcher present before this method was
    /// called.
    pub fn unwatch(self, activation: &mut Activation<'_, 'gc>, name: AvmString<'gc>) -> bool {
        //`super` cannot have properties defined on it
        // TODO(moulins): can this special case be removed? `super` can never have watched properties.
        if self.as_super_object().is_some() {
            return false;
        }

        self.0
            .borrow_mut(activation.gc())
            .watchers
            .remove(name, activation.is_case_sensitive())
            .is_some()
    }

    /// Define a value on an object.
    ///
    /// Unlike setting a value, this function is intended to replace any
    /// existing virtual or built-in properties already installed on a given
    /// object. As such, this should not run any setters; the resulting name
    /// slot should either be completely replaced with the value or completely
    /// untouched.
    ///
    /// It is not guaranteed that all objects accept value definitions,
    /// especially if a property name conflicts with a built-in property, such
    /// as `__proto__`.
    pub fn define_value(
        self,
        gc_context: &Mutation<'gc>,
        name: impl Into<AvmString<'gc>>,
        value: Value<'gc>,
        attributes: Attribute,
    ) {
        //`super` cannot have properties defined on it
        if self.as_super_object().is_some() {
            return;
        }

        self.0.borrow_mut(gc_context).properties.insert(
            name.into(),
            Property::new_stored(value, attributes),
            true,
        );
    }

    /// Set the attributes of a given property.
    ///
    /// Leaving `name` unspecified allows setting all properties on a given
    /// object to the same set of properties.
    ///
    /// Attributes can be set, cleared, or left as-is using the pairs of `set_`
    /// and `clear_attributes` parameters.
    pub fn set_attributes(
        self,
        gc_context: &Mutation<'gc>,
        name: Option<AvmString<'gc>>,
        set_attributes: Attribute,
        clear_attributes: Attribute,
    ) {
        // TODO(moulins): try to remove this special case? (`super` never has any properties)
        if self.as_super_object().is_some() {
            //TODO: Does ASSetPropFlags work on `super`? What would it even work on?
            return;
        }

        match name {
            None => {
                // Change *all* attributes.
                for (_name, prop) in self.0.borrow_mut(gc_context).properties.iter_mut() {
                    let new_atts = (prop.attributes() - clear_attributes) | set_attributes;
                    prop.set_attributes(new_atts);
                }
            }
            Some(name) => {
                if let Some(prop) = self
                    .0
                    .borrow_mut(gc_context)
                    .properties
                    .get_mut(name, false)
                {
                    let new_atts = (prop.attributes() - clear_attributes) | set_attributes;
                    prop.set_attributes(new_atts);
                }
            }
        }
    }

    /// Retrieve the `__proto__` of a given object.
    /// (don't confuse this with `self.prototype()`!)
    ///
    /// The proto is another object used to resolve methods across a class of
    /// multiple objects. It should also be accessible as `__proto__` from
    /// `get`.
    pub(super) fn proto(self, activation: &mut Activation<'_, 'gc>) -> Value<'gc> {
        if let Some(zuper) = self.as_super_object() {
            return zuper.proto(activation);
        }

        self.get_data(istr!("__proto__"), activation)
            .unwrap_or(Value::Undefined)
    }

    /// Retrieve the `prototype` of this object, as if it was a function.
    /// (don't confuse this with `self.proto()`!)
    pub fn prototype(self, activation: &Activation<'_, 'gc>) -> Option<Value<'gc>> {
        // Ignore getters, __proto__, and SWF version attributes.
        self.get_data(istr!("prototype"), activation)
    }

    /// Checks if the object has a given named property.
    pub fn has_property(self, activation: &mut Activation<'_, 'gc>, name: AvmString<'gc>) -> bool {
        let dobj = match self.native_no_super() {
            // `super` forwards property membership tests to its underlying object.
            NativeObject::Super(zuper) => {
                return zuper.this().has_property(activation, name);
            }
            native => native.as_display_object(),
        };

        // Normal property checks
        if dobj.is_none_or(|o| !o.avm1_removed()) {
            if self.has_own_property(activation, name) {
                return true;
            } else if let Value::Object(proto) = self.proto(activation)
                && proto.has_property(activation, name)
            {
                return true;
            }
        }

        // Fallback: display object properties
        dobj.is_some_and(|o| stage_object::has_display_object_property(o, activation, name))
    }

    /// Checks if the object has a given named property on itself (and not,
    /// say, the object's prototype or superclass)
    pub fn has_own_property(
        self,
        activation: &mut Activation<'_, 'gc>,
        name: AvmString<'gc>,
    ) -> bool {
        if let Some(zuper) = self.as_super_object() {
            // `super` forwards property membership tests to its underlying object,
            // even though it can't be enumerated.
            return zuper.this().has_own_property(activation, name);
        }

        // Note that `hasOwnProperty` does NOT return true for display object properties.
        self.0
            .borrow()
            .properties
            .contains_key(name, activation.is_case_sensitive())
    }

    /// Checks if the object has a given named property on itself that is
    /// virtual, ignoring SWF-version visibility flags.
    pub(crate) fn has_own_virtual_ignoring_swf_version(
        self,
        activation: &mut Activation<'_, 'gc>,
        name: AvmString<'gc>,
    ) -> bool {
        self.0
            .borrow()
            .properties
            .get(name, activation.is_case_sensitive())
            .is_some_and(|property| property.is_virtual())
    }

    /// Checks if the object has a given named property on itself that is
    /// virtual.
    pub(crate) fn has_own_virtual(
        self,
        activation: &mut Activation<'_, 'gc>,
        name: AvmString<'gc>,
    ) -> bool {
        if let Some(zuper) = self.as_super_object() {
            // `super` forwards property membership tests to its underlying object,
            // even though it can't be enumerated.
            return zuper.this().has_own_virtual(activation, name);
        }

        self.0
            .borrow()
            .properties
            .get(name, activation.is_case_sensitive())
            .is_some_and(|property| {
                property.is_virtual() && property.allow_swf_version(activation.swf_version())
            })
    }

    /// Checks if a named property appears when enumerating the object.
    pub fn is_property_enumerable(
        self,
        activation: &mut Activation<'_, 'gc>,
        name: AvmString<'gc>,
    ) -> bool {
        if let Some(zuper) = self.as_super_object() {
            // `super` forwards property membership tests to its underlying object,
            // even though it can't be enumerated.
            return zuper.this().is_property_enumerable(activation, name);
        }

        self.0
            .borrow()
            .properties
            .get(name, activation.is_case_sensitive())
            .is_some_and(|property| property.is_enumerable())
    }

    /// Enumerate the object.
    pub fn get_keys(
        self,
        activation: &mut Activation<'_, 'gc>,
        include_hidden: bool,
    ) -> Vec<AvmString<'gc>> {
        // TODO(moulins): can this special case be removed?
        if self.as_super_object().is_some() {
            return vec![];
        }

        let proto_keys = if let Value::Object(proto) = self.proto(activation) {
            proto.get_keys(activation, include_hidden)
        } else {
            Vec::new()
        };
        let mut out_keys = vec![];

        // Prototype keys come first.
        out_keys.extend(
            proto_keys
                .into_iter()
                .filter(|k| !self.has_own_property(activation, *k)),
        );

        // Then our own keys.
        let read = self.0.borrow();
        out_keys.extend(read.properties.iter().filter_map(move |(k, p)| {
            if include_hidden || p.is_enumerable() {
                Some(k)
            } else {
                None
            }
        }));

        // Then display object keys.
        if let Some(dobj) = read.native.as_display_object() {
            stage_object::enumerate_keys(dobj, &mut out_keys);
        }

        out_keys
    }

    /// Enumerate all interfaces implemented by this object.
    pub(super) fn interfaces(self) -> Ref<'gc, [Object<'gc>]> {
        Ref::map(self.0.borrow(), |this| match &this.interfaces {
            Some(slice) => slice.as_slice(),
            None => &[],
        })
    }

    /// Set the interface list for this object. (Only useful for prototypes.)
    /// Calling this a second time will have no effect.
    pub fn set_interfaces(self, gc_context: &Mutation<'gc>, iface_list: Vec<Object<'gc>>) {
        if self.as_super_object().is_some() {
            // `super` cannot have interfaces set on it
            return;
        }

        let mut write = self.0.borrow_mut(gc_context);
        write.interfaces.get_or_insert(iface_list);
    }

    pub(super) fn native_no_super(self) -> NativeObject<'gc> {
        self.0.borrow().native
    }

    pub fn native(self) -> NativeObject<'gc> {
        match self.0.borrow().native {
            // TODO(moulins): can `super` point to another `super`?
            NativeObject::Super(zuper) => zuper.this().native(),
            native => native,
        }
    }

    /// Sets the native data of this object, unless it already has some.
    ///
    /// Returns whether it was set, so that native constructors can skip
    /// what Flash Player only does for objects that weren't native yet.
    pub fn set_native(self, mc: &Mutation<'gc>, native: NativeObject<'gc>) -> bool {
        assert!(!matches!(native, NativeObject::None));

        let old_native = self.0.borrow().native;
        match old_native {
            // TODO(moulins): can `super` point to another `super`?
            NativeObject::Super(zuper) => zuper.this().set_native(mc, native),
            NativeObject::None => {
                self.0.borrow_mut(mc).native = native;
                true
            }
            // Trying to construct the same object twice (e.g. with `super()`) does nothing.
            _ if mem::discriminant(&old_native) == mem::discriminant(&native) => false,
            // FIXME: in FP, some native classes (e.g. Sound) appear to be constructible over
            // display objects; we don't support this properly.
            // See the `avm1/register_class_with_sound` test for an example.
            _ => {
                tracing::warn!(
                    "AVM1: tried to call set_native on an-already constructed native Object"
                );
                false
            }
        }
    }

    /// Copy a live display-object wrapper's prototype onto a restored wrapper shell.
    pub(crate) fn restore_display_object_prototype(self, mc: &Mutation<'gc>, source: Self) {
        let proto_name = AvmString::new_utf8(mc, "__proto__");
        let proto = source.0.borrow().properties.get(proto_name, true).cloned();
        if let Some(proto) = proto {
            self.0
                .borrow_mut(mc)
                .properties
                .insert(proto_name, proto, true);
        }
    }

    /// Get the underlying super object, if it exists.
    pub(super) fn as_super_object(self) -> Option<SuperObject<'gc>> {
        if let NativeObject::Super(zuper) = self.native_no_super() {
            Some(zuper)
        } else {
            None
        }
    }

    /// Get the underlying function for this object, if it exists.
    pub fn as_function(self) -> Option<FunctionObject<'gc>> {
        // Even though `super` calls the class constructor, it doesn't count as a function.
        if let NativeObject::Function(func) = self.native_no_super() {
            Some(*func)
        } else {
            None
        }
    }

    /// Get the underlying stage object, if it exists, but doesn't follow `super` objects.
    pub fn as_display_object_no_super(self) -> Option<DisplayObject<'gc>> {
        self.0.borrow().native.as_display_object()
    }

    /// Check if this object is a native array.
    ///
    /// This doesn't inspect the object's prototype chain, and so is unrelated to
    /// `instanceof Array`.
    ///
    /// Note that many built-ins don't check this and instead treat any object as
    /// array-like via its `length` and numeric properties.
    pub fn is_native_array(self) -> bool {
        matches!(self.native(), NativeObject::Array(_))
    }

    /// Get the underlying display node for this object, if it exists.
    pub fn as_display_object(self) -> Option<DisplayObject<'gc>> {
        //`super` actually can be used to invoke MovieClip methods
        self.native().as_display_object()
    }

    pub fn as_ptr(&self) -> *const ObjectPtr {
        self.0.as_ptr() as *const ObjectPtr
    }

    /// Gets the length of this object, as if it were an array.
    pub fn length(self, activation: &mut Activation<'_, 'gc>) -> Result<i32, Error<'gc>> {
        // TODO(moulins): can this special case be removed? `super` should never have a length property
        if self.as_super_object().is_some() {
            return Ok(0);
        }

        self.get_data(istr!("length"), activation)
            .unwrap_or(Value::Undefined)
            .coerce_to_i32(activation)
    }

    /// Sets the length of this object, as if it were an array.
    pub fn set_length(
        self,
        activation: &mut Activation<'_, 'gc>,
        new_length: i32,
    ) -> Result<(), Error<'gc>> {
        // `super` cannot have properties set on it
        if self.as_super_object().is_some() {
            return Ok(());
        }

        if self.is_native_array() {
            let old_length = self.get_data(istr!("length"), activation);
            if let Some(Value::Number(old_length)) = old_length {
                delete_array_elements_in_range(
                    self,
                    activation,
                    new_length.max(0),
                    f64_to_wrapping_i32(old_length),
                );
            }
        }

        self.set_data(istr!("length"), new_length.into(), activation)
    }

    /// Checks if this object has an element, as if it were an array.
    pub fn has_element(self, activation: &mut Activation<'_, 'gc>, index: i32) -> bool {
        // TODO(moulins): can this special case be removed? (as `super` never has elements)
        if self.as_super_object().is_some() {
            return false;
        }

        let index_str = AvmString::new_utf8(activation.gc(), index.to_string());
        self.has_own_property(activation, index_str)
    }

    /// Gets a property of this object, as if it were an array.
    pub fn get_element(self, activation: &mut Activation<'_, 'gc>, index: i32) -> Value<'gc> {
        // TODO(moulins): can this special case be removed? (as `super` never has elements to delete)
        if self.as_super_object().is_some() {
            return Value::Undefined;
        }

        let index_str = AvmString::new_utf8(activation.gc(), index.to_string());
        self.get_data(index_str, activation)
            .unwrap_or(Value::Undefined)
    }

    /// Sets a property of this object, as if it were an array.
    pub fn set_element(
        self,
        activation: &mut Activation<'_, 'gc>,
        index: i32,
        value: Value<'gc>,
    ) -> Result<(), Error<'gc>> {
        match self.native_no_super() {
            // `super` cannot have properties set on it
            NativeObject::Super(_) => return Ok(()),
            NativeObject::Array(_) => {
                let length = self.length(activation)?;
                if index >= length {
                    self.set_length(activation, index.wrapping_add(1))?;
                }
            }
            _ => (),
        }

        let index_str = AvmString::new_utf8(activation.gc(), index.to_string());
        self.set_data(index_str, value, activation)
    }

    /// Deletes a property of this object as if it were an array.
    pub fn delete_element(self, activation: &mut Activation<'_, 'gc>, index: i32) -> bool {
        // TODO(moulins): can this special case be removed? (as `super` never has elements to delete)
        if self.as_super_object().is_some() {
            return false;
        }

        let index_str = AvmString::new_utf8(activation.gc(), index.to_string());
        self.delete(activation, index_str)
    }
}

/// Delete array elements in a length-truncation range using the cheaper iteration strategy.
///
/// When the range is smaller than the number of stored properties, deleting indices directly
/// avoids enumerating every property. Otherwise, enumerating own properties avoids walking
/// large numbers of absent indices in a sparse array.
/// Flash Player does not use this optimization and visits every index in the truncated range.
fn delete_array_elements_in_range<'gc>(
    object: Object<'gc>,
    activation: &mut Activation<'_, 'gc>,
    start: i32,
    end: i32,
) {
    if start >= end {
        return;
    }

    let range = start..end;
    let range_length = range.len();
    let property_count = object.0.borrow().properties.len();

    if range_length <= property_count {
        for index in range {
            object.delete_element(activation, index);
        }
    } else {
        let keys = object
            .0
            .borrow()
            .properties
            .iter()
            .map(|(key, _)| key)
            .collect::<Vec<_>>();

        for key in keys {
            let Some(index) = super::parse_canonical_array_index(key.as_wstr()) else {
                continue;
            };

            // Only delete properties whose names are canonical decimal indices.
            if range.contains(&index) {
                object.delete(activation, key);
            }
        }
    }
}

fn parse_array_index(name: AvmString<'_>) -> Option<i32> {
    let name = name.trim_start_matches(|c| match u8::try_from(c) {
        Ok(c) => c.is_ascii_whitespace(),
        Err(_) => false,
    });

    name.parse::<std::num::Wrapping<i32>>().ok().map(|i| i.0)
}

/// Codec for ordinary AVM1 script objects and Array marker objects.
pub(crate) struct Avm1ObjectSnapshotCodec;

/// Codec for AVM1 MovieClip wrappers; display-tree restore rebinds their native clip.
pub(crate) struct Avm1DisplayObjectSnapshotCodec;
/// Codec for AVM1 Button wrappers.
pub(crate) struct Avm1ButtonSnapshotCodec;
/// Codec for AVM1 EditText wrappers.
pub(crate) struct Avm1EditTextSnapshotCodec;
/// Codec for AVM1 Video wrappers rebound through the display-tree path.
pub(crate) struct Avm1VideoSnapshotCodec;
/// Codec for bytecode-backed AVM1 function objects.
pub(crate) struct Avm1FunctionObjectSnapshotCodec;
/// Codec for native function aliases rebound from the target Player globals.
pub(crate) struct Avm1ExternalFunctionSnapshotCodec;

fn snapshot_string_from_json<'gc>(
    mc: &Mutation<'gc>,
    value: &serde_json::Value,
) -> Result<AvmString<'gc>, PlayerStateRestoreError> {
    let wide = value["wide"]
        .as_bool()
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
    let units = value["units"]
        .as_array()
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?
        .iter()
        .map(|unit| {
            unit.as_u64()
                .and_then(|unit| u16::try_from(unit).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let value = SnapshotString { wide, units }
        .to_wstring()
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
    Ok(AvmString::new(mc, value))
}

fn snapshot_node_id_from_json(
    value: &serde_json::Value,
) -> Result<NodeId, PlayerStateRestoreError> {
    value
        .as_u64()
        .and_then(|id| u32::try_from(id).ok())
        .and_then(NodeId::from_u32)
        .ok_or(PlayerStateRestoreError::InvalidNodeData)
}

fn text_snapshot_chunks_from_json(
    value: &serde_json::Value,
) -> Result<Vec<(WString, usize)>, PlayerStateRestoreError> {
    let chunks = value["chunks"]
        .as_array()
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
    let mut expected_global_index = 0usize;
    chunks
        .iter()
        .map(|chunk| {
            let text = SnapshotString::from_json_value(&chunk["text"])
                .and_then(|text| text.to_wstring())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let global_index = chunk["global_index"]
                .as_u64()
                .and_then(|index| usize::try_from(index).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            if global_index != expected_global_index {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            expected_global_index = expected_global_index
                .checked_add(text.len())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            Ok((text, global_index))
        })
        .collect()
}

fn style_sheet_styles_from_json(
    value: &serde_json::Value,
) -> Option<FnvHashMap<WString, TextFormat>> {
    let styles = value.get("styles")?.as_array()?;
    let style_count = styles.len();
    let styles = styles
        .iter()
        .map(|style| {
            Some((
                SnapshotString::from_json_value(style.get("selector")?)?.to_wstring()?,
                TextFormatSnapshot::from_json_value(style.get("format")?)?.to_format()?,
            ))
        })
        .collect::<Option<FnvHashMap<_, _>>>()?;
    (styles.len() == style_count).then_some(styles)
}

fn blur_filter_state_from_json(value: &serde_json::Value) -> Option<(u64, u64, i32)> {
    let blur_x_bits = value.get("blur_x_bits")?.as_u64()?;
    let blur_y_bits = value.get("blur_y_bits")?.as_u64()?;
    let quality = i32::try_from(value.get("quality")?.as_i64()?).ok()?;
    (f64::from_bits(blur_x_bits).is_finite()
        && f64::from_bits(blur_y_bits).is_finite()
        && (0..=15).contains(&quality))
    .then_some((blur_x_bits, blur_y_bits, quality))
}

fn color_matrix_filter_state_from_json(value: &serde_json::Value) -> Option<[u32; 20]> {
    value
        .get("matrix_bits")?
        .as_array()?
        .iter()
        .map(|value| u32::try_from(value.as_u64()?).ok())
        .collect::<Option<Vec<_>>>()?
        .try_into()
        .ok()
}

fn glow_filter_state_from_json(
    value: &serde_json::Value,
) -> Option<(u32, u8, i32, bool, bool, u64, u64, u16)> {
    let color = u32::try_from(value.get("color")?.as_u64()?).ok()?;
    let alpha = u8::try_from(value.get("alpha")?.as_u64()?).ok()?;
    let quality = i32::try_from(value.get("quality")?.as_i64()?).ok()?;
    let inner = value.get("inner")?.as_bool()?;
    let knockout = value.get("knockout")?.as_bool()?;
    let blur_x_bits = value.get("blur_x_bits")?.as_u64()?;
    let blur_y_bits = value.get("blur_y_bits")?.as_u64()?;
    let strength = u16::try_from(value.get("strength")?.as_u64()?).ok()?;
    (color <= 0xFF_FFFF
        && (0..=15).contains(&quality)
        && f64::from_bits(blur_x_bits).is_finite()
        && f64::from_bits(blur_y_bits).is_finite()
        && strength <= 0xFF00)
        .then_some((
            color,
            alpha,
            quality,
            inner,
            knockout,
            blur_x_bits,
            blur_y_bits,
            strength,
        ))
}

fn drop_shadow_filter_state_from_json(
    value: &serde_json::Value,
) -> Option<(u64, u64, u32, u8, i32, bool, bool, u64, u64, u16, bool)> {
    let distance_bits = value.get("distance_bits")?.as_u64()?;
    let angle_bits = value.get("angle_bits")?.as_u64()?;
    let color = u32::try_from(value.get("color")?.as_u64()?).ok()?;
    let alpha = u8::try_from(value.get("alpha")?.as_u64()?).ok()?;
    let quality = i32::try_from(value.get("quality")?.as_i64()?).ok()?;
    let inner = value.get("inner")?.as_bool()?;
    let knockout = value.get("knockout")?.as_bool()?;
    let blur_x_bits = value.get("blur_x_bits")?.as_u64()?;
    let blur_y_bits = value.get("blur_y_bits")?.as_u64()?;
    let strength = u16::try_from(value.get("strength")?.as_u64()?).ok()?;
    let hide_object = value.get("hide_object")?.as_bool()?;
    (f64::from_bits(distance_bits).is_finite()
        && f64::from_bits(angle_bits).is_finite()
        && color <= 0xFF_FFFF
        && (0..=15).contains(&quality)
        && f64::from_bits(blur_x_bits).is_finite()
        && f64::from_bits(blur_y_bits).is_finite()
        && strength <= 0xFF00)
        .then_some((
            distance_bits,
            angle_bits,
            color,
            alpha,
            quality,
            inner,
            knockout,
            blur_x_bits,
            blur_y_bits,
            strength,
            hide_object,
        ))
}

fn bevel_filter_state_from_json(
    value: &serde_json::Value,
) -> Option<(
    u64,
    u64,
    u32,
    u8,
    u32,
    u8,
    i32,
    bool,
    u64,
    u64,
    u16,
    BevelFilterType,
)> {
    let distance_bits = value.get("distance_bits")?.as_u64()?;
    let angle_bits = value.get("angle_bits")?.as_u64()?;
    let highlight = u32::try_from(value.get("highlight")?.as_u64()?).ok()?;
    let highlight_alpha = u8::try_from(value.get("highlight_alpha")?.as_u64()?).ok()?;
    let shadow = u32::try_from(value.get("shadow")?.as_u64()?).ok()?;
    let shadow_alpha = u8::try_from(value.get("shadow_alpha")?.as_u64()?).ok()?;
    let quality = i32::try_from(value.get("quality")?.as_i64()?).ok()?;
    let knockout = value.get("knockout")?.as_bool()?;
    let blur_x_bits = value.get("blur_x_bits")?.as_u64()?;
    let blur_y_bits = value.get("blur_y_bits")?.as_u64()?;
    let strength = u16::try_from(value.get("strength")?.as_u64()?).ok()?;
    let type_ = match value.get("type")?.as_u64()? {
        0 => BevelFilterType::Inner,
        1 => BevelFilterType::Outer,
        2 => BevelFilterType::Full,
        _ => return None,
    };
    (f64::from_bits(distance_bits).is_finite()
        && f64::from_bits(angle_bits).is_finite()
        && highlight <= 0xFF_FFFF
        && shadow <= 0xFF_FFFF
        && (0..=15).contains(&quality)
        && f64::from_bits(blur_x_bits).is_finite()
        && f64::from_bits(blur_y_bits).is_finite()
        && strength <= 0xFF00)
        .then_some((
            distance_bits,
            angle_bits,
            highlight,
            highlight_alpha,
            shadow,
            shadow_alpha,
            quality,
            knockout,
            blur_x_bits,
            blur_y_bits,
            strength,
            type_,
        ))
}

fn gradient_filter_state_from_json(
    value: &serde_json::Value,
) -> Option<GradientFilterArchiveState> {
    let distance_bits = value.get("distance_bits")?.as_u64()?;
    let angle_bits = value.get("angle_bits")?.as_u64()?;
    let colors = value.get("colors")?.as_array()?;
    if colors.len() > 16 {
        return None;
    }
    let colors = colors
        .iter()
        .map(|record| {
            let color = u32::try_from(record.get("color")?.as_u64()?).ok()?;
            let alpha = u8::try_from(record.get("alpha")?.as_u64()?).ok()?;
            let ratio = u8::try_from(record.get("ratio")?.as_u64()?).ok()?;
            (color <= 0xFF_FFFF).then_some((color, alpha, ratio))
        })
        .collect::<Option<Vec<_>>>()?;
    let blur_x_bits = value.get("blur_x_bits")?.as_u64()?;
    let blur_y_bits = value.get("blur_y_bits")?.as_u64()?;
    let strength = u16::try_from(value.get("strength")?.as_u64()?).ok()?;
    let quality = i32::try_from(value.get("quality")?.as_i64()?).ok()?;
    let type_ = match value.get("type")?.as_u64()? {
        0 => BevelFilterType::Inner,
        1 => BevelFilterType::Outer,
        2 => BevelFilterType::Full,
        _ => return None,
    };
    let knockout = value.get("knockout")?.as_bool()?;
    (f64::from_bits(distance_bits).is_finite()
        && f64::from_bits(angle_bits).is_finite()
        && f64::from_bits(blur_x_bits).is_finite()
        && f64::from_bits(blur_y_bits).is_finite()
        && (0..=15).contains(&quality)
        && strength <= 0xFF00)
        .then_some(GradientFilterArchiveState {
            distance_bits,
            angle_bits,
            colors,
            blur_x_bits,
            blur_y_bits,
            strength,
            quality,
            type_,
            knockout,
        })
}

fn convolution_filter_state_from_json(
    value: &serde_json::Value,
) -> Option<ConvolutionFilterArchiveState> {
    let matrix_x = u8::try_from(value.get("matrix_x")?.as_u64()?).ok()?;
    let matrix_y = u8::try_from(value.get("matrix_y")?.as_u64()?).ok()?;
    let matrix_bits = value
        .get("matrix_bits")?
        .as_array()?
        .iter()
        .map(|value| u32::try_from(value.as_u64()?).ok())
        .collect::<Option<Vec<_>>>()?;
    let divisor_bits = u32::try_from(value.get("divisor_bits")?.as_u64()?).ok()?;
    let bias_bits = u32::try_from(value.get("bias_bits")?.as_u64()?).ok()?;
    let preserve_alpha = value.get("preserve_alpha")?.as_bool()?;
    let clamp = value.get("clamp")?.as_bool()?;
    let color = u32::try_from(value.get("color")?.as_u64()?).ok()?;
    let alpha = u8::try_from(value.get("alpha")?.as_u64()?).ok()?;
    (matrix_x <= 15
        && matrix_y <= 15
        && usize::from(matrix_x) * usize::from(matrix_y) == matrix_bits.len()
        && color <= 0xFF_FFFF)
        .then_some(ConvolutionFilterArchiveState {
            matrix_x,
            matrix_y,
            matrix_bits,
            divisor_bits,
            bias_bits,
            preserve_alpha,
            clamp,
            color,
            alpha,
        })
}

fn displacement_map_filter_state_from_json(
    value: &serde_json::Value,
) -> Option<DisplacementMapFilterArchiveState> {
    let point = value.get("map_point")?.as_array()?;
    let [x, y] = point.as_slice() else {
        return None;
    };
    let mode = match value.get("mode")?.as_u64()? {
        0 => ruffle_render::filters::DisplacementMapFilterMode::Clamp,
        1 => ruffle_render::filters::DisplacementMapFilterMode::Color,
        2 => ruffle_render::filters::DisplacementMapFilterMode::Ignore,
        3 => ruffle_render::filters::DisplacementMapFilterMode::Wrap,
        _ => return None,
    };
    let color = value.get("color")?.as_array()?;
    let [r, g, b, a] = color.as_slice() else {
        return None;
    };
    Some(DisplacementMapFilterArchiveState {
        map_point: (
            i32::try_from(x.as_i64()?).ok()?,
            i32::try_from(y.as_i64()?).ok()?,
        ),
        component_x: i32::try_from(value.get("component_x")?.as_i64()?).ok()?,
        component_y: i32::try_from(value.get("component_y")?.as_i64()?).ok()?,
        scale_x_bits: u32::try_from(value.get("scale_x_bits")?.as_u64()?).ok()?,
        scale_y_bits: u32::try_from(value.get("scale_y_bits")?.as_u64()?).ok()?,
        mode,
        color: (
            u8::try_from(r.as_u64()?).ok()?,
            u8::try_from(g.as_u64()?).ok()?,
            u8::try_from(b.as_u64()?).ok()?,
            u8::try_from(a.as_u64()?).ok()?,
        ),
    })
}

fn displacement_map_bitmap_id_from_json(value: &serde_json::Value) -> Option<Option<NodeId>> {
    let Some(value) = value.get("map_bitmap") else {
        return Some(None);
    };
    if value.is_null() {
        return Some(None);
    }
    Some(Some(NodeId::from_u32(
        u32::try_from(value.as_u64()?).ok()?,
    )?))
}

fn bitmap_data_archive_state_from_json(
    value: &serde_json::Value,
) -> Option<BitmapDataArchiveState> {
    let width = u32::try_from(value.get("width")?.as_u64()?).ok()?;
    let height = u32::try_from(value.get("height")?.as_u64()?).ok()?;
    let transparency = value.get("transparency")?.as_bool()?;
    let disposed = value.get("disposed")?.as_bool()?;
    let pixels = value
        .get("pixels")?
        .as_array()?
        .iter()
        .map(|pixel| {
            let pixel = pixel.as_array()?;
            let [r, g, b, a] = pixel.as_slice() else {
                return None;
            };
            Some([
                u8::try_from(r.as_u64()?).ok()?,
                u8::try_from(g.as_u64()?).ok()?,
                u8::try_from(b.as_u64()?).ok()?,
                u8::try_from(a.as_u64()?).ok()?,
            ])
        })
        .collect::<Option<Vec<_>>>()?;
    if disposed {
        return (width == 0 && height == 0 && pixels.is_empty()).then_some(
            BitmapDataArchiveState {
                pixels,
                width,
                height,
                transparency,
                disposed,
            },
        );
    }
    let expected_len = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?;
    (expected_len == pixels.len()).then_some(BitmapDataArchiveState {
        pixels,
        width,
        height,
        transparency,
        disposed,
    })
}

#[derive(Collect)]
#[collect(no_drop)]
struct BitmapDataSnapshotNode<'gc> {
    bitmap_data: BitmapData<'gc>,
}

impl<'gc> BitmapDataSnapshotNode<'gc> {
    fn from_snapshot_node(
        graph: &RestoredPlayerGraph<'gc>,
        id: NodeId,
    ) -> Result<BitmapData<'gc>, PlayerStateRestoreError> {
        let shell = graph.get_erased(id)?;
        // SAFETY: the graph codec for this tag allocates BitmapDataSnapshotNode shells.
        Ok(unsafe { Gc::cast::<Self>(shell) }.bitmap_data)
    }
}

pub(crate) struct Avm1BitmapDataSnapshotCodec;

impl<'gc> PlayerStateNodeCodec<'gc> for Avm1BitmapDataSnapshotCodec {
    fn type_tag(&self) -> &'static str {
        BITMAP_DATA_SNAPSHOT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        let state = bitmap_data_archive_state_from_json(payload)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let bitmap_data = BitmapData::from_snapshot_archive_state(mc, state);
        Ok(Gc::erase(Gc::new(
            mc,
            BitmapDataSnapshotNode { bitmap_data },
        )))
    }

    fn restore_edges(
        &self,
        _mc: &Mutation<'gc>,
        _shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        _graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if record.strong_refs.is_empty() && record.weak_refs.is_empty() {
            return Ok(());
        }
        Err(PlayerStateRestoreError::InvalidNodeData)
    }
}

impl<'gc> PlayerStateNodeCodec<'gc> for Avm1ObjectSnapshotCodec {
    fn type_tag(&self) -> &'static str {
        OBJECT_SNAPSHOT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        let native = match payload["native"].as_str() {
            Some("none" | "array" | "super") if !payload["native_value"].is_null() => {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            Some("none" | "super") => NativeObject::None,
            Some("array") => NativeObject::Array(()),
            Some("bool") if payload["native_value"].as_bool().is_some() => NativeObject::None,
            Some("number") if payload["native_value"]["bits"].as_u64().is_some() => {
                NativeObject::None
            }
            Some("date") if payload["native_value"]["bits"].as_u64().is_some() => {
                NativeObject::None
            }
            Some("color_transform")
                if payload["native_value"]["bits"]
                    .as_array()
                    .is_some_and(|bits| {
                        bits.len() == 8 && bits.iter().all(|bit| bit.as_u64().is_some())
                    }) =>
            {
                NativeObject::None
            }
            Some("transform")
                if payload["native_value"].is_null()
                    || payload["native_value"]["clip_reference"].as_u64().is_some() =>
            {
                NativeObject::None
            }
            Some("text_snapshot")
                if text_snapshot_chunks_from_json(&payload["native_value"]).is_ok() =>
            {
                NativeObject::None
            }
            Some("text_format")
                if TextFormatSnapshot::from_json_value(&payload["native_value"]).is_some() =>
            {
                NativeObject::None
            }
            Some("style_sheet")
                if style_sheet_styles_from_json(&payload["native_value"]).is_some() =>
            {
                NativeObject::None
            }
            Some("blur_filter")
                if blur_filter_state_from_json(&payload["native_value"]).is_some() =>
            {
                NativeObject::None
            }
            Some("color_matrix_filter")
                if color_matrix_filter_state_from_json(&payload["native_value"]).is_some() =>
            {
                NativeObject::None
            }
            Some("glow_filter")
                if glow_filter_state_from_json(&payload["native_value"]).is_some() =>
            {
                NativeObject::None
            }
            Some("drop_shadow_filter")
                if drop_shadow_filter_state_from_json(&payload["native_value"]).is_some() =>
            {
                NativeObject::None
            }
            Some("bevel_filter")
                if bevel_filter_state_from_json(&payload["native_value"]).is_some() =>
            {
                NativeObject::None
            }
            Some("gradient_bevel_filter" | "gradient_glow_filter")
                if gradient_filter_state_from_json(&payload["native_value"]).is_some() =>
            {
                NativeObject::None
            }
            Some("convolution_filter")
                if convolution_filter_state_from_json(&payload["native_value"]).is_some() =>
            {
                NativeObject::None
            }
            Some("displacement_map_filter")
                if displacement_map_filter_state_from_json(&payload["native_value"]).is_some()
                    && displacement_map_bitmap_id_from_json(&payload["native_value"]).is_some() =>
            {
                NativeObject::None
            }
            Some("bitmap_data")
                if payload["native_value"]["data"]
                    .as_u64()
                    .and_then(|id| u32::try_from(id).ok())
                    .and_then(NodeId::from_u32)
                    .is_some() =>
            {
                NativeObject::None
            }
            Some("xml")
                if payload["native_value"]["id_map"].as_u64().is_some()
                    && payload["native_value"]["children"].as_array().is_some()
                    && payload["native_value"]["status"].as_i64().is_some()
                    && (payload["native_value"]["loaded"].is_null()
                        || payload["native_value"]["loaded"].as_bool().is_some()) =>
            {
                NativeObject::None
            }
            Some("xml_node")
                if payload["native_value"]["node_type"]
                    .as_u64()
                    .is_some_and(|value| u8::try_from(value).is_ok())
                    && payload["native_value"]["attributes"].as_u64().is_some()
                    && payload["native_value"]["children"].as_array().is_some()
                    && (payload["native_value"]["node_value"].is_null()
                        || SnapshotString::from_json_value(
                            &payload["native_value"]["node_value"],
                        )
                        .and_then(|value| value.to_wstring())
                        .is_some())
                    && (payload["native_value"]["cached_child_nodes"].is_null()
                        || payload["native_value"]["cached_child_nodes"]
                            .as_u64()
                            .is_some()) =>
            {
                NativeObject::None
            }
            Some("shared_object") if payload["native_value"]["name"].as_str().is_some() => {
                NativeObject::None
            }
            Some("sound")
                if (payload["native_value"]["target"].is_null()
                    || SnapshotString::from_json_value(&payload["native_value"]["target"])
                        .and_then(|value| value.to_wstring())
                        .is_some())
                    && payload["native_value"]["position"]
                        .as_u64()
                        .is_some_and(|value| u32::try_from(value).is_ok())
                    && (payload["native_value"]["duration"].is_null()
                        || payload["native_value"]["duration"]
                            .as_u64()
                            .is_some_and(|value| u32::try_from(value).is_ok()))
                    && (payload["native_value"]["has_source"].is_null()
                        || payload["native_value"]["has_source"].as_bool().is_some())
                    && (payload["native_value"]["has_instance"].is_null()
                        || payload["native_value"]["has_instance"].as_bool().is_some())
                    && (!payload["native_value"]["has_instance"]
                        .as_bool()
                        .unwrap_or(false)
                        || payload["native_value"]["has_source"]
                            .as_bool()
                            .unwrap_or(false)) =>
            {
                NativeObject::None
            }
            Some("local_connection")
                if payload["native_value"].is_null()
                    || SnapshotString::from_json_value(&payload["native_value"])
                        .and_then(|value| value.to_wstring())
                        .is_some() =>
            {
                NativeObject::None
            }
            Some("net_connection") if payload["native_value"].is_null() => NativeObject::None,
            Some("xml_socket")
                if payload["native_value"]["timeout"]
                    .as_u64()
                    .is_some_and(|value| u32::try_from(value).is_ok())
                    && payload["native_value"]["read_buffer"]
                        .as_array()
                        .is_some_and(|buffer| {
                            buffer.iter().all(|byte| {
                                byte.as_u64().is_some_and(|byte| u8::try_from(byte).is_ok())
                            })
                        }) =>
            {
                NativeObject::None
            }
            Some("file_reference")
                if payload["native_value"]["is_initialised"]
                    .as_bool()
                    .is_some()
                    && ["creation_date", "modification_date"].iter().all(|key| {
                        payload["native_value"][key].is_null()
                            || payload["native_value"][key].as_u64().is_some()
                    })
                    && ["creator", "name", "post_data", "file_type"]
                        .iter()
                        .all(|key| {
                            payload["native_value"][key].is_null()
                                || SnapshotString::from_json_value(&payload["native_value"][key])
                                    .and_then(|value| value.to_wstring())
                                    .is_some()
                        })
                    && (payload["native_value"]["size"].is_null()
                        || payload["native_value"]["size"].as_u64().is_some())
                    && payload["native_value"]["data"]
                        .as_array()
                        .is_some_and(|data| {
                            data.iter().all(|byte| {
                                byte.as_u64().is_some_and(|byte| u8::try_from(byte).is_ok())
                            })
                        }) =>
            {
                NativeObject::None
            }
            Some("net_stream")
                if crate::streams::NetStreamArchiveState::from_json_value(
                    &payload["native_value"],
                )
                .is_some() =>
            {
                NativeObject::None
            }
            Some("string")
                if SnapshotString::from_json_value(&payload["native_value"])
                    .and_then(|value| value.to_wstring())
                    .is_some() =>
            {
                NativeObject::None
            }
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        };
        let shell = Gc::new(
            mc,
            RefLock::new(ObjectData {
                native,
                properties: PropertyMap::new(),
                interfaces: None,
                watchers: PropertyMap::new(),
            }),
        );
        if payload["native"].as_str() == Some("xml") {
            // SAFETY: this codec's shell is an AVM1 ObjectData allocation.
            let object = Object(unsafe { Gc::cast(Gc::erase(shell)) });
            let root = crate::avm1::XmlNode::new(mc, crate::avm1::ELEMENT_NODE, None);
            Xml::from_archive(
                mc,
                object,
                root,
                None,
                None,
                Object::new_without_proto(mc),
                XmlStatus::NoError,
                None,
            );
        }
        if payload["native"].as_str() == Some("xml_node") {
            // SAFETY: this codec's shell is an AVM1 ObjectData allocation.
            let object = Object(unsafe { Gc::cast(Gc::erase(shell)) });
            let node_value = if payload["native_value"]["node_value"].is_null() {
                None
            } else {
                Some(snapshot_string_from_json(
                    mc,
                    &payload["native_value"]["node_value"],
                )?)
            };
            let node_type = u8::try_from(
                payload["native_value"]["node_type"]
                    .as_u64()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            )
            .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
            let node = crate::avm1::XmlNode::from_archive(
                mc,
                object,
                node_type,
                node_value,
                Object::new_without_proto(mc),
            );
            object.set_native(mc, NativeObject::XmlNode(node));
        }
        Ok(Gc::erase(shell))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !record.weak_refs.is_empty() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let boxed_native = match record.payload["native"].as_str() {
            Some("bool") => Some(NativeObject::Bool(
                record.payload["native_value"]
                    .as_bool()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            )),
            Some("number") => Some(NativeObject::Number(BoxedF64::new(
                mc,
                f64::from_bits(
                    record.payload["native_value"]["bits"]
                        .as_u64()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                ),
            ))),
            Some("date") => Some(NativeObject::Date(Gc::new(
                mc,
                Cell::new(Date::from_raw_time(f64::from_bits(
                    record.payload["native_value"]["bits"]
                        .as_u64()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                ))),
            ))),
            Some("bitmap_data") => Some(NativeObject::BitmapData(
                BitmapDataSnapshotNode::from_snapshot_node(
                    graph,
                    snapshot_node_id_from_json(&record.payload["native_value"]["data"])
                        ?,
                )?,
            )),
            Some("color_transform") => {
                let bits = record.payload["native_value"]["bits"]
                    .as_array()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                    .iter()
                    .map(|bit| bit.as_u64().ok_or(PlayerStateRestoreError::InvalidNodeData))
                    .collect::<Result<Vec<_>, _>>()?;
                let bits: [u64; 8] = bits
                    .try_into()
                    .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
                Some(NativeObject::ColorTransform(Gc::new(
                    mc,
                    ColorTransformObject::from_snapshot_bits(bits),
                )))
            }
            Some("transform") => {
                let clip = if record.payload["native_value"].is_null() {
                    None
                } else {
                    let id = snapshot_node_id_from_json(
                        &record.payload["native_value"]["clip_reference"],
                    )?;
                    Some(MovieClipReference::from_snapshot_node(graph, id)?)
                };
                Some(NativeObject::Transform(
                    TransformObject::from_snapshot_reference(clip),
                ))
            }
            Some("text_snapshot") => Some(NativeObject::TextSnapshot(
                TextSnapshotObject::from_snapshot_chunks(
                    mc,
                    text_snapshot_chunks_from_json(&record.payload["native_value"])?,
                ),
            )),
            Some("text_format") => {
                let format = TextFormatSnapshot::from_json_value(&record.payload["native_value"])
                    .and_then(|snapshot| snapshot.to_format())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                Some(NativeObject::TextFormat(Gc::new(mc, RefCell::new(format))))
            }
            Some("style_sheet") => {
                let styles = style_sheet_styles_from_json(&record.payload["native_value"])
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let style_sheet = StyleSheetObject::new(mc);
                for (selector, format) in styles {
                    style_sheet.set_style(selector, format);
                }
                Some(NativeObject::StyleSheet(style_sheet))
            }
            Some("blur_filter") => Some(NativeObject::BlurFilter(
                crate::avm1::globals::blur_filter::BlurFilter::from_snapshot_state(
                    mc,
                    blur_filter_state_from_json(&record.payload["native_value"])
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                ),
            )),
            Some("color_matrix_filter") => Some(NativeObject::ColorMatrixFilter(
                crate::avm1::globals::color_matrix_filter::ColorMatrixFilter::from_filter(
                    mc,
                    swf::ColorMatrixFilter {
                        matrix: color_matrix_filter_state_from_json(
                            &record.payload["native_value"],
                        )
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                        .map(f32::from_bits),
                    },
                ),
            )),
            Some("glow_filter") => Some(NativeObject::GlowFilter(
                crate::avm1::globals::glow_filter::GlowFilter::from_snapshot_state(
                    mc,
                    glow_filter_state_from_json(&record.payload["native_value"])
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                ),
            )),
            Some("drop_shadow_filter") => Some(NativeObject::DropShadowFilter(
                crate::avm1::globals::drop_shadow_filter::DropShadowFilter::from_snapshot_archive_state(
                    mc,
                    drop_shadow_filter_state_from_json(&record.payload["native_value"])
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                ),
            )),
            Some("bevel_filter") => Some(NativeObject::BevelFilter(BevelFilter::from_snapshot_archive_state(
                mc,
                bevel_filter_state_from_json(&record.payload["native_value"])
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            ))),
            Some("gradient_bevel_filter") => Some(NativeObject::GradientBevelFilter(
                GradientFilter::from_snapshot_archive_state(
                    mc,
                    gradient_filter_state_from_json(&record.payload["native_value"])
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                ),
            )),
            Some("gradient_glow_filter") => Some(NativeObject::GradientGlowFilter(
                GradientFilter::from_snapshot_archive_state(
                    mc,
                    gradient_filter_state_from_json(&record.payload["native_value"])
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                ),
            )),
            Some("convolution_filter") => Some(NativeObject::ConvolutionFilter(
                ConvolutionFilter::from_snapshot_archive_state(
                    mc,
                    convolution_filter_state_from_json(&record.payload["native_value"])
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                ),
            )),
            Some("displacement_map_filter") => Some(NativeObject::DisplacementMapFilter(
                {
                    let filter = DisplacementMapFilter::from_snapshot_archive_state(
                        mc,
                        displacement_map_filter_state_from_json(
                            &record.payload["native_value"],
                        )
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                    );
                    if let Some(id) =
                        displacement_map_bitmap_id_from_json(&record.payload["native_value"])
                            .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                    {
                        filter.set_map_bitmap_data(
                            mc,
                            Some(BitmapDataSnapshotNode::from_snapshot_node(graph, id)?),
                        );
                    }
                    filter
                },
            )),
            Some("xml") => {
                let id_map_id =
                    snapshot_node_id_from_json(&record.payload["native_value"]["id_map"])?;
                let id_map = Object::from_snapshot_node(graph, id_map_id)?;
                let children = record.payload["native_value"]["children"]
                    .as_array()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                    .iter()
                    .map(|id| {
                        let id = snapshot_node_id_from_json(id)?;
                        let object = Object::from_snapshot_node(graph, id)?;
                        match object.native() {
                            NativeObject::XmlNode(node) => Ok(node),
                            _ => Err(PlayerStateRestoreError::InvalidNodeData),
                        }
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let parse_optional_string = |key: &str| {
                    if record.payload["native_value"][key].is_null() {
                        Ok(None)
                    } else {
                        snapshot_string_from_json(mc, &record.payload["native_value"][key])
                            .map(Some)
                    }
                };
                let xml_decl = parse_optional_string("xml_decl")?;
                let doctype = parse_optional_string("doctype")?;
                let status = match record.payload["native_value"]["status"].as_i64() {
                    Some(0) => XmlStatus::NoError,
                    Some(-2) => XmlStatus::CdataNotTerminated,
                    Some(-3) => XmlStatus::DeclNotTerminated,
                    Some(-4) => XmlStatus::DoctypeNotTerminated,
                    Some(-5) => XmlStatus::CommentNotTerminated,
                    Some(-6) => XmlStatus::ElementMalformed,
                    Some(-7) => XmlStatus::OutOfMemory,
                    Some(-8) => XmlStatus::AttributeNotTerminated,
                    Some(-9) => XmlStatus::MismatchedStart,
                    Some(-10) => XmlStatus::MismatchedEnd,
                    _ => return Err(PlayerStateRestoreError::InvalidNodeData),
                };
                let object = Object::from_snapshot_node(graph, record.id)?;
                let NativeObject::Xml(xml) = object.native() else {
                    return Err(PlayerStateRestoreError::InvalidNodeData);
                };
                xml.restore_archive_state(
                    mc,
                    xml_decl,
                    doctype,
                    id_map,
                    status,
                    record.payload["native_value"]["loaded"].as_bool(),
                );
                let root = xml.root();
                root.restore_archive_links(mc, None, None, None, children, root.attributes(), None);
                None
            }
            Some("xml_node") => {
                let attributes_id =
                    snapshot_node_id_from_json(&record.payload["native_value"]["attributes"])?;
                let attributes = Object::from_snapshot_node(graph, attributes_id)?;
                let children = record.payload["native_value"]["children"]
                    .as_array()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                    .iter()
                    .map(|id| {
                        let id = snapshot_node_id_from_json(id)?;
                        let object = Object::from_snapshot_node(graph, id)?;
                        match object.native() {
                            NativeObject::XmlNode(node) => Ok(node),
                            _ => Err(PlayerStateRestoreError::InvalidNodeData),
                        }
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let cached_child_nodes =
                    if record.payload["native_value"]["cached_child_nodes"].is_null() {
                        None
                    } else {
                        let id = snapshot_node_id_from_json(
                            &record.payload["native_value"]["cached_child_nodes"],
                        )?;
                        Some(Object::from_snapshot_node(graph, id)?)
                    };
                let restore_optional_node = |key: &str| {
                    if record.payload["native_value"][key].is_null() {
                        Ok(None)
                    } else {
                        let id = snapshot_node_id_from_json(&record.payload["native_value"][key])?;
                        let object = Object::from_snapshot_node(graph, id)?;
                        match object.native() {
                            NativeObject::XmlNode(node) => Ok(Some(node)),
                            NativeObject::Xml(xml) if key == "parent" => Ok(Some(xml.root())),
                            _ => Err(PlayerStateRestoreError::InvalidNodeData),
                        }
                    }
                };
                let parent = restore_optional_node("parent")?;
                let previous = restore_optional_node("previous")?;
                let next = restore_optional_node("next")?;
                let object = Object::from_snapshot_node(graph, record.id)?;
                let NativeObject::XmlNode(node) = object.native() else {
                    return Err(PlayerStateRestoreError::InvalidNodeData);
                };
                node.restore_archive_links(
                    mc,
                    parent,
                    previous,
                    next,
                    children,
                    attributes,
                    cached_child_nodes,
                );
                None
            }
            Some("string") => Some(NativeObject::String(snapshot_string_from_json(
                mc,
                &record.payload["native_value"],
            )?)),
            Some("shared_object") => {
                let name = record.payload["native_value"]["name"]
                    .as_str()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let mut shared_object =
                    crate::avm1::globals::shared_object::SharedObject::default();
                shared_object.set_name(name.to_string());
                Some(NativeObject::SharedObject(Gc::new(
                    mc,
                    RefCell::new(shared_object),
                )))
            }
            Some("sound") => {
                let target = if record.payload["native_value"]["target"].is_null() {
                    None
                } else {
                    Some(snapshot_string_from_json(
                        mc,
                        &record.payload["native_value"]["target"],
                    )?)
                };
                let position = u32::try_from(
                    record.payload["native_value"]["position"]
                        .as_u64()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                )
                .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
                let duration = record.payload["native_value"]["duration"]
                    .as_u64()
                    .map(u32::try_from)
                    .transpose()
                    .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
                let sound = crate::avm1::globals::sound::Sound::empty(mc, target);
                sound.set_position(position);
                sound.set_duration(duration);
                if !record.payload["native_value"]["external"].is_null() {
                    let external = &record.payload["native_value"]["external"];
                    let transform = &external["transform"];
                    let read_transform = |key: &str| {
                        transform[key]
                            .as_i64()
                            .and_then(|value| i32::try_from(value).ok())
                            .ok_or(PlayerStateRestoreError::InvalidNodeData)
                    };
                    sound.restore_external_state(
                        mc,
                        Some((
                            external["will_autoplay"]
                                .as_bool()
                                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                            crate::display_object::SoundTransform {
                                volume: read_transform("volume")?,
                                left_to_left: read_transform("left_to_left")?,
                                left_to_right: read_transform("left_to_right")?,
                                right_to_left: read_transform("right_to_left")?,
                                right_to_right: read_transform("right_to_right")?,
                            },
                            u32::try_from(
                                external["load_id"]
                                    .as_u64()
                                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                            )
                            .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?,
                        )),
                    );
                }
                Some(NativeObject::Sound(sound))
            }
            Some("local_connection") => {
                let name = if record.payload["native_value"].is_null() {
                    None
                } else {
                    Some(
                        snapshot_string_from_json(mc, &record.payload["native_value"])?
                            .as_wstr()
                            .to_owned(),
                    )
                };
                let local_connection = LocalConnection::new(mc);
                local_connection.restore_connection_name(name);
                Some(NativeObject::LocalConnection(local_connection))
            }
            Some("net_connection") => Some(NativeObject::NetConnection(NetConnection::new(mc))),
            Some("xml_socket") => {
                let timeout = u32::try_from(
                    record.payload["native_value"]["timeout"]
                        .as_u64()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                )
                .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
                let read_buffer = record.payload["native_value"]["read_buffer"]
                    .as_array()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                    .iter()
                    .map(|byte| {
                        byte.as_u64()
                            .and_then(|byte| u8::try_from(byte).ok())
                            .ok_or(PlayerStateRestoreError::InvalidNodeData)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let socket = XmlSocket::new(mc);
                socket.restore_cold_archive_state(timeout, read_buffer);
                Some(NativeObject::XmlSocket(socket))
            }
            Some("file_reference") => {
                let restore_date = |key: &str| {
                    if record.payload["native_value"][key].is_null() {
                        Ok(None)
                    } else {
                        let id = snapshot_node_id_from_json(&record.payload["native_value"][key])?;
                        let object = Object::from_snapshot_node(graph, id)?;
                        if !matches!(object.native(), NativeObject::Date(_)) {
                            return Err(PlayerStateRestoreError::InvalidNodeData);
                        }
                        Ok(Some(object))
                    }
                };
                let restore_string = |key: &str| {
                    if record.payload["native_value"][key].is_null() {
                        Ok(None)
                    } else {
                        snapshot_string_from_json(mc, &record.payload["native_value"][key])
                            .map(Some)
                    }
                };
                let creation_date = restore_date("creation_date")?;
                let modification_date = restore_date("modification_date")?;
                let data = record.payload["native_value"]["data"]
                    .as_array()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                    .iter()
                    .map(|byte| {
                        byte.as_u64()
                            .and_then(|byte| u8::try_from(byte).ok())
                            .ok_or(PlayerStateRestoreError::InvalidNodeData)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let file_reference = FileReferenceObject::new(mc);
                file_reference.restore_archive_state(
                    mc,
                    FileReferenceArchiveState {
                        is_initialised: record.payload["native_value"]["is_initialised"]
                            .as_bool()
                            .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                        creation_date,
                        creator: restore_string("creator")?,
                        modification_date,
                        name: restore_string("name")?,
                        post_data: restore_string("post_data")?,
                        size: record.payload["native_value"]["size"].as_u64(),
                        file_type: restore_string("file_type")?,
                        data,
                    },
                );
                Some(NativeObject::FileReference(file_reference))
            }
            Some("net_stream") => {
                let state = crate::streams::NetStreamArchiveState::from_json_value(
                    &record.payload["native_value"],
                )
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let object = Object::from_snapshot_node(graph, record.id)?;
                let net_stream = NetStream::new_avm1(mc, object);
                net_stream.restore_cold_archive_state(mc, state);
                Some(NativeObject::NetStream(net_stream))
            }
            Some("video") => None,
            _ if record.payload["native_value"].is_null() => None,
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        };
        let mut expected_refs = Vec::new();
        if record.payload["native"].as_str() == Some("transform")
            && !record.payload["native_value"].is_null()
        {
            expected_refs.push(snapshot_node_id_from_json(
                &record.payload["native_value"]["clip_reference"],
            )?);
        }
        match record.payload["native"].as_str() {
            Some("bitmap_data") => expected_refs.push(snapshot_node_id_from_json(
                &record.payload["native_value"]["data"],
            )?),
            Some("displacement_map_filter") => {
                if let Some(id) =
                    displacement_map_bitmap_id_from_json(&record.payload["native_value"])
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                {
                    expected_refs.push(id);
                }
            }
            Some("xml") => {
                expected_refs.push(snapshot_node_id_from_json(
                    &record.payload["native_value"]["id_map"],
                )?);
                expected_refs.extend(
                    record.payload["native_value"]["children"]
                        .as_array()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                        .iter()
                        .map(snapshot_node_id_from_json)
                        .collect::<Result<Vec<_>, _>>()?,
                );
            }
            Some("xml_node") => {
                expected_refs.push(snapshot_node_id_from_json(
                    &record.payload["native_value"]["attributes"],
                )?);
                if !record.payload["native_value"]["cached_child_nodes"].is_null() {
                    expected_refs.push(snapshot_node_id_from_json(
                        &record.payload["native_value"]["cached_child_nodes"],
                    )?);
                }
                for key in ["parent", "previous", "next"] {
                    if !record.payload["native_value"][key].is_null() {
                        expected_refs.push(snapshot_node_id_from_json(
                            &record.payload["native_value"][key],
                        )?);
                    }
                }
                expected_refs.extend(
                    record.payload["native_value"]["children"]
                        .as_array()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                        .iter()
                        .map(snapshot_node_id_from_json)
                        .collect::<Result<Vec<_>, _>>()?,
                );
            }
            Some("file_reference") => {
                for key in ["creation_date", "modification_date"] {
                    if !record.payload["native_value"][key].is_null() {
                        expected_refs.push(snapshot_node_id_from_json(
                            &record.payload["native_value"][key],
                        )?);
                    }
                }
            }
            _ => {}
        }
        if !record.payload["detached_display_tree"].is_null() {
            if !matches!(
                record.payload["native"].as_str(),
                Some("button" | "edit_text" | "video")
            ) {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            #[cfg(feature = "serde")]
            expected_refs.extend(crate::avm1::runtime::display_tree_snapshot_object_ids(
                &record.payload["detached_display_tree"],
            )?);
            #[cfg(not(feature = "serde"))]
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let super_object = if record.payload["native"].as_str() == Some("super") {
            if !record.payload["function"].is_null()
                || !record.payload["function_code"].is_null()
                || !record.payload["interfaces"].is_null()
                || record.payload["properties"]
                    .as_array()
                    .is_none_or(|properties| !properties.is_empty())
                || record.payload["watchers"]
                    .as_array()
                    .is_none_or(|watchers| !watchers.is_empty())
            {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            let this_id = snapshot_node_id_from_json(&record.payload["super"]["this"])?;
            let depth = record.payload["super"]["depth"]
                .as_u64()
                .and_then(|depth| u8::try_from(depth).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            expected_refs.push(this_id);
            Some(SuperObject::new(
                Object::from_snapshot_node(graph, this_id)?,
                depth,
            ))
        } else {
            if !record.payload["super"].is_null() {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            None
        };
        if record.payload["native"].as_str() == Some("function_alias") {
            expected_refs.push(snapshot_node_id_from_json(
                &record.payload["function_code"],
            )?);
        } else if !record.payload["function_code"].is_null() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let mut properties = Vec::new();
        let case_sensitive = record.payload["case_sensitive"].as_bool().unwrap_or(true);
        let encoded_properties = record.payload["properties"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        for encoded in encoded_properties {
            let name = snapshot_string_from_json(mc, &encoded["name"])?;
            let value = Avm1ValueSnapshot::from_json_value(&encoded["value"])?;
            if let Some(id) = value.strong_node_id() {
                expected_refs.push(id);
            }
            let data = value.restore(mc, graph)?;
            let getter = if encoded["getter"].is_null() {
                None
            } else {
                let id = snapshot_node_id_from_json(&encoded["getter"])?;
                expected_refs.push(id);
                Some(Object::from_snapshot_node(graph, id)?)
            };
            let setter = if encoded["setter"].is_null() {
                None
            } else {
                let id = snapshot_node_id_from_json(&encoded["setter"])?;
                expected_refs.push(id);
                Some(Object::from_snapshot_node(graph, id)?)
            };
            let attributes = encoded["attributes"]
                .as_u64()
                .and_then(|bits| u16::try_from(bits).ok())
                .map(Attribute::from_bits_retain)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            properties.push((
                name,
                Property::from_snapshot(data, getter, setter, attributes),
            ));
        }

        let interfaces = if record.payload["interfaces"].is_null() {
            None
        } else {
            Some(
                record.payload["interfaces"]
                    .as_array()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                    .iter()
                    .map(|encoded| {
                        let id = snapshot_node_id_from_json(encoded)?;
                        expected_refs.push(id);
                        Object::from_snapshot_node(graph, id)
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            )
        };

        let mut watchers = Vec::new();
        let encoded_watchers = record.payload["watchers"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        for encoded in encoded_watchers {
            let name = snapshot_string_from_json(mc, &encoded["name"])?;
            let callback_id = snapshot_node_id_from_json(&encoded["callback"])?;
            expected_refs.push(callback_id);
            let callback = Object::from_snapshot_node(graph, callback_id)?;
            let user_data = Avm1ValueSnapshot::from_json_value(&encoded["user_data"])?;
            if let Some(id) = user_data.strong_node_id() {
                expected_refs.push(id);
            }
            watchers.push((name, Watcher::new(callback, user_data.restore(mc, graph)?)));
        }
        let function = if record.payload["native"].as_str() == Some("function_action") {
            Some(FunctionObject::restore_action(
                mc,
                &record.payload["function"],
                graph,
                &mut expected_refs,
            )?)
        } else {
            if !record.payload["function"].is_null() {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            None
        };
        if expected_refs != record.strong_refs {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }

        // SAFETY: the restorer dispatched this record to its registered object codec.
        let object = unsafe { Gc::cast::<RefLock<ObjectData<'gc>>>(shell) };
        let mut data = object.borrow_mut(mc);
        if let Some(native) = boxed_native {
            data.native = native;
        }
        if let Some(super_object) = super_object {
            data.native = NativeObject::Super(super_object);
        }
        if let Some(function) = function {
            data.native = NativeObject::Function(Gc::new(mc, function));
        }
        data.properties = PropertyMap::new();
        for (name, property) in properties {
            data.properties.insert(name, property, case_sensitive);
        }
        data.interfaces = interfaces;
        data.watchers = PropertyMap::new();
        for (name, watcher) in watchers {
            data.watchers.insert(name, watcher, case_sensitive);
        }
        Ok(())
    }
}

impl<'gc> PlayerStateNodeCodec<'gc> for Avm1FunctionObjectSnapshotCodec {
    fn type_tag(&self) -> &'static str {
        FUNCTION_OBJECT_SNAPSHOT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["native"].as_str() != Some("function_action") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(Gc::new(
            mc,
            RefLock::new(ObjectData {
                native: NativeObject::None,
                properties: PropertyMap::new(),
                interfaces: None,
                watchers: PropertyMap::new(),
            }),
        )))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        Avm1ObjectSnapshotCodec.restore_edges(mc, shell, record, graph)
    }
}

impl<'gc> PlayerStateNodeCodec<'gc> for Avm1ExternalFunctionSnapshotCodec {
    fn type_tag(&self) -> &'static str {
        EXTERNAL_FUNCTION_SNAPSHOT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["native"].as_str() != Some("external_function") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(Gc::new(
            mc,
            RefLock::new(ObjectData {
                native: NativeObject::None,
                properties: PropertyMap::new(),
                interfaces: None,
                watchers: PropertyMap::new(),
            }),
        )))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        Avm1ObjectSnapshotCodec.restore_edges(mc, shell, record, graph)
    }
}

/// Restores a distinct AVM1 function object by rebinding it to a canonical
/// native callable node after graph shells and own properties are restored.
pub struct Avm1NativeFunctionAliasSnapshotCodec;

impl<'gc> PlayerStateNodeCodec<'gc> for Avm1NativeFunctionAliasSnapshotCodec {
    fn type_tag(&self) -> &'static str {
        NATIVE_FUNCTION_ALIAS_SNAPSHOT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["native"].as_str() != Some("function_alias") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(Gc::new(
            mc,
            RefLock::new(ObjectData {
                native: NativeObject::None,
                properties: PropertyMap::new(),
                interfaces: None,
                watchers: PropertyMap::new(),
            }),
        )))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        Avm1ObjectSnapshotCodec.restore_edges(mc, shell, record, graph)
    }
}

impl<'gc> PlayerStateNodeCodec<'gc> for Avm1DisplayObjectSnapshotCodec {
    fn type_tag(&self) -> &'static str {
        DISPLAY_OBJECT_SNAPSHOT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["native"].as_str() != Some("movie_clip") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(Gc::new(
            mc,
            RefLock::new(ObjectData {
                native: NativeObject::None,
                properties: PropertyMap::new(),
                interfaces: None,
                watchers: PropertyMap::new(),
            }),
        )))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        Avm1ObjectSnapshotCodec.restore_edges(mc, shell, record, graph)
    }
}

impl<'gc> PlayerStateNodeCodec<'gc> for Avm1ButtonSnapshotCodec {
    fn type_tag(&self) -> &'static str {
        BUTTON_SNAPSHOT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["native"].as_str() != Some("button") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(Gc::new(
            mc,
            RefLock::new(ObjectData {
                native: NativeObject::None,
                properties: PropertyMap::new(),
                interfaces: None,
                watchers: PropertyMap::new(),
            }),
        )))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        Avm1ObjectSnapshotCodec.restore_edges(mc, shell, record, graph)
    }
}

impl<'gc> PlayerStateNodeCodec<'gc> for Avm1EditTextSnapshotCodec {
    fn type_tag(&self) -> &'static str {
        EDIT_TEXT_SNAPSHOT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["native"].as_str() != Some("edit_text") {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(Gc::new(
            mc,
            RefLock::new(ObjectData {
                native: NativeObject::None,
                properties: PropertyMap::new(),
                interfaces: None,
                watchers: PropertyMap::new(),
            }),
        )))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        Avm1ObjectSnapshotCodec.restore_edges(mc, shell, record, graph)
    }
}

impl<'gc> PlayerStateNodeCodec<'gc> for Avm1VideoSnapshotCodec {
    fn type_tag(&self) -> &'static str {
        VIDEO_SNAPSHOT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        if payload["native"].as_str() != Some("video") || !payload["native_value"].is_null() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::erase(Gc::new(
            mc,
            RefLock::new(ObjectData {
                native: NativeObject::None,
                properties: PropertyMap::new(),
                interfaces: None,
                watchers: PropertyMap::new(),
            }),
        )))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        Avm1ObjectSnapshotCodec.restore_edges(mc, shell, record, graph)
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;
    use crate::player_state::{
        AvmRngState, PLAYER_STATE_HEADER_VERSION, PlayerStateGraphBuilder, PlayerStateHeader,
        restore_player_state_graph,
    };
    use gc_arena::{Arena, Rootable};
    use ruffle_wstr::Units;

    #[derive(Collect)]
    #[collect(no_drop)]
    struct TestRoot<'gc> {
        restore_shells: Gc<'gc, RefLock<Vec<Gc<'gc, ()>>>>,
    }

    #[test]
    fn script_object_codec_restores_ordered_properties_and_cycles() {
        let arena = Arena::<Rootable![TestRoot<'_>]>::new(|mc| TestRoot {
            restore_shells: Gc::new(mc, RefLock::new(Vec::new())),
        });
        arena.mutate(|mc, root| {
            let first = Object::new_without_proto(mc);
            let second = Object::new_without_proto(mc);
            {
                let mut data = first.0.borrow_mut(mc);
                data.properties.insert(
                    AvmString::new_utf8(mc, "next"),
                    Property::new_stored(Value::Object(second), Attribute::DONT_ENUM),
                    true,
                );
                data.properties.insert(
                    AvmString::new_utf8(mc, "count"),
                    Property::new_stored(Value::Number(42.0), Attribute::READ_ONLY),
                    true,
                );
            }
            second.0.borrow_mut(mc).properties.insert(
                AvmString::new_utf8(mc, "back"),
                Property::new_stored(Value::Object(first), Attribute::empty()),
                true,
            );

            let mut writer = PlayerStateGraphBuilder::new(
                "3".repeat(64),
                PlayerStateHeader {
                    version: PLAYER_STATE_HEADER_VERSION,
                    player_version: Some(crate::DEFAULT_PLAYER_VERSION.into()),
                    frames_advanced_total: 8,
                    current_frame: Some(3),
                    frame_rate: 12.0,
                    frame_accumulator_ms: 0.0,
                    time_offset: 0,
                    wall_clock_elapsed_ms: 10,
                    forced_frame_rate: false,
                    time_til_next_timer_ms: None,
                    actions_since_timeout_check: 0,
                    rng: AvmRngState::default(),
                },
            );
            let root_id = first.snapshot_node(mc, &mut writer).unwrap();
            writer.add_root(root_id);
            let archive = writer.finish().unwrap();

            let codecs = crate::avm1::player_state_node_codecs();
            let codec_refs = codecs
                .iter()
                .map(|codec| codec.as_ref())
                .collect::<Vec<_>>();
            let mut restore_shells = root.restore_shells.borrow_mut(mc);
            let graph =
                restore_player_state_graph(&archive, mc, &mut restore_shells, &codec_refs).unwrap();
            let restored_first = Object::from_snapshot_node(&graph, root_id).unwrap();
            let restored_first_data = restored_first.0.borrow();
            let entries = restored_first_data
                .properties
                .iter_in_insertion_order()
                .collect::<Vec<_>>();
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].0.to_utf8_lossy(), "next");
            assert_eq!(
                entries[0].1.attributes().bits(),
                Attribute::DONT_ENUM.bits()
            );
            assert_eq!(entries[1].0.to_utf8_lossy(), "count");
            assert_eq!(
                entries[1].1.attributes().bits(),
                Attribute::READ_ONLY.bits()
            );

            let Value::Object(restored_second) = entries[0].1.data() else {
                panic!("next property should retain its object reference");
            };
            let Value::Object(restored_back) = restored_second
                .0
                .borrow()
                .properties
                .get(AvmString::new_utf8(mc, "back"), true)
                .unwrap()
                .data()
            else {
                panic!("back property should retain its object reference");
            };
            assert!(Object::ptr_eq(restored_first, restored_back));
        });
    }

    #[test]
    fn common_avm1_native_wrappers_round_trip_payloads_losslessly() {
        let arena = Arena::<Rootable![TestRoot<'_>]>::new(|mc| TestRoot {
            restore_shells: Gc::new(mc, RefLock::new(Vec::new())),
        });
        arena.mutate(|mc, root| {
            let number_bits = 0x7ff8_0000_0000_0042;
            let date_bits = 0x7ff8_0000_0000_0031;
            let color_bits = [
                0x7ff8_0000_0000_0011,
                0x8000_0000_0000_0000,
                0x3ff0_0000_0000_0001,
                0x4000_0000_0000_0000,
                0x4010_0000_0000_0000,
                0xc010_0000_0000_0000,
                0x0000_0000_0000_0000,
                0x7ff0_0000_0000_0000,
            ];
            let string_units = [0xD800, u16::from(b'x')];
            let boxed_bool = Object::new_without_proto(mc);
            boxed_bool.0.borrow_mut(mc).native = NativeObject::Bool(true);
            let boxed_number = Object::new_without_proto(mc);
            boxed_number.0.borrow_mut(mc).native =
                NativeObject::Number(BoxedF64::new(mc, f64::from_bits(number_bits)));
            let boxed_string = Object::new_without_proto(mc);
            boxed_string.0.borrow_mut(mc).native = NativeObject::String(AvmString::new(
                mc,
                WStr::from_units(Units::Wide(&string_units[..])).to_owned(),
            ));
            let boxed_date = Object::new_without_proto(mc);
            boxed_date.0.borrow_mut(mc).native = NativeObject::Date(Gc::new(
                mc,
                Cell::new(Date::from_raw_time(f64::from_bits(date_bits))),
            ));
            let boxed_color_transform = Object::new_without_proto(mc);
            boxed_color_transform.0.borrow_mut(mc).native = NativeObject::ColorTransform(Gc::new(
                mc,
                ColorTransformObject::from_snapshot_bits(color_bits),
            ));
            let boxed_sound = Object::new_without_proto(mc);
            let sound = crate::avm1::globals::sound::Sound::empty(
                mc,
                Some(AvmString::new_utf8(mc, "_root.owner")),
            );
            sound.set_position(1234);
            sound.set_duration(Some(4321));
            boxed_sound.0.borrow_mut(mc).native = NativeObject::Sound(sound);
            let transform = Object::new_without_proto(mc);
            let transform_reference =
                MovieClipReference::from_path(mc, WStr::from_units(b"_root.target"));
            transform.0.borrow_mut(mc).native = NativeObject::Transform(
                TransformObject::from_snapshot_reference(Some(transform_reference)),
            );
            let unbound_transform = Object::new_without_proto(mc);
            unbound_transform.0.borrow_mut(mc).native =
                NativeObject::Transform(TransformObject::from_snapshot_reference(None));
            let text_snapshot = Object::new_without_proto(mc);
            text_snapshot.0.borrow_mut(mc).native =
                NativeObject::TextSnapshot(TextSnapshotObject::from_snapshot_chunks(
                    mc,
                    vec![
                        (WStr::from_units(b"first").to_owned(), 0),
                        (WStr::from_units(b"text").to_owned(), 5),
                    ],
                ));
            let mut text_format_data = TextFormat::empty();
            text_format_data.font = Some(WStr::from_units(b"Archive Sans").to_owned());
            text_format_data.size = Some(17.5);
            text_format_data.color = Some(swf::Color {
                r: 0x12,
                g: 0x34,
                b: 0x56,
                a: 0x78,
            });
            text_format_data.align = Some(swf::TextAlign::Center);
            text_format_data.bold = Some(true);
            text_format_data.tab_stops = Some(vec![4.5, 19.25]);
            text_format_data.target = Some(WStr::from_units(b"_blank").to_owned());
            let format_payload = TextFormatSnapshot::from_format(&text_format_data).to_json_value();
            assert!(TextFormatSnapshot::from_json_value(&format_payload).is_some());
            let mut malformed_format_payload = format_payload.clone();
            malformed_format_payload
                .as_object_mut()
                .unwrap()
                .remove("bold");
            assert!(TextFormatSnapshot::from_json_value(&malformed_format_payload).is_none());
            let mut invalid_align_payload = format_payload;
            invalid_align_payload["align"] = serde_json::json!(9);
            assert!(TextFormatSnapshot::from_json_value(&invalid_align_payload).is_none());
            let text_format = Object::new_without_proto(mc);
            text_format.0.borrow_mut(mc).native =
                NativeObject::TextFormat(Gc::new(mc, RefCell::new(text_format_data)));
            let objects = [
                boxed_bool,
                boxed_number,
                boxed_string,
                boxed_date,
                boxed_color_transform,
                boxed_sound,
                transform,
                unbound_transform,
                text_snapshot,
                text_format,
            ];
            let mut writer = PlayerStateGraphBuilder::new(
                "4".repeat(64),
                PlayerStateHeader {
                    version: PLAYER_STATE_HEADER_VERSION,
                    player_version: Some(crate::DEFAULT_PLAYER_VERSION.into()),
                    frames_advanced_total: 8,
                    current_frame: Some(3),
                    frame_rate: 12.0,
                    frame_accumulator_ms: 0.0,
                    time_offset: 0,
                    wall_clock_elapsed_ms: 10,
                    forced_frame_rate: false,
                    time_til_next_timer_ms: None,
                    actions_since_timeout_check: 0,
                    rng: AvmRngState::default(),
                },
            );
            let ids = objects
                .into_iter()
                .map(|object| {
                    let id = object.snapshot_node(mc, &mut writer).unwrap();
                    writer.add_root(id);
                    id
                })
                .collect::<Vec<_>>();
            let archive = writer.finish().unwrap();
            let codecs = crate::avm1::player_state_node_codecs();
            let codec_refs = codecs
                .iter()
                .map(|codec| codec.as_ref())
                .collect::<Vec<_>>();
            let mut restore_shells = root.restore_shells.borrow_mut(mc);
            let graph =
                restore_player_state_graph(&archive, mc, &mut restore_shells, &codec_refs).unwrap();

            let restored_bool = Object::from_snapshot_node(&graph, ids[0]).unwrap();
            assert!(matches!(
                restored_bool.0.borrow().native,
                NativeObject::Bool(true)
            ));
            let restored_number = Object::from_snapshot_node(&graph, ids[1]).unwrap();
            assert!(matches!(
                restored_number.0.borrow().native,
                NativeObject::Number(value) if value.value().to_bits() == number_bits
            ));
            let restored_string = Object::from_snapshot_node(&graph, ids[2]).unwrap();
            let restored_string = restored_string.0.borrow();
            let NativeObject::String(restored_string) = restored_string.native else {
                panic!("boxed string should retain its native wrapper");
            };
            let restored_string = SnapshotString::from_wstr(restored_string.as_wstr());
            assert!(restored_string.wide);
            assert_eq!(restored_string.units, string_units);
            let restored_date = Object::from_snapshot_node(&graph, ids[3]).unwrap();
            assert!(matches!(
                restored_date.0.borrow().native,
                NativeObject::Date(value) if value.get().time().to_bits() == date_bits
            ));
            let restored_color_transform = Object::from_snapshot_node(&graph, ids[4]).unwrap();
            assert!(matches!(
                restored_color_transform.0.borrow().native,
                NativeObject::ColorTransform(value) if value.snapshot_bits() == color_bits
            ));
            let restored_sound = Object::from_snapshot_node(&graph, ids[5]).unwrap();
            let NativeObject::Sound(restored_sound) = restored_sound.0.borrow().native else {
                panic!("AVM1 Sound should retain its native wrapper");
            };
            let (target, position, duration, sound_handle, has_instance, external) = restored_sound
                .snapshot_wrapper_state()
                .expect("empty AVM1 Sound should remain restorable");
            assert_eq!(target.unwrap().to_utf8_lossy(), "_root.owner");
            assert_eq!(position, 1234);
            assert_eq!(duration, Some(4321));
            assert!(sound_handle.is_none());
            assert!(!has_instance);
            assert!(external.is_none());

            let restored_transform = Object::from_snapshot_node(&graph, ids[6]).unwrap();
            let NativeObject::Transform(restored_transform) = restored_transform.0.borrow().native
            else {
                panic!("AVM1 Transform should retain its native wrapper");
            };
            assert_eq!(
                restored_transform
                    .snapshot_reference()
                    .unwrap()
                    .path()
                    .to_utf8_lossy(),
                "_root.target"
            );
            let restored_unbound_transform = Object::from_snapshot_node(&graph, ids[7]).unwrap();
            assert!(matches!(
                restored_unbound_transform.0.borrow().native,
                NativeObject::Transform(transform) if transform.snapshot_reference().is_none()
            ));
            let restored_text_snapshot = Object::from_snapshot_node(&graph, ids[8]).unwrap();
            let NativeObject::TextSnapshot(restored_text_snapshot) =
                restored_text_snapshot.0.borrow().native
            else {
                panic!("AVM1 TextSnapshot should retain its native wrapper");
            };
            let restored_text_snapshot = restored_text_snapshot.text_snapshot();
            assert_eq!(restored_text_snapshot.count(), 9);
            assert_eq!(
                restored_text_snapshot.get_text(0, 9, true).to_utf8_lossy(),
                "first\ntext"
            );
            assert_eq!(
                restored_text_snapshot.find_text(0, WStr::from_units(b"TEXT"), false),
                5
            );
            let restored_text_format = Object::from_snapshot_node(&graph, ids[9]).unwrap();
            let NativeObject::TextFormat(restored_text_format) =
                restored_text_format.0.borrow().native
            else {
                panic!("AVM1 TextFormat should retain its native wrapper");
            };
            let restored_text_format = restored_text_format.borrow();
            assert_eq!(
                restored_text_format.font.as_deref(),
                Some(WStr::from_units(b"Archive Sans"))
            );
            assert_eq!(
                restored_text_format.size.map(f64::to_bits),
                Some(17.5f64.to_bits())
            );
            assert_eq!(
                restored_text_format.color,
                Some(swf::Color {
                    r: 0x12,
                    g: 0x34,
                    b: 0x56,
                    a: 0x78,
                })
            );
            assert_eq!(restored_text_format.align, Some(swf::TextAlign::Center));
            assert_eq!(restored_text_format.bold, Some(true));
            assert_eq!(restored_text_format.tab_stops, Some(vec![4.5, 19.25]));
            assert_eq!(
                restored_text_format.target.as_deref(),
                Some(WStr::from_units(b"_blank"))
            );
        });
    }

    #[test]
    fn script_object_codec_restores_displacement_filter_scalar_state() {
        let arena = Arena::<Rootable![TestRoot<'_>]>::new(|mc| TestRoot {
            restore_shells: Gc::new(mc, RefLock::new(Vec::new())),
        });
        arena.mutate(|mc, root| {
            let state = DisplacementMapFilterArchiveState {
                map_point: (-7, 13),
                component_x: 8,
                component_y: -1,
                scale_x_bits: f32::NAN.to_bits(),
                scale_y_bits: (-2.5_f32).to_bits(),
                mode: ruffle_render::filters::DisplacementMapFilterMode::Color,
                color: (17, 34, 51, 68),
            };
            let filter = DisplacementMapFilter::from_snapshot_archive_state(mc, state.clone());
            let object = Object::new_without_proto(mc);
            assert!(object.set_native(mc, NativeObject::DisplacementMapFilter(filter)));
            let mut writer = PlayerStateGraphBuilder::new(
                "4".repeat(64),
                PlayerStateHeader {
                    version: PLAYER_STATE_HEADER_VERSION,
                    player_version: Some(crate::DEFAULT_PLAYER_VERSION.into()),
                    frames_advanced_total: 0,
                    current_frame: Some(1),
                    frame_rate: 24.0,
                    frame_accumulator_ms: 0.0,
                    time_offset: 0,
                    wall_clock_elapsed_ms: 0,
                    forced_frame_rate: false,
                    time_til_next_timer_ms: None,
                    actions_since_timeout_check: 0,
                    rng: AvmRngState::default(),
                },
            );
            let id = object.snapshot_node(mc, &mut writer).unwrap();
            writer.add_root(id);
            let archive = writer.finish().unwrap();
            let codecs = crate::avm1::player_state_node_codecs();
            let codec_refs = codecs
                .iter()
                .map(|codec| codec.as_ref())
                .collect::<Vec<_>>();
            let mut restore_shells = root.restore_shells.borrow_mut(mc);
            let graph =
                restore_player_state_graph(&archive, mc, &mut restore_shells, &codec_refs).unwrap();
            let restored = Object::from_snapshot_node(&graph, id).unwrap();
            let NativeObject::DisplacementMapFilter(restored_filter) = restored.native() else {
                panic!("expected restored DisplacementMapFilter");
            };
            assert_eq!(restored_filter.snapshot_archive_state(), state);
        });
    }
}
