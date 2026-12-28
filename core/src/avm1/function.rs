//! Code relating to executable functions + calling conventions.

use super::NativeObject;
use crate::avm1::activation::Activation;
use crate::avm1::error::Error;
use crate::avm1::object::super_object::SuperObject;
use crate::avm1::object_reference::MovieClipReference;
use crate::avm1::property::Attribute;
use crate::avm1::property_decl::PropertyOrder;
use crate::avm1::scope::Scope;
use crate::avm1::value::{Avm1ValueSnapshot, Value};
use crate::avm1::{ArrayBuilder, Object};
use crate::display_object::TDisplayObject;
use crate::player_state::{
    NodeId, PlayerStateGraphBuilder, PlayerStateGraphError, PlayerStateRestoreError,
    RestoredPlayerGraph, SnapshotString,
};
use crate::string::{AvmString, StringContext, SwfStrExt as _, WString};
use crate::tag_utils::SwfSlice;
use gc_arena::{Collect, Gc, Mutation};
use ruffle_macros::istr;
use serde_json::json;
use std::{borrow::Cow, cell::Cell, num::NonZeroU8};
use swf::{SwfStr, avm1::types::FunctionFlags};

fn snapshot_wstring(payload: &serde_json::Value) -> Result<WString, PlayerStateRestoreError> {
    let wide = payload["wide"]
        .as_bool()
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
    let units = payload["units"]
        .as_array()
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?
        .iter()
        .map(|unit| {
            unit.as_u64()
                .and_then(|unit| u16::try_from(unit).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)
        })
        .collect::<Result<Vec<_>, _>>()?;
    SnapshotString { wide, units }
        .to_wstring()
        .ok_or(PlayerStateRestoreError::InvalidNodeData)
}

/// Represents a function defined in Ruffle's code.
pub type NativeFunction = for<'gc> fn(
    &mut Activation<'_, 'gc>,
    Object<'gc>,
    &[Value<'gc>],
) -> Result<Value<'gc>, Error<'gc>>;

/// Represents a function defined in Ruffle's code, compatible with ASnative.
pub type TableNativeFunction = for<'gc> fn(
    &mut Activation<'_, 'gc>,
    Object<'gc>,
    &[Value<'gc>],
    u16,
) -> Result<Value<'gc>, Error<'gc>>;

/// Indicates the reason for an execution
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ExecutionReason {
    /// This execution is a "normal" function call from ActionScript bytecode.
    FunctionCall,

    /// This execution is a "normal" constructor call from ActionScript bytecode.
    ConstructorCall,

    /// This execution is a property call, such as a getter, a setter, or
    /// a watcher call.
    PropertyCall { property_id: u32 },

    /// This execution is a "special" internal function call from the player,
    /// such as `toString` or event handlers.
    Special,
}

/// Represents a function defined in the AVM1 runtime, either through
/// `DefineFunction` or `DefineFunction2`.
#[derive(Clone, Collect)]
#[collect(no_drop)]
pub struct Avm1Function<'gc> {
    /// The file format version of the SWF that generated this function.
    swf_version: u8,

    /// A reference to the underlying SWF data.
    data: SwfSlice,

    /// The name of the function, if not anonymous.
    name: Option<AvmString<'gc>>,

    /// The number of registers to allocate for this function's private register
    /// set. Any register beyond this ID will be served from the global one.
    register_count: u8,

    /// The parameters of the function.
    params: Vec<Param<'gc>>,

    /// The scope the function was born into.
    scope: Gc<'gc, Scope<'gc>>,

    /// The constant pool the function executes with.
    constant_pool: Gc<'gc, Vec<Value<'gc>>>,

    /// The base movie clip that the function was defined on.
    /// This is the movie clip that contains the bytecode.
    base_clip: MovieClipReference<'gc>,

    /// The flags that define the preloaded registers of the function.
    #[collect(require_static)]
    flags: FunctionFlags,
}

impl<'gc> Avm1Function<'gc> {
    /// Construct a function from a DefineFunction2 action.
    pub fn from_swf_function(
        gc_context: &Mutation<'gc>,
        swf_version: u8,
        actions: SwfSlice,
        swf_function: swf::avm1::types::DefineFunction2,
        scope: Gc<'gc, Scope<'gc>>,
        constant_pool: Gc<'gc, Vec<Value<'gc>>>,
        base_clip: MovieClipReference<'gc>,
    ) -> Self {
        let encoding = SwfStr::encoding_for_version(swf_version);
        let name = if swf_function.name.is_empty() {
            None
        } else {
            Some(AvmString::new(
                gc_context,
                swf_function.name.decode(encoding),
            ))
        };

        let params = swf_function
            .params
            .iter()
            .map(|p| Param {
                register: p.register_index,
                name: AvmString::new(gc_context, p.name.decode(encoding)),
            })
            .collect();

        Avm1Function {
            swf_version,
            data: actions,
            name,
            register_count: swf_function.register_count,
            params,
            scope,
            constant_pool,
            base_clip,
            flags: swf_function.flags,
        }
    }

    pub fn swf_version(&self) -> u8 {
        self.swf_version
    }

    pub fn name(&self) -> Option<AvmString<'gc>> {
        self.name
    }

    pub fn scope(&self) -> Gc<'gc, Scope<'gc>> {
        self.scope
    }

    pub fn register_count(&self) -> u8 {
        self.register_count
    }

    fn snapshot_payload(
        &self,
        mc: &Mutation<'gc>,
        graph: &mut PlayerStateGraphBuilder,
    ) -> Result<(serde_json::Value, Vec<NodeId>), PlayerStateGraphError> {
        let (scope, mut strong_refs) =
            Scope::snapshot_chain(self.scope, self.swf_version >= 7, mc, graph)?;
        let mut constant_pool = Vec::with_capacity(self.constant_pool.len());
        for value in self.constant_pool.iter() {
            let value = Avm1ValueSnapshot::capture(*value, mc, graph)?;
            if let Some(id) = value.strong_node_id() {
                strong_refs.push(id);
            }
            constant_pool.push(value.to_json_value());
        }
        let base_clip = self.base_clip.snapshot_node(mc, graph)?;
        strong_refs.push(base_clip);
        let name = self.name.map(|name| {
            let name = SnapshotString::from_wstr(name.as_wstr());
            json!({"wide": name.wide, "units": name.units})
        });
        let params = self
            .params
            .iter()
            .map(|param| {
                let name = SnapshotString::from_wstr(param.name.as_wstr());
                json!({
                    "register": param.register.map(NonZeroU8::get),
                    "name": {"wide": name.wide, "units": name.units},
                })
            })
            .collect::<Vec<_>>();
        Ok((
            json!({
                "swf_version": self.swf_version,
                "data": self.data.data(),
                "name": name,
                "register_count": self.register_count,
                "params": params,
                "scope": scope,
                "constant_pool": constant_pool,
                "base_clip": base_clip.get(),
                "flags": self.flags.bits(),
            }),
            strong_refs,
        ))
    }

    fn restore_payload(
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
        graph: &RestoredPlayerGraph<'gc>,
        expected_refs: &mut Vec<NodeId>,
    ) -> Result<Self, PlayerStateRestoreError> {
        let swf_version = payload["swf_version"]
            .as_u64()
            .and_then(|value| u8::try_from(value).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let bytes = payload["data"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?
            .iter()
            .map(|byte| {
                byte.as_u64()
                    .and_then(|value| u8::try_from(value).ok())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let data = SwfSlice::from_bytes(bytes, swf_version);
        let name = if payload["name"].is_null() {
            None
        } else {
            Some(AvmString::new(mc, snapshot_wstring(&payload["name"])?))
        };
        let register_count = payload["register_count"]
            .as_u64()
            .and_then(|value| u8::try_from(value).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let params = payload["params"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?
            .iter()
            .map(|param| {
                let register = if param["register"].is_null() {
                    None
                } else {
                    Some(
                        u8::try_from(
                            param["register"]
                                .as_u64()
                                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                        )
                        .ok()
                        .and_then(NonZeroU8::new)
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                    )
                };
                Ok(Param {
                    register,
                    name: AvmString::new(mc, snapshot_wstring(&param["name"])?),
                })
            })
            .collect::<Result<Vec<_>, PlayerStateRestoreError>>()?;
        let scope = Scope::restore_chain(mc, &payload["scope"], graph, expected_refs)?;
        let constant_pool = payload["constant_pool"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?
            .iter()
            .map(|encoded| {
                let value = Avm1ValueSnapshot::from_json_value(encoded)?;
                if let Some(id) = value.strong_node_id() {
                    expected_refs.push(id);
                }
                value.restore(mc, graph)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let raw_base_clip = payload["base_clip"]
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let base_clip =
            NodeId::from_u32(raw_base_clip).ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        expected_refs.push(base_clip);
        let base_clip = MovieClipReference::from_snapshot_node(graph, base_clip)?;
        let flags = payload["flags"]
            .as_u64()
            .and_then(|value| u16::try_from(value).ok())
            .map(FunctionFlags::from_bits_retain)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        Ok(Self {
            swf_version,
            data,
            name,
            register_count,
            params,
            scope,
            constant_pool: Gc::new(mc, constant_pool),
            base_clip,
            flags,
        })
    }

    fn debug_string_for_call(
        &self,
        activation: &mut Activation<'_, 'gc>,
        name: ExecutionName<'gc>,
        args: &[Value<'gc>],
    ) -> String {
        let mut result = match self.name.map(ExecutionName::Dynamic).unwrap_or(name) {
            ExecutionName::Static(n) => n.to_owned(),
            ExecutionName::Dynamic(n) => n.to_utf8_lossy().into_owned(),
        };
        result.push('(');
        for (i, arg) in args.iter().enumerate() {
            let arg_type = arg.type_of(activation);
            result.push_str(&arg_type.to_string());

            if i < args.len() - 1 {
                result.push_str(", ");
            }
        }
        result.push(')');
        result
    }

    fn load_this(&self, frame: &mut Activation<'_, 'gc>, this: Value<'gc>, preload_r: &mut u8) {
        let preload = self.flags.contains(FunctionFlags::PRELOAD_THIS);
        let suppress = self.flags.contains(FunctionFlags::SUPPRESS_THIS);

        if preload {
            // The register is set to undefined if both flags are set.
            let this = if suppress { Value::Undefined } else { this };
            frame.set_local_register(*preload_r, this);
            *preload_r += 1;
        }
    }

    fn load_arguments(
        &self,
        frame: &mut Activation<'_, 'gc>,
        args: &[Value<'gc>],
        caller: Option<Object<'gc>>,
        preload_r: &mut u8,
    ) {
        let preload = self.flags.contains(FunctionFlags::PRELOAD_ARGUMENTS);
        let suppress = self.flags.contains(FunctionFlags::SUPPRESS_ARGUMENTS);

        if suppress && !preload {
            return;
        }

        let arguments = ArrayBuilder::new(frame).with(args.iter().cloned());

        arguments.define_value(
            frame.gc(),
            istr!(frame, "callee"),
            frame.callee.unwrap().into(),
            Attribute::DONT_ENUM,
        );

        arguments.define_value(
            frame.gc(),
            istr!(frame, "caller"),
            caller.map(Value::from).unwrap_or(Value::Null),
            Attribute::DONT_ENUM,
        );

        let arguments = Value::from(arguments);

        // Contrarily to `this` and `super`, setting both flags is equivalent to just setting `preload`.
        if preload {
            frame.set_local_register(*preload_r, arguments);
            *preload_r += 1;
        } else {
            frame.force_define_local(istr!(frame, "arguments"), arguments);
        }
    }

    fn load_super(
        &self,
        frame: &mut Activation<'_, 'gc>,
        this: Option<Object<'gc>>,
        depth: u8,
        preload_r: &mut u8,
    ) {
        let preload = self.flags.contains(FunctionFlags::PRELOAD_SUPER);
        let suppress = self.flags.contains(FunctionFlags::SUPPRESS_SUPER);

        // TODO: `super` should only be defined if this was a method call (depth > 0?)
        // `f[""]()` emits a CallMethod op, causing `this` to be undefined, but `super` is a function; what is it?
        let zuper = this.filter(|_| !suppress).map(|this| {
            let zuper = NativeObject::Super(SuperObject::new(this, depth));
            Object::new_with_native(frame.strings(), None::<Value<'_>>, zuper).into()
        });

        if preload {
            // The register is set to undefined if both flags are set.
            frame.set_local_register(*preload_r, zuper.unwrap_or(Value::Undefined));
            *preload_r += 1;
        } else if let Some(zuper) = zuper {
            frame.force_define_local(istr!(frame, "super"), zuper);
        }
    }

    fn load_root(&self, frame: &mut Activation<'_, 'gc>, preload_r: &mut u8) {
        if self.flags.contains(FunctionFlags::PRELOAD_ROOT) {
            let root = frame.base_clip().avm1_root().object1_or_undef();
            frame.set_local_register(*preload_r, root);
            *preload_r += 1;
        }
    }

    fn load_parent(&self, frame: &mut Activation<'_, 'gc>, preload_r: &mut u8) {
        if self.flags.contains(FunctionFlags::PRELOAD_PARENT) {
            // If _parent is undefined (because this is a root timeline), it actually does not get pushed,
            // and _global ends up incorrectly taking _parent's register.
            // See test for more info.
            if let Some(parent) = frame.base_clip().avm1_parent() {
                frame.set_local_register(*preload_r, parent.object1_or_undef());
                *preload_r += 1;
            }
        }
    }

    fn load_global(&self, frame: &mut Activation<'_, 'gc>, preload_r: &mut u8) {
        if self.flags.contains(FunctionFlags::PRELOAD_GLOBAL) {
            let global = frame.global_object();
            frame.set_local_register(*preload_r, global.into());
            *preload_r += 1;
        }
    }

    /// Execute the given function bytecode.
    #[expect(clippy::too_many_arguments)]
    fn exec(
        &self,
        name: ExecutionName<'gc>,
        activation: &mut Activation<'_, 'gc>,
        this: Value<'gc>,
        depth: u8,
        args: &[Value<'gc>],
        reason: ExecutionReason,
        callee: Object<'gc>,
    ) -> Result<Value<'gc>, Error<'gc>> {
        let this_obj = match this {
            Value::Object(obj) => Some(obj),
            _ => None,
        };

        let target = activation.target_clip_or_root();
        let is_closure = activation.swf_version() >= 6;

        let this_do = this_obj
            .and_then(|this| this.as_display_object())
            .unwrap_or(target);

        let base_clip = if is_closure || reason == ExecutionReason::Special {
            self.base_clip
                .resolve_reference(activation)
                .map(|(_, _, dobj)| dobj)
                .unwrap_or(this_do)
        } else {
            this_do
        };
        let (swf_version, parent_scope) = if is_closure {
            // Function calls in a v6+ SWF are proper closures, and "close" over the scope that defined the function:
            // * Use the SWF version from the SWF that defined the function.
            // * Use the base clip from when the function was defined.
            // * Close over the scope from when the function was defined.
            (self.swf_version(), self.scope())
        } else {
            // Function calls in a v5 SWF are *not* closures, and will use the settings of
            // `this`, regardless of the function's origin:
            // * Use the SWF version of `this`.
            // * Use the base clip of `this`.
            // * Allocate a new scope using the given base clip. No previous scope is closed over.
            let swf_version = base_clip.swf_version().max(5);
            let base_clip_obj = base_clip.object1().unwrap();
            // TODO: It would be nice to avoid these extra Scope allocs.
            let scope = Gc::new(
                activation.gc(),
                Scope::new(
                    activation.global_scope(),
                    super::scope::ScopeClass::Target,
                    base_clip_obj,
                ),
            );
            (swf_version, scope)
        };

        let child_scope = Gc::new(
            activation.gc(),
            Scope::new_local_scope(parent_scope, activation.gc()),
        );

        // The caller is the previous callee.
        let arguments_caller = activation.callee;

        let name = if cfg!(feature = "tracy_avm") {
            Cow::Owned(self.debug_string_for_call(activation, name, args))
        } else {
            Cow::Borrowed("[Anonymous]")
        };

        let is_this_inherited = self
            .flags
            .intersects(FunctionFlags::PRELOAD_THIS | FunctionFlags::SUPPRESS_THIS);
        let local_this = if is_this_inherited {
            activation.this_cell()
        } else {
            this
        };

        let local_registers: Box<[_]> = (0..self.register_count())
            .map(|_| Cell::new(Value::Undefined))
            .collect();

        let max_recursion_depth = activation.context.avm1.max_recursion_depth();
        let mut frame = Activation::from_action(
            activation.context,
            activation.id.function(&name, reason, max_recursion_depth)?,
            swf_version,
            child_scope,
            self.constant_pool,
            base_clip,
            local_this,
            Some(callee),
            &local_registers,
        );

        // Local register #0 is always left free.
        let mut preload_r = 1;
        self.load_this(&mut frame, this, &mut preload_r);
        self.load_arguments(&mut frame, args, arguments_caller, &mut preload_r);
        self.load_super(&mut frame, this_obj, depth, &mut preload_r);
        self.load_root(&mut frame, &mut preload_r);
        self.load_parent(&mut frame, &mut preload_r);
        self.load_global(&mut frame, &mut preload_r);

        // Any unassigned args are set to undefined to prevent assignments from leaking to the parent scope (#2166)
        let args_iter = args
            .iter()
            .cloned()
            .chain(std::iter::repeat(Value::Undefined));

        //TODO: What happens if the argument registers clash with the
        //preloaded registers? What gets done last?
        for (param, value) in self.params.iter().zip(args_iter) {
            if let Some(register) = param.register {
                frame.set_local_register(register.get(), value);
            } else {
                frame.force_define_local(param.name, value);
            }
        }

        Ok(frame.run_actions(self.data.clone())?.value())
    }
}

#[derive(Debug, Clone, Collect)]
#[collect(no_drop)]
struct Param<'gc> {
    /// The register the argument will be preloaded into.
    ///
    /// If `register` is `None`, then this parameter will be stored in a named variable in the
    /// function activation and can be accessed using `GetVariable`/`SetVariable`.
    /// Otherwise, the parameter is loaded into a register and must be accessed with
    /// `Push`/`StoreRegister`.
    #[collect(require_static)]
    register: Option<NonZeroU8>,

    /// The name of the parameter.
    name: AvmString<'gc>,
}

/// Represents a function that can be defined in the Ruffle runtime or by the
/// AVM1 bytecode itself.
#[derive(Copy, Clone, Collect)]
#[collect(no_drop)]
enum Executable<'gc> {
    /// A function provided by the Ruffle runtime and implemented in Rust.
    Native(#[collect(require_static)] NativeFunction),

    TableNative {
        #[collect(require_static)]
        native: TableNativeFunction,
        index: u16,
    },

    /// ActionScript data defined by a previous `DefineFunction` or
    /// `DefineFunction2` action.
    Action(Gc<'gc, Avm1Function<'gc>>),
}

/// Indicates the default name to use for this execution in debug builds.
#[derive(Debug)]
pub enum ExecutionName<'gc> {
    Static(&'static str),
    Dynamic(AvmString<'gc>),
}

impl From<&'static str> for ExecutionName<'_> {
    fn from(string: &'static str) -> Self {
        ExecutionName::Static(string)
    }
}

impl<'gc> From<AvmString<'gc>> for ExecutionName<'gc> {
    fn from(string: AvmString<'gc>) -> Self {
        ExecutionName::Dynamic(string)
    }
}

#[derive(Copy, Clone, Collect)]
#[collect(no_drop)]
pub struct FunctionObject<'gc> {
    /// The code that will be invoked when this object is called.
    function: Executable<'gc>,
    /// The code that will be invoked when this object is constructed.
    ///
    /// If `None`, falls back to `function`.
    #[collect(require_static)]
    constructor: Option<NativeFunction>,
}

impl<'gc> FunctionObject<'gc> {
    pub(crate) fn snapshot_swf_version(self) -> Option<u8> {
        match (self.constructor, self.function) {
            (None, Executable::Action(function)) => Some(function.swf_version),
            _ => None,
        }
    }

    /// Identity of the native executable in this process. This must only be
    /// used to locate a target-player alias while capturing; the identity is
    /// deliberately not written into a checkpoint.
    pub(crate) fn native_identity(self) -> Option<Vec<usize>> {
        let constructor = self.constructor.map_or(0, |function| function as usize);
        let has_constructor = usize::from(self.constructor.is_some());
        match self.function {
            Executable::Native(function) => {
                Some(vec![0, function as usize, constructor, has_constructor])
            }
            Executable::TableNative { native, index } => Some(vec![
                1,
                native as usize,
                usize::from(index),
                constructor,
                has_constructor,
            ]),
            Executable::Action(_) => None,
        }
    }

    /// Builds a new function object.
    ///
    /// `fn_proto` refers to the implicit proto of the function object, and the
    /// `prototype` refers to the explicit prototype of the function. If the
    /// prototype is present, it will be linked with the newly-created object.
    pub fn build(
        self,
        context: &StringContext<'gc>,
        fn_proto: Option<Value<'gc>>,
        prototype: Option<Object<'gc>>,
    ) -> Object<'gc> {
        let obj = Object::new(context, fn_proto);
        let native = NativeObject::Function(Gc::new(context.gc(), self));
        obj.set_native(context.gc(), native);

        if let Some(prototype) = prototype {
            prototype.define_value(
                context.gc(),
                istr!(context, "constructor"),
                Value::Object(obj),
                Attribute::DONT_ENUM,
            );
            obj.define_value(
                context.gc(),
                istr!(context, "prototype"),
                prototype.into(),
                Attribute::DONT_ENUM | Attribute::DONT_DELETE,
            );
        }

        obj
    }

    /// Builds a system class object with own properties inserted in the
    /// `order` selected by [`PropertyOrder`].
    pub fn build_class_object(
        self,
        context: &StringContext<'gc>,
        fn_proto: Object<'gc>,
        prototype: Object<'gc>,
        function_class: Object<'gc>,
        order: PropertyOrder,
    ) -> Object<'gc> {
        let obj = Object::new_without_proto(context.gc());
        let native = NativeObject::Function(Gc::new(context.gc(), self));
        obj.set_native(context.gc(), native);

        let attr = Attribute::DONT_ENUM | Attribute::DONT_DELETE;
        let define = |name: AvmString<'gc>, value: Value<'gc>| {
            obj.define_value(context.gc(), name, value, attr);
        };
        let constructor_name = istr!(context, "constructor");
        let proto_name = istr!(context, "__proto__");
        let prototype_name = istr!(context, "prototype");

        match order {
            PropertyOrder::PrototypeFirst => {
                define(prototype_name, prototype.into());
                define(constructor_name, function_class.into());
                define(proto_name, fn_proto.into());
                prototype.define_value(context.gc(), constructor_name, Value::Object(obj), attr);
            }
            PropertyOrder::PrototypeLast => {
                define(constructor_name, function_class.into());
                define(proto_name, fn_proto.into());
                prototype.define_value(context.gc(), constructor_name, Value::Object(obj), attr);
                define(prototype_name, prototype.into());
            }
        }

        obj
    }

    /// A function that does nothing.
    ///
    /// This can also serve as a no-op constructor.
    pub fn empty() -> Self {
        Self {
            function: Executable::Native(|_, _, _| Ok(Value::Undefined)),
            constructor: None,
        }
    }

    /// A function with AVM1 bytecode.
    pub fn bytecode(function: Gc<'gc, Avm1Function<'gc>>) -> Self {
        Self {
            function: Executable::Action(function),
            constructor: None,
        }
    }

    pub(crate) fn snapshot_action(
        self,
        mc: &Mutation<'gc>,
        graph: &mut PlayerStateGraphBuilder,
    ) -> Result<(serde_json::Value, Vec<NodeId>), PlayerStateGraphError> {
        if self.constructor.is_some() {
            return Err(PlayerStateGraphError::UnsupportedNativeCallable);
        }
        match self.function {
            Executable::Action(function) => function.snapshot_payload(mc, graph),
            Executable::Native(_) | Executable::TableNative { .. } => {
                Err(PlayerStateGraphError::UnsupportedNativeCallable)
            }
        }
    }

    pub(crate) fn restore_action(
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
        graph: &RestoredPlayerGraph<'gc>,
        expected_refs: &mut Vec<NodeId>,
    ) -> Result<Self, PlayerStateRestoreError> {
        let function = Avm1Function::restore_payload(mc, payload, graph, expected_refs)?;
        Ok(Self::bytecode(Gc::new(mc, function)))
    }

    pub(crate) fn rebind_global_scopes(
        self,
        mc: &Mutation<'gc>,
        case_sensitive: Object<'gc>,
        case_insensitive: Object<'gc>,
    ) {
        if let Executable::Action(function) = self.function {
            Scope::rebind_snapshot_globals(function.scope, mc, case_sensitive, case_insensitive);
        }
    }

    /// A function with a native executable.
    pub fn native(function: NativeFunction) -> Self {
        Self {
            function: Executable::Native(function),
            constructor: None,
        }
    }

    /// A function with a native executable, compatible with ASnative.
    pub fn table_native(native: TableNativeFunction, index: u16) -> Self {
        Self {
            function: Executable::TableNative { native, index },
            constructor: None,
        }
    }

    /// Whether this function is implemented by native code rather than AVM1 bytecode.
    pub fn is_native(self) -> bool {
        !matches!(self.function, Executable::Action(_))
    }

    /// A native constructor.
    ///
    /// This differs from [`Self::native`] in two important ways:
    /// - When called through `new`, the return value will always become the result of the
    ///   operation. Native constructors should therefore generally return either `this`,
    ///   if the object was successfully constructed, or `undefined` if not.
    /// - When called as a normal function, `function` will be called instead of `constructor`;
    ///   if it is `None`, the return value will be `undefined`.
    pub fn constructor(constructor: NativeFunction, function: Option<NativeFunction>) -> Self {
        Self {
            function: Executable::Native(function.unwrap_or(|_, _, _| Ok(Value::Undefined))),
            constructor: Some(constructor),
        }
    }

    /// Execute the given code.
    ///
    /// This is fairly low-level; prefer using other call methods if possible.
    #[expect(clippy::too_many_arguments)]
    pub fn exec(
        self,
        name: ExecutionName<'gc>,
        activation: &mut Activation<'_, 'gc>,
        this: Value<'gc>,
        depth: u8,
        args: &[Value<'gc>],
        reason: ExecutionReason,
        callee: Object<'gc>,
    ) -> Result<Value<'gc>, Error<'gc>> {
        match self.function {
            Executable::Native(nf) => {
                // TODO: Change NativeFunction to accept `this: Value`.
                let this = this.coerce_to_object_or_bare(activation)?;
                nf(activation, this, args)
            }
            Executable::TableNative { native, index } => {
                // TODO: Change TableNativeFunction to accept `this: Value`.
                let this = this.coerce_to_object_or_bare(activation)?;
                native(activation, this, args, index)
            }
            Executable::Action(af) => af.exec(name, activation, this, depth, args, reason, callee),
        }
    }

    /// Execute the given code as a constructor.
    ///
    /// This is fairly low-level; prefer using other call methods if possible.
    #[expect(clippy::too_many_arguments)]
    pub fn exec_constructor(
        self,
        name: ExecutionName<'gc>,
        activation: &mut Activation<'_, 'gc>,
        this: Value<'gc>,
        depth: u8,
        args: &[Value<'gc>],
        reason: ExecutionReason,
        callee: Object<'gc>,
    ) -> Result<Value<'gc>, Error<'gc>> {
        let constr = match self.constructor {
            Some(constr) => Executable::Native(constr),
            None => self.function,
        };
        match constr {
            Executable::Native(nf) => {
                // TODO: Change NativeFunction to accept `this: Value`.
                let this = this.coerce_to_object_or_bare(activation)?;
                nf(activation, this, args)
            }
            Executable::TableNative { native, index } => {
                // TODO: Change TableNativeFunction to accept `this: Value`.
                let this = this.coerce_to_object_or_bare(activation)?;
                native(activation, this, args, index)
            }
            Executable::Action(af) => af.exec(name, activation, this, depth, args, reason, callee),
        }
    }

    pub fn call(
        self,
        name: impl Into<ExecutionName<'gc>>,
        activation: &mut Activation<'_, 'gc>,
        callee: Object<'gc>,
        this: Value<'gc>,
        args: &[Value<'gc>],
    ) -> Result<Value<'gc>, Error<'gc>> {
        self.exec(
            name.into(),
            activation,
            this,
            0,
            args,
            ExecutionReason::FunctionCall,
            callee,
        )
    }

    pub fn construct_on_existing(
        self,
        activation: &mut Activation<'_, 'gc>,
        callee: Object<'gc>,
        this: Object<'gc>,
        args: &[Value<'gc>],
    ) -> Result<(), Error<'gc>> {
        Self::define_constructor_props(activation, this, callee.into());

        // Always ignore the constructor's return value.
        let _ = self.exec_constructor(
            ExecutionName::Static("[ctor]"),
            activation,
            this.into(),
            1,
            args,
            ExecutionReason::ConstructorCall,
            callee,
        )?;

        Ok(())
    }

    pub fn construct(
        self,
        activation: &mut Activation<'_, 'gc>,
        callee: Object<'gc>,
        args: &[Value<'gc>],
    ) -> Result<Value<'gc>, Error<'gc>> {
        let prototype = callee.prototype(activation);
        let this = Object::new(activation.strings(), prototype);

        Self::define_constructor_props(activation, this, callee.into());

        // Propagate the return value only for native constructors.
        let propagate = self.constructor.is_some();
        let ret = self.exec_constructor(
            ExecutionName::Static("[ctor]"),
            activation,
            this.into(),
            1,
            args,
            ExecutionReason::ConstructorCall,
            callee,
        )?;
        Ok(if propagate { ret } else { this.into() })
    }

    fn define_constructor_props(
        activation: &mut Activation<'_, 'gc>,
        this: Object<'gc>,
        callee: Value<'gc>,
    ) {
        this.define_value(
            activation.gc(),
            istr!("__constructor__"),
            callee,
            Attribute::DONT_ENUM,
        );
        if activation.swf_version() < 7 {
            this.define_value(
                activation.gc(),
                istr!("constructor"),
                callee,
                Attribute::DONT_ENUM,
            );
        }
    }
}
