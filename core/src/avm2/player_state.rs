//! AVM2 value/object graph codecs for Player state.
#![allow(dead_code)] // The domain-global and function-scope adapters are still being connected.

use crate::avm2::Avm2;
use crate::avm2::array::ArrayStorage;
use crate::avm2::dynamic_map::DynamicKey;
use crate::avm2::object::{
    ArrayObject, ClassObject, Object, ScriptObject, ScriptObjectData, ScriptObjectWrapper, TObject,
};
use crate::avm2::scope::{Scope, ScopeChain};
use crate::avm2::value::Avm2ValueSnapshot;
use crate::context::UpdateContext;
use crate::player_state::{
    NodeId, PlayerStateGraphBuilder, PlayerStateGraphError, PlayerStateNodeCodec,
    PlayerStateRestoreError, RestoredPlayerGraph, RuntimeNodeRecord, SnapshotString,
};
use crate::string::AvmString;
use gc_arena::{DynamicRoot, DynamicRootSet, Gc, Mutation, Rootable};

const SCRIPT_OBJECT_TYPE_TAG: &str = "ruffle.avm2.script_object.v1";
const ARRAY_OBJECT_TYPE_TAG: &str = "ruffle.avm2.array_object.v1";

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

/// Capture a closure's explicit scope values and retain their object graph as
/// roots. The owning FunctionObject codec can embed this payload in its node.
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
                let id = snapshot_object_root(object, context, graph)?;
                graph.add_root(id);
                Ok(id)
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
    context: &UpdateContext<'gc>,
    graph: &RestoredPlayerGraph<'gc>,
) -> Result<ScopeChain<'gc>, PlayerStateRestoreError> {
    let domain = context
        .avm2
        .domain_by_id(context.gc_context, snapshot.domain_id)
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
    let mut scopes = Vec::with_capacity(snapshot.scopes.len());
    for scope in &snapshot.scopes {
        let value = scope.value.restore(context.gc_context, |id| {
            Avm2ObjectNodeCodec::object_from_graph(graph, id)
        })?;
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
    Ok(ScopeChain::from_scope_entries(
        context.gc_context,
        domain,
        &scopes,
    ))
}

#[derive(Clone)]
pub(crate) struct Avm2ObjectHandle {
    root: DynamicRoot<Rootable![ScriptObjectData<'_>]>,
    array: bool,
}

impl Avm2ObjectHandle {
    pub(crate) fn stash<'gc>(context: &UpdateContext<'gc>, object: Object<'gc>) -> Self {
        let (base, array) = match object {
            Object::ScriptObject(object) => (object.0, false),
            Object::ArrayObject(object) => (object.gc_base(), true),
            _ => panic!("AVM2 ObjectHandle only supports ScriptObject and ArrayObject roots"),
        };
        Self {
            root: context.dynamic_root.stash(context.gc_context, base),
            array,
        }
    }

    pub(crate) fn fetch<'gc>(&self, context: &UpdateContext<'gc>) -> Object<'gc> {
        Self::fetch_from_root_set(&self.root, self.array, &context.dynamic_root)
    }

    fn fetch_from_root_set<'gc>(
        root: &DynamicRoot<Rootable![ScriptObjectData<'_>]>,
        array: bool,
        roots: &DynamicRootSet<'gc>,
    ) -> Object<'gc> {
        let base = roots.fetch(root);
        if array {
            Object::ArrayObject(ArrayObject::from_snapshot_shell(Gc::erase(base)))
        } else {
            Object::ScriptObject(ScriptObject(base))
        }
    }

    pub(crate) fn stash_in_root_set<'gc>(
        mc: &Mutation<'gc>,
        roots: &DynamicRootSet<'gc>,
        object: Object<'gc>,
    ) -> Self {
        let (base, array) = match object {
            Object::ScriptObject(object) => (object.0, false),
            Object::ArrayObject(object) => (object.gc_base(), true),
            _ => panic!("AVM2 ObjectHandle only supports ScriptObject and ArrayObject roots"),
        };
        Self {
            root: roots.stash(mc, base),
            array,
        }
    }
}

/// A deliberately narrow AVM2 object codec. Only plain Object and Array
/// instances with their standard target-Player prototype are accepted.
pub(crate) struct Avm2ObjectNodeCodec<'gc> {
    object_class: ClassObject<'gc>,
    array_class: ClassObject<'gc>,
    array: bool,
}

impl<'gc> Avm2ObjectNodeCodec<'gc> {
    fn tag(&self) -> &'static str {
        if self.array {
            ARRAY_OBJECT_TYPE_TAG
        } else {
            SCRIPT_OBJECT_TYPE_TAG
        }
    }

    fn object_node(
        &self,
        object: Object<'gc>,
        mc: &Mutation<'gc>,
        graph: &mut PlayerStateGraphBuilder,
    ) -> Result<NodeId, PlayerStateGraphError> {
        let (base, storage) = match (self.array, object) {
            (false, Object::ScriptObject(object))
                if object.base().instance_class() == self.object_class.inner_class_definition()
                    && object.base().proto().is_some_and(|proto| {
                        Object::ptr_eq(proto, self.object_class.prototype())
                    }) =>
            {
                (object.0, None)
            }
            (true, Object::ArrayObject(object))
                if object.base().instance_class() == self.array_class.inner_class_definition()
                    && object.base().proto().is_some_and(|proto| {
                        Object::ptr_eq(proto, self.array_class.prototype())
                    }) =>
            {
                (object.gc_base(), Some(object.storage().clone()))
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
                self.child_node(child, mc, graph)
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
                let value =
                    Avm2ValueSnapshot::capture(value, |child| self.child_node(child, mc, graph))?;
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
                "kind": if self.array { "array" } else { "object" },
                "properties":properties,
                "array_length":array_length,
                "elements":elements,
            }),
            strong_refs,
            Vec::new(),
        )?;
        Ok(id)
    }

    fn child_node(
        &self,
        object: Object<'gc>,
        mc: &Mutation<'gc>,
        graph: &mut PlayerStateGraphBuilder,
    ) -> Result<NodeId, PlayerStateGraphError> {
        if matches!(object, Object::ArrayObject(_)) {
            Self {
                object_class: self.object_class,
                array_class: self.array_class,
                array: true,
            }
            .object_node(object, mc, graph)
        } else {
            Self {
                object_class: self.object_class,
                array_class: self.array_class,
                array: false,
            }
            .object_node(object, mc, graph)
        }
    }

    fn object_from_graph(
        graph: &RestoredPlayerGraph<'gc>,
        id: NodeId,
    ) -> Result<Object<'gc>, PlayerStateRestoreError> {
        match graph.type_tag(id) {
            Some(SCRIPT_OBJECT_TYPE_TAG) => {
                // SAFETY: the graph tag identifies a ScriptObjectData allocation.
                let object =
                    unsafe { graph.resolve_typed::<ScriptObjectData>(id, SCRIPT_OBJECT_TYPE_TAG)? };
                Ok(Object::ScriptObject(ScriptObject(object)))
            }
            Some(ARRAY_OBJECT_TYPE_TAG) => Ok(Object::ArrayObject(
                ArrayObject::from_snapshot_shell(graph.get_erased(id)?),
            )),
            _ => Err(PlayerStateRestoreError::NodeTypeMismatch),
        }
    }
}

pub(crate) fn restore_object_root<'gc>(
    graph: &RestoredPlayerGraph<'gc>,
    id: NodeId,
) -> Result<Object<'gc>, PlayerStateRestoreError> {
    Avm2ObjectNodeCodec::object_from_graph(graph, id)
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
        let expected_kind = if self.array { "array" } else { "object" };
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
            || record.payload["kind"].as_str() != Some(if self.array { "array" } else { "object" })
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
    avm2: &Avm2<'gc>,
) -> Vec<Box<dyn PlayerStateNodeCodec<'gc> + 'gc>> {
    vec![
        Box::new(Avm2ObjectNodeCodec {
            object_class: avm2.classes().object,
            array_class: avm2.classes().array,
            array: false,
        }),
        Box::new(Avm2ObjectNodeCodec {
            object_class: avm2.classes().object,
            array_class: avm2.classes().array,
            array: true,
        }),
    ]
}

/// Snapshot a supported AVM2 object root into an existing typed graph.
pub(crate) fn snapshot_object_root<'gc>(
    object: Object<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<NodeId, PlayerStateGraphError> {
    let classes = context.avm2.classes();
    if matches!(object, Object::ArrayObject(_)) {
        Avm2ObjectNodeCodec {
            object_class: classes.object,
            array_class: classes.array,
            array: true,
        }
        .object_node(object, context.gc_context, graph)
    } else {
        Avm2ObjectNodeCodec {
            object_class: classes.object,
            array_class: classes.array,
            array: false,
        }
        .object_node(object, context.gc_context, graph)
    }
}
