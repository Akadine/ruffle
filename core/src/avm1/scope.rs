//! Represents AVM1 scope chain resolution.

use crate::avm1::activation::Activation;
use crate::avm1::callable_value::CallableValue;
use crate::avm1::error::Error;
use crate::avm1::object::stage_object::resolve_path_property;
use crate::avm1::property::Attribute;
use crate::avm1::{Object, Value};
use crate::display_object::TDisplayObject;
use crate::player_state::{
    NodeId, PlayerStateGraphBuilder, PlayerStateGraphError, PlayerStateRestoreError,
    RestoredPlayerGraph,
};
use crate::string::AvmString;
use gc_arena::barrier::unlock;
use gc_arena::lock::Lock;
use gc_arena::{Collect, Gc, Mutation};
use std::cell::Cell;

/// Indicates what kind of scope a scope is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScopeClass {
    /// Scope represents global scope.
    Global,

    /// Target represents timeline scope. All timeline actions execute with
    /// the current clip object in lieu of a local scope, and the timeline scope
    /// can be changed via `tellTarget`.
    Target,

    /// Scope represents local scope and is inherited when a closure is defined.
    Local,

    /// Scope represents an object added to the scope chain with `with`.
    /// It is not inherited when closures are defined.
    With,
}

/// Represents a scope chain for an AVM1 activation.
#[derive(Clone, Collect)]
#[collect(no_drop)]
pub struct Scope<'gc> {
    parent: Option<Gc<'gc, Scope<'gc>>>,
    #[collect(require_static)]
    class: ScopeClass,
    values: Lock<Object<'gc>>,
    /// Marks a placeholder global scope reconstructed from a portable function closure.
    snapshot_global_case_sensitive: Cell<Option<bool>>,
}

impl<'gc> Scope<'gc> {
    /// Construct a global scope (one without a parent).
    pub fn from_global_object(globals: Object<'gc>) -> Self {
        Scope {
            parent: None,
            class: ScopeClass::Global,
            values: Lock::new(globals),
            snapshot_global_case_sensitive: Cell::new(None),
        }
    }

    /// Construct a child scope of another scope.
    pub fn new_local_scope(parent: Gc<'gc, Self>, mc: &Mutation<'gc>) -> Self {
        Scope {
            parent: Some(parent),
            class: ScopeClass::Local,
            values: Lock::new(Object::new_without_proto(mc)),
            snapshot_global_case_sensitive: Cell::new(None),
        }
    }

    /// Construct a scope for use with `tellTarget` code where the timeline
    /// scope has been replaced with another given object.
    pub fn new_target_scope(
        parent: Gc<'gc, Self>,
        clip: Object<'gc>,
        mc: &Mutation<'gc>,
    ) -> Gc<'gc, Self> {
        let mut scope = (*parent).clone();

        if scope.class == ScopeClass::Target {
            scope.values = Lock::new(clip);
        } else {
            scope.parent = scope.parent.map(|p| Self::new_target_scope(p, clip, mc));
        }

        Gc::new(mc, scope)
    }

    /// Construct a with scope to be used as the scope during a with block.
    ///
    /// A with block adds an object to the top of the scope chain, so unqualified
    /// references will try to resolve on that object first.
    pub fn new_with_scope(parent_scope: Gc<'gc, Self>, with_object: Object<'gc>) -> Self {
        Scope {
            parent: Some(parent_scope),
            class: ScopeClass::With,
            values: Lock::new(with_object),
            snapshot_global_case_sensitive: Cell::new(None),
        }
    }

    /// Construct an arbitrary scope.
    pub fn new(parent: Gc<'gc, Self>, class: ScopeClass, with_object: Object<'gc>) -> Self {
        Scope {
            parent: Some(parent),
            class,
            values: Lock::new(with_object),
            snapshot_global_case_sensitive: Cell::new(None),
        }
    }

    /// Returns a reference to the current local scope object.
    pub fn locals(&self) -> Object<'gc> {
        self.values.get()
    }

    /// Returns a reference to the current local scope object.
    pub fn locals_cell(&self) -> Object<'gc> {
        self.values.get()
    }

    /// Returns a reference to the parent scope object.
    pub fn parent(&self) -> Option<Gc<'gc, Scope<'gc>>> {
        self.parent
    }

    /// Produces first the scope itself, then its ancestors
    pub fn ancestors(scope: Gc<'gc, Scope<'gc>>) -> impl Iterator<Item = Gc<'gc, Scope<'gc>>> {
        core::iter::successors(Some(scope), |scope| scope.parent)
    }

    /// Returns the class.
    pub fn class(&self) -> ScopeClass {
        self.class
    }

    /// Capture a closure scope chain, interning its local object bindings in the same graph.
    pub(crate) fn snapshot_chain(
        scope: Gc<'gc, Self>,
        global_case_sensitive: bool,
        mc: &Mutation<'gc>,
        graph: &mut PlayerStateGraphBuilder,
    ) -> Result<(serde_json::Value, Vec<NodeId>), PlayerStateGraphError> {
        fn walk<'gc>(
            scope: Gc<'gc, Scope<'gc>>,
            global_case_sensitive: bool,
            mc: &Mutation<'gc>,
            graph: &mut PlayerStateGraphBuilder,
            refs: &mut Vec<NodeId>,
        ) -> Result<serde_json::Value, PlayerStateGraphError> {
            let (class, values) = match scope.class {
                ScopeClass::Global => ("global", None),
                ScopeClass::Target => {
                    let id = scope.values.get().snapshot_node(mc, graph)?;
                    refs.push(id);
                    ("target", Some(id.get()))
                }
                ScopeClass::Local => {
                    let id = scope.values.get().snapshot_node(mc, graph)?;
                    refs.push(id);
                    ("local", Some(id.get()))
                }
                ScopeClass::With => {
                    let id = scope.values.get().snapshot_node(mc, graph)?;
                    refs.push(id);
                    ("with", Some(id.get()))
                }
            };
            let parent = scope
                .parent
                .map(|parent| walk(parent, global_case_sensitive, mc, graph, refs))
                .transpose()?;
            Ok(serde_json::json!({
                "class": class,
                "values": values,
                "global_case_sensitive": (scope.class == ScopeClass::Global)
                    .then_some(global_case_sensitive),
                "parent": parent,
            }))
        }

        let mut refs = Vec::new();
        let snapshot = walk(scope, global_case_sensitive, mc, graph, &mut refs)?;
        Ok((snapshot, refs))
    }

    /// Reconstruct a captured scope chain after all referenced objects have shells.
    pub(crate) fn restore_chain(
        mc: &Mutation<'gc>,
        snapshot: &serde_json::Value,
        graph: &RestoredPlayerGraph<'gc>,
        expected_refs: &mut Vec<NodeId>,
    ) -> Result<Gc<'gc, Self>, PlayerStateRestoreError> {
        let class = match snapshot["class"].as_str() {
            Some("global") => ScopeClass::Global,
            Some("target") => ScopeClass::Target,
            Some("local") => ScopeClass::Local,
            Some("with") => ScopeClass::With,
            _ => return Err(PlayerStateRestoreError::InvalidNodeData),
        };
        let global_case_sensitive = if class == ScopeClass::Global {
            Some(
                snapshot["global_case_sensitive"]
                    .as_bool()
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
            )
        } else {
            None
        };
        let values = if class == ScopeClass::Global {
            Object::new_without_proto(mc)
        } else {
            let raw_id = snapshot["values"]
                .as_u64()
                .and_then(|raw| u32::try_from(raw).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let id = NodeId::from_u32(raw_id).ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            expected_refs.push(id);
            Object::from_snapshot_node(graph, id)?
        };
        let parent = if snapshot["parent"].is_null() {
            None
        } else {
            Some(Self::restore_chain(
                mc,
                &snapshot["parent"],
                graph,
                expected_refs,
            )?)
        };
        if (class == ScopeClass::Global) != parent.is_none() {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        Ok(Gc::new(
            mc,
            Self {
                parent,
                class,
                values: Lock::new(values),
                snapshot_global_case_sensitive: Cell::new(global_case_sensitive),
            },
        ))
    }

    /// Replace placeholder globals in a restored closure with this Player's global objects.
    pub(crate) fn rebind_snapshot_globals(
        scope: Gc<'gc, Self>,
        mc: &Mutation<'gc>,
        case_sensitive: Object<'gc>,
        case_insensitive: Object<'gc>,
    ) {
        for scope in Self::ancestors(scope) {
            if let Some(is_case_sensitive) = scope.snapshot_global_case_sensitive.get() {
                unlock!(Gc::write(mc, scope), Scope, values).set(if is_case_sensitive {
                    case_sensitive
                } else {
                    case_insensitive
                });
                scope.snapshot_global_case_sensitive.set(None);
            }
        }
    }

    /// Resolve a particular value in the scope chain and the object which this value would expect as its `this` parameter if called.
    ///
    /// Because scopes are object chains, the same rules for `Object::get`
    /// still apply here. This function is allowed to yield `None` to indicate
    /// that the result will be calculated on the AVM stack.
    pub fn resolve(
        &self,
        name: AvmString<'gc>,
        activation: &mut Activation<'_, 'gc>,
    ) -> Result<CallableValue<'gc>, Error<'gc>> {
        let mut scope = self;
        loop {
            // The current target (`this` if it's a clip, otherwise the caller's target) stands in
            // for a removed clip that no longer takes part in variable resolution.
            let scope_values = scope.values.get();
            let values = match scope_values.as_display_object() {
                Some(clip) if clip.avm1_removed() => activation.target_clip_or_root().object1(),
                _ => Some(scope_values),
            };

            if let Some(values) = values
                && values.has_property(activation, name)
            {
                return values
                    .get(name, activation)
                    .map(|v| CallableValue::Callable(values, v));
            }

            let Some(parent) = scope.parent else { break };
            scope = Gc::as_ref(parent);
        }

        debug_assert_eq!(scope.class, ScopeClass::Global);
        // Resolve path properties (`_global`, `_root`, `_levelN`, etc.) when the scope chain has no clip at all (playerglobal).
        let value = resolve_path_property(activation.target_clip_or_root(), name, activation)
            .unwrap_or(Value::Undefined);
        Ok(CallableValue::UnCallable(value))
    }

    /// Update a particular value in the scope chain.
    ///
    /// Traverses the scope chain in search of a value. If it's found, it's overwritten.
    /// The traversal stops at Target scopes, which represents the movie clip timeline
    /// the code is executing in.
    /// If the value is not found, it is defined on this Target scope.
    pub fn set(
        &self,
        name: AvmString<'gc>,
        value: Value<'gc>,
        activation: &mut Activation<'_, 'gc>,
    ) -> Result<(), Error<'gc>> {
        let removed = self
            .values
            .get()
            .as_display_object()
            .is_some_and(|o| o.avm1_removed());

        if !removed
            && (self.class == ScopeClass::Target || self.locals().has_property(activation, name))
        {
            // Value found on this object, so overwrite it.
            // Or we've hit the executing movie clip, so create it here.
            self.locals().set(name, value, activation)
        } else if let Some(parent) = self.parent {
            // Traverse the scope chain in search of the value.
            parent.set(name, value, activation)
        } else {
            debug_assert_eq!(self.class, ScopeClass::Global);
            // This should only happen for playerglobals; define it on the top level scope.
            self.locals().set(name, value, activation)
        }
    }

    /// Define a named local variable on the scope.
    ///
    /// If the property does not already exist on the local scope, it will be created.
    /// Otherwise, the existing property will be set to `value`. This does not crawl the scope
    /// chain. Any properties with the same name deeper in the scope chain will be shadowed.
    pub fn define_local(
        &self,
        name: AvmString<'gc>,
        value: Value<'gc>,
        activation: &mut Activation<'_, 'gc>,
    ) -> Result<(), Error<'gc>> {
        // When defining a local in a with scope, we first need to check if that local already exists on the with target
        // If it does, then the property of the target itself should be modified
        // If it doesn't, then the property should be defined in the first non-with parent scope
        if let (ScopeClass::With, Some(parent)) = (self.class, self.parent) {
            // Does this property already exist on the target?
            if self.locals().has_own_property(activation, name) {
                self.locals().set(name, value, activation)
            } else {
                // Otherwise, carry up the scope chain
                parent.define_local(name, value, activation)
            }
        } else {
            self.locals().set(name, value, activation)
        }
    }

    /// Create a local property on the activation.
    ///
    /// This inserts a value as a stored property on the local scope. If the property already
    /// exists, it will be forcefully overwritten. Used internally to initialize objects.
    pub fn force_define_local(&self, name: AvmString<'gc>, value: Value<'gc>, mc: &Mutation<'gc>) {
        self.locals()
            .define_value(mc, name, value, Attribute::empty());
    }

    /// Delete a value from scope.
    pub fn delete(&self, activation: &mut Activation<'_, 'gc>, name: AvmString<'gc>) -> bool {
        if self.locals().has_property(activation, name) {
            return self.locals().delete(activation, name);
        }

        if let Some(parent) = self.parent {
            return parent.delete(activation, name);
        }

        false
    }
}
