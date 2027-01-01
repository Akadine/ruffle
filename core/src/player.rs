use crate::DEFAULT_PLAYER_VERSION;
use crate::avm_rng::AvmRng;
use crate::avm1::Attribute;
use crate::avm1::Avm1;
use crate::avm1::Value;
use crate::avm1::{Activation, ActivationIdentifier};
use crate::avm1::{Object, ObjectHandle};
use crate::avm2::object::EventObject as Avm2EventObject;
use crate::avm2::player_state::{Avm2ObjectHandle, restore_object_root, snapshot_object_root};
use crate::avm2::{
    Activation as Avm2Activation, Avm2, CallStack, OptimizerSettings, SharedObjectObject,
};
use crate::backend::navigator::ErrorResponse;
use crate::backend::navigator::FetchReason;
use crate::backend::navigator::OwnedFuture;
use crate::backend::navigator::SuccessResponse;
use crate::backend::ui::FontDefinition;
use crate::backend::{
    audio::{AudioBackend, AudioManager},
    locale::LocaleBackend,
    log::LogBackend,
    navigator::{NavigatorBackend, Request},
    storage::StorageBackend,
    ui::{MouseCursor, UiBackend},
};
use crate::compatibility_rules::CompatibilityRules;
use crate::compatibility_rules::UrlRewriteStage;
use crate::config::{Letterbox, NetworkingAccessMode};
use crate::context::{ActionQueue, ActionType, RenderContext, UpdateContext};
use crate::context_menu::{
    BuiltInItemFlags, ContextMenuCallback, ContextMenuItem, ContextMenuState,
};
use crate::display_object::Avm2MousePick;
use crate::display_object::{
    DisplayObject, EditText, GotoInfo, InteractiveObject, Stage, StageAlign, StageDisplayState,
    StageScaleMode, StopOrPlay, TDisplayObject, TDisplayObjectContainer, TInteractiveObject,
    WindowMode,
};
use crate::events::GamepadButton;
use crate::events::PlayerNotification;
use crate::events::{ButtonKeyCode, ClipEvent, ClipEventResult, KeyCode, MouseButton, PlayerEvent};
use crate::external::{ExternalInterface, ExternalInterfaceProvider, NullFsCommandProvider};
use crate::external::{FsCommandProvider, Value as ExternalValue};
use crate::focus_tracker::NavigationDirection;
use crate::font::DefaultFont;
use crate::frame_lifecycle::{FramePhase, run_all_phases_avm2};
use crate::input::InputEvent;
use crate::input::InputManager;
use crate::library::Library;
use crate::limits::ExecutionLimit;
use crate::loader::{LoadBehavior, LoadManager};
use crate::local_connection::LocalConnections;
use crate::net_connection::NetConnections;
use crate::orphan_manager::OrphanManager;
use crate::player_state::{
    AudioManagerSnapshot, Avm1SharedObjectArchiveRecord, Avm2SharedObjectArchiveRecord, NodeId,
    PLAYER_STATE_HEADER_VERSION, PlayerStateArchive, PlayerStateGraphBuilder, PlayerStateHeader,
    PlayerStateHeaderError, PlayerStateOperationError, PlayerStateRestoreError,
    SoundTransformSnapshot, restore_player_state_graph,
};
use crate::socket::Sockets;
use crate::streams::StreamManager;
use crate::string::{AvmString, AvmStringInterner, StringContext};
use crate::stub::StubCollection;
use crate::system_properties::SystemProperties;
use crate::tag_utils::{SwfMovie, SwfMovieData};
use crate::timer::{TimerClock, Timers};
use crate::vminterface::Instantiator;
use async_channel::Sender;
use enumset::EnumSet;
use fnv::FnvHashSet;
use gc_arena::lock::GcRefLock;
use gc_arena::{Collect, DynamicRootSet, Gc, Mutation, Rootable};
use ruffle_common::duration::FloatDuration;
use ruffle_common::player_version::PlayerVersion;
use ruffle_macros::istr;
use ruffle_render::backend::{RenderBackend, ViewportDimensions, null::NullRenderer};
use ruffle_render::commands::CommandList;
use ruffle_render::matrix::Matrix;
use ruffle_render::quality::StageQuality;
use ruffle_render::transform::TransformStack;
use ruffle_video::backend::VideoBackend;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::rc::{Rc, Weak as RcWeak};
use std::str::FromStr;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use swf::{Color, Point, Rectangle, Twips, VideoCodec};
use tracing::instrument;
use web_time::Instant;

#[cfg(feature = "default_font")]
pub const FALLBACK_DEVICE_FONT: &[u8] = include_bytes!("../assets/notosans.subset.ttf.gz");

fn restore_display_child_records<'gc>(
    context: &mut UpdateContext<'gc>,
    parent: DisplayObject<'gc>,
    children: &[serde_json::Value],
    graph: &crate::player_state::RestoredPlayerGraph<'gc>,
) -> Result<(), PlayerStateOperationError> {
    let container = parent
        .as_container()
        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
    for child in children {
        let child_node = child["node_id"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(NodeId::from_u32)
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let child_stage = restore_object_root(graph, child_node)?
            .as_stage_object()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let child_display = child_stage.display_object();
        match (
            child["display_kind"].as_str().or(Some("loader_display")),
            child_display,
        ) {
            (Some("loader_display"), DisplayObject::LoaderDisplay(_)) => {}
            (Some("movie_clip"), DisplayObject::MovieClip(movie_clip)) => {
                movie_clip.set_object2(context, child_stage);
            }
            (Some("bitmap"), DisplayObject::Bitmap(bitmap)) => {
                bitmap.set_object2(context, child_stage);
            }
            (Some("graphic"), DisplayObject::Graphic(graphic)) => {
                graphic.set_object2(context, child_stage);
            }
            (Some("morph_shape"), DisplayObject::MorphShape(morph_shape)) => {
                morph_shape.set_object2(context, child_stage);
            }
            (Some("text"), DisplayObject::Text(text)) => {
                text.set_object2(context, child_stage);
            }
            (Some("edit_text"), DisplayObject::EditText(edit_text)) => {
                edit_text.set_object2(context, child_stage);
                if edit_text.variable().is_some()
                    && !context.unbound_text_fields.iter().any(|pending| {
                        DisplayObject::ptr_eq(
                            DisplayObject::EditText(*pending),
                            DisplayObject::EditText(edit_text),
                        )
                    })
                {
                    context.unbound_text_fields.push(edit_text);
                }
            }
            (Some("video"), DisplayObject::Video(video)) => {
                video.restore_avm2_stage_object(child_stage, context.gc_context);
            }
            (Some("simple_button"), DisplayObject::Avm2Button(_)) => {}
            _ => return Err(PlayerStateRestoreError::InvalidNodeData.into()),
        }
        let matrix = child["matrix"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let translation = |index: usize| {
            matrix[index]
                .as_i64()
                .and_then(|value| i32::try_from(value).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)
        };
        child_display.set_matrix(Matrix {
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
        let color = child["color_transform"]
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
        child_display.set_visible(
            context,
            child["visible"]
                .as_bool()
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
        );
        if !child["name"].is_null() {
            let name = crate::player_state::SnapshotString::from_json_value(&child["name"])
                .and_then(|name| name.to_wstring())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            child_display.set_name(context.gc_context, AvmString::new(context.gc_context, name));
        }
        let depth = child["depth"]
            .as_i64()
            .and_then(|depth| i32::try_from(depth).ok())
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        container.replace_at_depth(context, child_display, depth);
    }
    Ok(())
}

/// Rebind restored variable-backed EditText objects after AVM1 object state is restored.
fn rebind_restored_text_field_variables(context: &mut UpdateContext<'_>) {
    let pending = context.unbound_text_fields.clone();
    for edit_text in pending {
        let Some(parent) = DisplayObject::EditText(edit_text).avm1_parent() else {
            continue;
        };
        if parent.object1().is_some() {
            Avm1::run_with_stack_frame_for_display_object(
                parent,
                context,
                crate::display_object::Avm1TextFieldBinding::bind_variables,
            );
        }
    }
}

#[derive(Collect)]
#[collect(no_drop)]
struct GcRoot<'gc> {
    avm2_callstack: GcRefLock<'gc, CallStack<'gc>>,
    data: GcRefLock<'gc, GcRootData<'gc>>,
}

#[derive(Clone)]
pub struct StaticCallstack {
    arena: RcWeak<RefCell<GcArena>>,
}

impl StaticCallstack {
    pub fn avm2(&self, f: impl for<'gc> FnOnce(&CallStack<'gc>)) {
        if let Some(arena) = self.arena.upgrade()
            && let Ok(arena) = arena.try_borrow()
        {
            arena.mutate(|_, root| {
                let callstack = root.avm2_callstack.borrow();
                if !callstack.is_empty() {
                    f(&callstack);
                }
            })
        }
    }
}

#[derive(Clone, Collect)]
#[collect(no_drop)]
pub struct MouseData<'gc> {
    /// A set of custom cursors registered via `flash.ui.Mouse.registerCursor()`.
    pub custom_cursors: FnvHashSet<AvmString<'gc>>,

    /// When setting `flash.ui.Mouse.cursor`, if the value exists
    /// in `custom_cursors`, then it will be stored here for the
    /// getter to return, but `forced_cursor` will still be `None`.
    pub current_custom_cursor: Option<AvmString<'gc>>,

    /// The object that the mouse is currently hovering over.
    pub hovered: Option<InteractiveObject<'gc>>,

    /// If the mouse is down, the object that the mouse is currently pressing.
    pub pressed: Option<InteractiveObject<'gc>>,
    pub right_pressed: Option<InteractiveObject<'gc>>,
    pub middle_pressed: Option<InteractiveObject<'gc>>,

    /// The cursor forced through `flash.ui.Mouse.cursor`. `None` corresponds to
    /// `MouseCursor.AUTO`: the cursor is chosen automatically from the object
    /// under the pointer. Any other value overrides that automatic choice.
    #[collect(require_static)]
    pub forced_cursor: Option<MouseCursor>,

    /// Whether `Player::update_drag` is currently inside its drop-target
    /// mouse pick.
    ///
    /// That pick resolves AVM1 `hitArea` properties, which can run a user
    /// getter that calls `stopDrag()` and thereby re-enter `update_drag`
    /// while the drag is still active; this flag makes the nested call a
    /// no-op instead of recursing until stack overflow.
    pub updating_drop_target: bool,
}

impl<'gc> MouseData<'gc> {
    pub fn pressed(&self, button: MouseButton) -> Option<InteractiveObject<'gc>> {
        match button {
            MouseButton::Unknown => None,
            MouseButton::Left => self.pressed,
            MouseButton::Right => self.right_pressed,
            MouseButton::Middle => self.middle_pressed,
        }
    }

    pub fn set_pressed(&mut self, button: MouseButton, value: Option<InteractiveObject<'gc>>) {
        match button {
            MouseButton::Unknown => {}
            MouseButton::Left => self.pressed = value,
            MouseButton::Right => self.right_pressed = value,
            MouseButton::Middle => self.middle_pressed = value,
        }
    }
}

#[derive(Collect)]
#[collect(no_drop)]
struct GcRootData<'gc> {
    root_swf: SwfMovie<'gc>,

    library: Library<'gc>,

    /// The root of the display object hierarchy.
    ///
    /// It's children are the `level`s of AVM1, it may also be directly
    /// accessed in AVM2.
    stage: Stage<'gc>,

    mouse_data: MouseData<'gc>,

    /// The object being dragged via a `startDrag` action.
    drag_object: Option<DragObject<'gc>>,

    /// Interpreter state for AVM1 code.
    avm1: Avm1<'gc>,

    /// Interpreter state for AVM2 code.
    avm2: Avm2<'gc>,

    action_queue: ActionQueue<'gc>,
    interner: AvmStringInterner<'gc>,

    /// Object which manages asynchronous processes that need to interact with
    /// data in the GC arena.
    load_manager: LoadManager<'gc>,

    avm1_shared_objects: HashMap<String, Object<'gc>>,

    avm2_shared_objects: HashMap<String, SharedObjectObject<'gc>>,

    /// Text fields with unbound variable bindings.
    unbound_text_fields: Vec<EditText<'gc>>,

    /// Timed callbacks created with `setInterval`/`setTimeout`.
    timers: Timers<'gc>,

    /// Rooted copy of timer state during a transactional restore attempt.
    restore_timers_backup: Option<Timers<'gc>>,

    /// Rooted AVM2 registry checkpoint during a transactional restore attempt.
    restore_avm2_registry_backup: Option<crate::avm2::Avm2RegistryBackup<'gc>>,

    /// Existing display tree retained across a transactional restore attempt.
    restore_display_tree_backup: Option<DisplayTreeRestoreBackup<'gc>>,

    /// Other mutable runtime roots retained across a transactional restore attempt.
    restore_runtime_state_backup: Option<RuntimeStateRestoreBackup<'gc>>,

    current_context_menu: Option<ContextMenuState<'gc>>,

    /// External interface for (for example) JavaScript <-> ActionScript interaction
    external_interface: ExternalInterface<'gc>,

    /// Manager of active sound instances.
    audio_manager: AudioManager<'gc>,

    /// List of actively playing streams to decode.
    stream_manager: StreamManager<'gc>,

    sockets: Sockets<'gc>,

    /// List of active NetConnection objects.
    net_connections: NetConnections<'gc>,

    local_connections: LocalConnections<'gc>,

    orphan_manager: OrphanManager<'gc>,

    /// Dynamic root for allowing handles to GC objects to exist outside of the GC.
    dynamic_root: DynamicRootSet<'gc>,

    /// Temporary strong roots while typed runtime graph shells are restored.
    restore_shells: Vec<Gc<'gc, ()>>,

    post_frame_callbacks: Vec<PostFrameCallback<'gc>>,
}

#[derive(Collect)]
#[collect(no_drop)]
pub(crate) struct DisplayTreeRestoreBackup<'gc> {
    containers: Vec<crate::display_object::DisplayContainerBackup<'gc>>,
}

#[derive(Collect)]
#[collect(no_drop)]
pub(crate) struct RuntimeStateRestoreBackup<'gc> {
    avm1_global_state: crate::avm1::Avm1GlobalStateRestoreBackup<'gc>,
    action_queue: ActionQueue<'gc>,
    avm1_shared_objects: HashMap<String, Object<'gc>>,
    avm2_shared_objects: HashMap<String, SharedObjectObject<'gc>>,
    local_connections: crate::local_connection::LocalConnections<'gc>,
    stream_manager: StreamManager<'gc>,
    unbound_text_fields: Vec<EditText<'gc>>,
    current_context_menu: Option<ContextMenuState<'gc>>,
    mouse_data: MouseData<'gc>,
    drag_object: Option<DragObject<'gc>>,
    orphan_manager: OrphanManager<'gc>,
}

impl<'gc> RuntimeStateRestoreBackup<'gc> {
    fn capture(context: &mut UpdateContext<'gc>) -> Self {
        let avm1_global_state = context.avm1.global_state_restore_backup(context.renderer);
        Self {
            avm1_global_state,
            action_queue: context.action_queue.clone(),
            avm1_shared_objects: context.avm1_shared_objects.clone(),
            avm2_shared_objects: context.avm2_shared_objects.clone(),
            local_connections: context.local_connections.clone(),
            stream_manager: context.stream_manager.clone(),
            unbound_text_fields: context.unbound_text_fields.clone(),
            current_context_menu: context.current_context_menu.clone(),
            mouse_data: context.mouse_data.clone(),
            drag_object: context.drag_object.clone(),
            orphan_manager: context.orphan_manager.clone(),
        }
    }

    fn restore(self, context: &mut UpdateContext<'gc>) {
        context
            .avm1
            .restore_global_state_backup(context.gc_context, self.avm1_global_state);
        *context.action_queue = self.action_queue;
        *context.avm1_shared_objects = self.avm1_shared_objects;
        *context.avm2_shared_objects = self.avm2_shared_objects;
        *context.local_connections = self.local_connections;
        *context.stream_manager = self.stream_manager;
        *context.unbound_text_fields = self.unbound_text_fields;
        *context.current_context_menu = self.current_context_menu;
        *context.mouse_data = self.mouse_data;
        *context.drag_object = self.drag_object;
        *context.orphan_manager = self.orphan_manager;
    }
}

impl<'gc> DisplayTreeRestoreBackup<'gc> {
    fn capture(stage: Stage<'gc>) -> Self {
        let mut pending = vec![DisplayObject::Stage(stage)];
        let mut containers = Vec::new();
        while let Some(display_object) = pending.pop() {
            let Some(container) = display_object.as_container() else {
                continue;
            };
            let backup = crate::display_object::DisplayContainerBackup::capture(container);
            pending.extend(backup.children());
            containers.push(backup);
        }
        Self { containers }
    }

    fn restore(&self, context: &mut UpdateContext<'gc>) {
        for container in &self.containers {
            container.restore(context);
        }
    }
}

#[derive(Collect)]
#[collect(no_drop)]
pub struct PostFrameCallback<'gc> {
    pub(crate) kind: PostFrameCallbackKind,
    pub data: DisplayObject<'gc>,
}

/// Stable, serializable callback discriminator. Loader-manager state and
/// callback display-object roots still need their own archive codecs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Collect)]
#[collect(require_static)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(tag = "kind", rename_all = "snake_case"))]
pub(crate) enum PostFrameCallbackKind {
    /// Complete an AVM2 `Loader.loadBytes` movie after this frame.
    LoaderMovieComplete {
        handle: crate::loader::LoaderHandle,
        status: u16,
        redirected: bool,
    },
    /// Wait one more frame before completing an image loaded by `loadBytes`.
    LoaderImageCompletionDelay {
        handle: crate::loader::LoaderHandle,
        status: u16,
        redirected: bool,
    },
    /// Complete an image loaded by `loadBytes` after its second-frame delay.
    LoaderImageComplete {
        handle: crate::loader::LoaderHandle,
        status: u16,
        redirected: bool,
    },
}

impl PostFrameCallbackKind {
    pub(crate) fn next_frame(self) -> Option<Self> {
        match self {
            Self::LoaderImageCompletionDelay {
                handle,
                status,
                redirected,
            } => Some(Self::LoaderImageComplete {
                handle,
                status,
                redirected,
            }),
            Self::LoaderMovieComplete { .. } | Self::LoaderImageComplete { .. } => None,
        }
    }

    #[allow(dead_code)] // Used once display-object roots are included in full snapshots.
    pub(crate) fn archive_record(
        self,
        display_root: Option<NodeId>,
        display_path: Option<crate::player_state::DisplayObjectPathSnapshot>,
    ) -> crate::player_state::LoaderCallbackArchiveRecord {
        let (kind, handle, status, redirected) = match self {
            Self::LoaderMovieComplete {
                handle,
                status,
                redirected,
            } => (
                crate::player_state::LoaderCallbackArchiveKind::MovieComplete,
                handle,
                status,
                redirected,
            ),
            Self::LoaderImageCompletionDelay {
                handle,
                status,
                redirected,
            } => (
                crate::player_state::LoaderCallbackArchiveKind::ImageCompletionDelay,
                handle,
                status,
                redirected,
            ),
            Self::LoaderImageComplete {
                handle,
                status,
                redirected,
            } => (
                crate::player_state::LoaderCallbackArchiveKind::ImageComplete,
                handle,
                status,
                redirected,
            ),
        };
        crate::player_state::LoaderCallbackArchiveRecord {
            kind,
            handle,
            status,
            redirected,
            display_root,
            display_path,
        }
    }
}

impl<'gc> GcRootData<'gc> {
    /// Splits out parameters for creating an `UpdateContext`
    /// (because we can borrow fields of `self` independently)
    #[expect(clippy::type_complexity)]
    fn update_context_params(
        &mut self,
    ) -> (
        Stage<'gc>,
        &mut SwfMovie<'gc>,
        &mut Library<'gc>,
        &mut ActionQueue<'gc>,
        &mut AvmStringInterner<'gc>,
        &mut Avm1<'gc>,
        &mut Avm2<'gc>,
        &mut Option<DragObject<'gc>>,
        &mut LoadManager<'gc>,
        &mut HashMap<String, Object<'gc>>,
        &mut HashMap<String, SharedObjectObject<'gc>>,
        &mut Vec<EditText<'gc>>,
        &mut Timers<'gc>,
        &mut Option<Timers<'gc>>,
        &mut Option<crate::avm2::Avm2RegistryBackup<'gc>>,
        &mut Option<DisplayTreeRestoreBackup<'gc>>,
        &mut Option<RuntimeStateRestoreBackup<'gc>>,
        &mut Option<ContextMenuState<'gc>>,
        &mut ExternalInterface<'gc>,
        &mut AudioManager<'gc>,
        &mut StreamManager<'gc>,
        &mut Sockets<'gc>,
        &mut NetConnections<'gc>,
        &mut LocalConnections<'gc>,
        &mut OrphanManager<'gc>,
        &mut Vec<PostFrameCallback<'gc>>,
        &mut MouseData<'gc>,
        &mut Vec<Gc<'gc, ()>>,
        DynamicRootSet<'gc>,
    ) {
        (
            self.stage,
            &mut self.root_swf,
            &mut self.library,
            &mut self.action_queue,
            &mut self.interner,
            &mut self.avm1,
            &mut self.avm2,
            &mut self.drag_object,
            &mut self.load_manager,
            &mut self.avm1_shared_objects,
            &mut self.avm2_shared_objects,
            &mut self.unbound_text_fields,
            &mut self.timers,
            &mut self.restore_timers_backup,
            &mut self.restore_avm2_registry_backup,
            &mut self.restore_display_tree_backup,
            &mut self.restore_runtime_state_backup,
            &mut self.current_context_menu,
            &mut self.external_interface,
            &mut self.audio_manager,
            &mut self.stream_manager,
            &mut self.sockets,
            &mut self.net_connections,
            &mut self.local_connections,
            &mut self.orphan_manager,
            &mut self.post_frame_callbacks,
            &mut self.mouse_data,
            &mut self.restore_shells,
            self.dynamic_root,
        )
    }
}

type GcArena = gc_arena::Arena<Rootable![GcRoot<'_>]>;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum RunState {
    Playing,
    Suspended,
    Stepping,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Avm2UnitIndexReference {
    Class(u32),
    Method(u32),
    Script(u32),
}

impl Avm2UnitIndexReference {
    fn is_valid(self, abc: &swf::avm2::types::AbcFile) -> bool {
        self.is_valid_counts(abc.classes.len(), abc.methods.len(), abc.scripts.len())
    }

    fn is_valid_counts(self, class_count: usize, method_count: usize, script_count: usize) -> bool {
        match self {
            Self::Class(index) => (index as usize) < class_count,
            Self::Method(index) => (index as usize) < method_count,
            Self::Script(index) => (index as usize) < script_count,
        }
    }
}

pub struct Player {
    /// The version of the player we're emulating.
    ///
    /// This serves a few purposes, primarily for compatibility:
    ///
    /// * ActionScript can query the player version, ostensibly for graceful
    ///   degradation on older platforms. Certain SWF files broke with the
    ///   release of Flash Player 10 because the version string contains two
    ///   digits. This allows the user to play those old files.
    /// * Player-specific behavior that was not properly versioned in Flash
    ///   Player can be enabled by setting a particular player version.
    player_version: PlayerVersion,

    /// The runtime we're emulating (Flash Player or Adobe AIR).
    /// In Adobe AIR mode, additional classes are available
    player_runtime: PlayerRuntime,

    /// Whether we're emulating the release or the debug build.
    player_mode: PlayerMode,

    /// The platform of the Flash Player whose behavior we're matching.
    platform: EmulatedPlatform,

    tick_mode: TickMode,

    run_state: RunState,
    needs_render: bool,

    renderer: Box<dyn RenderBackend>,
    audio: Box<dyn AudioBackend>,
    navigator: Box<dyn NavigatorBackend>,
    storage: Box<dyn StorageBackend>,
    log: Box<dyn LogBackend>,
    ui: Box<dyn UiBackend>,
    video: Box<dyn VideoBackend>,
    locale: Box<dyn LocaleBackend>,

    transform_stack: TransformStack,

    rng: AvmRng,

    gc_arena: Rc<RefCell<GcArena>>,

    frame_rate: f64,
    forced_frame_rate: bool,
    actions_since_timeout_check: u32,

    frame_phase: FramePhase,

    stub_tracker: StubCollection,

    /// A time budget for executing frames.
    /// Gained by passage of time between host frames, spent by executing SWF frames.
    /// This is how we support custom SWF framerates
    /// and compensate for small lags by "catching up" (up to MAX_FRAMES_PER_TICK).
    frame_accumulator: FloatDuration,
    recent_run_frame_timings: VecDeque<f64>,

    /// Monotonic count of SWF frames executed since load. The input recorder
    /// stamps events with this, not `current_frame`: a stopped/looping root
    /// timeline parks its playhead, so it cannot order a playthrough.
    frames_advanced_total: u64,

    /// Faked time passage for fooling hand-written busy-loop FPS limiters.
    time_offset: u32,

    input: InputManager,

    mouse_in_stage: bool,
    mouse_position: Point<Twips>,

    /// The current mouse cursor icon.
    mouse_cursor: MouseCursor,
    mouse_cursor_needs_check: bool,

    system: SystemProperties,

    page_url: Option<String>,

    /// The current instance ID. Used to generate default `instanceN` names.
    instance_counter: i32,

    /// Time remaining until the next timer will fire.
    time_til_next_timer: Option<f64>,

    /// The maximum amount of time that can be called before a `Error::ExecutionTimeout`
    /// is raised. This defaults to 15 seconds but can be changed.
    max_execution_duration: Duration,

    /// Self-reference to ourselves.
    ///
    /// This is a weak reference that is upgraded and handed out in various
    /// contexts to other parts of the player. It can be used to ensure the
    /// player lives across `await` calls in async code.
    self_reference: Weak<Mutex<Self>>,

    /// The current frame of the main timeline, if available.
    /// The first frame is frame 1.
    current_frame: Option<u16>,

    /// How Ruffle should load movies.
    load_behavior: LoadBehavior,

    /// The root SWF URL provided to ActionScript. If None,
    /// the actual loaded url will be used
    spoofed_url: Option<String>,

    /// The value of "allowNetworking" param
    allow_networking: NetworkingAccessMode,

    /// Any compatibility rules to apply for this movie.
    compatibility_rules: CompatibilityRules,

    /// Sends notifications back from the core player to the frontend.
    notification_sender: Option<Sender<PlayerNotification>>,

    /// Debug UI windows
    #[cfg(feature = "egui")]
    debug_ui: Rc<RefCell<crate::debug_ui::DebugUi>>,
}

fn snapshot_attached_video_stage_objects<'gc>(
    display: DisplayObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
    nodes: &mut HashMap<String, NodeId>,
) -> Result<(), crate::player_state::PlayerStateGraphError> {
    if display.as_video().is_some() {
        let stage_object = display
            .object2()
            .ok_or(crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode)?;
        let node_id = snapshot_object_root(
            crate::avm2::Object::StageObject(stage_object),
            context,
            graph,
        )?;
        nodes.insert(format!("{:?}", display.id()), node_id);
    }
    let children = display
        .as_container()
        .map(|container| container.iter_render_list().collect::<Vec<_>>())
        .unwrap_or_default();
    for child in children {
        snapshot_attached_video_stage_objects(child, context, graph, nodes)?;
    }
    Ok(())
}

impl Player {
    // This method will panic if called inside an `enter_arena_mut` call.
    fn enter_arena<F, T>(&self, f: F) -> T
    where
        F: for<'gc> FnOnce(&'gc Mutation<'gc>, &'gc GcRootData<'gc>, &'gc Self) -> T,
    {
        let borrow = self.gc_arena.try_borrow().ok();
        let result = borrow.and_then(|arena| {
            arena.mutate(|mc, root| {
                let root = root.data.try_borrow().ok()?;

                // SAFETY: The 'gc lifetime is generative, and can be soundly conflated with
                // the lifetime of shorter borrows, as `&'gc T`s aren't `Collect` and cannot
                // outlive the closure.
                Some(unsafe {
                    let root = &*(root.deref() as *const _);
                    let this = &*(self as *const _);
                    f(mc, root, this)
                })
            })
        });
        result.expect("arena already mutably borrowed")
    }

    // This method will panic if called inside another `enter_arena_mut` call.
    fn enter_arena_mut<F, T>(&mut self, f: F) -> T
    where
        F: for<'gc> FnOnce(&'gc Mutation<'gc>, &'gc mut GcRootData<'gc>, &'gc mut Self) -> T,
    {
        // To allow passing a `&mut Self` to the user-provided function, we avoid borrowing directly from self.
        let arena = Rc::clone(&self.gc_arena);

        // Do not borrow the arena mutably, to keep it accessible while inside a panic handler.
        let borrow = arena.try_borrow().ok();

        let result = borrow.and_then(|arena| {
            arena.mutate(|mc, root| {
                let mut root = root.data.try_borrow_mut(mc).ok()?;

                // SAFETY: The 'gc lifetime is generative, and can be soundly conflated with
                // the lifetime of shorter borrows, as `&'gc T`s aren't `Collect` and cannot
                // outlive the closure.
                Some(unsafe {
                    let root = &mut *(root.deref_mut() as *mut _);
                    let this = &mut *(self as *mut _);
                    f(mc, root, this)
                })
            })
        });
        result.expect("arena already borrowed")
    }

    /// Fetch the root movie.
    ///
    /// This should not be called if a root movie fetch has already been kicked
    /// off.
    ///
    /// `parameters` are *extra* parameters to set on the LoaderInfo -
    /// parameters from `movie_url` query parameters will be automatically added.
    pub fn fetch_root_movie(
        &mut self,
        movie_url: String,
        parameters: Vec<(String, String)>,
        on_metadata: Box<dyn FnOnce(&swf::HeaderExt)>,
    ) {
        self.mutate_with_update_context(|context| {
            let future = crate::loader::load_root_movie(
                context,
                Request::get(movie_url),
                parameters,
                on_metadata,
            );
            context.navigator.spawn_future(future);
        });
    }

    /// Get rough estimate of the max # of times we can update the frame.
    ///
    /// In some cases, we might want to update several times in a row.
    /// For example, if the game runs at 60FPS, but the host runs at 30FPS
    /// Or if for some reason the we miss a couple of frames.
    /// However, if the code is simply slow, this is the opposite of what we want;
    /// If run_frame() consistently takes say 100ms, we don't want `tick` to try to "catch up",
    /// as this will only make it worse.
    ///
    /// This rough heuristic manages this job; for example if average run_frame()
    /// takes more than 1/3 of frame_time, we shouldn't run it more than twice in a row.
    /// This logic is far from perfect, as it doesn't take into account
    /// that things like rendering also take time. But for now it's good enough.
    fn max_frames_per_tick(&self) -> u32 {
        const MAX_FRAMES_PER_TICK: u32 = 5;

        if self.recent_run_frame_timings.is_empty() {
            5
        } else {
            let frame_time = self.frame_time(1000.0);
            let average_run_frame_time = self.recent_run_frame_timings.iter().sum::<f64>()
                / self.recent_run_frame_timings.len() as f64;
            ((frame_time / average_run_frame_time) as u32).clamp(1, MAX_FRAMES_PER_TICK)
        }
    }

    fn add_frame_timing(&mut self, elapsed: f64) {
        self.recent_run_frame_timings.push_back(elapsed);
        if self.recent_run_frame_timings.len() >= 10 {
            self.recent_run_frame_timings.pop_front();
        }
    }

    fn frame_time(&self, time_unit: f64) -> f64 {
        let frame_rate = self.frame_rate;
        if frame_rate == 0.0 || frame_rate.is_nan() {
            0.0
        } else {
            time_unit / frame_rate
        }
    }

    /// Returns the duration of a single frame.
    fn frame_duration(&self) -> FloatDuration {
        FloatDuration::from_millis(self.frame_time(1000.0))
    }

    pub fn tick(&mut self, dt: FloatDuration) {
        if !self.is_playing() {
            return;
        }

        self.frame_accumulator += dt;
        let frame_duration = self.frame_duration();

        // Display refresh timestamps jitter by fractions of a millisecond, which would leave the
        // remainder at the frame boundary and alternate zero and two frames per refresh. Run a frame
        // due within half a tick (at most half a frame) now, so frames advance steadily.
        let early_frame_tolerance = match self.tick_mode {
            TickMode::Scheduling => FloatDuration::ZERO,
            TickMode::ConstantRate => {
                FloatDuration::from_millis((dt.min(frame_duration).as_millis() / 2.0).max(0.0))
            }
        };

        let max_frames_per_tick = self.max_frames_per_tick();
        let mut frame = 0;

        while frame < max_frames_per_tick
            && self.frame_accumulator + early_frame_tolerance >= frame_duration
        {
            let timer = Instant::now();
            self.run_frame();
            let elapsed = timer.elapsed().as_millis() as f64;

            self.add_frame_timing(elapsed);

            self.frame_accumulator -= frame_duration;
            frame += 1;
            self.frames_advanced_total += 1;
            // The script probably tried implementing an FPS limiter with a busy loop.
            // We fooled the busy loop by pretending that more time has passed that actually did.
            // Then we need to actually pass this time, by decreasing frame_accumulator
            // to delay the future frame.
            if self.time_offset > 0 {
                self.frame_accumulator -= FloatDuration::from_millis(self.time_offset as f64);
            }

            // If we are stepping a single frame, immediately suspend ourselves.
            if self.run_state == RunState::Stepping {
                self.set_run_state(RunState::Suspended);
                break;
            }
        }

        // Now that we're done running code,
        // we can stop pretending that more time passed than actually did.
        // Note: update_timers(dt) doesn't need to see this either.
        // Timers will run at correct times and see correct time.
        // Also note that in Flash, a blocking busy loop would delay setTimeout
        // and cancel some setInterval callbacks, but here busy loops don't block
        // so timer callbacks won't get cancelled/delayed.
        self.time_offset = 0;

        // Sanity: If we had too many frames to tick, just reset the accumulator
        // to prevent running at turbo speed.
        if self.frame_accumulator >= frame_duration {
            self.frame_accumulator = FloatDuration::ZERO;
        }

        // Adjust playback speed for next frame to stay in sync with timeline audio tracks ("stream" sounds).
        let cur_frame_offset = self.frame_accumulator.as_millis();
        let audio_skew = self.mutate_with_update_context(|context| {
            context
                .audio_manager
                .audio_skew_time(context.audio, cur_frame_offset)
        });
        self.frame_accumulator += FloatDuration::from_secs(audio_skew);

        self.update_sockets();
        self.update_net_connections();
        self.update_workers();
        self.update_timers(dt);
        self.update(|context| {
            StreamManager::tick(context, dt);
        });
        self.audio.tick();
    }

    pub fn time_til_next_timer(&self) -> Option<f64> {
        self.time_til_next_timer
    }

    /// Returns the approximate duration of time until the next frame is due to run.
    /// This is only an approximation to be used for sleep durations.
    /// Its main use is scheduling the next tick when the tick mode is `TickMode::Scheduling`.
    pub fn time_til_next_frame(&self) -> Duration {
        let frame_duration = self.frame_duration();
        let mut time_til_next = if self.frame_accumulator.as_millis() <= 0.0 {
            frame_duration
        } else if self.frame_accumulator >= frame_duration {
            FloatDuration::ZERO
        } else {
            frame_duration - self.frame_accumulator
        };

        if let Some(time_til_next_timer) = self.time_til_next_timer {
            time_til_next = time_til_next.min(FloatDuration::from_millis(time_til_next_timer));
        }

        time_til_next.max(FloatDuration::ZERO).to_std()
    }

    pub fn is_playing(&self) -> bool {
        match self.run_state {
            RunState::Playing | RunState::Stepping => true,
            RunState::Suspended => false,
        }
    }

    pub fn mouse_in_stage(&self) -> bool {
        self.mouse_in_stage
    }

    pub fn set_mouse_in_stage(&mut self, is_in: bool) {
        self.mouse_in_stage = is_in;
    }

    pub fn mouse_cursor(&self) -> MouseCursor {
        self.mouse_cursor
    }

    /// Returns the master volume of the player. 1.0 is 100% volume.
    ///
    /// The volume is linear and not adapted for logarithmic hearing.
    pub fn volume(&self) -> f32 {
        self.audio.volume()
    }

    /// Sets the master volume of the player. 1.0 is 100% volume.
    ///
    /// The volume should be linear and not adapted for logarithmic hearing.
    pub fn set_volume(&mut self, volume: f32) {
        self.audio.set_volume(volume)
    }

    pub fn prepare_context_menu(&mut self) -> Vec<ContextMenuItem> {
        self.mutate_with_update_context(|context| {
            if !context.stage.show_menu() {
                return vec![];
            }

            let display_obj = Player::get_context_menu_display_object(context);

            let menu = if let Some(obj) = display_obj.and_then(|obj| obj.object1()) {
                let mut activation =
                    Activation::from_stub(context, ActivationIdentifier::root("[ContextMenu]"));
                let menu_object = if let Ok(Value::Object(menu)) =
                    obj.get(istr!("menu"), &mut activation)
                {
                    if let Ok(Value::Object(on_select)) =
                        menu.get(istr!("onSelect"), &mut activation)
                    {
                        Self::run_context_menu_custom_callback(menu, on_select, activation.context);
                    }
                    Some(menu)
                } else {
                    None
                };

                crate::avm1::make_context_menu_state(menu_object, display_obj, &mut activation)
            } else if let Some(hit_obj) = display_obj.and_then(|obj| obj.object2()) {
                let mut activation = Avm2Activation::from_nothing(context);

                let menu_object = display_obj
                    .expect("Root is confirmed to exist here")
                    .as_interactive()
                    .map(|iobj| iobj.context_menu())
                    .and_then(|v| v.as_object());

                if let Some(menu_object) = menu_object {
                    // TODO: contextMenuOwner and mouseTarget might not be the same
                    let context_menu_event_cls = activation.avm2().classes().contextmenuevent;
                    let menu_select_string = istr!("menuSelect");
                    let menu_evt = Avm2EventObject::from_class_and_args(
                        &mut activation,
                        context_menu_event_cls,
                        &[
                            menu_select_string.into(),
                            false.into(),
                            false.into(),
                            hit_obj.into(),
                            hit_obj.into(),
                        ],
                    );

                    Avm2::dispatch_event(activation.context, menu_evt, menu_object);
                }

                crate::avm2::make_context_menu_state(menu_object, display_obj, &mut activation)
            } else {
                // no AVM1 or AVM2 object - so just prepare the builtin items
                let mut menu = ContextMenuState::new();
                let builtin_items = BuiltInItemFlags::for_stage(context.stage);
                menu.build_builtin_items(builtin_items, context);
                menu
            };

            let ret = menu.info().clone();
            *context.current_context_menu = Some(menu);
            ret
        })
    }

    pub fn clear_custom_menu_items(&mut self) {
        self.enter_arena_mut(|_, gc_root, _| {
            gc_root.current_context_menu = None;
        });
    }

    pub fn run_context_menu_callback(&mut self, index: usize) {
        self.mutate_with_update_context(|context| {
            let menu = &context.current_context_menu;
            if let Some(menu) = menu {
                match menu.callback(index) {
                    ContextMenuCallback::Avm1 { item, callback } => {
                        Self::run_context_menu_custom_callback(*item, *callback, context)
                    }
                    ContextMenuCallback::Play => Self::toggle_play_root_movie(context),
                    ContextMenuCallback::Forward => Self::forward_root_movie(context),
                    ContextMenuCallback::Back => Self::back_root_movie(context),
                    ContextMenuCallback::Rewind => Self::rewind_root_movie(context),
                    ContextMenuCallback::Avm2 { item } => {
                        if let Some(display_obj) = menu.get_display_object() {
                            let menu_item = *item;
                            let mut activation = Avm2Activation::from_nothing(context);

                            let menu_obj = display_obj
                                .as_interactive()
                                .map(|iobj| iobj.context_menu())
                                .and_then(|v| v.as_object());

                            if menu_obj.is_some() {
                                // TODO: contextMenuOwner and mouseTarget might not be the same (see above comment)
                                let context_menu_event_cls =
                                    activation.avm2().classes().contextmenuevent;
                                let menu_item_select_string = istr!("menuItemSelect");
                                let menu_evt = Avm2EventObject::from_class_and_args(
                                    &mut activation,
                                    context_menu_event_cls,
                                    &[
                                        menu_item_select_string.into(),
                                        false.into(),
                                        false.into(),
                                        display_obj.object2_or_null(),
                                        display_obj.object2_or_null(),
                                    ],
                                );

                                Avm2::dispatch_event(context, menu_evt, menu_item);
                            }
                        }
                    }
                    ContextMenuCallback::QualityLow => {
                        context.stage.set_quality(context, StageQuality::Low)
                    }
                    ContextMenuCallback::QualityMedium => {
                        context.stage.set_quality(context, StageQuality::Medium)
                    }
                    ContextMenuCallback::QualityHigh => {
                        context.stage.set_quality(context, StageQuality::High)
                    }
                    ContextMenuCallback::TextControl { code, text } => {
                        text.text_control_input(*code, context)
                    }
                    _ => {}
                }
                Self::run_actions(context);
            }
        });
    }

    fn run_context_menu_custom_callback<'gc>(
        item: Object<'gc>,
        callback: Object<'gc>,
        context: &mut UpdateContext<'gc>,
    ) {
        if let Some(menu_state) = context.current_context_menu
            && let Some(display_object) = menu_state.get_display_object()
        {
            let mut activation = Activation::from_nothing(
                context,
                ActivationIdentifier::root("[Context Menu Callback]"),
                display_object,
            );

            let params = [display_object.object1_or_undef(), Value::Object(item)];

            let _ = callback.call(
                "[Context Menu Callback]",
                &mut activation,
                Value::Undefined,
                &params,
            );
        }
    }

    ///Returns the first display object that the mouse is hovering over that has a custom context menu. Returns root if none is found.
    fn get_context_menu_display_object<'gc>(
        context: &mut UpdateContext<'gc>,
    ) -> Option<DisplayObject<'gc>> {
        let mut picked_obj =
            run_mouse_pick(context, false).map(|picked_obj| picked_obj.as_displayobject());

        while let Some(display_obj) = picked_obj {
            if let Some(obj) = display_obj.object1() {
                let mut activation =
                    Activation::from_stub(context, ActivationIdentifier::root("[ContextMenu]"));

                if let Ok(Value::Object(_)) = obj.get(istr!("menu"), &mut activation) {
                    return Some(display_obj);
                }
            }

            picked_obj = display_obj.parent();
        }

        context.stage.root_clip()
    }

    pub fn is_fullscreen(&mut self) -> bool {
        self.mutate_with_update_context(|context| {
            context.stage.display_state() != StageDisplayState::Normal
        })
    }

    pub fn set_fullscreen(&mut self, is_fullscreen: bool) {
        self.mutate_with_update_context(|context| {
            let display_state = if is_fullscreen {
                StageDisplayState::FullScreen
            } else {
                StageDisplayState::Normal
            };
            context.stage.set_display_state(context, display_state);
        });
    }

    fn toggle_play_root_movie(context: &mut UpdateContext<'_>) {
        if let Some(mc) = context
            .stage
            .root_clip()
            .and_then(|root| root.as_movie_clip())
        {
            if mc.playing() {
                mc.stop(context);
            } else {
                mc.play();
            }
        }
    }
    fn rewind_root_movie(context: &mut UpdateContext<'_>) {
        if let Some(mc) = context
            .stage
            .root_clip()
            .and_then(|root| root.as_movie_clip())
        {
            let goto_info = GotoInfo {
                frame: 1,
                stop_or_play: StopOrPlay::Stop,
            };

            mc.goto_frame(context, goto_info);
        }
    }
    fn forward_root_movie(context: &mut UpdateContext<'_>) {
        if let Some(mc) = context
            .stage
            .root_clip()
            .and_then(|root| root.as_movie_clip())
        {
            mc.next_frame(context);
        }
    }
    fn back_root_movie(context: &mut UpdateContext<'_>) {
        if let Some(mc) = context
            .stage
            .root_clip()
            .and_then(|root| root.as_movie_clip())
        {
            mc.prev_frame(context);
        }
    }

    fn set_run_state(&mut self, state: RunState) {
        let play_audio = match state {
            RunState::Playing => true,
            RunState::Suspended => false,
            // Do not run audio when stepping frame-by-frame,
            // to avoid unpleasant short bursts of sound.
            RunState::Stepping => false,
        };

        if play_audio {
            // Allow auto-play after user gesture for web backends.
            self.audio.play();
        } else {
            self.audio.pause();
        }

        self.run_state = state;
    }

    pub fn set_is_playing(&mut self, v: bool) {
        self.set_run_state(if v {
            RunState::Playing
        } else {
            RunState::Suspended
        });
    }

    pub fn suspend_after_next_frame(&mut self) {
        self.set_run_state(RunState::Stepping);
    }

    pub fn needs_render(&self) -> bool {
        self.needs_render
    }

    pub fn background_color(&mut self) -> Option<Color> {
        self.mutate_with_update_context(|context| context.stage.background_color())
    }

    pub fn set_background_color(&mut self, color: Option<Color>) {
        self.mutate_with_update_context(|context| context.stage.set_background_color(color))
    }

    pub fn letterbox(&mut self) -> Letterbox {
        self.mutate_with_update_context(|context| context.stage.letterbox())
    }

    pub fn set_letterbox(&mut self, letterbox: Letterbox) {
        self.mutate_with_update_context(|context| context.stage.set_letterbox(letterbox))
    }

    pub fn movie_width(&mut self) -> u32 {
        self.mutate_with_update_context(|context| context.stage.movie_size().0)
    }

    pub fn movie_height(&mut self) -> u32 {
        self.mutate_with_update_context(|context| context.stage.movie_size().1)
    }

    pub fn viewport_dimensions(&mut self) -> ViewportDimensions {
        self.mutate_with_update_context(|context| context.renderer.viewport_dimensions())
    }

    pub fn set_viewport_dimensions(&mut self, dimensions: ViewportDimensions) {
        self.mutate_with_update_context(|context| {
            context.renderer.set_viewport_dimensions(dimensions);
            context.stage.build_matrices(context);
        });

        // Flash Player renders right away when the viewport is resized,
        // without waiting for the next frame.
        self.needs_render = true;
    }

    pub fn set_show_menu(&mut self, show_menu: bool) {
        self.mutate_with_update_context(|context| {
            let stage = context.stage;
            stage.set_show_menu(show_menu);
        })
    }

    /// Set whether the Stage's display state can be changed.
    pub fn set_allow_fullscreen(&mut self, allow_fullscreen: bool) {
        self.mutate_with_update_context(|context| {
            let stage = context.stage;
            stage.set_allow_fullscreen(allow_fullscreen);
        })
    }

    pub fn quality(&mut self) -> StageQuality {
        self.mutate_with_update_context(|context| context.stage.quality())
    }

    pub fn set_quality(&mut self, quality: StageQuality) {
        self.mutate_with_update_context(|context| {
            context.stage.set_quality(context, quality);
        })
    }

    pub fn set_window_mode(&mut self, window_mode: &str) {
        self.mutate_with_update_context(|context| {
            let stage = context.stage;
            if let Ok(window_mode) = WindowMode::from_str(window_mode) {
                stage.set_window_mode(window_mode);
            }
        })
    }

    pub fn scale_mode(&mut self) -> StageScaleMode {
        self.mutate_with_update_context(|context| context.stage.scale_mode())
    }

    pub fn set_scale_mode(&mut self, scale_mode: StageScaleMode) {
        self.mutate_with_update_context(|context| {
            context.stage.set_scale_mode(context, scale_mode, false);
        })
    }

    pub fn forced_scale_mode(&mut self) -> bool {
        self.mutate_with_update_context(|context| context.stage.forced_scale_mode())
    }

    pub fn set_forced_scale_mode(&mut self, force: bool) {
        self.mutate_with_update_context(|context| {
            context.stage.set_forced_scale_mode(force);
        })
    }

    /// Handle an event sent into the player from the external windowing system
    /// or an HTML element.
    pub fn handle_event(&mut self, event: PlayerEvent) -> bool {
        match event {
            PlayerEvent::FocusGained | PlayerEvent::FocusLost => self.handle_focus_event(event),
            PlayerEvent::KeyDown { .. }
            | PlayerEvent::KeyUp { .. }
            | PlayerEvent::MouseMove { .. }
            | PlayerEvent::MouseUp { .. }
            | PlayerEvent::MouseDown { .. }
            | PlayerEvent::MouseLeave
            | PlayerEvent::MouseWheel { .. }
            | PlayerEvent::GamepadButtonDown { .. }
            | PlayerEvent::GamepadButtonUp { .. }
            | PlayerEvent::Ime { .. }
            | PlayerEvent::TextInput { .. }
            | PlayerEvent::TextControl { .. } => self.handle_input_event(event),
        }
    }

    fn handle_focus_event(&mut self, event: PlayerEvent) -> bool {
        if let PlayerEvent::FocusLost = event {
            self.mutate_with_update_context(|context| {
                let focus_tracker = context.focus_tracker;
                focus_tracker.reset_focus(context);
            });
        }

        true
    }

    /// Input event handling is a complicated affair, involving several different
    /// concerns that need to resolve with specific priority.
    ///
    /// 0. Transform gamepad button events into key events.
    /// 1. If the incoming event is text input or key input that could be
    ///    related to text input (e.g. pressing a letter key), we dispatch a
    ///    key press event onto the stage.
    /// 2. If the event from step 3 was not handled, we check if an `EditText`
    ///    object is in focus and dispatch a text-control event to said object.
    /// 3. If the incoming event is text input, and neither step 3 nor step 4
    ///    resulted in an event being handled, we dispatch a text input event
    ///    to the currently focused `EditText` (if present).
    /// 4. Regardless of all prior event handling, we dispatch the event
    ///    through the stage normally.
    /// 5. Then, we dispatch the event through AVM1 global listener objects.
    /// 6. The AVM1 action queue is drained.
    /// 7. Mouse state is updated. This triggers button rollovers, which are a
    ///    second wave of event processing.
    fn handle_input_event(&mut self, event: PlayerEvent) -> bool {
        let mut player_event_handled = false;
        let prev_mouse_buttons = self.input.get_mouse_down_buttons();
        let Some(event) = self.input.process_event(event) else {
            return false;
        };

        let changed_mouse_buttons = self
            .input
            .get_mouse_down_buttons()
            .symmetric_difference(prev_mouse_buttons);

        self.mutate_with_update_context(|context| {
            let button_event = ButtonKeyCode::from_input_event(&event)
                .map(|key_code| ClipEvent::KeyPress { key_code });

            if let InputEvent::KeyDown {
                key_code,
                key_char,
                key_location,
            }
            | InputEvent::KeyUp {
                key_code,
                key_char,
                key_location,
            } = &event
            {
                let ctrl_key = context.input.is_key_down(KeyCode::CONTROL);
                let alt_key = context.input.is_key_down(KeyCode::ALT);
                let shift_key = context.input.is_key_down(KeyCode::SHIFT);

                let mut activation = Avm2Activation::from_nothing(context);

                let event_name = match event {
                    InputEvent::KeyDown { .. } => istr!("keyDown"),
                    InputEvent::KeyUp { .. } => istr!("keyUp"),
                    _ => unreachable!(),
                };

                let keyboardevent_class = activation.avm2().classes().keyboardevent;

                // ctrlKey and controlKey can be different from each other on Mac.
                // commandKey should be supported.
                let keyboard_event = Avm2EventObject::from_class_and_args(
                    &mut activation,
                    keyboardevent_class,
                    &[
                        event_name.into(),                       /* type */
                        true.into(),                             /* bubbles */
                        false.into(),                            /* cancelable */
                        key_char.map_or(0, |c| c as u32).into(), /* charCode */
                        key_code.value().into(),                 /* keyCode */
                        (*key_location as u32).into(),           /* keyLocation */
                        ctrl_key.into(),                         /* ctrlKey */
                        alt_key.into(),                          /* altKey */
                        shift_key.into(),                        /* shiftKey */
                        ctrl_key.into(),                         /* controlKey */
                    ],
                );

                let target_object = activation
                    .context
                    .focus_tracker
                    .get()
                    .map(|o| o.as_displayobject())
                    .unwrap_or_else(|| activation.context.stage.into());

                if target_object.movie().is_action_script_3() {
                    let target = target_object
                        .object2()
                        .expect("DisplayObject was not constructed!");

                    Avm2::dispatch_event(activation.context, keyboard_event, target.into());
                }
            }

            // Propagate clip events.
            let (clip_event, listener) = match &event {
                InputEvent::KeyDown { .. } => (
                    Some(ClipEvent::KeyDown),
                    Some((istr!(context, "Key"), istr!(context, "onKeyDown"), vec![])),
                ),
                InputEvent::KeyUp { .. } => (
                    Some(ClipEvent::KeyUp),
                    Some((istr!(context, "Key"), istr!(context, "onKeyUp"), vec![])),
                ),
                InputEvent::MouseMove { .. } => (
                    Some(ClipEvent::MouseMove),
                    Some((
                        istr!(context, "Mouse"),
                        istr!(context, "onMouseMove"),
                        vec![],
                    )),
                ),
                InputEvent::MouseUp {
                    button: MouseButton::Left,
                    ..
                } => (
                    Some(ClipEvent::MouseUp),
                    Some((istr!(context, "Mouse"), istr!(context, "onMouseUp"), vec![])),
                ),
                InputEvent::MouseDown {
                    button: MouseButton::Left,
                    ..
                } => (
                    Some(ClipEvent::MouseDown),
                    Some((
                        istr!(context, "Mouse"),
                        istr!(context, "onMouseDown"),
                        vec![],
                    )),
                ),
                InputEvent::MouseWheel { delta } => {
                    let delta = Value::from(delta.lines());
                    (
                        None,
                        Some((
                            istr!(context, "Mouse"),
                            istr!(context, "onMouseWheel"),
                            vec![delta],
                        )),
                    )
                }
                InputEvent::MouseUp {
                    button: MouseButton::Right,
                    ..
                } => (Some(ClipEvent::RightMouseUp), None),
                InputEvent::MouseDown {
                    button: MouseButton::Right,
                    ..
                } => (Some(ClipEvent::RightMouseDown), None),
                InputEvent::MouseUp {
                    button: MouseButton::Middle,
                    ..
                } => (Some(ClipEvent::MiddleMouseUp), None),
                InputEvent::MouseDown {
                    button: MouseButton::Middle,
                    ..
                } => (Some(ClipEvent::MiddleMouseDown), None),
                _ => (None, None),
            };

            // Fire clip event on all clips.
            if let Some(clip_event) = clip_event
                && context.stage.handle_clip_event(context, clip_event) == ClipEventResult::Handled
            {
                player_event_handled = true;
            }

            // Fire event listener on appropriate object
            if let Some((listener_type, event_name, args)) = listener
                && let Some(root_clip) = context.stage.root_clip()
            {
                context.action_queue.queue_action(
                    root_clip,
                    ActionType::NotifyListeners {
                        listener: listener_type,
                        method: event_name,
                        args,
                    },
                    false,
                );
            }

            // Propagate button events.
            // It has to be done after propagating the clip event,
            // so that KeyPress is always fired after KeyDown.
            let key_press_handled = if let Some(button_event) = button_event {
                context.stage.handle_clip_event(context, button_event) == ClipEventResult::Handled
            } else {
                false
            };

            if key_press_handled {
                player_event_handled = true;
            }

            // KeyPress events take precedence over text input.
            if !key_press_handled && let Some(text) = context.focus_tracker.get_as_edit_text() {
                if let InputEvent::TextInput { codepoint } = &event {
                    text.text_input((*codepoint).to_string(), context);
                }
                if let InputEvent::TextControl { code } = &event {
                    text.text_control_input(*code, context);
                }
                if let InputEvent::Ime(ime) = &event {
                    text.ime(ime.clone(), context);
                }
            }

            // KeyPress events also take precedence over tabbing.
            if !key_press_handled
                && let InputEvent::KeyDown {
                    key_code: KeyCode::TAB,
                    ..
                } = &event
            {
                let reversed = context.input.is_key_down(KeyCode::SHIFT);
                let tracker = context.focus_tracker;
                tracker.cycle(context, reversed);
            }

            // KeyPress events also take precedence over keyboard navigation.
            // Note that keyboard navigation works only when the highlight is visible.
            if !key_press_handled
                && context.focus_tracker.highlight().is_visible()
                && let Some(focus) = context.focus_tracker.get()
            {
                if matches!(
                    &event,
                    InputEvent::KeyDown {
                        key_code: KeyCode::ENTER,
                        ..
                    } | InputEvent::TextInput { codepoint: ' ' }
                ) {
                    // The button/clip is pressed and then immediately released.
                    // We do not have to wait for KeyUp.
                    focus.handle_clip_event(context, ClipEvent::Press { index: 0 });
                    focus.handle_clip_event(context, ClipEvent::Release { index: 0 });
                }

                if let InputEvent::KeyDown { key_code, .. } = &event
                    && let Some(direction) = NavigationDirection::from_key_code(*key_code)
                {
                    let tracker = context.focus_tracker;
                    tracker.navigate(context, direction);
                }
            }

            Self::run_actions(context);
        });

        // Update mouse state.
        if let InputEvent::MouseMove { x, y }
        | InputEvent::MouseDown { x, y, .. }
        | InputEvent::MouseUp { x, y, .. } = event
        {
            let inverse_view_matrix =
                self.mutate_with_update_context(|context| context.stage.inverse_view_matrix());
            let prev_mouse_position = self.mouse_position;
            self.mouse_position = inverse_view_matrix * Point::from_pixels(x, y);

            // Update the dragged object here to keep it constantly in sync with the mouse position.
            self.mutate_with_update_context(|context| {
                Self::update_drag(context);
            });

            let is_mouse_moved = prev_mouse_position != self.mouse_position;

            // This fires button rollover/press events, which should run after the above mouseMove events.
            if self.update_mouse_state(
                changed_mouse_buttons,
                is_mouse_moved,
                &mut player_event_handled,
            ) {
                self.needs_render = true;
            }
        }

        if let InputEvent::MouseWheel { delta } = &event {
            self.mutate_with_update_context(|context| {
                let target = if let Some(over_object) = context.mouse_data.hovered {
                    if over_object.as_displayobject().movie().is_action_script_3()
                        || !over_object.as_displayobject().avm1_removed()
                    {
                        Some(over_object)
                    } else {
                        None
                    }
                } else {
                    Some(context.stage.into())
                };
                if let Some(target) = target {
                    let event = ClipEvent::MouseWheel { delta: *delta };
                    if target.event_dispatch_to_avm2(context, event) == ClipEventResult::Handled {
                        player_event_handled = true;
                    }
                    if target.handle_clip_event(context, event) == ClipEventResult::Handled {
                        player_event_handled = true;
                    }
                }
            });
        }

        if let InputEvent::MouseLeave = event
            && self.update_mouse_state(changed_mouse_buttons, true, &mut player_event_handled)
        {
            self.needs_render = true;
        }

        self.mutate_with_update_context(|context| {
            if Self::should_reset_highlight(context, event) {
                context.focus_tracker.reset_highlight();
            }
        });

        player_event_handled
    }

    fn should_reset_highlight(context: &mut UpdateContext<'_>, event: InputEvent) -> bool {
        if matches!(
            event,
            InputEvent::MouseDown {
                button: MouseButton::Left,
                ..
            }
        ) {
            // Left mouse button down always resets the highlight.
            return true;
        }

        if context.root_swf.version() < 9
            && matches!(
                event,
                InputEvent::MouseDown {
                    button: MouseButton::Left | MouseButton::Right,
                    ..
                } | InputEvent::MouseUp {
                    button: MouseButton::Left | MouseButton::Right,
                    ..
                } | InputEvent::MouseMove { .. }
            )
        {
            // For SWF8 and older, other mouse events also reset the highlight.
            return true;
        }

        false
    }

    /// Update dragged object, if any.
    pub fn update_drag(context: &mut UpdateContext<'_>) {
        if context.mouse_data.updating_drop_target {
            // Prevent stack overflow.
            return;
        }
        let mouse_position = *context.mouse_position;
        if let Some(drag_object) = context.drag_object {
            let display_object = drag_object.display_object;
            if !display_object.movie().is_action_script_3() && display_object.avm1_removed() {
                // Be sure to clear the drag if the object was removed.
                *context.drag_object = None;
                return;
            }

            let local_to_global_matrix = match display_object.parent() {
                Some(parent) => parent.local_to_global_matrix(),
                None => Matrix::IDENTITY,
            };
            let global_to_local_matrix = local_to_global_matrix.inverse().unwrap_or_default();

            let new_position = if drag_object.lock_center {
                let new_position = global_to_local_matrix * mouse_position;
                drag_object.constraint.clamp(new_position)
            } else {
                // TODO: Introduce `DisplayObject::position()`?
                let position = Point::new(display_object.x(), display_object.y());
                let mouse_delta = mouse_position - drag_object.last_mouse_position;
                let new_position = position + global_to_local_matrix * mouse_delta;
                let new_position = drag_object.constraint.clamp(new_position);

                let mouse_delta = local_to_global_matrix * (new_position - position);
                drag_object.last_mouse_position += mouse_delta;

                new_position
            };

            // TODO: Introduce `DisplayObject::set_position()`?
            display_object.set_x(new_position.x);
            display_object.set_y(new_position.y);

            // Update `_droptarget` property of dragged object.
            if let Some(movie_clip) = display_object.as_movie_clip() {
                // Turn the dragged object invisible so that we don't pick it.
                // TODO: This could be handled via adding a `HitTestOptions::SKIP_DRAGGED`.
                let was_visible = display_object.visible();
                display_object.set_visible(context, false);
                // Set `_droptarget` to the object the mouse is hovering over.
                context.mouse_data.updating_drop_target = true;
                let drop_target_object = run_mouse_pick(context, false);
                context.mouse_data.updating_drop_target = false;
                movie_clip.set_drop_target(
                    context.gc(),
                    drop_target_object.map(|d| d.as_displayobject()),
                );
                display_object.set_visible(context, was_visible);
            }
        }
    }

    /// Updates the hover state of buttons.
    fn update_mouse_state(
        &mut self,
        changed_mouse_buttons: EnumSet<MouseButton>,
        is_mouse_moved: bool,
        player_event_handled: &mut bool,
    ) -> bool {
        let mut new_cursor = self.mouse_cursor;
        let mut mouse_cursor_needs_check = self.mouse_cursor_needs_check;
        let mouse_in_stage = self.mouse_in_stage();

        // Determine the display object the mouse is hovering over.
        // Search through levels from top-to-bottom, returning the first display object that is under the mouse.
        let needs_render = self.mutate_with_update_context(|context| {
            // Objects may be hovered using Tab,
            // skip mouse hover when it's not necessary.
            let mut skip_mouse_hover = !is_mouse_moved
                && changed_mouse_buttons.is_empty()
                && context.mouse_data.hovered.is_some();

            let new_over_object = if mouse_in_stage {
                run_mouse_pick(context, true)
            } else {
                None
            };
            let mut events: smallvec::SmallVec<[(InteractiveObject<'_>, ClipEvent); 2]> =
                Default::default();

            if is_mouse_moved {
                events.push((
                    new_over_object.unwrap_or_else(|| context.stage.into()),
                    ClipEvent::MouseMoveInside,
                ));
            }

            let mut new_over_object_updated = false;
            if let Some(hovered) = context.mouse_data.hovered {
                // Cancel hover if an object is removed from the stage.
                if !hovered.as_displayobject().movie().is_action_script_3()
                    && hovered.as_displayobject().avm1_removed()
                {
                    context.mouse_data.hovered = None;
                    if let Some(new_object) = new_over_object
                        && Self::check_display_object_equality(
                            new_object.as_displayobject(),
                            hovered.as_displayobject(),
                        )
                    {
                        if let Some(state) = hovered.as_displayobject().state() {
                            new_object.as_displayobject().set_state(context, state);
                        }
                        context.mouse_data.hovered = Some(new_object);
                        new_over_object_updated = true;
                    }
                }

                // Ensure that hover is canceled when an object disappears,
                // even if the mouse was idle.
                if !hovered.as_displayobject().visible() {
                    skip_mouse_hover = false;
                }
            }

            if let Some(pressed) = context.mouse_data.pressed
                && !pressed.as_displayobject().movie().is_action_script_3()
                && pressed.as_displayobject().avm1_removed()
            {
                context.mouse_data.pressed = None;
                let mut display_object = None;
                if let Some(root_clip) = context.stage.root_clip() {
                    display_object =
                        Self::find_first_character_instance(root_clip, pressed.as_displayobject());
                }

                if let Some(new_down_object) = display_object {
                    if let Some(state) = pressed.as_displayobject().state() {
                        new_down_object.set_state(context, state);
                    }

                    context.mouse_data.pressed = new_down_object.as_interactive();
                }
            }

            // Update the cursor if the object was removed from the stage.
            if new_cursor != MouseCursor::Arrow {
                let object_removed =
                    context.mouse_data.hovered.is_none() && context.mouse_data.pressed.is_none();
                if !object_removed {
                    mouse_cursor_needs_check = false;
                    if changed_mouse_buttons.contains(MouseButton::Left) {
                        // The object is pressed/released and may be removed immediately, we need to check
                        // in the next frame if it still exists. If it doesn't, we'll update the cursor.
                        mouse_cursor_needs_check = true;
                    }
                } else if mouse_cursor_needs_check {
                    mouse_cursor_needs_check = false;
                    new_cursor = MouseCursor::Arrow;
                } else if !context.input.is_mouse_down(MouseButton::Left)
                    && (is_mouse_moved || changed_mouse_buttons.contains(MouseButton::Left))
                {
                    // In every other case, the cursor remains until the user interacts with the mouse again.
                    new_cursor = MouseCursor::Arrow;
                }
            } else {
                mouse_cursor_needs_check = false;
            }

            let cur_over_object = context.mouse_data.hovered;
            // Check if a new object has been hovered over.
            if !skip_mouse_hover
                && !InteractiveObject::option_ptr_eq(cur_over_object, new_over_object)
            {
                // If the mouse button is down, the object the user clicked on grabs the focus
                // and fires "drag" events.
                if context.input.is_mouse_down(MouseButton::Left) {
                    context.mouse_data.hovered = new_over_object;
                    if let Some(down_object) = context.mouse_data.pressed {
                        if InteractiveObject::option_ptr_eq(
                            context.mouse_data.pressed,
                            cur_over_object,
                        ) {
                            // Dragged from inside the clicked object to the outside.
                            events.push((
                                down_object,
                                ClipEvent::DragOut {
                                    to: new_over_object,
                                },
                            ));
                        } else if InteractiveObject::option_ptr_eq(
                            context.mouse_data.pressed,
                            new_over_object,
                        ) {
                            // Dragged from outside the clicked object to the inside.
                            events.push((
                                down_object,
                                ClipEvent::DragOver {
                                    from: cur_over_object,
                                },
                            ));
                        }
                    }

                    // While dragging, dispatch hover roll/drag events.
                    // Suppress RollOver/RollOut and DragOver/DragOut events to hovered objects while AVM1 startDrag is active
                    let suppress_hover_events = context.drag_object.is_some()
                        && !context.stage.movie().is_action_script_3();

                    if !suppress_hover_events {
                        // For AVM1, avoid roll events while dragging; only drag events should be emitted.
                        let allow_roll_while_dragging = context.stage.movie().is_action_script_3();

                        if let Some(cur_over_object) = cur_over_object {
                            if allow_roll_while_dragging {
                                events.push((
                                    cur_over_object,
                                    ClipEvent::RollOut {
                                        to: new_over_object,
                                    },
                                ));
                            }
                            if !InteractiveObject::option_ptr_eq(
                                context.mouse_data.pressed,
                                Some(cur_over_object),
                            ) && !cur_over_object
                                .as_displayobject()
                                .movie()
                                .is_action_script_3()
                            {
                                events.push((
                                    cur_over_object,
                                    ClipEvent::DragOut {
                                        to: new_over_object,
                                    },
                                ));
                            }
                        }
                        if let Some(new_over_object) = new_over_object {
                            if allow_roll_while_dragging {
                                events.push((
                                    new_over_object,
                                    ClipEvent::RollOver {
                                        from: cur_over_object,
                                    },
                                ));
                            }
                            if !InteractiveObject::option_ptr_eq(
                                context.mouse_data.pressed,
                                Some(new_over_object),
                            ) && !new_over_object
                                .as_displayobject()
                                .movie()
                                .is_action_script_3()
                            {
                                events.push((
                                    new_over_object,
                                    ClipEvent::DragOver {
                                        from: cur_over_object,
                                    },
                                ));
                            }
                        }
                    }
                } else {
                    // The mouse button is up, so fire rollover states for the object we are hovering over.
                    // Rolled out of the previous object.
                    if let Some(cur_over_object) = cur_over_object {
                        events.push((
                            cur_over_object,
                            ClipEvent::RollOut {
                                to: new_over_object,
                            },
                        ));
                    }
                    // Rolled over the new object.
                    if let Some(new_over_object) = new_over_object {
                        events.push((
                            new_over_object,
                            ClipEvent::RollOver {
                                from: cur_over_object,
                            },
                        ));
                    }
                }
            }
            if !skip_mouse_hover && !new_over_object_updated {
                context.mouse_data.hovered = new_over_object;
            }

            // This needs set even when the new_over_object hasn't changed,
            // so that the forced cursor, if previously set, can reset properly.
            if is_mouse_moved && context.mouse_data.forced_cursor.is_none() {
                new_cursor =
                    new_over_object.map_or(MouseCursor::Arrow, |o| o.mouse_cursor(context));
            }

            // Handle presses and releases.
            for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
                if !changed_mouse_buttons.contains(button) {
                    continue;
                }

                if context.input.is_mouse_down(button) {
                    let event = match button {
                        MouseButton::Left => ClipEvent::Press {
                            index: context.input.last_click_index(),
                        },
                        MouseButton::Right => ClipEvent::RightPress,
                        MouseButton::Middle => ClipEvent::MiddlePress,
                        _ => unreachable!(),
                    };
                    // Pressed on a hovered object.
                    if let Some(over_object) = context.mouse_data.hovered {
                        events.push((over_object, event));
                        context
                            .mouse_data
                            .set_pressed(button, context.mouse_data.hovered);
                    } else {
                        events.push((context.stage.into(), event));
                    }
                } else {
                    let event = match button {
                        MouseButton::Left => ClipEvent::MouseUpInside,
                        MouseButton::Right => ClipEvent::RightMouseUpInside,
                        MouseButton::Middle => ClipEvent::MiddleMouseUpInside,
                        _ => unreachable!(),
                    };
                    if let Some(over_object) = context.mouse_data.hovered {
                        events.push((over_object, event));
                    } else {
                        events.push((context.stage.into(), event));
                    }

                    let mut released_inside = InteractiveObject::option_ptr_eq(
                        context.mouse_data.pressed(button),
                        context.mouse_data.hovered,
                    );
                    if let Some(down) = context.mouse_data.pressed(button)
                        && let Some(over) = context.mouse_data.hovered
                        && !released_inside
                    {
                        released_inside = Self::check_display_object_equality(
                            down.as_displayobject(),
                            over.as_displayobject(),
                        );
                    }
                    if released_inside {
                        let event = match button {
                            MouseButton::Left => ClipEvent::Release {
                                index: context.input.last_click_index(),
                            },
                            MouseButton::Right => ClipEvent::RightRelease,
                            MouseButton::Middle => ClipEvent::MiddleRelease,
                            _ => unreachable!(),
                        };
                        // Released inside the clicked object.
                        if let Some(down_object) = context.mouse_data.pressed(button) {
                            if button == MouseButton::Left {
                                new_cursor = down_object.mouse_cursor(context);
                            }
                            events.push((down_object, event));
                        } else {
                            events.push((context.stage.into(), event));
                        }
                    } else {
                        let event = match button {
                            MouseButton::Left => ClipEvent::ReleaseOutside,
                            MouseButton::Right => ClipEvent::RightReleaseOutside,
                            MouseButton::Middle => ClipEvent::MiddleReleaseOutside,
                            _ => unreachable!(),
                        };
                        // Released outside the clicked object.
                        if let Some(down_object) = context.mouse_data.pressed(button) {
                            events.push((down_object, event));
                        } else {
                            events.push((context.stage.into(), event));
                        }

                        if button == MouseButton::Left {
                            // The new object is rolled over immediately.
                            if let Some(over_object) = context.mouse_data.hovered {
                                new_cursor = over_object.mouse_cursor(context);
                                events.push((
                                    over_object,
                                    ClipEvent::RollOver {
                                        from: cur_over_object,
                                    },
                                ));
                            } else {
                                new_cursor = MouseCursor::Arrow;
                            }
                        }
                    }
                    context.mouse_data.set_pressed(button, None);
                }
            }

            // Fire any pending mouse events.
            let needs_render = if events.is_empty() {
                false
            } else {
                let mut refresh = false;
                for (object, event) in events {
                    let display_object = object.as_displayobject();
                    if !display_object.avm1_removed() {
                        if object.handle_clip_event(context, event) == ClipEventResult::Handled {
                            *player_event_handled = true;
                        }
                        if matches!(event, ClipEvent::Press { .. }) {
                            Self::update_focus_on_mouse_press(context, display_object);
                        }
                        if object.event_dispatch_to_avm2(context, event) == ClipEventResult::Handled
                        {
                            *player_event_handled = true;
                        }
                    }
                    if !refresh && event.is_button_event() {
                        let is_button_mode = display_object.as_avm1_button().is_some()
                            || display_object.as_avm2_button().is_some()
                            || display_object
                                .as_movie_clip()
                                .is_some_and(|mc| mc.is_button_mode(context));
                        if is_button_mode {
                            refresh = true;
                        }
                    }
                }
                refresh
            };

            // A cursor forced through `flash.ui.Mouse.cursor`
            // overrides the automatic cursor.
            if let Some(forced) = context.mouse_data.forced_cursor {
                new_cursor = forced;
            }

            Self::run_actions(context);
            needs_render
        });

        // Update mouse cursor if it has changed.
        if new_cursor != self.mouse_cursor {
            self.mouse_cursor = new_cursor;
            self.ui.set_mouse_cursor(new_cursor)
        }
        self.mouse_cursor_needs_check = mouse_cursor_needs_check;

        needs_render
    }

    fn update_focus_on_mouse_press<'gc>(
        context: &mut UpdateContext<'gc>,
        pressed_object: DisplayObject<'gc>,
    ) {
        let tracker = context.focus_tracker;
        let mut pressed_object = pressed_object.as_interactive();
        if InteractiveObject::option_ptr_eq(pressed_object, Some(context.stage.into())) {
            pressed_object = None;
        }

        let should_focus = pressed_object.is_some_and(|int| {
            // AVM2 fires focus change events even if the related object is not focusable
            int.as_displayobject().movie().is_action_script_3()
                || int.is_focusable_by_mouse(context)
        });
        if should_focus {
            tracker.set_by_mouse(pressed_object, context);
        } else if tracker
            .get()
            .is_some_and(|int| int.is_focusable_by_mouse(context))
        {
            // Need to clear the focus if an object focusable by mouse was un-focused.
            tracker.set_by_mouse(None, context);
        }
    }

    //Checks if two displayObjects have the same depth and id and accur in the same movie.s
    fn check_display_object_equality<'gc>(
        object1: DisplayObject<'gc>,
        object2: DisplayObject<'gc>,
    ) -> bool {
        object1.depth() == object2.depth()
            && object1.id() == object2.id()
            && SwfMovie::ptr_eq(&object1.movie(), &object2.movie())
    }
    ///This searches for a display object by it's id.
    ///When a button is being held down but the mouse stops hovering over the object
    ///we need to know if th button is still there after goto.
    //TODO: is there a better place to place next two functions?
    fn find_first_character_instance<'gc>(
        obj: DisplayObject<'gc>,
        previous_object: DisplayObject<'gc>,
    ) -> Option<DisplayObject<'gc>> {
        if let Some(parent) = obj.as_container() {
            for child in parent.iter_render_list() {
                if Self::check_display_object_equality(child, previous_object) {
                    return Some(child);
                }

                let display_object = Self::find_first_character_instance(child, previous_object);
                if display_object.is_some() {
                    return display_object;
                }
            }
        }
        None
    }

    /// Preload all pending movies in the player, including the root movie.
    ///
    /// This should be called periodically with a reasonable execution limit.
    /// By default, the Player will do so after every `run_frame` using a limit
    /// derived from the current frame rate and execution time. Clients that
    /// want synchronous or 'lockstep' preloading may call this function with
    /// an unlimited execution limit.
    ///
    /// Returns true if all preloading work has completed. Clients that want to
    /// simulate a particular load condition or stress chunked loading may use
    /// this in lieu of an unlimited execution limit.
    pub fn preload(&mut self, limit: &mut ExecutionLimit) -> bool {
        self.mutate_with_update_context(|context| {
            let mut did_finish = true;

            if let Some(root) = context
                .stage
                .root_clip()
                .and_then(|root| root.as_movie_clip())
            {
                let was_root_movie_loaded = root.loaded_bytes() as i32 == root.total_bytes();
                did_finish = root.preload(context, limit);
                let is_root_movie_loaded = root.loaded_bytes() as i32 == root.total_bytes();

                // The final `progress` event is fired at the end of the frame, together with
                // `init` and `complete` (see `LoaderInfoObject::fire_init_and_complete_events`).
                if let Some(loader_info) = root
                    .loader_info()
                    .filter(|_| !was_root_movie_loaded && !is_root_movie_loaded)
                {
                    let mut activation = Avm2Activation::from_nothing(context);

                    let progress_evt = Avm2EventObject::progress_event(
                        &mut activation,
                        "progress",
                        root.compressed_loaded_bytes() as usize,
                        root.compressed_total_bytes() as usize,
                    );

                    Avm2::dispatch_event(context, progress_evt, loader_info.into());
                }
            }

            if did_finish {
                did_finish = LoadManager::preload_tick(context, limit);
            }

            Self::run_actions(context);

            did_finish
        })
    }

    #[instrument(level = "debug", skip_all)]
    pub fn run_frame(&mut self) {
        let frame_time = self.frame_time(750_000_000.0);
        let frame_time = Duration::from_nanos(frame_time as u64);
        let (mut execution_limit, may_execute_while_streaming) = match self.load_behavior {
            LoadBehavior::Streaming => (
                ExecutionLimit::with_max_ops_and_time(10000, frame_time),
                true,
            ),
            LoadBehavior::Delayed => (
                ExecutionLimit::with_max_ops_and_time(10000, frame_time),
                false,
            ),
            LoadBehavior::Blocking => (ExecutionLimit::none(), false),
        };
        let preload_finished = self.preload(&mut execution_limit);

        if !preload_finished && !may_execute_while_streaming {
            return;
        }

        self.update(|context| {
            // TODO: Is this order correct?
            run_all_phases_avm2(context);
            Avm1::run_frame(context);
            AudioManager::update_sounds(context);
            LocalConnections::update_connections(context);

            // Only run the current list of callbacks - any callbacks added during callback execution
            // will be run at the end of the *next* frame.
            for cb in std::mem::take(context.post_frame_callbacks) {
                crate::loader::run_post_frame_callback(context, cb);
            }
        });

        self.needs_render = true;
    }

    pub fn render(&mut self) {
        self.render_impl::<true>();
    }

    /// Does everything `render` does, except drawing the frame itself.
    ///
    /// `Event.RENDER` is dispatched, the display list is updated (e.g. pending
    /// `scrollRect` changes are applied) and bitmap caches are drawn, but the
    /// frame isn't. This is for frames that nobody looks at, like in tests.
    pub fn render_no_draw(&mut self) {
        self.render_impl::<false>();
    }

    #[instrument(name = "render", level = "debug", skip_all)]
    fn render_impl<const DRAW_FRAME: bool>(&mut self) {
        let invalidated = self.enter_arena(|_, gc_root, _| gc_root.stage.invalidated());

        if invalidated {
            self.update(|context| {
                let stage = context.stage;
                stage.broadcast_render(context);
            });
        }

        let mut background_color = Color::WHITE;

        let (cache_draws, commands) = self.enter_arena_mut(|gc_context, gc_root, this| {
            let stage = gc_root.stage;

            let mut cache_draws = vec![];
            let mut render_context = RenderContext {
                renderer: this.renderer.deref_mut(),
                commands: CommandList::new(),
                cache_draws: &mut cache_draws,
                gc_context,
                library: &mut gc_root.library,
                ui: this.ui.deref(),
                transform_stack: &mut this.transform_stack,
                is_offscreen: false,
                use_bitmap_cache: true,
                stage,
                player_runtime: this.player_runtime,
            };

            stage.render_viewport(&mut render_context);

            #[cfg(feature = "egui")]
            {
                this.debug_ui
                    .borrow_mut()
                    .draw_debug_rects(&mut render_context, gc_root.dynamic_root);
            }

            background_color =
                if stage.window_mode() != WindowMode::Transparent || stage.is_fullscreen() {
                    stage.background_color().unwrap_or(Color::WHITE)
                } else {
                    Color::from_rgba(0)
                };

            let commands = render_context.commands;

            gc_root.library.sweep_font_caches();

            (cache_draws, commands)
        });

        if DRAW_FRAME {
            self.renderer
                .submit_frame(background_color, commands, cache_draws);
        } else if !cache_draws.is_empty() {
            // Even an empty frame gets cleared and copied to the target, which
            // is expensive on software renderers, so only submit it when the
            // bitmap caches need updating.
            self.renderer
                .submit_frame(background_color, CommandList::new(), cache_draws);
        }

        self.needs_render = false;
    }

    /// The current frame of the main timeline, if available.
    /// The first frame is frame 1.
    pub fn current_frame(&self) -> Option<u16> {
        self.current_frame
    }

    /// Monotonic simulation-frame clock for tick-based input recording: counts
    /// every `run_frame()` since load, so a laggy host (catch-up frames) keeps
    /// a recorded route aligned.
    pub fn frames_advanced_total(&self) -> u64 {
        self.frames_advanced_total
    }

    /// Frame scheduler diagnostics for the headless AVM1 parity worker.
    pub fn frame_scheduler_state(&self) -> (f64, u32, u32) {
        (
            self.frame_accumulator.as_millis(),
            self.time_offset,
            self.max_frames_per_tick(),
        )
    }

    /// Capture deterministic non-GC state at an idle frame boundary.
    ///
    /// This is the scalar header for a complete runtime snapshot. It does not
    /// serialize the AVM/display-object graph or pending runtime queues.
    pub fn snapshot_state_header(&self) -> Result<PlayerStateHeader, PlayerStateHeaderError> {
        if self.frame_phase != FramePhase::Idle {
            return Err(PlayerStateHeaderError::NotAtFrameBoundary);
        }
        if self.is_playing() {
            return Err(PlayerStateHeaderError::NotPaused);
        }
        let frame_accumulator_ms = self.frame_accumulator.as_millis();
        let time_til_next_timer_ms = self.time_til_next_timer;
        if !self.frame_rate.is_finite()
            || self.frame_rate <= 0.0
            || !frame_accumulator_ms.is_finite()
        {
            return Err(PlayerStateHeaderError::InvalidSchedulerState);
        }
        if time_til_next_timer_ms.is_some_and(|value| !value.is_finite()) {
            return Err(PlayerStateHeaderError::InvalidTimerState);
        }

        let wall_clock_elapsed_ms =
            self.enter_arena(|_, root, _| root.timers.elapsed_time().as_millis());
        Ok(PlayerStateHeader {
            version: PLAYER_STATE_HEADER_VERSION,
            player_version: Some(self.player_version.into()),
            frames_advanced_total: self.frames_advanced_total,
            current_frame: self.current_frame,
            frame_rate: self.frame_rate,
            frame_accumulator_ms,
            time_offset: self.time_offset,
            wall_clock_elapsed_ms: u64::try_from(wall_clock_elapsed_ms).unwrap_or(u64::MAX),
            forced_frame_rate: self.forced_frame_rate,
            time_til_next_timer_ms,
            actions_since_timeout_check: self.actions_since_timeout_check,
            rng: self.rng.snapshot_state(),
        })
    }

    /// Restore deterministic scalar state while the player is paused at a frame boundary.
    ///
    /// The caller must restore the GC graph before setting the player running.
    fn validate_state_header_for_restore(
        &self,
        header: &PlayerStateHeader,
    ) -> Result<(), PlayerStateHeaderError> {
        if self.frame_phase != FramePhase::Idle {
            return Err(PlayerStateHeaderError::NotAtFrameBoundary);
        }
        let player_version_header_is_valid = match header.version {
            3 => header.player_version.is_none(),
            4 => header.player_version.is_some(),
            _ => false,
        };
        if !player_version_header_is_valid {
            return Err(PlayerStateHeaderError::UnsupportedVersion);
        }
        if !header.frame_rate.is_finite()
            || header.frame_rate <= 0.0
            || !header.frame_accumulator_ms.is_finite()
        {
            return Err(PlayerStateHeaderError::InvalidSchedulerState);
        }
        if header
            .time_til_next_timer_ms
            .is_some_and(|value| !value.is_finite())
        {
            return Err(PlayerStateHeaderError::InvalidTimerState);
        }
        if header.rng.seed == Some(0) || (header.rng.seed.is_none() && header.rng.draw_count != 0) {
            return Err(PlayerStateHeaderError::InvalidRngState);
        }
        let elapsed = Duration::from_millis(header.wall_clock_elapsed_ms);
        if !self.enter_arena(|_, root, _| root.timers.can_restore_elapsed_time(elapsed)) {
            return Err(PlayerStateHeaderError::InvalidSchedulerState);
        }
        Ok(())
    }

    /// Restore deterministic scalar state while the player is paused at a frame boundary.
    ///
    /// The caller must restore the GC graph before setting the player running.
    pub fn restore_state_header(
        &mut self,
        header: &PlayerStateHeader,
    ) -> Result<(), PlayerStateHeaderError> {
        self.validate_state_header_for_restore(header)?;
        if let Some(version) = header.player_version {
            self.set_player_version(version.into());
        }
        let elapsed = Duration::from_millis(header.wall_clock_elapsed_ms);
        if !self.enter_arena_mut(|_, root, _| root.timers.restore_elapsed_time(elapsed)) {
            return Err(PlayerStateHeaderError::InvalidSchedulerState);
        }

        self.set_run_state(RunState::Suspended);
        self.frames_advanced_total = header.frames_advanced_total;
        self.current_frame = header.current_frame;
        self.frame_rate = header.frame_rate;
        self.frame_accumulator = FloatDuration::from_millis(header.frame_accumulator_ms);
        self.time_offset = header.time_offset;
        self.forced_frame_rate = header.forced_frame_rate;
        self.time_til_next_timer = header.time_til_next_timer_ms;
        self.actions_since_timeout_check = header.actions_since_timeout_check;
        self.rng.restore_state(header.rng);
        self.frame_phase = FramePhase::Idle;
        self.needs_render = true;
        Ok(())
    }

    fn set_player_version(&mut self, version: PlayerVersion) {
        self.enter_arena_mut(|_, root, player| {
            player.player_version = version;
            root.avm1.set_player_version(version);
            root.avm2.set_player_version(version);
        });
    }

    /// Capture a typed AVM1 script-object subgraph using this Player's GC arena.
    ///
    /// This is a rooted graph building block, not yet a complete Player save:
    /// native AVM1 wrappers other than MovieClip, Button, and EditText and AVM2/runtime roots are not covered.
    pub fn snapshot_avm1_object_archive(
        &self,
        root_object: &ObjectHandle,
        swf_sha256: &str,
    ) -> Result<PlayerStateArchive, PlayerStateOperationError> {
        let header = self.snapshot_state_header()?;
        self.enter_arena(|mc, root, _| {
            if !root.post_frame_callbacks.is_empty() || !root.load_manager.is_empty() {
                return Err(
                    crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode.into(),
                );
            }
            let mut graph = PlayerStateGraphBuilder::new(swf_sha256, header.clone());
            let mut avm1_runtime = crate::avm1::Avm1RuntimeSnapshot::capture(
                &root.avm1,
                DisplayObject::Stage(root.stage),
                &root.action_queue,
                mc,
                &mut graph,
            )?;
            let object = root_object.fetch_from_root_set(&root.dynamic_root);
            let root_id = object.snapshot_node(mc, &mut graph)?;
            graph.add_root(root_id);
            avm1_runtime.refresh_native_callable_aliases(&graph)?;
            for id in avm1_runtime.root_node_ids() {
                graph.add_root(id);
            }
            graph.set_avm1_runtime(avm1_runtime);
            graph.finish().map_err(Into::into)
        })
    }

    /// Capture the currently supported Player-owned AVM1/runtime roots.
    ///
    /// Library-backed display children and MovieClip wrapper properties are
    /// restored. Native callables without a canonical target alias, other native
    /// wrappers, and runtime roots remain unsupported.
    pub fn snapshot_avm1_runtime_archive(
        &self,
        swf_sha256: &str,
    ) -> Result<PlayerStateArchive, PlayerStateOperationError> {
        let header = self.snapshot_state_header()?;
        self.enter_arena(|mc, root, _| {
            if !root.post_frame_callbacks.is_empty() || !root.load_manager.is_empty() {
                return Err(
                    crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode.into(),
                );
            }
            let mut graph = PlayerStateGraphBuilder::new(swf_sha256, header);
            let runtime = crate::avm1::Avm1RuntimeSnapshot::capture(
                &root.avm1,
                DisplayObject::Stage(root.stage),
                &root.action_queue,
                mc,
                &mut graph,
            )?;
            for id in runtime.root_node_ids() {
                graph.add_root(id);
            }
            graph.set_avm1_runtime(runtime);
            graph.finish().map_err(Into::into)
        })
    }

    /// Capture AVM1 runtime state and loaded AVM2 Script globals into one
    /// deterministic typed graph for a paused Player.
    pub fn snapshot_runtime_archive(
        &mut self,
        swf_sha256: &str,
    ) -> Result<PlayerStateArchive, PlayerStateOperationError> {
        let header = self.snapshot_state_header()?;
        let input_snapshot = self.input.snapshot_state();
        self.mutate_with_update_context(|context| {
            // Frame-script cleanup work is scoped to UpdateContext and drained
            // before a frame returns to Idle. AVM1 MovieLoader state remains
            // unsupported; AVM2 LoaderInfo roots are captured as typed graph roots.
            if !context.frame_script_cleanup_queue.is_empty() {
                return Err(
                    crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode.into(),
                );
            }
            let local_connection_objects = context.local_connections.avm1_registration_roots();
            let avm2_local_connection_objects =
                context.local_connections.avm2_registration_states();
            let local_connection_messages = context.local_connections.queued_message_states();
            let active_net_stream_objects = context.stream_manager.archive_roots();
            if active_net_stream_objects.is_none()
                || avm2_local_connection_objects.is_none()
                || context.net_connections.has_runtime_state()
                || context.sockets.has_runtime_state()
                || context.external_interface.has_runtime_state()
                || context
                    .stage
                    .stage3ds()
                    .iter()
                    .any(|stage3d| stage3d.has_context3d_state())
            {
                return Err(
                    crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode.into(),
                );
            }
            let loader_handles = context.load_manager.loader_handles();
            if loader_handles
                .iter()
                .any(|handle| context.load_manager.avm2_loader_info(*handle).is_none())
            {
                return Err(
                    crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode.into(),
                );
            }
            let mut graph = PlayerStateGraphBuilder::new(swf_sha256, header.clone());
            let context_menu_state = std::mem::take(context.current_context_menu);
            let current_context_menu = context_menu_state
                .as_ref()
                .map(|menu| menu.snapshot(context, &mut graph))
                .transpose();
            *context.current_context_menu = context_menu_state;
            let current_context_menu = current_context_menu?;
            let active_channels = context.audio_manager.active_avm2_sound_channels();
            let mut channel_nodes = std::collections::HashMap::new();
            for (instance, channel) in active_channels {
                let node = crate::avm2::player_state::snapshot_object_root(
                    crate::avm2::Object::SoundChannelObject(channel),
                    context,
                    &mut graph,
                )?;
                graph.add_root(node);
                channel_nodes.insert(instance, node);
            }
            let active_sound_objects = context.audio_manager.active_avm2_sound_objects();
            let mut sound_object_nodes = std::collections::HashMap::new();
            for (instance, sound_object) in active_sound_objects {
                let node = crate::avm2::player_state::snapshot_object_root(
                    crate::avm2::Object::SoundObject(sound_object),
                    context,
                    &mut graph,
                )?;
                graph.add_root(node);
                sound_object_nodes.insert(instance, node);
            }
            let active_avm1_sounds = context.audio_manager.active_avm1_sound_objects();
            let mut avm1_sound_nodes = std::collections::HashMap::new();
            for (instance, sound_object) in active_avm1_sounds {
                let node = sound_object.snapshot_node(context.gc_context, &mut graph)?;
                graph.add_root(node);
                avm1_sound_nodes.insert(instance, node);
            }
            let active_sounds = context
                .audio_manager
                .snapshot_active_event_sounds_with_channels(
                    context.audio,
                    &channel_nodes,
                    &sound_object_nodes,
                    &avm1_sound_nodes,
                )
                .ok_or(crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode)?;
            let timeline_streams = context
                .audio_manager
                .snapshot_timeline_streams(context.audio)
                .ok_or(crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode)?;
            if !timeline_streams.is_empty() && !context.audio.supports_timeline_stream_checkpoints()
            {
                return Err(
                    crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode.into(),
                );
            }
            let mut avm1_runtime = crate::avm1::Avm1RuntimeSnapshot::capture(
                context.avm1,
                DisplayObject::Stage(context.stage),
                context.action_queue,
                context.gc_context,
                &mut graph,
            )?;
            let mut avm2_display_roots = HashMap::new();
            snapshot_attached_video_stage_objects(
                DisplayObject::Stage(context.stage),
                context,
                &mut graph,
                &mut avm2_display_roots,
            )?;
            avm1_runtime.bind_avm2_stage_objects(&avm2_display_roots);
            for node_id in avm2_display_roots.values().copied() {
                graph.add_root(node_id);
            }
            for id in avm1_runtime.root_node_ids() {
                graph.add_root(id);
            }
            let mut local_connection_roots = Vec::new();
            for object in local_connection_objects {
                let node_id = object.snapshot_node(context.gc_context, &mut graph)?;
                graph.add_root(node_id);
                local_connection_roots.push(node_id);
            }
            let mut avm2_local_connection_roots = Vec::new();
            for (domain, object, name) in avm2_local_connection_objects.unwrap_or_default() {
                let node_id = crate::avm2::player_state::snapshot_object_root(
                    crate::avm2::Object::LocalConnectionObject(object),
                    context,
                    &mut graph,
                )?;
                let domain_id = context
                    .avm2
                    .domain_id(context.gc_context, domain)
                    .ok_or(crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode)?;
                graph.add_root(node_id);
                avm2_local_connection_roots.push(
                    crate::player_state::Avm2LocalConnectionArchiveRecord {
                        node_id,
                        domain_id,
                        name: crate::player_state::SnapshotString::from_wstr(name.as_wstr()),
                    },
                );
            }
            let mut local_connection_message_records = Vec::new();
            for message in local_connection_messages {
                let message = match message {
                    crate::local_connection::QueuedMessageArchiveState::Failure { source } => {
                        let (source, source_domain_id) =
                            snapshot_local_connection_source(source, context, &mut graph)?;
                        crate::player_state::LocalConnectionMessageArchiveRecord {
                            source,
                            source_domain_id,
                            kind: crate::player_state::LocalConnectionMessageArchiveKind::Failure,
                        }
                    }
                    crate::local_connection::QueuedMessageArchiveState::Message {
                        source,
                        connection_name,
                        method_name,
                        arguments,
                    } => {
                        let (source, source_domain_id) =
                            snapshot_local_connection_source(source, context, &mut graph)?;
                        crate::player_state::LocalConnectionMessageArchiveRecord {
                            source,
                            source_domain_id,
                            kind: crate::player_state::LocalConnectionMessageArchiveKind::Message {
                                connection_name: crate::player_state::SnapshotString::from_wstr(
                                    connection_name.as_wstr(),
                                ),
                                method_name: crate::player_state::SnapshotString::from_wstr(
                                    method_name.as_wstr(),
                                ),
                                arguments: encode_local_connection_arguments(arguments)?,
                            },
                        }
                    }
                };
                graph.add_root(message.source);
                local_connection_message_records.push(message);
            }
            let mut active_net_stream_roots = Vec::new();
            for stream_root in active_net_stream_objects.unwrap_or_default() {
                let node_id = match stream_root {
                    crate::streams::NetStreamArchiveRoot::Avm1(object) => {
                        object.snapshot_node(context.gc_context, &mut graph)?
                    }
                    crate::streams::NetStreamArchiveRoot::Avm2(object) => {
                        crate::avm2::player_state::snapshot_object_root(
                            crate::avm2::Object::NetStreamObject(object),
                            context,
                            &mut graph,
                        )?
                    }
                };
                graph.add_root(node_id);
                active_net_stream_roots.push(node_id);
            }
            let mut shared_objects = context.avm1_shared_objects.iter().collect::<Vec<_>>();
            shared_objects.sort_by(|(left, _), (right, _)| left.cmp(right));
            let mut avm1_shared_objects = Vec::with_capacity(shared_objects.len());
            for (key, object) in shared_objects {
                let node_id = object.snapshot_node(context.gc_context, &mut graph)?;
                graph.add_root(node_id);
                avm1_shared_objects.push(Avm1SharedObjectArchiveRecord {
                    key: key.clone(),
                    node_id,
                });
            }
            let mut avm2_shared_objects = context
                .avm2_shared_objects
                .iter()
                .map(|(key, shared_object)| (key.clone(), *shared_object))
                .collect::<Vec<_>>();
            avm2_shared_objects.sort_by(|(left, _), (right, _)| left.cmp(right));
            let mut avm2_shared_object_records = Vec::with_capacity(avm2_shared_objects.len());
            for (key, shared_object) in avm2_shared_objects {
                let node_id = crate::avm2::player_state::snapshot_object_root(
                    crate::avm2::Object::SharedObjectObject(shared_object),
                    context,
                    &mut graph,
                )?;
                graph.add_root(node_id);
                avm2_shared_object_records.push(Avm2SharedObjectArchiveRecord { key, node_id });
            }
            let mut avm2_orphan_roots = Vec::new();
            let mut orphan_capture_error = None;
            OrphanManager::each_orphan_obj(context, |display_object, context| {
                let Some(stage_object) = display_object.object2() else {
                    orphan_capture_error =
                        Some(crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode);
                    return;
                };
                match crate::avm2::player_state::snapshot_object_root(
                    crate::avm2::Object::StageObject(stage_object),
                    context,
                    &mut graph,
                ) {
                    Ok(node_id) => avm2_orphan_roots.push(node_id),
                    Err(error) => orphan_capture_error = Some(error),
                }
            });
            if let Some(error) = orphan_capture_error {
                return Err(error.into());
            }
            for global_id in crate::avm2::player_state::snapshot_loaded_script_globals(
                context, &mut graph, &header,
            )? {
                graph.add_root(global_id);
            }
            let timers = crate::timer::snapshot_timers(context, &mut graph)?;
            for timer_root in timers.root_node_ids() {
                graph.add_root(timer_root);
            }
            for handle in &loader_handles {
                let loader_info = context
                    .load_manager
                    .avm2_loader_info(*handle)
                    .ok_or(crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode)?;
                let loader_info_node = crate::avm2::player_state::snapshot_object_root(
                    loader_info.into(),
                    context,
                    &mut graph,
                )?;
                graph.add_root(loader_info_node);
            }
            for callback in context.post_frame_callbacks.iter() {
                let handle = match callback.kind {
                    PostFrameCallbackKind::LoaderMovieComplete { handle, .. }
                    | PostFrameCallbackKind::LoaderImageCompletionDelay { handle, .. }
                    | PostFrameCallbackKind::LoaderImageComplete { handle, .. } => handle,
                };
                if !loader_handles.contains(&handle) {
                    return Err(
                        crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode.into(),
                    );
                }
            }
            avm1_runtime.refresh_native_callable_aliases(&graph)?;
            graph.set_avm1_runtime(avm1_runtime);
            let mut source_ids = std::collections::HashMap::new();
            let mut avm1_sound_sources = Vec::<crate::player_state::Avm1SoundSourceSnapshot>::new();
            for (node_id, sound_handle) in graph.avm1_sound_sources() {
                if let Some(source_id) = source_ids.get(sound_handle).copied() {
                    let source = avm1_sound_sources
                        .get_mut(source_id as usize - 1)
                        .ok_or(crate::player_state::PlayerStateGraphError::UnknownNode)?;
                    source.wrapper_nodes.push(*node_id);
                    continue;
                }
                let source_id = u32::try_from(source_ids.len() + 1).map_err(|_| {
                    crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode
                })?;
                let asset = context
                    .audio
                    .snapshot_sound_asset(*sound_handle)
                    .ok_or(crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode)?;
                source_ids.insert(*sound_handle, source_id);
                avm1_sound_sources.push(crate::player_state::Avm1SoundSourceSnapshot {
                    source_id,
                    asset: crate::player_state::SoundAssetSnapshot {
                        compression: asset.format.compression as u8,
                        sample_rate: asset.format.sample_rate,
                        is_stereo: asset.format.is_stereo,
                        is_16_bit: asset.format.is_16_bit,
                        data: asset.data,
                        num_sample_frames: asset.num_sample_frames,
                        skip_sample_frames: asset.skip_sample_frames,
                    },
                    wrapper_nodes: vec![*node_id],
                });
            }
            let global_transform = context.audio_manager.global_sound_transform();
            graph.set_audio_manager(AudioManagerSnapshot {
                global_transform: SoundTransformSnapshot {
                    volume: global_transform.volume,
                    left_to_left: global_transform.left_to_left,
                    left_to_right: global_transform.left_to_right,
                    right_to_left: global_transform.right_to_left,
                    right_to_right: global_transform.right_to_right,
                },
                stream_buffer_time: context.audio_manager.stream_buffer_time(),
                active_sounds,
                avm1_sound_sources,
                timeline_streams,
            });
            let drag_object_data = context.drag_object.as_ref().map(|drag_object| {
                (
                    drag_object.display_object,
                    drag_object.last_mouse_position,
                    drag_object.lock_center,
                    drag_object.constraint,
                )
            });
            let drag_object = drag_object_data
                .map(
                    |(display_object, last_mouse_position, lock_center, constraint)| {
                        crate::player_state::DragObjectSnapshot::capture(
                            display_object,
                            last_mouse_position,
                            lock_center,
                            constraint,
                            context,
                            &mut graph,
                        )
                    },
                )
                .transpose()?;
            if drag_object.as_ref().is_some_and(|drag| !drag.is_valid()) {
                return Err(
                    crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode.into(),
                );
            }
            let mouse_custom_cursors = context
                .mouse_data
                .custom_cursors
                .iter()
                .map(|cursor| crate::player_state::SnapshotString::from_wstr(cursor.as_wstr()))
                .collect::<Vec<_>>();
            let (
                mouse_current_custom_cursor,
                mouse_hovered,
                mouse_pressed,
                mouse_right_pressed,
                mouse_middle_pressed,
                mouse_forced_cursor,
                mouse_updating_drop_target,
            ) = (
                context
                    .mouse_data
                    .current_custom_cursor
                    .map(|cursor| crate::player_state::SnapshotString::from_wstr(cursor.as_wstr())),
                context.mouse_data.hovered,
                context.mouse_data.pressed,
                context.mouse_data.right_pressed,
                context.mouse_data.middle_pressed,
                context.mouse_data.forced_cursor,
                context.mouse_data.updating_drop_target,
            );
            let mouse_data = crate::player_state::MouseDataSnapshot::capture(
                mouse_custom_cursors,
                mouse_current_custom_cursor,
                mouse_hovered,
                mouse_pressed,
                mouse_right_pressed,
                mouse_middle_pressed,
                mouse_forced_cursor,
                mouse_updating_drop_target,
                context,
                &mut graph,
            )?;
            if !mouse_data.is_valid() {
                return Err(
                    crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode.into(),
                );
            }
            let mut archive = graph.finish()?;
            archive.local_connection_roots = local_connection_roots;
            archive.avm2_local_connection_roots = avm2_local_connection_roots;
            archive.local_connection_messages = local_connection_message_records;
            archive.active_net_stream_roots = active_net_stream_roots;
            archive.avm1_shared_objects = avm1_shared_objects;
            archive.avm2_shared_objects = avm2_shared_object_records;
            archive.avm2_orphan_roots = avm2_orphan_roots;
            archive.current_context_menu = current_context_menu;
            archive.timers = Some(timers);
            archive.input = Some(input_snapshot);
            archive.mouse_data = Some(mouse_data);
            archive.drag_object = drag_object;
            context.load_manager.append_snapshot_records(
                context.avm2,
                context.gc_context,
                &loader_handles,
                &mut archive,
            )?;
            for callback in context.post_frame_callbacks.iter() {
                let display_path = crate::loader::snapshot_display_object_path(callback.data);
                archive
                    .add_loader_callback(callback.kind.archive_record(None, Some(display_path)))?;
            }
            archive.avm2_domains = context.avm2.snapshot_domain_registry(context.gc_context);
            archive.avm2_translation_units = context
                .avm2
                .snapshot_translation_unit_registry(context.gc_context);
            archive.validate()?;
            Ok(archive)
        })
    }

    /// Explain why Desktop must disable state saving for the current runtime.
    /// Completed one-off URL requests do not leave this runtime-state gate set.
    pub fn save_state_block_reason(&mut self) -> Option<&'static str> {
        self.mutate_with_update_context(|context| {
            if context
                .local_connections
                .avm2_registration_states()
                .is_none()
                || context.net_connections.has_runtime_state()
                || context.sockets.has_runtime_state()
                || context.stream_manager.archive_roots().is_none()
                || context.external_interface.has_runtime_state()
                || context
                    .stage
                    .stage3ds()
                    .iter()
                    .any(|stage3d| stage3d.has_context3d_state())
            {
                Some("Save states are unavailable while this SWF has active connection, graphics, stream, or host state.")
            } else {
                None
            }
        })
    }

    /// Capture a rooted AVM2 object graph plus every loaded Script global object.
    /// Script initializers are inspected but never run by snapshotting.
    #[allow(dead_code)] // Kept as an internal seam until per-domain roots call it.
    pub(crate) fn snapshot_avm2_object_archive(
        &mut self,
        root_object: &Avm2ObjectHandle,
        swf_sha256: &str,
    ) -> Result<PlayerStateArchive, PlayerStateOperationError> {
        let header = self.snapshot_state_header()?;
        self.mutate_with_update_context(|context| {
            let mut graph = PlayerStateGraphBuilder::new(swf_sha256, header.clone());
            let object = root_object.fetch(context);
            let root_id = snapshot_object_root(object, context, &mut graph)?;
            graph.add_root(root_id);
            for global_id in crate::avm2::player_state::snapshot_loaded_script_globals(
                context, &mut graph, &header,
            )? {
                graph.add_root(global_id);
            }
            let mut archive = graph.finish()?;
            archive.avm2_domains = context.avm2.snapshot_domain_registry(context.gc_context);
            archive.avm2_translation_units = context
                .avm2
                .snapshot_translation_unit_registry(context.gc_context);
            Ok(archive)
        })
    }

    /// Restore an AVM2 object graph and its Script globals in a cold Player.
    /// The first root is returned as a rooted handle; Script-global roots are
    /// reattached by stable TranslationUnit/script indexes.
    #[allow(dead_code)] // Kept as an internal seam until per-domain roots call it.
    pub(crate) fn restore_avm2_object_archive(
        &mut self,
        archive: &PlayerStateArchive,
        swf_sha256: &str,
    ) -> Result<Avm2ObjectHandle, PlayerStateOperationError> {
        if self.frame_phase != FramePhase::Idle {
            return Err(PlayerStateHeaderError::NotAtFrameBoundary.into());
        }
        if self.is_playing() {
            return Err(PlayerStateHeaderError::NotPaused.into());
        }
        archive.validate_swf(swf_sha256)?;
        if !archive.movie_loaders.is_empty()
            || !archive.loader_infos.is_empty()
            || !archive.loader_callbacks.is_empty()
        {
            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
        }
        if archive.avm1_runtime.is_some()
            || archive.root_nodes.is_empty()
            || archive.avm2_domains.is_empty()
            || archive.avm2_translation_units.is_empty()
        {
            return Err(crate::player_state::PlayerStateRestoreError::InvalidNodeData.into());
        }
        self.validate_state_header_for_restore(&archive.header)?;
        self.preflight_runtime_unit_dependencies(archive)?;
        self.preflight_target_display_characters(archive)?;

        let previous_player_version = self.player_version;
        if let Some(version) = archive.header.player_version {
            self.set_player_version(version.into());
        }
        let restored_result =
            self.mutate_with_update_context_and_shells(|context, restore_shells| {
                restore_shells.clear();
                let result = (|| {
                    if context.avm2.snapshot_domain_registry(context.gc_context)
                        != archive.avm2_domains
                        || !Self::translation_unit_registries_match(
                            &archive.avm2_translation_units,
                            &context
                                .avm2
                                .snapshot_translation_unit_registry(context.gc_context),
                        )
                        || archive.avm2_translation_units.iter().any(|unit| {
                            unit.live
                                && context
                                    .avm2
                                    .translation_unit_by_id(context.gc_context, unit.id)
                                    .is_none()
                        })
                    {
                        return Err(
                            crate::player_state::PlayerStateRestoreError::InvalidNodeData.into(),
                        );
                    }
                    let codecs =
                        crate::avm2::player_state::player_state_node_codecs(context, archive)?;
                    let codec_refs = codecs
                        .iter()
                        .map(|codec| codec.as_ref())
                        .collect::<Vec<_>>();
                    let graph = restore_player_state_graph(
                        archive,
                        context.gc_context,
                        restore_shells,
                        &codec_refs,
                    )?;
                    let root = restore_object_root(&graph, archive.root_nodes[0])?;
                    Ok::<_, PlayerStateOperationError>(Avm2ObjectHandle::stash_in_root_set(
                        context.gc_context,
                        &context.dynamic_root,
                        root,
                    ))
                })();
                restore_shells.clear();
                result
            });
        if restored_result.is_err() {
            self.set_player_version(previous_player_version);
        }
        let restored = restored_result?;
        self.restore_state_header(&archive.header)?;
        Ok(restored)
    }

    /// Restore a supported AVM1/runtime archive into this Player.
    pub fn restore_avm1_runtime_archive(
        &mut self,
        archive: &PlayerStateArchive,
        swf_sha256: &str,
    ) -> Result<(), PlayerStateOperationError> {
        if self.frame_phase != FramePhase::Idle {
            return Err(PlayerStateHeaderError::NotAtFrameBoundary.into());
        }
        if self.is_playing() {
            return Err(PlayerStateHeaderError::NotPaused.into());
        }
        archive.validate_swf(swf_sha256)?;
        if !archive.movie_loaders.is_empty()
            || !archive.loader_infos.is_empty()
            || !archive.loader_callbacks.is_empty()
        {
            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
        }
        if archive.avm1_runtime.is_none() {
            return Err(crate::player_state::PlayerStateRestoreError::InvalidNodeData.into());
        }
        self.validate_state_header_for_restore(&archive.header)?;
        let avm1_dependencies_resolve = self.mutate_with_update_context(|context| {
            archive.avm1_runtime.as_ref().is_some_and(|runtime| {
                runtime.preflight_external_callable_paths(context)
                    && runtime.preflight_display_tree_root(context)
            })
        });
        if !avm1_dependencies_resolve {
            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
        }
        self.preflight_target_display_characters(archive)?;
        let previous_player_version = self.player_version;
        if let Some(version) = archive.header.player_version {
            self.set_player_version(version.into());
        }
        let restore_result =
            self.mutate_with_update_context_and_shells(|context, restore_shells| {
                restore_shells.clear();
                let result = (|| {
                    let codecs = crate::avm1::player_state_node_codecs();
                    let codec_refs = codecs
                        .iter()
                        .map(|codec| codec.as_ref())
                        .collect::<Vec<_>>();
                    let graph = restore_player_state_graph(
                        archive,
                        context.gc_context,
                        restore_shells,
                        &codec_refs,
                    )?;
                    archive
                        .avm1_runtime
                        .as_ref()
                        .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?
                        .restore_into(context, &graph)?;
                    Ok::<_, PlayerStateOperationError>(())
                })();
                restore_shells.clear();
                result
            });
        if restore_result.is_err() {
            self.set_player_version(previous_player_version);
        }
        restore_result?;
        self.restore_state_header(&archive.header)?;
        Ok(())
    }

    /// Check known target-library display characters before restore mutates Player state.
    fn preflight_target_display_characters(
        &mut self,
        archive: &PlayerStateArchive,
    ) -> Result<(), PlayerStateOperationError> {
        Self::preflight_display_child_node_types(archive)?;
        self.mutate_with_update_context(|context| -> Result<(), PlayerStateOperationError> {
            let mut target_movies = HashMap::new();
            let mut archived_movie_characters = HashMap::new();
            for node in &archive.nodes {
                match node.type_tag.as_str() {
                    "ruffle.avm2.loader_stage_object.v1" => {
                        crate::avm2::player_state::validate_loader_content_root_payload(
                            &node.payload,
                        )?;
                    }
                    "ruffle.avm2.movie_clip_stage_object.v1" => {
                        let children = node.payload["children"].as_array();
                        if archive.version >= 14 && children.is_none() {
                            return Err(PlayerStateRestoreError::InvalidNodeData.into());
                        }
                        if let Some(children) = children {
                            crate::avm2::player_state::validate_display_child_records(children)?;
                        }
                    }
                    _ => {}
                }
            }
            if let Some(runtime) = &archive.avm1_runtime {
                let node_types = archive
                    .nodes
                    .iter()
                    .map(|node| (node.id, node.type_tag.as_str()))
                    .collect::<HashMap<_, _>>();
                let loader_paths = archive
                    .nodes
                    .iter()
                    .filter(|node| node.type_tag == "ruffle.avm2.loader_stage_object.v1")
                    .filter_map(|node| {
                        crate::player_state::DisplayObjectPathSnapshot::from_json_value(
                            &node.payload["display_path"],
                        )
                    })
                    .collect::<Vec<_>>();
                let nodes_by_id = archive
                    .nodes
                    .iter()
                    .map(|node| (node.id, node))
                    .collect::<HashMap<_, _>>();
                let mut reachable_nodes = FnvHashSet::default();
                let mut pending_nodes = archive.root_nodes.clone();
                while let Some(node_id) = pending_nodes.pop() {
                    if !reachable_nodes.insert(node_id) {
                        continue;
                    }
                    if let Some(node) = nodes_by_id.get(&node_id) {
                        pending_nodes.extend(node.strong_refs.iter().copied());
                    }
                }
                let mut archived_loader_movie_ids = FnvHashSet::default();
                let mut archived_detached_loader_movies = Vec::new();
                for node in archive.nodes.iter().filter(|node| {
                    node.type_tag == "ruffle.avm2.loader_stage_object.v1"
                        && node.payload["has_load_bytes_content"].as_bool() == Some(true)
                        && reachable_nodes.contains(&node.id)
                }) {
                    let movie_id = node.payload["movie_data"]
                        .as_u64()
                        .and_then(|id| usize::try_from(id).ok())
                        .filter(|id| *id < archive.swf_movies.len())
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                    archived_loader_movie_ids.insert(movie_id);
                    if node.payload["content_root_state"]["kind"] == "movie_clip"
                        && let Some(path) =
                            crate::player_state::DisplayObjectPathSnapshot::from_json_value(
                                &node.payload["display_path"],
                            )
                    {
                        if path.anchor == crate::player_state::DisplayObjectPathAnchor::DetachedRoot
                        {
                            archived_detached_loader_movies.push((path, movie_id));
                        }
                    }
                }
                for movie_id in archived_loader_movie_ids.iter().copied() {
                    if let std::collections::hash_map::Entry::Vacant(entry) =
                        archived_movie_characters.entry(movie_id)
                    {
                        let snapshot = archive
                            .swf_movies
                            .get(movie_id)
                            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                        entry.insert(Self::archived_swf_character_definitions(snapshot)?);
                    }
                }
                let archived_movie_for_root = |character_id: u16| {
                    let mut candidates = archived_loader_movie_ids.iter().copied().filter(|id| {
                        archived_movie_characters
                            .get(id)
                            .is_some_and(|definitions| {
                                definitions.contains(&(character_id, "movie_clip"))
                            })
                    });
                    let candidate = candidates.next()?;
                    candidates.next().is_none().then_some(candidate)
                };
                if !runtime.preflight_display_tree_container_paths(
                    DisplayObject::Stage(context.stage),
                    &node_types,
                    &loader_paths,
                ) {
                    return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                }
                if !runtime.preflight_zero_id_display_movie_clips(
                    DisplayObject::Stage(context.stage),
                    &archive.nodes,
                    &loader_paths,
                ) {
                    return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                }
                let target_root_movie = context.stage.movie();
                if !runtime.preflight_detached_display_roots(&node_types, |character_id, kind| {
                    context
                        .library
                        .library_for_movie(target_root_movie)
                        .and_then(|library| library.character_by_id(character_id))
                        .is_some_and(|character| match kind {
                            "movie_clip" => {
                                matches!(character, crate::character::Character::MovieClip(_))
                            }
                            "button" => {
                                matches!(character, crate::character::Character::Avm1Button(_))
                            }
                            "edit_text" => {
                                matches!(character, crate::character::Character::EditText(_))
                            }
                            "any" => true,
                            _ => false,
                        })
                }) {
                    return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                }
                if !runtime.preflight_detached_clip_exec_roots(
                    DisplayObject::Stage(context.stage),
                    context.avm1.clip_exec_list_head(),
                    |character_id| {
                        context
                            .library
                            .library_for_movie(target_root_movie)
                            .and_then(|library| library.character_by_id(character_id))
                            .is_some_and(|character| {
                                matches!(character, crate::character::Character::MovieClip(_))
                            })
                            || archived_movie_for_root(character_id).is_some()
                    },
                ) {
                    return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                }
                if !runtime.preflight_detached_clip_exec_character_templates(
                    DisplayObject::Stage(context.stage),
                    context.avm1.clip_exec_list_head(),
                    &node_types,
                    &archived_detached_loader_movies,
                    |character_id| {
                        let target_has_character = context
                            .library
                            .library_for_movie(target_root_movie)
                            .and_then(|library| library.character_by_id(character_id))
                            .is_some_and(|character| {
                                matches!(character, crate::character::Character::MovieClip(_))
                            });
                        (!target_has_character)
                            .then(|| archived_movie_for_root(character_id))
                            .flatten()
                    },
                    |owner, character_id, kind| match owner {
                        crate::avm1::DetachedCharacterMovie::Target(movie) => context
                            .library
                            .library_for_movie(movie)
                            .and_then(|library| library.character_by_id(character_id))
                            .is_some_and(|character| match kind {
                                "movie_clip" => {
                                    matches!(character, crate::character::Character::MovieClip(_))
                                }
                                "button" => {
                                    matches!(character, crate::character::Character::Avm1Button(_))
                                }
                                "edit_text" => {
                                    matches!(character, crate::character::Character::EditText(_))
                                }
                                "any" => true,
                                _ => false,
                            }),
                        crate::avm1::DetachedCharacterMovie::ArchivedLoadBytes(movie_id) => {
                            archived_movie_characters
                                .get(&movie_id)
                                .is_some_and(|definitions| match kind {
                                    "movie_clip" => {
                                        definitions.contains(&(character_id, "movie_clip"))
                                    }
                                    "button" => {
                                        definitions.contains(&(character_id, "button"))
                                            || definitions
                                                .contains(&(character_id, "simple_button"))
                                    }
                                    "edit_text" => {
                                        definitions.contains(&(character_id, "edit_text"))
                                    }
                                    "any" => definitions.iter().any(|(id, _)| *id == character_id),
                                    _ => false,
                                })
                        }
                    },
                ) {
                    return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                }
                let character_requirements = runtime
                    .display_tree_character_requirements(&node_types)
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                for requirement in character_requirements {
                    let target_has_character = runtime
                        .target_movie_for_display_requirement(
                            DisplayObject::Stage(context.stage),
                            &requirement,
                        )
                        .and_then(|movie| context.library.library_for_movie(movie))
                        .and_then(|library| library.character_by_id(requirement.character_id))
                        .is_some_and(|character| match requirement.kind {
                            "movie_clip" => {
                                matches!(character, crate::character::Character::MovieClip(_))
                            }
                            "button" => {
                                matches!(character, crate::character::Character::Avm1Button(_))
                            }
                            "edit_text" => {
                                matches!(character, crate::character::Character::EditText(_))
                            }
                            _ => false,
                        });
                    if target_has_character {
                        continue;
                    }
                    let movie_id = runtime
                        .archived_movie_data_for_display_requirement(&requirement, &archive.nodes)
                        .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
                    let snapshot = archive
                        .swf_movies
                        .get(movie_id)
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                    if let std::collections::hash_map::Entry::Vacant(entry) =
                        archived_movie_characters.entry(movie_id)
                    {
                        entry.insert(Self::archived_swf_character_definitions(snapshot)?);
                    }
                    if !archived_movie_characters
                        .get(&movie_id)
                        .is_some_and(|definitions| {
                            definitions.contains(&(requirement.character_id, requirement.kind))
                                || (requirement.kind == "button"
                                    && definitions
                                        .contains(&(requirement.character_id, "simple_button")))
                        })
                    {
                        return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                    }
                }
            }
            for node in &archive.nodes {
                let expected_character_kind = match node.type_tag.as_str() {
                    "ruffle.avm2.movie_clip_stage_object.v1" => "movie_clip",
                    "ruffle.avm2.character_stage_object.v1" => {
                        match node.payload["display_kind"].as_str() {
                            Some("graphic") => "graphic",
                            Some("morph_shape") => "morph_shape",
                            Some("text") => "text",
                            Some("edit_text") => "edit_text",
                            Some("bitmap") => "bitmap",
                            // Video is an unconnected runtime display object, not a SWF character.
                            Some("video") => continue,
                            _ => continue,
                        }
                    }
                    "ruffle.avm2.simple_button_stage_object.v1" => "simple_button",
                    _ => continue,
                };
                let character_id = node.payload["character_id"]
                    .as_u64()
                    .and_then(|id| u16::try_from(id).ok())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                if character_id == 0 {
                    // Runtime-created MovieClips have no SWF character template.
                    if expected_character_kind == "movie_clip" {
                        continue;
                    }
                    return Err(PlayerStateRestoreError::InvalidNodeData.into());
                }
                let movie_id = node.payload["movie_data"]
                    .as_u64()
                    .and_then(|id| usize::try_from(id).ok())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let snapshot = archive
                    .swf_movies
                    .get(movie_id)
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let target_movie = *target_movies.entry(movie_id).or_insert_with(|| {
                    context.library.known_movies().find(|movie| {
                        movie
                            .snapshot()
                            .is_ok_and(|target_snapshot| target_snapshot == *snapshot)
                    })
                });
                let Some(target_movie) = target_movie else {
                    let definitions =
                        if let Some(definitions) = archived_movie_characters.get(&movie_id) {
                            definitions
                        } else {
                            let definitions = Self::archived_swf_character_definitions(snapshot)?;
                            archived_movie_characters.insert(movie_id, definitions);
                            archived_movie_characters.get(&movie_id).unwrap()
                        };
                    if !definitions.contains(&(character_id, expected_character_kind)) {
                        return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                    }
                    continue;
                };
                let matches_target_character = context
                    .library
                    .library_for_movie(target_movie)
                    .and_then(|library| library.character_by_id(character_id))
                    .is_some_and(|character| match expected_character_kind {
                        "movie_clip" => {
                            matches!(character, crate::character::Character::MovieClip(_))
                        }
                        "graphic" => {
                            matches!(character, crate::character::Character::Graphic(_))
                        }
                        "morph_shape" => {
                            matches!(character, crate::character::Character::MorphShape(_))
                        }
                        "text" => matches!(character, crate::character::Character::Text(_)),
                        "edit_text" => {
                            matches!(character, crate::character::Character::EditText(_))
                        }
                        "bitmap" => {
                            matches!(character, crate::character::Character::Bitmap(_))
                        }
                        "simple_button" => {
                            matches!(character, crate::character::Character::Avm2Button(_))
                        }
                        _ => false,
                    });
                if !matches_target_character {
                    return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                }
            }
            Ok(())
        })?;
        Ok(())
    }

    /// Reject child records whose declared display kind disagrees with the
    /// referenced graph node before StageObject restoration allocates shells.
    fn preflight_display_child_node_types(
        archive: &PlayerStateArchive,
    ) -> Result<(), PlayerStateRestoreError> {
        let nodes = archive
            .nodes
            .iter()
            .map(|node| (node.id, node))
            .collect::<HashMap<_, _>>();
        let validate_children = |children: &[serde_json::Value]| {
            for child in children {
                let child_id = child["node_id"]
                    .as_u64()
                    .and_then(|id| u32::try_from(id).ok())
                    .and_then(NodeId::from_u32)
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let child_node = nodes
                    .get(&child_id)
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let display_kind = child["display_kind"].as_str().unwrap_or("loader_display");
                let matches_kind = match display_kind {
                    "loader_display" => child_node.type_tag == "ruffle.avm2.loader_stage_object.v1",
                    "movie_clip" => child_node.type_tag == "ruffle.avm2.movie_clip_stage_object.v1",
                    "simple_button" => {
                        child_node.type_tag == "ruffle.avm2.simple_button_stage_object.v1"
                    }
                    "bitmap" | "graphic" | "morph_shape" | "text" | "edit_text" | "video" => {
                        child_node.type_tag == "ruffle.avm2.character_stage_object.v1"
                            && child_node.payload["display_kind"] == display_kind
                    }
                    _ => false,
                };
                if !matches_kind {
                    return Err(PlayerStateRestoreError::InvalidNodeData);
                }
            }
            Ok(())
        };

        for node in &archive.nodes {
            match node.type_tag.as_str() {
                "ruffle.avm2.movie_clip_stage_object.v1" => {
                    if let Some(children) = node.payload["children"].as_array() {
                        validate_children(children)?;
                    }
                }
                "ruffle.avm2.loader_stage_object.v1" => {
                    if let Some(children) =
                        node.payload["content_root_state"]["children"].as_array()
                    {
                        validate_children(children)?;
                    }
                }
                "ruffle.avm2.simple_button_stage_object.v1" => {
                    for state in ["up", "over", "down", "hit_test"] {
                        if node.payload["states"][state].is_object() {
                            validate_children(std::slice::from_ref(
                                &node.payload["states"][state],
                            ))?;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Check archived ABC unit references before bootstrap mutates registries.
    fn preflight_runtime_unit_dependencies(
        &mut self,
        archive: &PlayerStateArchive,
    ) -> Result<(), PlayerStateOperationError> {
        let avm1_dependencies_resolve = self.mutate_with_update_context(|context| {
            archive.avm1_runtime.as_ref().is_none_or(|runtime| {
                runtime.preflight_external_callable_paths(context)
                    && runtime.preflight_display_tree_root(context)
            })
        });
        if !avm1_dependencies_resolve {
            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
        }
        if !archive.avm2_domains.is_empty() {
            let target_domains = self.mutate_with_update_context(|context| {
                context.avm2.snapshot_domain_registry(context.gc_context)
            });
            if target_domains.len() > archive.avm2_domains.len()
                || target_domains
                    .iter()
                    .zip(&archive.avm2_domains)
                    .any(|(target, archived)| target != archived)
            {
                return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
            }
        }

        let mut unit_references = FnvHashSet::default();
        for node in &archive.nodes {
            let mut values = vec![(&node.payload, None)];
            while let Some((value, parent_field)) = values.pop() {
                match value {
                    serde_json::Value::Object(fields) => {
                        let is_class_descriptor =
                            fields.get("kind").and_then(serde_json::Value::as_str) == Some("abc")
                                || matches!(parent_field, Some("class" | "bound_superclass"));
                        if is_class_descriptor
                            && (fields.contains_key("unit_id")
                                || fields.contains_key("class_index"))
                        {
                            let (Some(unit_id), Some(class_index)) = (
                                fields
                                    .get("unit_id")
                                    .and_then(serde_json::Value::as_u64)
                                    .and_then(|id| u32::try_from(id).ok()),
                                fields
                                    .get("class_index")
                                    .and_then(serde_json::Value::as_u64)
                                    .and_then(|index| u32::try_from(index).ok()),
                            ) else {
                                return Err(PlayerStateRestoreError::InvalidNodeData.into());
                            };
                            unit_references
                                .insert((unit_id, Avm2UnitIndexReference::Class(class_index)));
                        }
                        if parent_field == Some("method") && fields.contains_key("method_index") {
                            let (Some(unit_id), Some(method_index), Some(_is_function)) = (
                                fields
                                    .get("unit_id")
                                    .and_then(serde_json::Value::as_u64)
                                    .and_then(|id| u32::try_from(id).ok()),
                                fields
                                    .get("method_index")
                                    .and_then(serde_json::Value::as_u64)
                                    .and_then(|index| u32::try_from(index).ok()),
                                fields
                                    .get("is_function")
                                    .and_then(serde_json::Value::as_bool),
                            ) else {
                                return Err(PlayerStateRestoreError::InvalidNodeData.into());
                            };
                            unit_references
                                .insert((unit_id, Avm2UnitIndexReference::Method(method_index)));
                        }
                        if fields.get("kind").and_then(serde_json::Value::as_str)
                            == Some("script_global")
                        {
                            let (Some(unit_id), Some(script_index)) = (
                                fields
                                    .get("unit_id")
                                    .and_then(serde_json::Value::as_u64)
                                    .and_then(|id| u32::try_from(id).ok()),
                                fields
                                    .get("script_index")
                                    .and_then(serde_json::Value::as_u64)
                                    .and_then(|index| u32::try_from(index).ok()),
                            ) else {
                                return Err(PlayerStateRestoreError::InvalidNodeData.into());
                            };
                            unit_references
                                .insert((unit_id, Avm2UnitIndexReference::Script(script_index)));
                        }
                        values.extend(
                            fields
                                .iter()
                                .map(|(name, value)| (value, Some(name.as_str()))),
                        );
                    }
                    serde_json::Value::Array(items) => {
                        values.extend(items.iter().map(|value| (value, parent_field)))
                    }
                    _ => {}
                }
            }
        }
        // Every registered unit must have an ABC binding even if no archived
        // graph node currently points into its tables (for example, a Loader
        // movie with no captured Script global or FunctionObject).
        for unit in archive
            .avm2_translation_units
            .iter()
            .filter(|unit| unit.live)
        {
            unit_references.insert((unit.id, Avm2UnitIndexReference::Script(0)));
        }
        if unit_references.is_empty() {
            return Ok(());
        }

        for (unit_id, _) in &unit_references {
            let unit_record = archive
                .avm2_translation_units
                .get(*unit_id as usize)
                .filter(|record| record.id == *unit_id && record.live)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let domain_id = unit_record
                .domain_id
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            if !archive
                .avm2_domains
                .get(domain_id as usize)
                .is_some_and(|domain| domain.id == domain_id && domain.live)
            {
                return Err(PlayerStateRestoreError::InvalidNodeData.into());
            }
        }

        self.mutate_with_update_context(|context| -> Result<(), PlayerStateOperationError> {
            let current_units = context
                .avm2
                .snapshot_translation_unit_registry(context.gc_context);
            let mut bootstrap_units = HashMap::<u32, (u32, usize, usize, usize, String)>::new();
            let mut bootstrap_class_counts = HashMap::<u32, Vec<usize>>::new();
            let mut next_bootstrap_unit_id = u32::try_from(current_units.len())
                .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
            let stage_domain_id = context
                .avm2
                .domain_id(context.gc_context, context.avm2.stage_domain())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            let has_missing_unit_reference = unit_references.iter().any(|(unit_id, _)| {
                context
                    .avm2
                    .translation_unit_by_id(context.gc_context, *unit_id)
                    .is_none()
            });
            let root_has_units = current_units
                .iter()
                .any(|unit| unit.live && unit.domain_id == Some(stage_domain_id));
            if has_missing_unit_reference
                && let Some(root) = context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
            {
                let snapshot = root
                    .movie()
                    .snapshot()
                    .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
                let root_abc_signatures =
                    Self::archived_swf_abc_signatures(&snapshot, root.current_frame())?;
                if root_has_units {
                    let mut registered_root_hashes = current_units
                        .iter()
                        .filter(|unit| unit.live && unit.domain_id == Some(stage_domain_id))
                        .filter_map(|unit| unit.abc_sha256.clone())
                        .collect::<Vec<_>>();
                    let all_root_units_registered =
                        root_abc_signatures.iter().all(|(_, _, _, abc_sha256)| {
                            registered_root_hashes
                                .iter()
                                .position(|registered| registered == abc_sha256)
                                .is_some_and(|position| {
                                    registered_root_hashes.remove(position);
                                    true
                                })
                        });
                    if !all_root_units_registered {
                        return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                    }
                } else {
                    for (class_count, method_count, script_count, abc_sha256) in root_abc_signatures
                    {
                        bootstrap_units.insert(
                            next_bootstrap_unit_id,
                            (
                                stage_domain_id,
                                class_count,
                                method_count,
                                script_count,
                                abc_sha256,
                            ),
                        );
                        bootstrap_class_counts
                            .entry(stage_domain_id)
                            .or_default()
                            .push(class_count);
                        next_bootstrap_unit_id = next_bootstrap_unit_id
                            .checked_add(1)
                            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                    }
                }
            }
            if has_missing_unit_reference {
                for loader in &archive.movie_loaders {
                    if loader.vm_kind != crate::player_state::MovieLoaderVmKind::Avm2 {
                        continue;
                    }
                    let (Some(domain_id), Some(movie_id)) =
                        (loader.movie_domain_id, loader.movie_data)
                    else {
                        continue;
                    };
                    let snapshot = archive
                        .swf_movies
                        .get(movie_id.get() as usize)
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                    for (class_count, method_count, script_count, abc_sha256) in
                        Self::archived_swf_abc_signatures(snapshot, 0)?
                    {
                        bootstrap_units.insert(
                            next_bootstrap_unit_id,
                            (
                                domain_id,
                                class_count,
                                method_count,
                                script_count,
                                abc_sha256,
                            ),
                        );
                        bootstrap_class_counts
                            .entry(domain_id)
                            .or_default()
                            .push(class_count);
                        next_bootstrap_unit_id = next_bootstrap_unit_id
                            .checked_add(1)
                            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                    }
                }
            }

            for (unit_id, reference) in &unit_references {
                let unit_record = &archive.avm2_translation_units[*unit_id as usize];
                let expected_domain = unit_record.domain_id;
                let Some(unit) = context
                    .avm2
                    .translation_unit_by_id(context.gc_context, *unit_id)
                else {
                    // Cold target TUs may be created by root or LoadBytes bootstrap later.
                    if let Some((domain_id, class_count, method_count, script_count, abc_sha256)) =
                        bootstrap_units.get(unit_id)
                    {
                        if Some(*domain_id) != expected_domain
                            || unit_record
                                .class_count
                                .is_some_and(|count| count as usize != *class_count)
                            || unit_record
                                .abc_sha256
                                .as_ref()
                                .is_some_and(|expected| expected != abc_sha256)
                            || !reference.is_valid_counts(
                                *class_count,
                                *method_count,
                                *script_count,
                            )
                        {
                            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                        }
                        continue;
                    }
                    if let (Avm2UnitIndexReference::Class(class_index), Some(domain_id)) =
                        (*reference, expected_domain)
                    {
                        if unit_record.class_count.is_some()
                            || bootstrap_class_counts
                                .get(&domain_id)
                                .and_then(|class_counts| class_counts.iter().max())
                                .is_none_or(|max_class_count| {
                                    class_index as usize >= *max_class_count
                                })
                        {
                            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                        }
                        continue;
                    }
                    return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                };
                if context.avm2.domain_id(context.gc_context, unit.domain()) != expected_domain
                    || unit_record
                        .class_count
                        .is_some_and(|count| count as usize != unit.abc().classes.len())
                    || unit_record.abc_sha256.as_ref().is_some_and(|expected| {
                        crate::player_state::abc_file_sha256(unit.abc().as_ref()).as_ref()
                            != Some(expected)
                    })
                    || !reference.is_valid(&unit.abc())
                {
                    return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                }
            }
            Ok(())
        })?;
        Ok(())
    }

    /// Read ordered ABC table sizes and canonical hashes for cold bootstrap checks.
    fn archived_swf_abc_signatures(
        snapshot: &crate::tag_utils::SwfMovieDataSnapshot,
        frame_number: u16,
    ) -> Result<Vec<(usize, usize, usize, String)>, PlayerStateRestoreError> {
        let swf_buf = swf::read::decompress_swf(snapshot.swf_bytes())
            .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
        let movie =
            swf::read::parse_swf(&swf_buf).map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
        let mut class_counts = Vec::new();
        let mut current_frame = 0u16;
        for tag in movie.tags {
            if let swf::Tag::ShowFrame = tag {
                current_frame = current_frame.saturating_add(1);
                continue;
            }
            if current_frame != frame_number {
                continue;
            }
            let data = match tag {
                swf::Tag::DoAbc(data) => data,
                swf::Tag::DoAbc2(abc_data) => abc_data.data,
                _ => continue,
            };
            let abc = swf::avm2::read::Reader::new(data)
                .read()
                .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
            if !abc.scripts.is_empty() {
                let abc_sha256 = crate::player_state::abc_file_sha256(&abc)
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                class_counts.push((
                    abc.classes.len(),
                    abc.methods.len(),
                    abc.scripts.len(),
                    abc_sha256,
                ));
            }
        }
        Ok(class_counts)
    }

    /// Compare registry IDs/domain ownership; referenced ABC fingerprints are checked separately.
    fn translation_unit_registries_match(
        expected: &[crate::player_state::Avm2TranslationUnitRecord],
        actual: &[crate::player_state::Avm2TranslationUnitRecord],
    ) -> bool {
        expected.len() == actual.len()
            && expected.iter().zip(actual).all(|(expected, actual)| {
                expected.id == actual.id
                    && expected.domain_id == actual.domain_id
                    && expected.live == actual.live
            })
    }

    /// Collect the supported display-character definitions in an archived SWF.
    fn archived_swf_character_definitions(
        snapshot: &crate::tag_utils::SwfMovieDataSnapshot,
    ) -> Result<FnvHashSet<(u16, &'static str)>, PlayerStateRestoreError> {
        let swf_buf = swf::read::decompress_swf(snapshot.swf_bytes())
            .map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
        let movie =
            swf::read::parse_swf(&swf_buf).map_err(|_| PlayerStateRestoreError::InvalidNodeData)?;
        let mut definitions = FnvHashSet::default();
        let mut tag_lists = vec![movie.tags.as_slice()];
        while let Some(tags) = tag_lists.pop() {
            for tag in tags {
                match tag {
                    swf::Tag::DefineSprite(sprite) => {
                        definitions.insert((sprite.id, "movie_clip"));
                        tag_lists.push(&sprite.tags);
                    }
                    swf::Tag::DefineShape(shape) => {
                        definitions.insert((shape.id, "graphic"));
                    }
                    swf::Tag::DefineMorphShape(shape) => {
                        definitions.insert((shape.id, "morph_shape"));
                    }
                    swf::Tag::DefineText(text) | swf::Tag::DefineText2(text) => {
                        definitions.insert((text.id, "text"));
                    }
                    swf::Tag::DefineEditText(text) => {
                        definitions.insert((text.id(), "edit_text"));
                    }
                    swf::Tag::DefineBits { id, .. } | swf::Tag::DefineBitsJpeg2 { id, .. } => {
                        definitions.insert((*id, "bitmap"));
                    }
                    swf::Tag::DefineBitsJpeg3(bitmap) => {
                        definitions.insert((bitmap.id, "bitmap"));
                    }
                    swf::Tag::DefineBitsLossless(bitmap) => {
                        definitions.insert((bitmap.id, "bitmap"));
                    }
                    swf::Tag::DefineButton2(button) => {
                        definitions.insert((button.id, "simple_button"));
                    }
                    swf::Tag::DefineButton(button) => {
                        definitions.insert((button.id, "button"));
                    }
                    _ => {}
                }
            }
        }
        Ok(definitions)
    }

    /// Restore the combined AVM1/AVM2 runtime graph into a cold Player whose
    /// ApplicationDomain and TranslationUnit registries match the archive.
    pub fn restore_runtime_archive(
        &mut self,
        archive: &PlayerStateArchive,
        swf_sha256: &str,
    ) -> Result<(), PlayerStateOperationError> {
        if self.frame_phase != FramePhase::Idle {
            return Err(PlayerStateHeaderError::NotAtFrameBoundary.into());
        }
        if self.is_playing() {
            return Err(PlayerStateHeaderError::NotPaused.into());
        }
        let has_existing_unsupported_runtime = self.mutate_with_update_context(|context| {
            !context.load_manager.loader_handles().is_empty()
                || !context.post_frame_callbacks.is_empty()
                || context.drag_object.is_some()
                || !context.avm1_shared_objects.is_empty()
                || !context.avm2_shared_objects.is_empty()
                || context.orphan_manager.has_orphans()
                || context.audio_manager.has_active_sounds()
                || context.current_context_menu.is_some()
        });
        if has_existing_unsupported_runtime {
            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
        }
        archive.validate_swf(swf_sha256)?;
        let has_net_stream_audio_checkpoint = archive.nodes.iter().any(|node| {
            (node.payload["kind"] == "net_stream"
                && node.payload["stream_state"]["audio_stream"].is_object())
                || (node.payload["native"] == "net_stream"
                    && node.payload["native_value"]["audio_stream"].is_object())
        });
        if has_net_stream_audio_checkpoint
            && !self.mutate_with_update_context(|context| {
                context.audio.supports_substream_checkpoints()
            })
        {
            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
        }
        let net_stream_video_codecs = archive
            .nodes
            .iter()
            .filter_map(|node| {
                let state = if node.payload["kind"] == "net_stream" {
                    &node.payload["stream_state"]
                } else if node.payload["native"] == "net_stream" {
                    &node.payload["native_value"]
                } else {
                    return None;
                };
                state["video_stream"].is_object().then(|| {
                    state["video_stream"]["codec"]
                        .as_u64()
                        .and_then(|codec| u8::try_from(codec).ok())
                })
            })
            .collect::<Vec<_>>();
        if self.mutate_with_update_context(|context| {
            net_stream_video_codecs.iter().any(|codec| {
                codec.is_none_or(|codec| {
                    VideoCodec::from_u8(codec)
                        .is_none_or(|codec| !context.video.supports_stream_checkpoints(codec))
                })
            })
        }) {
            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
        }
        if archive
            .audio_manager
            .as_ref()
            .is_some_and(|audio| !audio.active_sounds.is_empty())
            && !self.mutate_with_update_context(|context| {
                context.audio.supports_event_sound_checkpoints()
            })
        {
            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
        }
        if archive
            .audio_manager
            .as_ref()
            .is_some_and(|audio| !audio.timeline_streams.is_empty())
            && !self.mutate_with_update_context(|context| {
                context.audio.supports_timeline_stream_checkpoints()
            })
        {
            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
        }
        if archive
            .audio_manager
            .as_ref()
            .is_some_and(|audio| !audio.active_sounds.is_empty())
            && self.mutate_with_update_context(|context| {
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .is_some_and(|root| root.iter_render_list().next().is_some())
            })
            && archive.audio_manager.as_ref().is_some_and(|audio| {
                audio.active_sounds.iter().any(|sound| {
                    !self.mutate_with_update_context(|context| sound.can_restore_in(context))
                })
            })
        {
            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
        }
        if archive
            .input
            .as_ref()
            .is_some_and(|input| !input.can_restore_into(&self.input))
        {
            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
        }
        if let Some(mouse_data) = &archive.mouse_data
            && (!mouse_data.is_valid()
                || (self.mutate_with_update_context(|context| {
                    context
                        .stage
                        .root_clip()
                        .and_then(DisplayObject::as_movie_clip)
                        .is_some_and(|root| root.iter_render_list().next().is_some())
                }) && !self
                    .mutate_with_update_context(|context| mouse_data.can_restore_in(context))))
        {
            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
        }
        if let Some(drag_object) = &archive.drag_object
            && (!drag_object.is_valid()
                || (self.mutate_with_update_context(|context| {
                    context
                        .stage
                        .root_clip()
                        .and_then(DisplayObject::as_movie_clip)
                        .is_some_and(|root| root.iter_render_list().next().is_some())
                }) && !self
                    .mutate_with_update_context(|context| drag_object.can_restore_in(context))))
        {
            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
        }
        self.validate_state_header_for_restore(&archive.header)?;
        // Validate scalar Loader node payloads before domain or ABC bootstrap.
        // The graph archive validator checks IDs/edges but does not know each
        // codec's payload schema; letting a malformed LoaderInfo reach the
        // graph pass would otherwise leave newly registered dynamic ABC behind.
        for node in &archive.nodes {
            match node.type_tag.as_str() {
                "ruffle.avm2.loader_info_object.v1" => {
                    let payload = &node.payload;
                    let movie_id = payload["movie_data"]
                        .as_u64()
                        .and_then(|id| usize::try_from(id).ok());
                    if payload["kind"].as_str() != Some("loader_info")
                        || ![
                            "is_stage",
                            "has_display_root",
                            "has_loader",
                            "init_event_fired",
                            "complete_event_fired",
                            "expose_content",
                            "errored",
                        ]
                        .iter()
                        .all(|field| payload[*field].as_bool().is_some())
                        || !matches!(
                            payload["stream_kind"].as_str(),
                            Some("not_yet_loaded" | "swf")
                        )
                        || !matches!(
                            payload["content_type"].as_str(),
                            Some("swf" | "jpeg" | "jpeg_xr" | "png" | "gif" | "unknown")
                        )
                        || movie_id.is_none_or(|movie_id| movie_id >= archive.swf_movies.len())
                        || payload["properties"].as_array().is_none()
                        || serde_json::from_value::<Option<crate::loader::LoaderHandle>>(
                            payload["owner_loader_handle"].clone(),
                        )
                        .is_err()
                    {
                        return Err(PlayerStateRestoreError::InvalidNodeData.into());
                    }
                }
                "ruffle.avm2.movie_clip_stage_object.v1" => {
                    let payload = &node.payload;
                    let movie_id = payload["movie_data"]
                        .as_u64()
                        .and_then(|id| usize::try_from(id).ok());
                    let children = payload["children"].as_array();
                    let character_id = payload["character_id"]
                        .as_u64()
                        .and_then(|id| u16::try_from(id).ok());
                    let class_descriptor_valid = if archive.version < 14 {
                        payload["class"].is_null()
                    } else {
                        match payload["class"]["kind"].as_str() {
                            Some("builtin") => payload["class"]["node_id"].is_null(),
                            Some("abc") => {
                                let class_node = payload["class"]["node_id"]
                                    .as_u64()
                                    .and_then(|id| u32::try_from(id).ok())
                                    .and_then(NodeId::from_u32);
                                payload["class"]["unit_id"]
                                    .as_u64()
                                    .and_then(|id| u32::try_from(id).ok())
                                    .is_some()
                                    && payload["class"]["class_index"]
                                        .as_u64()
                                        .and_then(|id| u32::try_from(id).ok())
                                        .is_some()
                                    && class_node.is_some_and(|class_node| {
                                        node.strong_refs.first() == Some(&class_node)
                                            && archive.nodes.iter().any(|candidate| {
                                                candidate.id == class_node
                                                    && candidate.type_tag
                                                        == "ruffle.avm2.class_object.v1"
                                            })
                                    })
                            }
                            _ => false,
                        }
                    };
                    if payload["kind"].as_str() != Some("movie_clip_stage_object")
                        || !class_descriptor_valid
                        || movie_id.is_none_or(|movie_id| movie_id >= archive.swf_movies.len())
                        || payload["playing"].as_bool().is_none()
                        || payload["properties"].as_array().is_none()
                        || payload["slots"].as_array().is_none()
                        || (archive.version >= 14
                            && (character_id.is_none()
                                || payload["current_frame"]
                                    .as_u64()
                                    .and_then(|frame| u16::try_from(frame).ok())
                                    .is_none()
                                || payload["tag_stream_position"].as_u64().is_none()
                                || children.is_none()))
                        || children.is_some_and(|children| {
                            children
                                .iter()
                                .any(|child| child["display_kind"].as_str().is_none())
                                || crate::avm2::player_state::validate_display_child_records(
                                    children,
                                )
                                .is_err()
                        })
                        || !node.weak_refs.is_empty()
                    {
                        return Err(PlayerStateRestoreError::InvalidNodeData.into());
                    }
                    for child in children.into_iter().flatten() {
                        let child_id = child["node_id"]
                            .as_u64()
                            .and_then(|id| u32::try_from(id).ok())
                            .and_then(NodeId::from_u32)
                            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                        let expected_type = match child["display_kind"]
                            .as_str()
                            .or(Some("loader_display"))
                        {
                            Some("loader_display") => "ruffle.avm2.loader_stage_object.v1",
                            Some("movie_clip") => "ruffle.avm2.movie_clip_stage_object.v1",
                            Some(
                                "graphic" | "morph_shape" | "text" | "edit_text" | "bitmap"
                                | "video",
                            ) => "ruffle.avm2.character_stage_object.v1",
                            Some("simple_button") => "ruffle.avm2.simple_button_stage_object.v1",
                            _ => return Err(PlayerStateRestoreError::InvalidNodeData.into()),
                        };
                        if !archive.nodes.iter().any(|candidate| {
                            candidate.id == child_id && candidate.type_tag == expected_type
                        }) {
                            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                        }
                    }
                }
                "ruffle.avm2.character_stage_object.v1" => {
                    let payload = &node.payload;
                    let movie_id = payload["movie_data"]
                        .as_u64()
                        .and_then(|id| usize::try_from(id).ok());
                    let character_id = payload["character_id"]
                        .as_u64()
                        .and_then(|id| u16::try_from(id).ok());
                    let character_id_valid = match payload["display_kind"].as_str() {
                        Some("video") => character_id == Some(0),
                        Some("graphic" | "morph_shape" | "text" | "edit_text" | "bitmap") => {
                            character_id.is_some_and(|id| id != 0)
                        }
                        _ => false,
                    };
                    let class_descriptor_valid = match payload["class"]["kind"].as_str() {
                        Some("builtin") => payload["class"]["node_id"].is_null(),
                        Some("abc") => {
                            let class_node = payload["class"]["node_id"]
                                .as_u64()
                                .and_then(|id| u32::try_from(id).ok())
                                .and_then(NodeId::from_u32);
                            payload["class"]["unit_id"]
                                .as_u64()
                                .and_then(|id| u32::try_from(id).ok())
                                .is_some()
                                && payload["class"]["class_index"]
                                    .as_u64()
                                    .and_then(|id| u32::try_from(id).ok())
                                    .is_some()
                                && class_node.is_some_and(|class_node| {
                                    node.strong_refs.first() == Some(&class_node)
                                        && archive.nodes.iter().any(|candidate| {
                                            candidate.id == class_node
                                                && candidate.type_tag
                                                    == "ruffle.avm2.class_object.v1"
                                        })
                                })
                        }
                        _ => false,
                    };
                    let display_state_valid = match payload["display_kind"].as_str() {
                        Some("edit_text") if archive.version >= 16 => {
                            let style_sheet_edge_valid = if archive.version < 20 {
                                true
                            } else {
                                payload["edit_text_state"].get("style_sheet").is_some_and(
                                    |style_sheet| {
                                        if style_sheet.is_null() {
                                            return true;
                                        }
                                        let Some(style_sheet_id) = style_sheet
                                            .as_u64()
                                            .and_then(|id| u32::try_from(id).ok())
                                            .and_then(NodeId::from_u32)
                                        else {
                                            return false;
                                        };
                                        node.strong_refs.contains(&style_sheet_id)
                                            && archive.nodes.iter().any(|candidate| {
                                                candidate.id == style_sheet_id
                                                    && candidate.type_tag
                                                        == "ruffle.avm2.stylesheet_object.v1"
                                            })
                                    },
                                )
                            };
                            crate::avm2::player_state::validate_edit_text_runtime_state(
                                &payload["edit_text_state"],
                            ) && payload["bitmap_state"].is_null()
                                && payload["video_state"].is_null()
                                && style_sheet_edge_valid
                                && (archive.version < 19
                                    || payload["edit_text_state"].get("variable").is_some())
                                && (archive.version < 17
                                    || payload["edit_text_state"]["span_formats"].is_array())
                        }
                        Some("bitmap") if archive.version >= 18 => {
                            crate::avm2::player_state::validate_bitmap_runtime_state(
                                &payload["bitmap_state"],
                            ) && payload["edit_text_state"].is_null()
                                && payload["video_state"].is_null()
                        }
                        Some("graphic" | "morph_shape" | "text") => {
                            payload["edit_text_state"].is_null()
                                && payload["bitmap_state"].is_null()
                                && payload["video_state"].is_null()
                        }
                        Some("video") if archive.version >= 27 => {
                            crate::avm2::player_state::validate_video_runtime_state(
                                &payload["video_state"],
                            ) && payload["edit_text_state"].is_null()
                                && payload["bitmap_state"].is_null()
                        }
                        _ => false,
                    };
                    if payload["kind"].as_str() != Some("character_stage_object")
                        || !matches!(
                            payload["display_kind"].as_str(),
                            Some(
                                "graphic"
                                    | "morph_shape"
                                    | "text"
                                    | "edit_text"
                                    | "bitmap"
                                    | "video"
                            )
                        )
                        || movie_id.is_none_or(|id| id >= archive.swf_movies.len())
                        || !character_id_valid
                        || (payload["display_kind"] == "video"
                            && payload["class"]["kind"] != "builtin")
                        || !class_descriptor_valid
                        || !display_state_valid
                        || payload["properties"].as_array().is_none()
                        || payload["slots"].as_array().is_none()
                        || !node.weak_refs.is_empty()
                    {
                        return Err(PlayerStateRestoreError::InvalidNodeData.into());
                    }
                }
                "ruffle.avm2.simple_button_stage_object.v1" => {
                    let payload = &node.payload;
                    let movie_id = payload["movie_data"]
                        .as_u64()
                        .and_then(|id| usize::try_from(id).ok());
                    let class_descriptor_valid = match payload["class"]["kind"].as_str() {
                        Some("builtin") => payload["class"]["node_id"].is_null(),
                        Some("abc") => {
                            let class_node = payload["class"]["node_id"]
                                .as_u64()
                                .and_then(|id| u32::try_from(id).ok())
                                .and_then(NodeId::from_u32);
                            payload["class"]["unit_id"]
                                .as_u64()
                                .and_then(|id| u32::try_from(id).ok())
                                .is_some()
                                && payload["class"]["class_index"]
                                    .as_u64()
                                    .and_then(|id| u32::try_from(id).ok())
                                    .is_some()
                                && class_node.is_some_and(|class_node| {
                                    node.strong_refs.first() == Some(&class_node)
                                        && archive.nodes.iter().any(|candidate| {
                                            candidate.id == class_node
                                                && candidate.type_tag
                                                    == "ruffle.avm2.class_object.v1"
                                        })
                                })
                        }
                        _ => false,
                    };
                    if archive.version < 28
                        || movie_id.is_none_or(|id| id >= archive.swf_movies.len())
                        || !class_descriptor_valid
                        || !crate::avm2::player_state::validate_simple_button_stage_object_edges(
                            payload,
                            &node.strong_refs,
                            &node.weak_refs,
                        )
                    {
                        return Err(PlayerStateRestoreError::InvalidNodeData.into());
                    }
                    for field in ["up", "over", "down", "hit_test"] {
                        let Some(child_id) = payload["states"][field]["node_id"]
                            .as_u64()
                            .and_then(|id| u32::try_from(id).ok())
                            .and_then(NodeId::from_u32)
                        else {
                            continue;
                        };
                        let expected_type = match payload["states"][field]["display_kind"].as_str()
                        {
                            Some("loader_display") => "ruffle.avm2.loader_stage_object.v1",
                            Some("movie_clip") => "ruffle.avm2.movie_clip_stage_object.v1",
                            Some(
                                "bitmap" | "graphic" | "morph_shape" | "text" | "edit_text"
                                | "video",
                            ) => "ruffle.avm2.character_stage_object.v1",
                            Some("simple_button") => "ruffle.avm2.simple_button_stage_object.v1",
                            _ => return Err(PlayerStateRestoreError::InvalidNodeData.into()),
                        };
                        let child_is_stage_object = archive.nodes.iter().any(|candidate| {
                            candidate.id == child_id && candidate.type_tag == expected_type
                        });
                        if !child_is_stage_object {
                            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                        }
                    }
                }
                "ruffle.avm2.stylesheet_object.v1" => {
                    if archive.version < 20
                        || !crate::avm2::player_state::validate_style_sheet_object_edges(
                            &node.payload,
                            &node.strong_refs,
                            &node.weak_refs,
                        )
                    {
                        return Err(PlayerStateRestoreError::InvalidNodeData.into());
                    }
                }
                "ruffle.avm2.text_line_stage_object.v1" => {
                    let movie_id = node.payload["movie_data"]
                        .as_u64()
                        .and_then(|id| usize::try_from(id).ok());
                    let link_matches = |field: &str, expected_type: &str| {
                        node.payload.get(field).is_none_or(|value| {
                            value.is_null()
                                || value.as_u64().is_some_and(|id| {
                                    archive.nodes.iter().any(|candidate| {
                                        candidate.id.get() as u64 == id
                                            && candidate.type_tag == expected_type
                                    })
                                })
                        })
                    };
                    if archive.version < 21
                        || movie_id.is_none_or(|id| id >= archive.swf_movies.len())
                        || !link_matches("text_block", "ruffle.avm2.text_block_object.v1")
                        || !link_matches("previous_line", "ruffle.avm2.text_line_stage_object.v1")
                        || !link_matches("next_line", "ruffle.avm2.text_line_stage_object.v1")
                        || !crate::avm2::player_state::validate_text_line_stage_object_edges(
                            &node.payload,
                            &node.strong_refs,
                            &node.weak_refs,
                        )
                    {
                        return Err(PlayerStateRestoreError::InvalidNodeData.into());
                    }
                }
                "ruffle.avm2.text_block_object.v1" => {
                    let content_id = node.payload["content"]
                        .as_u64()
                        .and_then(|id| u32::try_from(id).ok())
                        .and_then(NodeId::from_u32);
                    let first_line_matches = node.payload.get("first_line").is_none_or(|value| {
                        value.is_null()
                            || value.as_u64().is_some_and(|id| {
                                archive.nodes.iter().any(|candidate| {
                                    candidate.id.get() as u64 == id
                                        && candidate.type_tag
                                            == "ruffle.avm2.text_line_stage_object.v1"
                                })
                            })
                    });
                    let baseline_font_description_matches = node
                        .payload
                        .get("baseline_font_description")
                        .is_none_or(|value| {
                            value.is_null()
                                || value.as_u64().is_some_and(|id| {
                                    archive.nodes.iter().any(|candidate| {
                                        candidate.id.get() as u64 == id
                                            && candidate.type_tag
                                                == "ruffle.avm2.font_description_object.v1"
                                    })
                                })
                        });
                    let tab_stops_matches = node.payload.get("tab_stops").is_none_or(|value| {
                        value.is_null()
                            || value.as_u64().is_some_and(|id| {
                                archive.nodes.iter().any(|candidate| {
                                    candidate.id.get() as u64 == id
                                        && candidate.type_tag == "ruffle.avm2.vector_object.v1"
                                })
                            })
                    });
                    let text_justifier_matches =
                        node.payload.get("text_justifier").is_none_or(|value| {
                            value.is_null()
                                || value.as_u64().is_some_and(|id| {
                                    archive.nodes.iter().any(|candidate| {
                                        candidate.id.get() as u64 == id
                                            && candidate.type_tag
                                                == "ruffle.avm2.text_justifier_object.v1"
                                    })
                                })
                        });
                    if archive.version < 22
                        || (archive.version < 25
                            && (node.payload.get("tab_stops").is_some()
                                || node.payload.get("text_justifier").is_some()))
                        || !crate::avm2::player_state::validate_text_block_object_edges(
                            &node.payload,
                            &node.strong_refs,
                            &node.weak_refs,
                        )
                        || content_id.is_some_and(|content_id| {
                            !archive.nodes.iter().any(|candidate| {
                                candidate.id == content_id
                                    && candidate.type_tag == "ruffle.avm2.content_element_object.v1"
                            })
                        })
                        || !first_line_matches
                        || !baseline_font_description_matches
                        || !tab_stops_matches
                        || !text_justifier_matches
                    {
                        return Err(PlayerStateRestoreError::InvalidNodeData.into());
                    }
                }
                "ruffle.avm2.content_element_object.v1" => {
                    let element_format_matches =
                        node.payload.get("element_format").is_none_or(|value| {
                            value.is_null()
                                || value.as_u64().is_some_and(|id| {
                                    archive.nodes.iter().any(|candidate| {
                                        candidate.id.get() as u64 == id
                                            && candidate.type_tag
                                                == "ruffle.avm2.element_format_object.v1"
                                    })
                                })
                        });
                    let children_match =
                        node.payload["children"].as_array().is_some_and(|children| {
                            children.iter().all(|child| {
                                child.as_u64().is_some_and(|id| {
                                    archive.nodes.iter().any(|candidate| {
                                        candidate.id.get() as u64 == id
                                            && candidate.type_tag
                                                == "ruffle.avm2.content_element_object.v1"
                                    })
                                })
                            })
                        });
                    let graphic_matches = node.payload.get("graphic").is_none_or(|value| {
                        value.is_null()
                            || value.as_u64().is_some_and(|id| {
                                archive.nodes.iter().any(|candidate| {
                                    candidate.id.get() as u64 == id
                                        && matches!(
                                            candidate.type_tag.as_str(),
                                            "ruffle.avm2.loader_stage_object.v1"
                                                | "ruffle.avm2.movie_clip_stage_object.v1"
                                                | "ruffle.avm2.character_stage_object.v1"
                                                | "ruffle.avm2.simple_button_stage_object.v1"
                                                | "ruffle.avm2.text_line_stage_object.v1"
                                        )
                                })
                            })
                    });
                    if archive.version < 22
                        || (archive.version < 26
                            && (node.payload["element_kind"].as_str() == Some("graphic")
                                || node.payload.get("graphic").is_some()
                                || node.payload.get("element_width").is_some()
                                || node.payload.get("element_height").is_some()
                                || node.payload.get("slots").is_some()))
                        || !crate::avm2::player_state::validate_content_element_object_edges(
                            &node.payload,
                            &node.strong_refs,
                            &node.weak_refs,
                        )
                        || !element_format_matches
                        || !children_match
                        || !graphic_matches
                    {
                        return Err(PlayerStateRestoreError::InvalidNodeData.into());
                    }
                }
                "ruffle.avm2.font_description_object.v1" => {
                    if archive.version < 24
                        || !crate::avm2::player_state::validate_font_description_object_edges(
                            &node.payload,
                            &node.strong_refs,
                            &node.weak_refs,
                        )
                    {
                        return Err(PlayerStateRestoreError::InvalidNodeData.into());
                    }
                }
                "ruffle.avm2.element_format_object.v1" => {
                    let font_description_matches =
                        node.payload["font_description"].as_u64().is_some_and(|id| {
                            archive.nodes.iter().any(|candidate| {
                                candidate.id.get() as u64 == id
                                    && candidate.type_tag
                                        == "ruffle.avm2.font_description_object.v1"
                            })
                        });
                    if archive.version < 24
                        || !font_description_matches
                        || !crate::avm2::player_state::validate_element_format_object_edges(
                            &node.payload,
                            &node.strong_refs,
                            &node.weak_refs,
                        )
                    {
                        return Err(PlayerStateRestoreError::InvalidNodeData.into());
                    }
                }
                "ruffle.avm2.tab_stop_object.v1" => {
                    if archive.version < 25
                        || !crate::avm2::player_state::validate_tab_stop_object_edges(
                            &node.payload,
                            &node.strong_refs,
                            &node.weak_refs,
                        )
                    {
                        return Err(PlayerStateRestoreError::InvalidNodeData.into());
                    }
                }
                "ruffle.avm2.text_justifier_object.v1" => {
                    if archive.version < 25
                        || !crate::avm2::player_state::validate_text_justifier_object_edges(
                            &node.payload,
                            &node.strong_refs,
                            &node.weak_refs,
                        )
                    {
                        return Err(PlayerStateRestoreError::InvalidNodeData.into());
                    }
                }
                "ruffle.avm2.loader_stage_object.v1" => {
                    let payload = &node.payload;
                    let loader_info_id = payload["loader_info"]
                        .as_u64()
                        .and_then(|id| u32::try_from(id).ok())
                        .and_then(NodeId::from_u32);
                    let child_node_ids = payload["content_root_state"]["children"]
                        .as_array()
                        .map(|children| {
                            children
                                .iter()
                                .map(|child| {
                                    child["node_id"]
                                        .as_u64()
                                        .and_then(|id| u32::try_from(id).ok())
                                        .and_then(NodeId::from_u32)
                                })
                                .collect::<Option<Vec<_>>>()
                        })
                        .unwrap_or(Some(Vec::new()));
                    let strong_refs_match = loader_info_id
                        .zip(child_node_ids.as_ref())
                        .is_some_and(|(loader_info_id, child_node_ids)| {
                            let mut expected_refs = vec![loader_info_id];
                            expected_refs.extend(child_node_ids.iter().copied());
                            node.strong_refs == expected_refs
                        });
                    let movie_id = payload["movie_data"]
                        .as_u64()
                        .and_then(|id| usize::try_from(id).ok());
                    if payload["kind"].as_str() != Some("loader_stage_object")
                        || !strong_refs_match
                        || loader_info_id.is_none_or(|loader_info_id| {
                            !archive.nodes.iter().any(|candidate| {
                                candidate.id == loader_info_id
                                    && candidate.type_tag == "ruffle.avm2.loader_info_object.v1"
                            })
                        })
                        || movie_id.is_none_or(|movie_id| movie_id >= archive.swf_movies.len())
                        || !node.weak_refs.is_empty()
                        || crate::avm2::player_state::validate_loader_content_root_payload(payload)
                            .is_err()
                        || (!payload["display_path"].is_null()
                            && crate::player_state::DisplayObjectPathSnapshot::from_json_value(
                                &payload["display_path"],
                            )
                            .is_none())
                        || (!payload["has_load_bytes_content"].is_null()
                            && payload["has_load_bytes_content"].as_bool().is_none())
                    {
                        return Err(PlayerStateRestoreError::InvalidNodeData.into());
                    }
                    if payload["has_load_bytes_content"].as_bool() == Some(true) {
                        let children = payload["content_root_state"]["children"]
                            .as_array()
                            .cloned()
                            .unwrap_or_default();
                        for child in children {
                            let child_id = child["node_id"]
                                .as_u64()
                                .and_then(|id| u32::try_from(id).ok())
                                .and_then(NodeId::from_u32)
                                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                            let expected_type =
                                match child["display_kind"].as_str().or(Some("loader_display")) {
                                    Some("loader_display") => "ruffle.avm2.loader_stage_object.v1",
                                    Some("movie_clip") => "ruffle.avm2.movie_clip_stage_object.v1",
                                    Some(
                                        "graphic" | "morph_shape" | "text" | "edit_text" | "bitmap"
                                        | "video",
                                    ) => "ruffle.avm2.character_stage_object.v1",
                                    Some("simple_button") => {
                                        "ruffle.avm2.simple_button_stage_object.v1"
                                    }
                                    _ => {
                                        return Err(PlayerStateRestoreError::InvalidNodeData.into());
                                    }
                                };
                            if !archive.nodes.iter().any(|candidate| {
                                candidate.id == child_id && candidate.type_tag == expected_type
                            }) {
                                return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        let has_loader_state = !archive.movie_loaders.is_empty()
            || !archive.loader_infos.is_empty()
            || !archive.loader_callbacks.is_empty();
        if has_loader_state {
            if archive.movie_loaders.is_empty()
                || archive.loader_infos.len() != archive.movie_loaders.len()
                || archive.loader_callbacks.len()
                    != archive
                        .movie_loaders
                        .iter()
                        .filter(|loader| {
                            loader.status == crate::player_state::MovieLoaderArchiveStatus::Parsing
                        })
                        .count()
                || archive.movie_loaders.iter().any(|loader| {
                    loader.vm_kind != crate::player_state::MovieLoaderVmKind::Avm2
                        || !matches!(
                            loader.status,
                            crate::player_state::MovieLoaderArchiveStatus::Parsing
                                | crate::player_state::MovieLoaderArchiveStatus::Succeeded
                        )
                        || loader.movie_data.is_none()
                        || loader.default_domain_id.is_none()
                        || loader.movie_domain_id.is_none()
                })
            {
                return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
            }
            for loader in &archive.movie_loaders {
                let info = archive
                    .loader_infos
                    .iter()
                    .find(|info| info.handle == loader.handle)
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let callback = archive
                    .loader_callbacks
                    .iter()
                    .find(|callback| callback.handle == loader.handle);
                let valid_stream_and_callback = match loader.status {
                    crate::player_state::MovieLoaderArchiveStatus::Parsing => {
                        info.stream_kind
                            == crate::player_state::LoaderInfoStreamKind::NotYetLoaded
                            && callback.is_some_and(|callback| {
                                callback.kind
                                    == crate::player_state::LoaderCallbackArchiveKind::MovieComplete
                                    && callback.display_path.as_ref().is_some_and(|path| {
                                        path.anchor
                                            == crate::player_state::DisplayObjectPathAnchor::DetachedRoot
                                            && path.segments.len() == 1
                                            && path.segments[0].kind
                                                == crate::player_state::DisplayObjectPathKind::MovieClip
                                            && path.segments[0].depth == 0
                                            && path.segments[0].name.is_none()
                                    })
                            })
                    }
                    crate::player_state::MovieLoaderArchiveStatus::Succeeded => {
                        info.stream_kind == crate::player_state::LoaderInfoStreamKind::Swf
                            && callback.is_none()
                    }
                    _ => false,
                };
                if !valid_stream_and_callback || !info.has_loader || !info.has_display_root {
                    return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                }
                let movie_id = loader
                    .movie_data
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                let movie = archive.restore_swf_movie_data(movie_id)?;
                if !movie.is_movie() {
                    return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                }
                if !movie.is_from_bytes() {
                    return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                }
                let info_node = archive
                    .nodes
                    .iter()
                    .find(|node| {
                        node.type_tag == "ruffle.avm2.loader_info_object.v1"
                            && serde_json::from_value::<Option<crate::loader::LoaderHandle>>(
                                node.payload["owner_loader_handle"].clone(),
                            )
                            .ok()
                            .flatten()
                                == Some(loader.handle)
                    })
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                if let Some(content_state) = archive.nodes.iter().find_map(|node| {
                    (node.type_tag == "ruffle.avm2.loader_stage_object.v1"
                        && node.payload["loader_info"].as_u64()
                            == Some(u64::from(info_node.id.get())))
                    .then_some(&node.payload["content_root_state"])
                    .filter(|state| !state.is_null())
                }) {
                    let tag_stream_position = content_state["tag_stream_position"]
                        .as_u64()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                    let movie_size = archive
                        .swf_movies
                        .get(movie_id.get() as usize)
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                        .swf_bytes()
                        .len();
                    if tag_stream_position > movie_size as u64 {
                        return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                    }
                }
                if loader.status == crate::player_state::MovieLoaderArchiveStatus::Succeeded {
                    let info_id = u64::from(info_node.id.get());
                    let content = archive
                        .nodes
                        .iter()
                        .find(|node| {
                            node.type_tag == "ruffle.avm2.loader_stage_object.v1"
                                && node.payload["loader_info"].as_u64() == Some(info_id)
                        })
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                    if content.payload["has_load_bytes_content"].as_bool() != Some(true) {
                        return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                    }
                }
                if !archive.nodes.iter().any(|node| {
                    node.type_tag == "ruffle.avm2.loader_info_object.v1"
                        && serde_json::from_value::<Option<crate::loader::LoaderHandle>>(
                            node.payload["owner_loader_handle"].clone(),
                        )
                        .ok()
                        .flatten()
                            == Some(loader.handle)
                }) {
                    return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                }
            }
        }
        if archive.avm1_runtime.is_none() {
            return Err(crate::player_state::PlayerStateRestoreError::InvalidNodeData.into());
        }
        self.preflight_runtime_unit_dependencies(archive)?;
        self.preflight_target_display_characters(archive)?;
        let mut archive_for_restore = archive.clone();

        let previous_player_version = self.player_version;
        if let Some(version) = archive.header.player_version {
            self.set_player_version(version.into());
        }
        let restore_result = self.mutate_with_update_context_and_shells(|context, restore_shells| {
            restore_shells.clear();
            let previous_global_sound_transform =
                context.audio_manager.global_sound_transform().clone();
            let previous_stream_buffer_time = context.audio_manager.stream_buffer_time();
            let timer_clock = context.timers.clock_type();
            debug_assert!(context.restore_timers_backup.is_none());
            let previous_timers =
                std::mem::replace(context.timers, crate::timer::Timers::new(timer_clock));
            *context.restore_timers_backup = Some(previous_timers);
            debug_assert!(context.restore_avm2_registry_backup.is_none());
            *context.restore_avm2_registry_backup =
                Some(context.avm2.registry_backup(context.gc_context));
            debug_assert!(context.restore_display_tree_backup.is_none());
            *context.restore_display_tree_backup =
                Some(DisplayTreeRestoreBackup::capture(context.stage));
            debug_assert!(context.restore_runtime_state_backup.is_none());
            *context.restore_runtime_state_backup =
                Some(RuntimeStateRestoreBackup::capture(context));
            *context.local_connections = crate::local_connection::LocalConnections::empty();
            *context.stream_manager = crate::streams::StreamManager::new();
            let result = (|| {
                let _restored_domains = if archive.avm2_domains.is_empty() {
                    Vec::new()
                } else {
                    crate::avm2::Avm2::restore_domain_registry(context, &archive.avm2_domains)
                        .map_err(|_| {
                            crate::player_state::PlayerStateRestoreError::InvalidNodeData
                        })?
                };
                if !Self::translation_unit_registries_match(
                    &archive.avm2_translation_units,
                    &context
                        .avm2
                        .snapshot_translation_unit_registry(context.gc_context),
                ) {
                    let root = context
                        .stage
                        .root_clip()
                        .and_then(DisplayObject::as_movie_clip)
                        .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                    let root_domain = context.avm2.stage_domain();
                    context
                        .library
                        .library_for_movie_mut(root.movie())
                        .set_avm2_domain(root_domain);
                    root.register_eager_abc_for_restore(context, root.current_frame())
                        .map_err(|_| {
                            crate::player_state::PlayerStateRestoreError::InvalidNodeData
                        })?;
                }
                let mut load_bytes_roots = Vec::new();
                for loader in &archive_for_restore.movie_loaders {
                    let movie_id = loader
                        .movie_data
                        .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                    let movie = SwfMovie::new(
                        context.gc(),
                        archive_for_restore.restore_swf_movie_data(movie_id)?,
                    );
                    let default_domain = context
                        .avm2
                        .domain_by_id(
                            context.gc_context,
                            loader.default_domain_id.ok_or(
                                crate::player_state::PlayerStateRestoreError::InvalidNodeData,
                            )?,
                        )
                        .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                    let movie_domain = context
                        .avm2
                        .domain_by_id(
                            context.gc_context,
                            loader.movie_domain_id.ok_or(
                                crate::player_state::PlayerStateRestoreError::InvalidNodeData,
                            )?,
                        )
                        .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                    let mut activation = Avm2Activation::from_nothing(context);
                    let bootstrap_info = crate::avm2::object::LoaderInfoObject::not_yet_loaded(
                        &mut activation,
                        movie,
                        None,
                        None,
                        false,
                    )
                    .map_err(|_| crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                    let root = crate::loader::bootstrap_loader_movie_for_restore(
                        activation.context,
                        movie,
                        movie_domain,
                        bootstrap_info,
                    )
                    .map_err(|_| crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                    let root_handle =
                        crate::display_object::MovieClipHandle::stash(activation.context, root);
                    load_bytes_roots.push((
                        loader.handle,
                        root_handle,
                        movie,
                        default_domain,
                        movie_domain,
                        loader.status,
                    ));
                }
                let registered_units = context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context);
                if archive_for_restore.avm2_translation_units.len() > registered_units.len()
                    || !archive_for_restore
                        .avm2_translation_units
                        .iter()
                        .zip(&registered_units)
                        .all(|(expected, actual)| {
                            Self::translation_unit_registries_match(
                                std::slice::from_ref(expected),
                                std::slice::from_ref(actual),
                            )
                        })
                {
                    return Err(
                        crate::player_state::PlayerStateRestoreError::InvalidNodeData.into(),
                    );
                }
                let loader_domain_ids = archive_for_restore
                    .movie_loaders
                    .iter()
                    .filter_map(|loader| loader.movie_domain_id)
                    .collect::<FnvHashSet<_>>();
                if registered_units[archive_for_restore.avm2_translation_units.len()..]
                    .iter()
                    .any(|unit| {
                        unit.domain_id
                            .is_none_or(|id| !loader_domain_ids.contains(&id))
                    })
                {
                    return Err(
                        crate::player_state::PlayerStateRestoreError::InvalidNodeData.into(),
                    );
                }
                archive_for_restore.avm2_translation_units = registered_units;
                if context.avm2.snapshot_domain_registry(context.gc_context) != archive.avm2_domains
                    || context
                        .avm2
                        .snapshot_translation_unit_registry(context.gc_context)
                        != archive_for_restore.avm2_translation_units
                    || archive_for_restore
                        .avm2_translation_units
                        .iter()
                        .any(|unit| {
                            unit.live
                                && context
                                    .avm2
                                    .translation_unit_by_id(context.gc_context, unit.id)
                                    .is_none()
                        })
                {
                    return Err(
                        crate::player_state::PlayerStateRestoreError::InvalidNodeData.into(),
                    );
                }
                let mut codecs = crate::avm1::player_state_node_codecs();
                let avm2_codecs = crate::avm2::player_state::player_state_node_codecs(
                    context,
                    &archive_for_restore,
                );
                codecs.extend(avm2_codecs?);
                let codec_refs = codecs
                    .iter()
                    .map(|codec| codec.as_ref())
                    .collect::<Vec<_>>();
                let graph = restore_player_state_graph(
                    &archive_for_restore,
                    context.gc_context,
                    restore_shells,
                    &codec_refs,
                )?;
                for node_id in &archive_for_restore.local_connection_roots {
                    let object = crate::avm1::Object::from_snapshot_node(&graph, *node_id)?;
                    let local_connection =
                        crate::avm1::globals::local_connection::LocalConnection::cast(
                            object.into(),
                        )
                        .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                    let name = local_connection
                        .connection_name()
                        .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                    if !context.local_connections.restore_avm1_registration(
                        context.gc_context,
                        name,
                        object,
                    ) {
                        return Err(
                            crate::player_state::PlayerStateRestoreError::InvalidNodeData.into(),
                        );
                    }
                }
                for listener in &archive_for_restore.avm2_local_connection_roots {
                    let object = crate::avm2::player_state::restore_object_root(
                        &graph,
                        listener.node_id,
                    )?;
                    let crate::avm2::Object::LocalConnectionObject(local_connection) = object
                    else {
                        return Err(
                            crate::player_state::PlayerStateRestoreError::InvalidNodeData.into(),
                        );
                    };
                    let domain = context
                        .avm2
                        .domain_by_id(context.gc_context, listener.domain_id)
                        .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                    let name = listener
                        .name
                        .to_wstring()
                        .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                    if !context.local_connections.restore_avm2_registration(
                        context.gc_context,
                        domain,
                        local_connection,
                        name,
                    ) {
                        return Err(
                            crate::player_state::PlayerStateRestoreError::InvalidNodeData.into(),
                        );
                    }
                }
                for message in &archive_for_restore.local_connection_messages {
                    let source = if let Some(domain_id) = message.source_domain_id {
                        let object = crate::avm2::player_state::restore_object_root(
                            &graph,
                            message.source,
                        )?;
                        let crate::avm2::Object::LocalConnectionObject(object) = object else {
                            return Err(crate::player_state::PlayerStateRestoreError::InvalidNodeData.into());
                        };
                        let domain = context
                            .avm2
                            .domain_by_id(context.gc_context, domain_id)
                            .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                        crate::local_connection::LocalConnectionKind::Avm2(domain, object)
                    } else {
                        crate::local_connection::LocalConnectionKind::Avm1(
                            crate::avm1::Object::from_snapshot_node(&graph, message.source)?,
                        )
                    };
                    let kind = match &message.kind {
                        crate::player_state::LocalConnectionMessageArchiveKind::Failure => {
                            crate::local_connection::QueuedMessageKind::Failure
                        }
                        crate::player_state::LocalConnectionMessageArchiveKind::Message {
                            connection_name,
                            method_name,
                            arguments,
                        } => {
                            let connection_name = connection_name
                                .to_wstring()
                                .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                            let method_name = method_name
                                .to_wstring()
                                .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                            let arguments = decode_local_connection_arguments(arguments)?;
                            crate::local_connection::QueuedMessageKind::Message {
                                connection_name,
                                method_name: AvmString::new(context.gc_context, method_name),
                                arguments,
                            }
                        }
                    };
                    context
                        .local_connections
                        .restore_queued_message(source, kind);
                }
                for node_id in &archive_for_restore.active_net_stream_roots {
                    let net_stream = if graph.type_tag(*node_id)
                        == Some(crate::avm2::player_state::NET_STREAM_OBJECT_TYPE_TAG)
                    {
                        let object = crate::avm2::player_state::restore_object_root(&graph, *node_id)?;
                        let crate::avm2::Object::NetStreamObject(object) = object else {
                            return Err(crate::player_state::PlayerStateRestoreError::InvalidNodeData.into());
                        };
                        object.netstream()
                    } else {
                        let object = crate::avm1::Object::from_snapshot_node(&graph, *node_id)?;
                        let crate::avm1::NativeObject::NetStream(net_stream) = object.native() else {
                            return Err(crate::player_state::PlayerStateRestoreError::InvalidNodeData.into());
                        };
                        net_stream
                    };
                    crate::streams::StreamManager::activate(context, net_stream);
                }
                for node in archive_for_restore.nodes.iter().filter(|node| {
                    node.type_tag == "ruffle.avm2.text_line_stage_object.v1"
                        || node.type_tag == "ruffle.avm2.simple_button_stage_object.v1"
                        || (node.type_tag == "ruffle.avm2.character_stage_object.v1"
                            && matches!(
                                node.payload["display_kind"].as_str(),
                                Some("edit_text" | "bitmap" | "video")
                            ))
                }) {
                    let stage_object = crate::avm2::player_state::restore_object_root(
                        &graph,
                        NodeId::from_u32(node.id.get())
                            .ok_or(crate::player_state::PlayerStateRestoreError::MissingNode)?,
                    )?
                    .as_stage_object()
                    .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                    if node.type_tag == "ruffle.avm2.text_line_stage_object.v1" {
                        crate::avm2::player_state::restore_text_line_stage_object_runtime_state(
                            context,
                            stage_object,
                            &node.payload,
                        )?;
                    } else if node.type_tag == "ruffle.avm2.simple_button_stage_object.v1" {
                        crate::avm2::player_state::restore_simple_button_stage_object_runtime_state(
                            context,
                            stage_object,
                            &node.payload,
                            &graph,
                        )?;
                    } else {
                        crate::avm2::player_state::restore_character_stage_object_runtime_state(
                            context,
                            stage_object,
                            &node.payload,
                            &graph,
                        )?;
                    }
                }
                let mut pending_root_children = Vec::new();
                for (
                    archived_handle,
                    root_handle,
                    movie,
                    default_domain,
                    movie_domain,
                    archived_status,
                ) in load_bytes_roots
                {
                    let info_node = archive_for_restore
                        .nodes
                        .iter()
                        .find(|node| {
                            node.type_tag == "ruffle.avm2.loader_info_object.v1"
                                && serde_json::from_value::<Option<crate::loader::LoaderHandle>>(
                                    node.payload["owner_loader_handle"].clone(),
                                )
                                .ok()
                                .flatten()
                                    == Some(archived_handle)
                        })
                        .and_then(|node| NodeId::from_u32(node.id.get()))
                        .ok_or(crate::player_state::PlayerStateRestoreError::MissingNode)?;
                    let loader_info =
                        crate::avm2::player_state::restore_object_root(&graph, info_node)?
                            .as_loader_info_object()
                            .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                    let root = root_handle.fetch(context);
                    root.set_loader_info_for_restore(context.gc_context, loader_info);
                    let content_root_node = archive_for_restore.nodes.iter().find(|node| {
                        node.type_tag == "ruffle.avm2.loader_stage_object.v1"
                            && node.payload["loader_info"].as_u64()
                                == Some(u64::from(info_node.get()))
                    });
                    if let Some(state) = content_root_node
                        .map(|node| &node.payload["content_root_state"])
                        .filter(|state| !state.is_null())
                    {
                        let frame = state["current_frame"]
                            .as_u64()
                            .and_then(|frame| u16::try_from(frame).ok())
                            .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                        let tag_stream_position = state["tag_stream_position"]
                            .as_u64()
                            .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                        if tag_stream_position > root.tag_stream_len() as u64 {
                            return Err(
                                crate::player_state::PlayerStateRestoreError::UnsupportedRuntimeNode
                                    .into(),
                            );
                        }
                        root.set_current_frame(frame);
                        root.set_tag_stream_position(tag_stream_position);
                        if state["playing"].as_bool().unwrap_or(false) {
                            root.play();
                        } else {
                            root.stop(context);
                        }
                        pending_root_children.push((
                            root_handle,
                            state["children"].as_array().cloned().unwrap_or_default(),
                        ));
                    }
                    let is_completed =
                        archived_status == crate::player_state::MovieLoaderArchiveStatus::Succeeded;
                    if is_completed {
                        loader_info.set_loader_stream(
                            crate::avm2::object::LoaderStream::Swf(movie, root.into()),
                            context.gc_context,
                        );
                    } else {
                        loader_info.set_loader_stream(
                            crate::avm2::object::LoaderStream::NotYetLoaded(
                                movie,
                                Some(root.into()),
                                false,
                            ),
                            context.gc_context,
                        );
                    }
                    loader_info
                        .loader()
                        .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                    let runtime_handle = if is_completed {
                        context.load_manager.restore_completed_load_bytes_entry(
                            root.into(),
                            loader_info,
                            movie,
                            default_domain,
                            movie_domain,
                        )
                    } else {
                        context.load_manager.restore_load_bytes_entry(
                            root.into(),
                            loader_info,
                            movie,
                            default_domain,
                            movie_domain,
                        )
                    }
                    .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                    let has_saved_loader_content = archive_for_restore.nodes.iter().any(|node| {
                        node.type_tag == "ruffle.avm2.loader_stage_object.v1"
                            && node.payload["loader_info"].as_u64()
                                == Some(u64::from(info_node.get()))
                            && node.payload["has_load_bytes_content"].as_bool() == Some(true)
                    });
                    if has_saved_loader_content
                        && !crate::loader::attach_load_bytes_target(
                            context,
                            loader_info,
                            root.into(),
                        )
                    {
                        return Err(
                            crate::player_state::PlayerStateRestoreError::InvalidNodeData.into(),
                        );
                    }
                    if !is_completed {
                        let callback = archive_for_restore
                            .loader_callbacks
                            .iter()
                            .find(|callback| callback.handle == archived_handle)
                            .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                        let path = callback
                            .display_path
                            .as_ref()
                            .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                        let callback_data = crate::loader::resolve_display_object_path(
                            path,
                            DisplayObject::Stage(context.stage),
                            Some(root.into()),
                        )
                        .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                        if !DisplayObject::ptr_eq(callback_data, root.into()) {
                            return Err(
                                crate::player_state::PlayerStateRestoreError::InvalidNodeData
                                    .into(),
                            );
                        }
                        context.post_frame_callbacks.push(PostFrameCallback {
                            kind: PostFrameCallbackKind::LoaderMovieComplete {
                                handle: runtime_handle,
                                status: callback.status,
                                redirected: callback.redirected,
                            },
                            data: callback_data,
                        });
                    }
                }
                for (root_handle, children) in pending_root_children {
                    let root = root_handle.fetch(context);
                    restore_display_child_records(context, root.into(), &children, &graph)?;
                }
                for node in archive_for_restore
                    .nodes
                    .iter()
                    .filter(|node| node.type_tag == "ruffle.avm2.movie_clip_stage_object.v1")
                {
                    let children = node.payload["children"]
                        .as_array()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                    let parent = restore_object_root(&graph, node.id)?
                        .as_stage_object()
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?
                        .display_object();
                    restore_display_child_records(context, parent, children, &graph)?;
                }
                let mut loader_display_paths = archive_for_restore
                    .nodes
                    .iter()
                    .filter(|node| node.type_tag == "ruffle.avm2.loader_stage_object.v1")
                    .filter_map(|node| {
                        crate::player_state::DisplayObjectPathSnapshot::from_json_value(
                            &node.payload["display_path"],
                        )
                        .map(|path| (node.id, path))
                    })
                    .collect::<Vec<_>>();
                loader_display_paths.sort_by_key(|(_, path)| path.segments.len());
                for (node_id, path) in loader_display_paths {
                    if path.anchor != crate::player_state::DisplayObjectPathAnchor::Stage
                        || path.segments.len() < 2
                    {
                        continue;
                    }
                    let loader_display =
                        crate::avm2::player_state::restore_object_root(&graph, node_id)?
                            .as_stage_object()
                            .filter(|loader| {
                                matches!(loader.display_object(), DisplayObject::LoaderDisplay(_))
                            })
                            .map(|loader| loader.display_object())
                            .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                    if loader_display.parent().is_some() {
                        continue;
                    }
                    let target = path
                        .segments
                        .last()
                        .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                    let mut parent_path = path.clone();
                    parent_path.segments.pop();
                    let parent = crate::loader::resolve_display_object_path(
                        &parent_path,
                        DisplayObject::Stage(context.stage),
                        None,
                    )
                    .ok_or(crate::player_state::PlayerStateRestoreError::UnsupportedRuntimeNode)?;
                    let parent = parent
                        .as_container()
                        .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                    if let Some(name) = &target.name {
                        let name = name
                            .to_wstring()
                            .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
                        loader_display
                            .set_name(context.gc_context, AvmString::new(context.gc_context, name));
                    }
                    parent.replace_at_depth(context, loader_display, target.depth);
                }
                archive_for_restore
                    .avm1_runtime
                    .as_ref()
                    .ok_or(crate::player_state::PlayerStateRestoreError::InvalidNodeData)?
                    .restore_into(context, &graph)?;
                for shared_object in &archive_for_restore.avm1_shared_objects {
                    let object = Object::from_snapshot_node(&graph, shared_object.node_id)?;
                    if !matches!(object.native(), crate::avm1::NativeObject::SharedObject(_)) {
                        return Err(
                            crate::player_state::PlayerStateRestoreError::InvalidNodeData.into(),
                        );
                    }
                    context
                        .avm1_shared_objects
                        .insert(shared_object.key.clone(), object);
                }
                for shared_object in &archive_for_restore.avm2_shared_objects {
                    let crate::avm2::Object::SharedObjectObject(object) =
                        crate::avm2::player_state::restore_object_root(
                            &graph,
                            shared_object.node_id,
                        )?
                    else {
                        return Err(
                            crate::player_state::PlayerStateRestoreError::InvalidNodeData.into(),
                        );
                    };
                    context
                        .avm2_shared_objects
                        .insert(shared_object.key.clone(), object);
                }
                for orphan_root in &archive_for_restore.avm2_orphan_roots {
                    let crate::avm2::Object::StageObject(stage_object) =
                        crate::avm2::player_state::restore_object_root(&graph, *orphan_root)?
                    else {
                        return Err(
                            crate::player_state::PlayerStateRestoreError::InvalidNodeData.into(),
                        );
                    };
                    context
                        .orphan_manager
                        .add_orphan_obj(stage_object.display_object());
                }
                if let Some(audio_manager) = &archive_for_restore.audio_manager {
                    let mut sound_object_handles = std::collections::HashMap::new();
                    for node in archive_for_restore.nodes.iter().filter(|node| {
                        node.type_tag == crate::avm2::player_state::SOUND_OBJECT_TYPE_TAG
                    }) {
                        let asset = crate::player_state::SoundAssetSnapshot::from_json_value(
                            &node.payload["asset"],
                        )
                        .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                        let compression =
                            crate::backend::audio::swf::AudioCompression::from_u8(asset.compression)
                                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                        let backend_asset = crate::backend::audio::SoundAssetSnapshot {
                            format: crate::backend::audio::swf::SoundFormat {
                                compression,
                                sample_rate: asset.sample_rate,
                                is_stereo: asset.is_stereo,
                                is_16_bit: asset.is_16_bit,
                            },
                            data: asset.data,
                            num_sample_frames: asset.num_sample_frames,
                            skip_sample_frames: asset.skip_sample_frames,
                        };
                        let sound_handle = context
                            .audio
                            .restore_sound_asset(&backend_asset)
                            .map_err(|_| PlayerStateRestoreError::UnsupportedRuntimeNode)?
                            .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
                        let crate::avm2::Object::SoundObject(sound) =
                            crate::avm2::player_state::restore_object_root(&graph, node.id)?
                        else {
                            return Err(PlayerStateRestoreError::InvalidNodeData.into());
                        };
                        if !sound.set_restored_sound(context.gc_context, sound_handle) {
                            return Err(PlayerStateRestoreError::InvalidNodeData.into());
                        }
                        sound_object_handles.insert(node.id, sound_handle);
                    }
                    let mut avm1_source_handles = std::collections::HashMap::new();
                    for source in &audio_manager.avm1_sound_sources {
                        let compression =
                            crate::backend::audio::swf::AudioCompression::from_u8(
                                source.asset.compression,
                            )
                            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
                        let backend_asset = crate::backend::audio::SoundAssetSnapshot {
                            format: crate::backend::audio::swf::SoundFormat {
                                compression,
                                sample_rate: source.asset.sample_rate,
                                is_stereo: source.asset.is_stereo,
                                is_16_bit: source.asset.is_16_bit,
                            },
                            data: source.asset.data.clone(),
                            num_sample_frames: source.asset.num_sample_frames,
                            skip_sample_frames: source.asset.skip_sample_frames,
                        };
                        let sound_handle = context
                            .audio
                            .restore_sound_asset(&backend_asset)
                            .map_err(|_| PlayerStateRestoreError::UnsupportedRuntimeNode)?
                            .ok_or(PlayerStateRestoreError::UnsupportedRuntimeNode)?;
                        for node_id in &source.wrapper_nodes {
                            let object = crate::avm1::Object::from_snapshot_node(&graph, *node_id)?;
                            let crate::avm1::NativeObject::Sound(sound) = object.native() else {
                                return Err(PlayerStateRestoreError::InvalidNodeData.into());
                            };
                            sound.restore_source_handle(sound_handle);
                            avm1_source_handles.insert(*node_id, sound_handle);
                        }
                    }
                    context.audio_manager.set_global_sound_transform(
                        crate::display_object::SoundTransform {
                            volume: audio_manager.global_transform.volume,
                            left_to_left: audio_manager.global_transform.left_to_left,
                            left_to_right: audio_manager.global_transform.left_to_right,
                            right_to_left: audio_manager.global_transform.right_to_left,
                            right_to_right: audio_manager.global_transform.right_to_right,
                        },
                    );
                    context
                        .audio_manager
                        .set_stream_buffer_time(audio_manager.stream_buffer_time);
                    let restored_instances = context
                        .audio_manager
                        .restore_active_event_sounds(
                            context.audio,
                            DisplayObject::Stage(context.stage),
                            &audio_manager.active_sounds,
                            &sound_object_handles,
                            &avm1_source_handles,
                        )
                        .ok_or_else(|| PlayerStateRestoreError::UnsupportedRuntimeNode)?;
                    for (sound, (instance, sound_handle)) in
                        audio_manager.active_sounds.iter().zip(restored_instances)
                    {
                        if let Some(avm1_sound_node) = sound.avm1_sound_node {
                            let avm1_object = crate::avm1::Object::from_snapshot_node(
                                &graph,
                                avm1_sound_node,
                            )?;
                            let crate::avm1::NativeObject::Sound(avm1_sound) =
                                avm1_object.native()
                            else {
                                return Err(
                                    PlayerStateRestoreError::InvalidNodeData.into(),
                                );
                            };
                            avm1_sound.restore_active_handles(sound_handle, instance);
                            context
                                .audio_manager
                                .attach_avm1_sound_object(instance, avm1_object);
                        }
                        if let Some(channel_node) = sound.sound_channel_node {
                            let crate::avm2::Object::SoundChannelObject(channel) =
                                crate::avm2::player_state::restore_object_root(
                                    &graph,
                                    channel_node,
                                )?
                            else {
                                return Err(
                                    crate::player_state::PlayerStateRestoreError::UnsupportedRuntimeNode
                                        .into(),
                                );
                            };
                            channel.set_sound_instance(context, instance);
                            context
                                .audio_manager
                                .attach_avm2_sound_channel(instance, channel);
                        }
                        if let Some(sound_object_node) = sound.sound_object_node {
                            let crate::avm2::Object::SoundObject(sound_object) =
                                crate::avm2::player_state::restore_object_root(
                                    &graph,
                                    sound_object_node,
                                )?
                            else {
                                return Err(
                                    crate::player_state::PlayerStateRestoreError::UnsupportedRuntimeNode
                                        .into(),
                                );
                            };
                            context
                                .audio_manager
                                .attach_avm2_sound_object(instance, sound_object);
                        }
                    }
                    for stream in &audio_manager.timeline_streams {
                        let Some(DisplayObject::MovieClip(movie_clip)) =
                            crate::loader::resolve_display_object_path(
                                &stream.display_path,
                                DisplayObject::Stage(context.stage),
                                None,
                            )
                        else {
                            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                        };
                        if stream.start_frame > movie_clip.current_frame()
                            || context
                                .audio_manager
                                .restore_timeline_stream(
                                    context.audio,
                                    movie_clip,
                                    stream.start_frame,
                                    stream.start_tag_position,
                                    stream.position_ms,
                                )
                                .is_none()
                        {
                            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                        }
                    }
                }
                let restored_context_menu = archive_for_restore
                    .current_context_menu
                    .as_ref()
                    .map(|menu| menu.restore(context, &graph))
                    .transpose()?;
                *context.current_context_menu = restored_context_menu;
                rebind_restored_text_field_variables(context);
                if let Some(timers) = &archive_for_restore.timers {
                    crate::timer::restore_timers(context, timers, &graph)?;
                } else {
                    // Schema-5 archives predate timer snapshots.
                    let clock = context.timers.clock_type();
                    *context.timers = crate::timer::Timers::new(clock);
                }
                if let Some(drag_object) = &archive_for_restore.drag_object
                    && !drag_object.restore_into(context, &graph)
                {
                    return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                }
                if let Some(mouse_data) = &archive_for_restore.mouse_data
                    && !mouse_data.restore_into(context, &graph)
                {
                    return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
                }
                Ok::<_, PlayerStateOperationError>(())
            })();
            restore_shells.clear();
            if result.is_err() {
                if let Some(display_tree) = context.restore_display_tree_backup.take() {
                    display_tree.restore(context);
                }
                if let Some(runtime_state) = context.restore_runtime_state_backup.take() {
                    runtime_state.restore(context);
                }
                // A later Loader/display restore can fail after event
                // sounds or timeline streams have already been started. The
                // cold-Player preflight guarantees no pre-existing instances,
                // so stopping the backend and resetting AudioManager is a
                // safe rollback for all audio effects created by this pass.
                // The Loader manager and post-frame queue are also guaranteed
                // empty at entry, so clear only this attempt's new entries.
                context.audio_manager.stop_all_sounds(context.audio);
                context.audio.stop_all_sounds();
                context
                    .audio_manager
                    .set_global_sound_transform(previous_global_sound_transform);
                context
                    .audio_manager
                    .set_stream_buffer_time(previous_stream_buffer_time);
                context.load_manager.clear_after_failed_restore();
                context.post_frame_callbacks.clear();
                if let Some(previous_timers) = context.restore_timers_backup.take() {
                    *context.timers = previous_timers;
                }
                if let Some(previous_registry) = context.restore_avm2_registry_backup.take() {
                    context
                        .avm2
                        .restore_registry_backup(context.gc_context, previous_registry);
                }
            } else {
                *context.restore_timers_backup = None;
                *context.restore_avm2_registry_backup = None;
                *context.restore_display_tree_backup = None;
                *context.restore_runtime_state_backup = None;
            }
            result
        });
        if restore_result.is_err() {
            self.set_player_version(previous_player_version);
        }
        restore_result?;
        self.restore_state_header(&archive.header)?;
        if let Some(input) = &archive.input
            && !input.restore_into(&mut self.input)
        {
            return Err(PlayerStateRestoreError::UnsupportedRuntimeNode.into());
        }
        Ok(())
    }

    /// Restore a script-object graph into this Player's arena and return handles
    /// rooted by its `DynamicRootSet`. A later Player adapter must attach those
    /// roots to globals/display/runtime state before claiming a full Player save.
    pub fn restore_avm1_object_archive(
        &mut self,
        archive: &PlayerStateArchive,
        swf_sha256: &str,
    ) -> Result<Vec<ObjectHandle>, PlayerStateOperationError> {
        if self.frame_phase != FramePhase::Idle {
            return Err(PlayerStateHeaderError::NotAtFrameBoundary.into());
        }
        if self.is_playing() {
            return Err(PlayerStateHeaderError::NotPaused.into());
        }
        archive.validate_swf(swf_sha256)?;
        self.validate_state_header_for_restore(&archive.header)?;

        let previous_player_version = self.player_version;
        if let Some(version) = archive.header.player_version {
            self.set_player_version(version.into());
        }
        let restored_handles_result =
            self.mutate_with_update_context_and_shells(|context, restore_shells| {
                restore_shells.clear();
                let result: Result<Vec<ObjectHandle>, PlayerStateOperationError> = (|| {
                    let codecs = crate::avm1::player_state_node_codecs();
                    let codec_refs = codecs
                        .iter()
                        .map(|codec| codec.as_ref())
                        .collect::<Vec<_>>();
                    let graph = restore_player_state_graph(
                        archive,
                        context.gc_context,
                        restore_shells,
                        &codec_refs,
                    )?;
                    if let Some(avm1_runtime) = &archive.avm1_runtime {
                        avm1_runtime.restore_into(context, &graph)?;
                    }
                    let root_id = graph
                        .roots()
                        .first()
                        .copied()
                        .ok_or(crate::player_state::PlayerStateRestoreError::MissingNode)?;
                    let object = Object::from_snapshot_node(&graph, root_id)?;
                    Ok(vec![ObjectHandle::stash_in_root_set(
                        context.gc_context,
                        &context.dynamic_root,
                        object,
                    )])
                })(
                );
                restore_shells.clear();
                result
            });
        if restored_handles_result.is_err() {
            self.set_player_version(previous_player_version);
        }
        let restored_handles = restored_handles_result?;
        self.restore_state_header(&archive.header)?;
        Ok(restored_handles)
    }

    pub fn audio(&self) -> &dyn AudioBackend {
        &*self.audio
    }

    pub fn audio_mut(&mut self) -> &mut dyn AudioBackend {
        &mut *self.audio
    }

    pub fn navigator(&self) -> &dyn NavigatorBackend {
        &*self.navigator
    }

    pub fn navigator_mut(&mut self) -> &mut dyn NavigatorBackend {
        &mut *self.navigator
    }

    // The frame rate of the current movie in FPS.
    pub fn frame_rate(&self) -> f64 {
        self.frame_rate
    }

    pub fn renderer(&self) -> &dyn RenderBackend {
        &*self.renderer
    }

    pub fn renderer_mut(&mut self) -> &mut dyn RenderBackend {
        &mut *self.renderer
    }

    pub fn storage(&self) -> &dyn StorageBackend {
        &*self.storage
    }

    pub fn storage_mut(&mut self) -> &mut dyn StorageBackend {
        &mut *self.storage
    }

    /// Only used by tests.
    // TODO: consider removing this?
    pub fn swap_storage(&mut self, storage: &mut Box<dyn StorageBackend>) {
        std::mem::swap(&mut self.storage, storage);
    }

    pub fn ui(&self) -> &dyn UiBackend {
        &*self.ui
    }

    pub fn ui_mut(&mut self) -> &mut dyn UiBackend {
        &mut *self.ui
    }

    pub fn run_actions(context: &mut UpdateContext<'_>) {
        // Note that actions can queue further actions, so a while loop is necessary here.
        while let Some(action) = context.action_queue.pop_action() {
            // We don't run frame actions if the clip was removed (or scheduled to be removed) after it queued the action.
            if !action.is_unload
                && (!action.clip.movie().is_action_script_3()
                    && (action.clip.avm1_removed() || action.clip.avm1_pending_removal()))
            {
                continue;
            }

            match action.action_type {
                // DoAction/clip event code.
                ActionType::Normal { bytecode, name }
                | ActionType::Initialize { bytecode, name } => {
                    Avm1::run_stack_frame_for_action(action.clip, name, bytecode, context);
                }
                // Change the prototype of a MovieClip and run constructor events.
                ActionType::Construct {
                    constructor: Some(constructor),
                    events,
                } => {
                    let mut activation = Activation::from_nothing(
                        context,
                        ActivationIdentifier::root("[Construct]"),
                        action.clip,
                    );
                    // TODO(moulins): should this use `Object::prototype`?
                    if let Ok(prototype) = constructor.get(istr!("prototype"), &mut activation)
                        && let Some(object) = action.clip.object1()
                    {
                        object.define_value(
                            activation.gc(),
                            istr!("__proto__"),
                            prototype,
                            Attribute::DONT_ENUM | Attribute::DONT_DELETE,
                        );
                        for event in events {
                            let _ = activation.run_child_frame_for_action(
                                "[Actions]",
                                action.clip,
                                event,
                            );
                        }

                        let _ = constructor.construct_on_existing(&mut activation, object, &[]);
                    }
                }
                // Run constructor events without changing the prototype.
                ActionType::Construct {
                    constructor: None,
                    events,
                } => {
                    for event in events {
                        Avm1::run_stack_frame_for_action(
                            action.clip,
                            "[Construct]",
                            event,
                            context,
                        );
                    }
                }
                // Event handler method call (e.g. onEnterFrame).
                ActionType::Method { object, name, args } => {
                    Avm1::run_stack_frame_for_method(action.clip, object, name, &args, context);
                }

                // Event handler method call (e.g. onEnterFrame).
                ActionType::NotifyListeners {
                    listener,
                    method,
                    args,
                } => {
                    // A native function ends up resolving immediately,
                    // so this doesn't require any further execution.
                    Avm1::notify_system_listeners(action.clip, listener, method, &args, context);
                }
            }
        }
    }

    /// Runs the closure `f` with an `UpdateContext`.
    /// This takes cares of populating the `UpdateContext` struct, avoiding borrow issues.
    pub fn mutate_with_update_context<F, R>(&mut self, f: F) -> R
    where
        F: for<'gc> FnOnce(&mut UpdateContext<'gc>) -> R,
    {
        self.mutate_with_update_context_and_shells(|context, _| f(context))
    }

    fn mutate_with_update_context_and_shells<F, R>(&mut self, f: F) -> R
    where
        F: for<'gc> FnOnce(&mut UpdateContext<'gc>, &mut Vec<Gc<'gc, ()>>) -> R,
    {
        self.enter_arena_mut(|gc_context, gc_root, this| {
            #[allow(unused_variables)]
            let (
                stage,
                root_swf,
                library,
                action_queue,
                interner,
                avm1,
                avm2,
                drag_object,
                load_manager,
                avm1_shared_objects,
                avm2_shared_objects,
                unbound_text_fields,
                timers,
                restore_timers_backup,
                restore_avm2_registry_backup,
                restore_display_tree_backup,
                restore_runtime_state_backup,
                current_context_menu,
                external_interface,
                audio_manager,
                stream_manager,
                sockets,
                net_connections,
                local_connections,
                orphan_manager,
                post_frame_callbacks,
                mouse_data,
                restore_shells,
                dynamic_root,
            ) = gc_root.update_context_params();

            let mut update_context = UpdateContext {
                player_version: this.player_version,
                player_mode: this.player_mode,
                platform: this.platform,
                allow_networking: this.allow_networking,
                root_swf,
                library,
                rng: &mut this.rng,
                renderer: this.renderer.deref_mut(),
                audio: this.audio.deref_mut(),
                navigator: this.navigator.deref_mut(),
                ui: this.ui.deref_mut(),
                action_queue,
                gc_context,
                strings: StringContext::from_parts(gc_context, interner),
                stage,
                mouse_data,
                input: &this.input,
                mouse_position: &this.mouse_position,
                drag_object,
                player: this.self_reference.clone(),
                load_manager,
                system: &mut this.system,
                page_url: &mut this.page_url,
                instance_counter: &mut this.instance_counter,
                storage: this.storage.deref_mut(),
                log: this.log.deref_mut(),
                video: this.video.deref_mut(),
                locale: this.locale.deref_mut(),
                avm1_shared_objects,
                avm2_shared_objects,
                unbound_text_fields,
                timers,
                restore_timers_backup,
                restore_avm2_registry_backup,
                restore_display_tree_backup,
                restore_runtime_state_backup,
                current_context_menu,
                needs_render: &mut this.needs_render,
                avm1,
                avm2,
                external_interface,
                update_start: Instant::now(),
                max_execution_duration: this.max_execution_duration,
                focus_tracker: stage.focus_tracker(),
                times_get_time_called: 0,
                time_offset: &mut this.time_offset,
                audio_manager,
                frame_rate: &mut this.frame_rate,
                forced_frame_rate: this.forced_frame_rate,
                actions_since_timeout_check: &mut this.actions_since_timeout_check,
                frame_phase: &mut this.frame_phase,
                stub_tracker: &mut this.stub_tracker,
                stream_manager,
                sockets,
                net_connections,
                local_connections,
                orphan_manager,
                dynamic_root,
                post_frame_callbacks,
                notification_sender: this.notification_sender.as_ref(),
                frame_script_cleanup_queue: VecDeque::new(),
            };

            let prev_frame_rate = *update_context.frame_rate;

            let ret = f(&mut update_context, restore_shells);

            // If we changed the framerate, let the audio handler now.
            if *update_context.frame_rate != prev_frame_rate {
                update_context
                    .audio
                    .set_frame_rate(*update_context.frame_rate);
            }

            this.current_frame = update_context
                .stage
                .root_clip()
                .and_then(|root| root.as_movie_clip())
                .map(|clip| clip.current_frame());
            ret
        })
    }

    #[cfg(feature = "egui")]
    pub fn show_debug_ui(&mut self, egui_ctx: &egui::Context, movie_offset: f64) {
        // To allow using `mutate_with_update_context` and passing the context inside the debug ui,
        // we avoid borrowing directly from self here.
        // This method should only be called once and it will panic if it tries to recursively render.
        let debug_ui = self.debug_ui.clone();
        let mut debug_ui = debug_ui.borrow_mut();
        self.mutate_with_update_context(|context| {
            debug_ui.show(egui_ctx, context, movie_offset);
        });
    }

    #[cfg(feature = "egui")]
    pub fn debug_ui(&mut self) -> core::cell::RefMut<'_, crate::debug_ui::DebugUi> {
        self.debug_ui.borrow_mut()
    }

    /// Update the current state of the player.
    ///
    /// The given function will be called with the current stage root, current
    /// mouse hover node, AVM, and an update context.
    ///
    /// This particular function runs necessary post-update bookkeeping, such
    /// as executing any actions queued on the update context, keeping the
    /// hover state up to date, and running garbage collection.
    pub fn update<F, R>(&mut self, func: F) -> R
    where
        F: for<'gc> FnOnce(&mut UpdateContext<'gc>) -> R,
    {
        let rval = self.mutate_with_update_context(|context| {
            let rval = func(context);

            Self::run_actions(context);

            rval
        });

        // Update mouse state (check for new hovered button, etc.)
        self.mutate_with_update_context(|context| {
            Self::update_drag(context);
        });
        self.update_mouse_state(EnumSet::empty(), false, &mut false);

        // GC
        self.gc_arena.borrow_mut().collect_debt();

        rval
    }

    pub fn flush_shared_objects(&mut self) {
        self.update(|context| {
            if let Some(mut avm1_activation) =
                Activation::try_from_stub(context, ActivationIdentifier::root("[Flush]"))
            {
                for so in avm1_activation.context.avm1_shared_objects.clone().values() {
                    if let Err(e) =
                        crate::avm1::globals::shared_object::flush(&mut avm1_activation, *so, &[])
                    {
                        tracing::error!("Error flushing AVM1 shared object `{:?}`: {:?}", so, e);
                    }
                }
            }

            let mut avm2_activation = Avm2Activation::from_nothing(context);
            for so in avm2_activation.context.avm2_shared_objects.clone().values() {
                if crate::avm2::globals::flash::net::shared_object::flush_impl(
                    &mut avm2_activation,
                    *so,
                    0,
                )
                .is_err()
                {
                    tracing::error!("Error flushing AVM2 shared object");
                }
            }
        });
    }

    /// Update all AVM-based timers (such as created via setInterval).
    /// Returns the approximate amount of time until the next timer tick.
    pub fn update_timers(&mut self, dt: FloatDuration) {
        self.time_til_next_timer =
            self.mutate_with_update_context(|context| Timers::update_timers(context, dt));
    }

    /// Update connected Sockets.
    pub fn update_sockets(&mut self) {
        self.mutate_with_update_context(|context| {
            Sockets::update_sockets(context);
        })
    }

    /// Apply worker state changes and dispatch their `workerState` events.
    pub fn update_workers(&mut self) {
        self.update(|context| {
            Avm2::update_pending_workers(context);
        });
    }

    /// Update connected NetConnections.
    pub fn update_net_connections(&mut self) {
        self.mutate_with_update_context(|context| {
            NetConnections::update_connections(context);
        })
    }

    /// Returns whether this player consumes mouse wheel events.
    /// Used by web to prevent scrolling.
    pub fn should_prevent_scrolling(&mut self) -> bool {
        self.mutate_with_update_context(|context| context.avm1.has_mouse_listener())
    }

    pub fn set_external_interface_provider(
        &mut self,
        provider: Option<Box<dyn ExternalInterfaceProvider>>,
    ) {
        self.mutate_with_update_context(|context| {
            context.external_interface.set_provider(provider)
        });
    }

    pub fn call_internal_interface(
        &mut self,
        name: &str,
        args: impl IntoIterator<Item = ExternalValue>,
    ) -> ExternalValue {
        self.mutate_with_update_context(|context| {
            if let Some(callback) = context.external_interface.get_callback(name) {
                callback.call(context, name, args)
            } else {
                tracing::warn!("Calling unknown internal interface: {}", name);
                ExternalValue::Null
            }
        })
    }

    pub fn spoofed_url(&self) -> Option<&str> {
        self.spoofed_url.as_deref()
    }

    pub fn compatibility_rules(&self) -> &CompatibilityRules {
        &self.compatibility_rules
    }

    pub fn log_backend(&self) -> &dyn LogBackend {
        &*self.log
    }

    pub fn max_execution_duration(&self) -> Duration {
        self.max_execution_duration
    }

    pub fn set_max_execution_duration(&mut self, max_execution_duration: Duration) {
        self.max_execution_duration = max_execution_duration
    }

    pub fn callstack(&self) -> StaticCallstack {
        StaticCallstack {
            arena: Rc::downgrade(&self.gc_arena),
        }
    }

    /// Eagerly load any device fonts.
    /// It's preferable to use [UiBackend::load_device_font] for lazy font loading,
    /// but this is for situations where you don't know the names of the fonts you're going to register.
    pub fn register_device_font(&mut self, definition: FontDefinition<'_>) {
        self.mutate_with_update_context(|context| {
            context
                .library
                .register_device_font(context.gc(), context.renderer, definition);
        });
    }

    pub fn set_default_font(&mut self, font: DefaultFont, names: Vec<String>) {
        self.mutate_with_update_context(|context| {
            context.library.set_default_font(font, names);
        });
    }

    pub fn fetch(
        &self,
        mut request: Request,
        fetch_reason: FetchReason,
    ) -> OwnedFuture<Box<dyn SuccessResponse>, ErrorResponse> {
        match self.compatibility_rules.block_or_rewrite_swf_url(
            request.url().into(),
            UrlRewriteStage::BeforeRequest,
            fetch_reason,
        ) {
            Ok(Some(new_url)) => request.set_url(new_url),
            Ok(None) => {}
            Err(error) => return Box::pin(async move { Err(error) }),
        }

        let self_reference = self.self_reference.clone();
        let fetch = self.navigator.fetch(request);
        Box::pin(async move {
            let response = fetch.await;

            let Ok(mut response) = response else {
                return response;
            };

            let Some(player) = self_reference.upgrade() else {
                return Ok(response);
            };

            let new_url = player
                .lock()
                .unwrap()
                .compatibility_rules
                .block_or_rewrite_swf_url(
                    response.url(),
                    UrlRewriteStage::AfterResponse,
                    fetch_reason,
                )?;
            if let Some(new_url) = new_url {
                response.set_url(new_url);
            }

            Ok(response)
        })
    }
}

fn encode_local_connection_arguments(
    arguments: Vec<flash_lso::types::Value>,
) -> Result<Vec<u8>, crate::player_state::PlayerStateGraphError> {
    let body = arguments
        .into_iter()
        .rev()
        .enumerate()
        .map(|(index, value)| flash_lso::types::Element::new(index.to_string(), value))
        .collect();
    let mut lso = flash_lso::types::Lso::new(
        body,
        "RuffleLocalConnection",
        flash_lso::types::AMFVersion::AMF0,
    );
    flash_lso::write::write_to_bytes(&mut lso)
        .map_err(|_| crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode)
}

fn decode_local_connection_arguments(
    bytes: &[u8],
) -> Result<Vec<flash_lso::types::Value>, crate::player_state::PlayerStateRestoreError> {
    let lso = flash_lso::read::Reader::default()
        .parse(bytes)
        .map_err(|_| crate::player_state::PlayerStateRestoreError::InvalidNodeData)?;
    if lso.header.format_version != flash_lso::types::AMFVersion::AMF0 {
        return Err(crate::player_state::PlayerStateRestoreError::InvalidNodeData);
    }
    Ok(lso
        .body
        .into_iter()
        .rev()
        .map(|element| element.value)
        .collect())
}

fn snapshot_local_connection_source<'gc>(
    source: crate::local_connection::LocalConnectionKind<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<(crate::player_state::NodeId, Option<u32>), crate::player_state::PlayerStateGraphError>
{
    match source {
        crate::local_connection::LocalConnectionKind::Avm1(source) => {
            Ok((source.snapshot_node(context.gc_context, graph)?, None))
        }
        crate::local_connection::LocalConnectionKind::Avm2(domain, source) => {
            let node_id = crate::avm2::player_state::snapshot_object_root(
                crate::avm2::Object::LocalConnectionObject(source),
                context,
                graph,
            )?;
            let domain_id = context
                .avm2
                .domain_id(context.gc_context, domain)
                .ok_or(crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode)?;
            Ok((node_id, Some(domain_id)))
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.flush_shared_objects();
    }
}

#[cfg(test)]
mod player_state_tests {
    use super::*;
    #[cfg(feature = "audio")]
    use crate as ruffle_core;
    use crate::avm2::object::{
        ArrayObject, Object as Avm2Object, ScriptObject, ScriptObjectData, ScriptObjectWrapper,
        SharedObjectObject, TObject,
    };
    use crate::avm2::{Scope, ScopeChain};
    #[cfg(feature = "audio")]
    use crate::backend::audio::{
        DecodeError, RegisterError, SoundAssetSnapshot, SoundHandle, SoundInstanceHandle,
        SoundStreamInfo, SoundTransform,
    };
    use crate::display_object::{DisplayObjectBase, TDisplayObjectContainer};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CheckpointVideoBackend {
        streams: slotmap::SlotMap<ruffle_video::VideoStreamHandle, Option<u8>>,
        decode_count: std::sync::Arc<AtomicUsize>,
        stream_count: std::sync::Arc<AtomicUsize>,
        stream_handles: std::sync::Arc<std::sync::Mutex<Vec<ruffle_video::VideoStreamHandle>>>,
    }

    #[derive(Clone)]
    struct DisplayObjectIdentityHandle(gc_arena::DynamicRoot<Rootable![DisplayObject<'_>]>);

    impl DisplayObjectIdentityHandle {
        fn stash<'gc>(context: &mut UpdateContext<'gc>, object: DisplayObject<'gc>) -> Self {
            Self(
                context
                    .dynamic_root
                    .stash(context.gc(), Gc::new(context.gc(), object)),
            )
        }

        fn fetch<'gc>(&self, roots: DynamicRootSet<'gc>) -> DisplayObject<'gc> {
            *roots.fetch(&self.0)
        }
    }

    #[derive(Clone)]
    struct Avm2ObjectIdentityHandle(gc_arena::DynamicRoot<Rootable![crate::avm2::Object<'_>]>);

    impl Avm2ObjectIdentityHandle {
        fn stash<'gc>(context: &mut UpdateContext<'gc>, object: crate::avm2::Object<'gc>) -> Self {
            Self(
                context
                    .dynamic_root
                    .stash(context.gc(), Gc::new(context.gc(), object)),
            )
        }

        fn fetch<'gc>(&self, roots: DynamicRootSet<'gc>) -> crate::avm2::Object<'gc> {
            *roots.fetch(&self.0)
        }
    }

    impl CheckpointVideoBackend {
        fn new(decode_count: std::sync::Arc<AtomicUsize>) -> Self {
            Self::with_stream_count(
                decode_count,
                std::sync::Arc::new(AtomicUsize::new(0)),
                std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            )
        }

        fn with_stream_count(
            decode_count: std::sync::Arc<AtomicUsize>,
            stream_count: std::sync::Arc<AtomicUsize>,
            stream_handles: std::sync::Arc<std::sync::Mutex<Vec<ruffle_video::VideoStreamHandle>>>,
        ) -> Self {
            Self {
                streams: slotmap::SlotMap::with_key(),
                decode_count,
                stream_count,
                stream_handles,
            }
        }
    }

    impl ruffle_video::backend::VideoBackend for CheckpointVideoBackend {
        fn supports_stream_checkpoints(&self, codec: VideoCodec) -> bool {
            matches!(codec, VideoCodec::H263 | VideoCodec::H264)
        }

        fn unregister_video_stream(&mut self, stream: ruffle_video::VideoStreamHandle) {
            if self.streams.remove(stream).is_some() {
                self.stream_count.fetch_sub(1, Ordering::SeqCst);
                self.stream_handles
                    .lock()
                    .unwrap()
                    .retain(|registered| *registered != stream);
            }
        }

        fn register_video_stream(
            &mut self,
            _num_frames: u32,
            _size: (u16, u16),
            codec: VideoCodec,
            _filter: swf::VideoDeblocking,
        ) -> Result<ruffle_video::VideoStreamHandle, ruffle_video::error::Error> {
            if !matches!(codec, VideoCodec::H263 | VideoCodec::H264) {
                return Err(ruffle_video::error::Error::UnsupportedCodec(codec));
            }
            let stream = self.streams.insert(None);
            self.stream_count.fetch_add(1, Ordering::SeqCst);
            self.stream_handles.lock().unwrap().push(stream);
            Ok(stream)
        }

        fn configure_video_stream_decoder(
            &mut self,
            stream: ruffle_video::VideoStreamHandle,
            _configuration_data: &[u8],
        ) -> Result<(), ruffle_video::error::Error> {
            self.streams
                .contains_key(stream)
                .then_some(())
                .ok_or(ruffle_video::error::Error::VideoStreamIsNotRegistered)
        }

        fn preload_video_stream_frame(
            &mut self,
            stream: ruffle_video::VideoStreamHandle,
            _encoded_frame: ruffle_video::frame::EncodedFrame<'_>,
        ) -> Result<ruffle_video::frame::FrameDependency, ruffle_video::error::Error> {
            self.streams
                .contains_key(stream)
                .then_some(ruffle_video::frame::FrameDependency::None)
                .ok_or(ruffle_video::error::Error::VideoStreamIsNotRegistered)
        }

        fn decode_video_stream_frame(
            &mut self,
            stream: ruffle_video::VideoStreamHandle,
            encoded_frame: ruffle_video::frame::EncodedFrame<'_>,
            renderer: &mut dyn ruffle_render::backend::RenderBackend,
        ) -> Result<ruffle_render::bitmap::BitmapInfo, ruffle_video::error::Error> {
            let last_frame = self
                .streams
                .get_mut(stream)
                .ok_or(ruffle_video::error::Error::VideoStreamIsNotRegistered)?;
            let marker = encoded_frame.data.last().copied().unwrap_or_default();
            if encoded_frame.codec == VideoCodec::H264 && marker == 0xA0 {
                return Err(ruffle_video::error::Error::DecoderNoOutputFrame);
            }
            if last_frame.is_some_and(|last_marker| marker != last_marker.wrapping_add(0x11)) {
                return Err(ruffle_video::error::Error::DecoderNoOutputFrame);
            }
            *last_frame = Some(marker);
            self.decode_count.fetch_add(1, Ordering::SeqCst);
            let handle = renderer.register_bitmap(ruffle_render::bitmap::Bitmap::new(
                1,
                1,
                ruffle_render::bitmap::BitmapFormat::Rgba,
                vec![0, 0, 0, 255],
            ))?;
            Ok(ruffle_render::bitmap::BitmapInfo {
                handle,
                // Use the encoded marker as observable output for deterministic
                // checkpoint/rollback tests with the null renderer.
                width: u32::from(marker),
                height: 1,
            })
        }
    }

    #[cfg(feature = "audio")]
    struct CheckpointAudioBackend {
        mixer: crate::backend::audio::AudioMixer,
    }

    #[cfg(feature = "audio")]
    impl Default for CheckpointAudioBackend {
        fn default() -> Self {
            Self {
                mixer: crate::backend::audio::AudioMixer::new(2, 44_100),
            }
        }
    }

    #[cfg(feature = "audio")]
    impl AudioBackend for CheckpointAudioBackend {
        crate::impl_audio_mixer_backend!(mixer);

        fn play(&mut self) {}
        fn pause(&mut self) {}

        fn tick(&mut self) {
            let mut samples = [0_i16; 2048];
            self.mixer.mix(&mut samples);
        }
    }

    #[cfg(all(feature = "audio", feature = "serde"))]
    #[test]
    fn full_runtime_archive_cold_restores_active_event_sound_cursor_and_asset() {
        let movie = crate::tag_utils::SwfMovieData::empty(10, None);
        let source_player = PlayerBuilder::new()
            .with_movie(movie.clone())
            .with_audio(CheckpointAudioBackend::default())
            .build();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.mutate_with_update_context(|context| {
            let data = vec![0_u8; 44_100 * 4];
            let sound = context
                .audio
                .register_sound(&crate::backend::audio::swf::Sound {
                    id: 1,
                    format: crate::backend::audio::swf::SoundFormat {
                        compression: crate::backend::audio::swf::AudioCompression::Uncompressed,
                        sample_rate: 44_100,
                        is_stereo: true,
                        is_16_bit: true,
                    },
                    num_samples: 44_100,
                    data: &data,
                })
                .unwrap();
            let settings = crate::backend::audio::swf::SoundInfo {
                event: crate::backend::audio::swf::SoundEvent::Event,
                in_sample: None,
                out_sample: None,
                num_loops: 1,
                envelope: Some(vec![
                    crate::backend::audio::swf::SoundEnvelopePoint {
                        sample: 0,
                        left_volume: 1.0,
                        right_volume: 1.0,
                    },
                    crate::backend::audio::swf::SoundEnvelopePoint {
                        sample: 22_050,
                        left_volume: 0.5,
                        right_volume: 0.75,
                    },
                    crate::backend::audio::swf::SoundEnvelopePoint {
                        sample: 88_200,
                        left_volume: 0.25,
                        right_volume: 0.5,
                    },
                ]),
            };
            let local_transform = crate::display_object::SoundTransform {
                volume: 57,
                left_to_left: 80,
                left_to_right: 3,
                right_to_left: 4,
                right_to_right: 72,
            };
            let instance = context
                .audio_manager
                .start_sound(
                    context.audio,
                    sound,
                    &settings,
                    Some(local_transform),
                    Some(
                        context
                            .stage
                            .root_clip()
                            .expect("test movie has a root clip"),
                    ),
                    None,
                )
                .expect("event sound should start");
            let sound_class =
                crate::avm2::player_state::resolve_sound_object_class(context).unwrap();
            let sound_object = crate::avm2::object::SoundObject::from_snapshot_shell(
                context.gc_context,
                sound_class,
            );
            assert!(sound_object.set_restored_sound(context.gc_context, sound));
            context
                .audio_manager
                .attach_avm2_sound_object(instance, sound_object);
            let domain = context.avm2.playerglobals_domain();
            let mut activation = crate::avm2::activation::Activation::from_domain(context, domain);
            let channel = crate::avm2::object::SoundChannelObject::empty(&mut activation);
            channel.set_sound_instance(activation.context, instance);
            activation
                .context
                .attach_avm2_sound_channel(instance, channel);
            activation.context.audio.tick();
        });
        let archive = source.snapshot_runtime_archive(&"a".repeat(64)).unwrap();
        assert_eq!(
            archive.version,
            crate::player_state::PLAYER_STATE_ARCHIVE_VERSION
        );
        let saved_sound = archive
            .audio_manager
            .as_ref()
            .and_then(|audio| audio.active_sounds.first())
            .expect("archive should contain the active event sound");
        assert!(saved_sound.position_ms > 0.0);
        assert_eq!(saved_sound.settings.envelope.as_ref().unwrap().len(), 3);
        assert_eq!(saved_sound.settings.envelope.as_ref().unwrap()[0].sample, 0);
        assert!(saved_sound.settings.envelope.as_ref().unwrap()[0].left_volume < 1.0);
        assert!(saved_sound.display_path.is_some());
        assert!(saved_sound.sound_channel_node.is_some());
        assert!(saved_sound.sound_object_node.is_some());
        let saved_envelope = saved_sound.settings.envelope.clone();
        let mut schema76_compatible = serde_json::to_value(&archive).unwrap();
        schema76_compatible["version"] = serde_json::json!(76);
        schema76_compatible["audio_manager"]["active_sounds"][0]["settings"]
            .as_object_mut()
            .unwrap()
            .remove("envelope");
        assert!(
            crate::player_state::PlayerStateArchive::from_json(
                &serde_json::to_vec(&schema76_compatible).unwrap()
            )
            .is_ok()
        );
        let mut invalid_envelope = serde_json::to_value(&archive).unwrap();
        invalid_envelope["audio_manager"]["active_sounds"][0]["settings"]["envelope"][1]["sample"] =
            serde_json::json!(0);
        assert!(
            crate::player_state::PlayerStateArchive::from_json(
                &serde_json::to_vec(&invalid_envelope).unwrap()
            )
            .is_err()
        );
        let mut mismatched_source_asset = serde_json::to_value(&archive).unwrap();
        let source_node = mismatched_source_asset["nodes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|node| node["type_tag"] == crate::avm2::player_state::SOUND_OBJECT_TYPE_TAG)
            .unwrap();
        source_node["payload"]["asset"]["sample_rate"] = serde_json::json!(22_050);
        assert!(
            crate::player_state::PlayerStateArchive::from_json(
                &serde_json::to_vec(&mismatched_source_asset).unwrap()
            )
            .is_err()
        );
        let mut schema48_compatible = serde_json::to_value(&archive).unwrap();
        schema48_compatible["version"] = serde_json::json!(48);
        schema48_compatible["audio_manager"]["active_sounds"][0]
            .as_object_mut()
            .unwrap()
            .remove("sound_object_node");
        assert!(
            crate::player_state::PlayerStateArchive::from_json(
                &serde_json::to_vec(&schema48_compatible).unwrap()
            )
            .is_ok()
        );
        let saved_position = saved_sound.position_ms;
        let mut schema46_compatible = serde_json::to_value(&archive).unwrap();
        schema46_compatible["version"] = serde_json::json!(46);
        schema46_compatible["audio_manager"]["active_sounds"][0]
            .as_object_mut()
            .unwrap()
            .remove("sound_channel_node");
        schema46_compatible["audio_manager"]["active_sounds"][0]
            .as_object_mut()
            .unwrap()
            .remove("sound_object_node");
        assert!(
            crate::player_state::PlayerStateArchive::from_json(
                &serde_json::to_vec(&schema46_compatible).unwrap()
            )
            .is_ok()
        );
        let archive =
            crate::player_state::PlayerStateArchive::from_json(&archive.to_json().unwrap())
                .unwrap();
        drop(source);

        let mut late_audio_failure_archive = archive.clone();
        late_audio_failure_archive
            .audio_manager
            .as_mut()
            .unwrap()
            .timeline_streams
            .push(crate::player_state::TimelineSoundStreamSnapshot {
                display_path: crate::player_state::DisplayObjectPathSnapshot {
                    anchor: crate::player_state::DisplayObjectPathAnchor::Stage,
                    segments: vec![crate::player_state::DisplayObjectPathSegment {
                        depth: 1234,
                        name: None,
                        kind: crate::player_state::DisplayObjectPathKind::MovieClip,
                    }],
                },
                start_frame: 1,
                start_tag_position: 0,
                position_ms: 0.0,
            });
        assert!(
            late_audio_failure_archive
                .validate_swf(&"a".repeat(64))
                .is_ok()
        );
        let late_failure_player = PlayerBuilder::new()
            .with_movie(movie.clone())
            .with_audio(CheckpointAudioBackend::default())
            .build();
        let mut late_failure_target = late_failure_player.lock().unwrap();
        while !late_failure_target.preload(&mut ExecutionLimit::none()) {}
        let previous_audio_settings = late_failure_target.mutate_with_update_context(|context| {
            let transform = crate::display_object::SoundTransform {
                volume: 33,
                left_to_left: 70,
                left_to_right: 5,
                right_to_left: 6,
                right_to_right: 65,
            };
            context
                .audio_manager
                .set_global_sound_transform(transform.clone());
            context.audio_manager.set_stream_buffer_time(11);
            (transform, 11)
        });
        assert!(
            late_failure_target
                .restore_runtime_archive(&late_audio_failure_archive, &"a".repeat(64))
                .is_err()
        );
        let restored_audio_settings = late_failure_target.mutate_with_update_context(|context| {
            (
                context.audio_manager.has_active_sounds(),
                context.audio_manager.global_sound_transform().clone(),
                context.audio_manager.stream_buffer_time(),
            )
        });
        assert_eq!(
            restored_audio_settings,
            (false, previous_audio_settings.0, previous_audio_settings.1)
        );
        drop(late_failure_target);

        let restored_player = PlayerBuilder::new()
            .with_movie(movie)
            .with_audio(CheckpointAudioBackend::default())
            .build();
        let mut restored = restored_player.lock().unwrap();
        while !restored.preload(&mut ExecutionLimit::none()) {}
        restored
            .restore_runtime_archive(&archive, &"a".repeat(64))
            .unwrap();
        let restored_sounds = restored.mutate_with_update_context(|context| {
            let channel_nodes = context
                .audio_manager
                .active_avm2_sound_channels()
                .into_iter()
                .map(|(instance, _)| (instance, crate::player_state::NodeId::from_u32(1).unwrap()))
                .collect();
            let sound_object_nodes = context
                .audio_manager
                .active_avm2_sound_objects()
                .into_iter()
                .map(|(instance, _)| (instance, crate::player_state::NodeId::from_u32(2).unwrap()))
                .collect();
            context
                .audio_manager
                .snapshot_active_event_sounds_with_channels(
                    context.audio,
                    &channel_nodes,
                    &sound_object_nodes,
                    &std::collections::HashMap::new(),
                )
                .unwrap()
        });
        assert_eq!(restored_sounds.len(), 1);
        let restored_envelope = restored_sounds[0]
            .settings
            .envelope
            .as_ref()
            .expect("restored sound should retain its envelope");
        let saved_envelope = saved_envelope.as_ref().unwrap();
        assert_eq!(restored_envelope.len(), saved_envelope.len());
        assert!(
            restored_envelope
                .iter()
                .zip(saved_envelope)
                .all(|(restored, saved)| {
                    restored.sample.abs_diff(saved.sample) <= 3
                        && (restored.left_volume - saved.left_volume).abs() < 0.0001
                        && (restored.right_volume - saved.right_volume).abs() < 0.0001
                })
        );
        assert_eq!(
            restored.mutate_with_update_context(|context| context
                .audio_manager
                .avm2_sound_channel_count()),
            1,
            "active SoundChannel wrapper should reconnect to the resumed sound"
        );
        let source_handle_reconnected = restored.mutate_with_update_context(|context| {
            let Some((instance, sound_object)) = context
                .audio_manager
                .active_avm2_sound_objects()
                .first()
                .copied()
            else {
                return false;
            };
            sound_object
                .sound_handle()
                .is_some_and(|handle| context.audio_manager.is_sound_playing_with_handle(handle))
                && context.audio_manager.is_sound_playing(instance)
        });
        assert!(source_handle_reconnected);
        assert!(
            (restored_sounds[0].position_ms - saved_position).abs() <= 0.05,
            "saved position {saved_position}ms, restored position {}ms",
            restored_sounds[0].position_ms
        );
        assert_eq!(restored_sounds[0].asset.data.len(), 44_100 * 4);
        assert_eq!(
            restored_sounds[0].local_transform,
            crate::player_state::SoundTransformSnapshot {
                volume: 57,
                left_to_left: 80,
                left_to_right: 3,
                right_to_left: 4,
                right_to_right: 72,
            }
        );
    }

    #[cfg(all(feature = "audio", feature = "serde"))]
    #[test]
    fn full_runtime_archive_cold_restores_active_avm1_sound_source_and_instance() {
        let movie = crate::tag_utils::SwfMovieData::empty(10, None);
        let source_player = PlayerBuilder::new()
            .with_movie(movie.clone())
            .with_audio(CheckpointAudioBackend::default())
            .build();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.mutate_with_update_context(|context| {
            let data = vec![0_u8; 44_100 * 4];
            let sound_handle = context
                .audio
                .register_sound(&crate::backend::audio::swf::Sound {
                    id: 2,
                    format: crate::backend::audio::swf::SoundFormat {
                        compression: crate::backend::audio::swf::AudioCompression::Uncompressed,
                        sample_rate: 44_100,
                        is_stereo: true,
                        is_16_bit: true,
                    },
                    num_samples: 44_100,
                    data: &data,
                })
                .unwrap();
            let sound = crate::avm1::globals::sound::Sound::empty(context.gc_context, None);
            let avm1_object = crate::avm1::Object::new_without_proto(context.gc_context);
            assert!(
                avm1_object
                    .set_native(context.gc_context, crate::avm1::NativeObject::Sound(sound),)
            );
            let _first_instance = context
                .audio_manager
                .start_sound(
                    context.audio,
                    sound_handle,
                    &crate::backend::audio::swf::SoundInfo {
                        event: crate::backend::audio::swf::SoundEvent::Start,
                        in_sample: Some(0),
                        out_sample: None,
                        num_loops: 1,
                        envelope: None,
                    },
                    None,
                    None,
                    Some(avm1_object),
                )
                .expect("AVM1 event sound should start");
            let second_instance = context
                .audio_manager
                .start_sound(
                    context.audio,
                    sound_handle,
                    &crate::backend::audio::swf::SoundInfo {
                        event: crate::backend::audio::swf::SoundEvent::Start,
                        in_sample: Some(0),
                        out_sample: None,
                        num_loops: 1,
                        envelope: None,
                    },
                    None,
                    None,
                    Some(avm1_object),
                )
                .expect("second AVM1 event sound should start");
            sound.restore_active_handles(sound_handle, second_instance);
            context.audio.tick();
        });

        let archive = source.snapshot_runtime_archive(&"c".repeat(64)).unwrap();
        let saved_sound = archive
            .audio_manager
            .as_ref()
            .and_then(|audio| audio.active_sounds.first())
            .expect("archive should contain the active AVM1 event sounds");
        assert_eq!(
            archive.audio_manager.as_ref().unwrap().active_sounds.len(),
            2
        );
        let sound_node = saved_sound
            .avm1_sound_node
            .expect("active AVM1 sound should link its wrapper graph node");
        assert!(archive.nodes.iter().any(|node| {
            node.id == sound_node
                && node.type_tag == "avm1.object.v1"
                && node.payload["native"] == "sound"
                && node.payload["native_value"]["has_source"] == true
                && node.payload["native_value"]["has_instance"] == true
        }));
        let mut schema50_compatible = serde_json::to_value(&archive).unwrap();
        schema50_compatible["version"] = serde_json::json!(50);
        schema50_compatible["audio_manager"]
            .as_object_mut()
            .unwrap()
            .remove("avm1_sound_sources");
        assert!(
            crate::player_state::PlayerStateArchive::from_json(
                &serde_json::to_vec(&schema50_compatible).unwrap()
            )
            .is_ok()
        );
        let mut invalid_source_link = serde_json::to_value(&archive).unwrap();
        invalid_source_link["audio_manager"]["avm1_sound_sources"][0]["wrapper_nodes"][0] =
            serde_json::json!(u32::MAX);
        assert!(
            crate::player_state::PlayerStateArchive::from_json(
                &serde_json::to_vec(&invalid_source_link).unwrap()
            )
            .is_err()
        );
        let archive =
            crate::player_state::PlayerStateArchive::from_json(&archive.to_json().unwrap())
                .unwrap();
        drop(source);

        let restored_player = PlayerBuilder::new()
            .with_movie(movie)
            .with_audio(CheckpointAudioBackend::default())
            .build();
        let mut restored = restored_player.lock().unwrap();
        while !restored.preload(&mut ExecutionLimit::none()) {}
        restored
            .restore_runtime_archive(&archive, &"c".repeat(64))
            .unwrap();
        let avm1_source_reconnected = restored.mutate_with_update_context(|context| {
            let active = context.audio_manager.active_avm1_sound_objects();
            let Some((_, object)) = active.first().copied() else {
                return false;
            };
            let crate::avm1::NativeObject::Sound(sound) = object.native() else {
                return false;
            };
            sound
                .sound_instance()
                .is_some_and(|instance| active.iter().any(|(active, _)| *active == instance))
                && sound.sound().is_some_and(|handle| {
                    context.audio_manager.is_sound_playing_with_handle(handle)
                })
        });
        assert!(avm1_source_reconnected);
        let source_stop_reconnected = restored.mutate_with_update_context(|context| {
            let active_instances = context
                .audio_manager
                .active_avm1_sound_objects()
                .into_iter()
                .map(|(instance, _)| instance)
                .collect::<Vec<_>>();
            let Some((_, object)) = context
                .audio_manager
                .active_avm1_sound_objects()
                .first()
                .copied()
            else {
                return false;
            };
            let crate::avm1::NativeObject::Sound(sound) = object.native() else {
                return false;
            };
            let Some(sound_handle) = sound.sound() else {
                return false;
            };
            context.stop_sounds_with_handle(sound_handle);
            active_instances
                .iter()
                .all(|instance| !context.audio_manager.is_sound_playing(*instance))
        });
        assert!(source_stop_reconnected);
    }

    #[cfg(all(feature = "audio", feature = "serde"))]
    #[test]
    fn full_runtime_archive_cold_restores_loaded_inactive_avm1_sound_sources() {
        let movie = crate::tag_utils::SwfMovieData::empty(10, None);
        let source_player = PlayerBuilder::new()
            .with_movie(movie.clone())
            .with_audio(CheckpointAudioBackend::default())
            .build();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.mutate_with_update_context(|context| {
            let data = vec![0_u8; 44_100 * 4];
            let sound_handle = context
                .audio
                .register_sound(&crate::backend::audio::swf::Sound {
                    id: 3,
                    format: crate::backend::audio::swf::SoundFormat {
                        compression: crate::backend::audio::swf::AudioCompression::Uncompressed,
                        sample_rate: 44_100,
                        is_stereo: true,
                        is_16_bit: true,
                    },
                    num_samples: 44_100,
                    data: &data,
                })
                .unwrap();
            let first_sound = crate::avm1::globals::sound::Sound::empty(context.gc_context, None);
            let first_object = crate::avm1::Object::new_without_proto(context.gc_context);
            assert!(first_object.set_native(
                context.gc_context,
                crate::avm1::NativeObject::Sound(first_sound),
            ));
            first_object.set_snapshot_property(
                context.gc_context,
                AvmString::new_utf8(context.gc_context, "position"),
                Value::Number(0.0),
                Attribute::empty(),
            );
            first_object.set_snapshot_property(
                context.gc_context,
                AvmString::new_utf8(context.gc_context, "duration"),
                Value::Number(1000.0),
                Attribute::empty(),
            );
            let second_sound = crate::avm1::globals::sound::Sound::empty(context.gc_context, None);
            let second_object = crate::avm1::Object::new_without_proto(context.gc_context);
            assert!(second_object.set_native(
                context.gc_context,
                crate::avm1::NativeObject::Sound(second_sound),
            ));
            second_object.set_snapshot_property(
                context.gc_context,
                AvmString::new_utf8(context.gc_context, "position"),
                Value::Number(0.0),
                Attribute::empty(),
            );
            second_object.set_snapshot_property(
                context.gc_context,
                AvmString::new_utf8(context.gc_context, "duration"),
                Value::Number(1000.0),
                Attribute::empty(),
            );
            let stage = DisplayObject::Stage(context.stage);
            let mut activation = crate::avm1::Activation::from_nothing(
                context,
                crate::avm1::ActivationIdentifier::root("[InactiveSoundCheckpoint]"),
                stage,
            );
            first_sound.set_sound(&mut activation, first_object, Some(sound_handle));
            first_sound.set_duration(Some(1000));
            second_sound.set_sound(&mut activation, second_object, Some(sound_handle));
            second_sound.set_duration(Some(1000));
            let mc = activation.context.gc_context;
            let globals = activation.context.avm1.global_scope(10).locals_cell();
            globals.set_snapshot_property(
                mc,
                AvmString::new_utf8(mc, "checkpointSoundA"),
                Value::Object(first_object),
                Attribute::empty(),
            );
            globals.set_snapshot_property(
                mc,
                AvmString::new_utf8(mc, "checkpointSoundB"),
                Value::Object(second_object),
                Attribute::empty(),
            );
        });

        let archive = source.snapshot_runtime_archive(&"d".repeat(64)).unwrap();
        let audio = archive.audio_manager.as_ref().unwrap();
        assert!(audio.active_sounds.is_empty());
        assert_eq!(audio.avm1_sound_sources.len(), 1);
        assert_eq!(audio.avm1_sound_sources[0].wrapper_nodes.len(), 2);
        assert_eq!(audio.avm1_sound_sources[0].asset.data.len(), 44_100 * 4);
        let archive =
            crate::player_state::PlayerStateArchive::from_json(&archive.to_json().unwrap())
                .unwrap();
        drop(source);

        let restored_player = PlayerBuilder::new()
            .with_movie(movie)
            .with_audio(CheckpointAudioBackend::default())
            .build();
        let mut restored = restored_player.lock().unwrap();
        while !restored.preload(&mut ExecutionLimit::none()) {}
        restored
            .restore_runtime_archive(&archive, &"d".repeat(64))
            .unwrap();
        let restored_source_state = restored.mutate_with_update_context(|context| {
            let globals = context.avm1.global_scope(10).locals_cell();
            let Some(Value::Object(first_object)) = globals
                .get_snapshot_property(AvmString::new_utf8(context.gc_context, "checkpointSoundA"))
            else {
                return false;
            };
            let Some(Value::Object(second_object)) = globals
                .get_snapshot_property(AvmString::new_utf8(context.gc_context, "checkpointSoundB"))
            else {
                return false;
            };
            let crate::avm1::NativeObject::Sound(first_sound) = first_object.native() else {
                return false;
            };
            let crate::avm1::NativeObject::Sound(second_sound) = second_object.native() else {
                return false;
            };
            let (Some(first_handle), Some(second_handle)) =
                (first_sound.sound(), second_sound.sound())
            else {
                return false;
            };
            first_handle == second_handle
                && first_sound.sound_instance().is_none()
                && second_sound.sound_instance().is_none()
                && context
                    .audio
                    .snapshot_sound_asset(first_handle)
                    .is_some_and(|asset| {
                        asset.data.len() == 44_100 * 4
                            && !context
                                .audio_manager
                                .is_sound_playing_with_handle(first_handle)
                    })
        });
        assert!(restored_source_state);
    }

    #[cfg(all(feature = "audio", feature = "serde"))]
    #[test]
    fn full_runtime_archive_cold_restores_timeline_stream_decoder_cursor() {
        let sample_rate = 5512_u16;
        let first_block = vec![0_u8; usize::from(sample_rate) * 2];
        let second_block = first_block.clone();
        let format = crate::backend::audio::swf::SoundFormat {
            compression: crate::backend::audio::swf::AudioCompression::Uncompressed,
            sample_rate,
            is_stereo: false,
            is_16_bit: true,
        };
        let header = swf::Header::default_with_swf_version(10);
        let tags = vec![
            swf::Tag::SoundStreamHead2(swf::SoundStreamHead {
                stream_format: format,
                playback_format: crate::backend::audio::swf::SoundFormat {
                    compression:
                        crate::backend::audio::swf::AudioCompression::UncompressedUnknownEndian,
                    sample_rate,
                    is_stereo: false,
                    is_16_bit: true,
                },
                num_samples_per_block: sample_rate,
                latency_seek: 0,
            }),
            swf::Tag::SoundStreamBlock(&first_block),
            swf::Tag::ShowFrame,
            swf::Tag::SoundStreamBlock(&second_block),
            swf::Tag::ShowFrame,
            swf::Tag::End,
        ];
        let mut swf_bytes = Vec::new();
        swf::write::write_swf(&header, &tags, &mut swf_bytes).unwrap();
        let movie = crate::tag_utils::SwfMovieData::from_data(
            &swf_bytes,
            "file:///timeline-stream-checkpoint.swf".to_string(),
            None,
            None,
        )
        .unwrap();
        let source_player = PlayerBuilder::new()
            .with_movie(movie.clone())
            .with_audio(CheckpointAudioBackend::default())
            .build();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.run_frame();
        source.mutate_with_update_context(|context| {
            context.audio.tick();
            context.audio.tick();
        });
        let archive = source.snapshot_runtime_archive(&"f".repeat(64)).unwrap();
        let timeline_stream = archive
            .audio_manager
            .as_ref()
            .and_then(|audio| audio.timeline_streams.first())
            .expect("archive should capture the active timeline stream");
        assert!(timeline_stream.position_ms > 0.0);
        assert_eq!(
            archive
                .audio_manager
                .as_ref()
                .unwrap()
                .timeline_streams
                .len(),
            1
        );
        let saved_position = timeline_stream.position_ms;
        let mut schema51_compatible = serde_json::to_value(&archive).unwrap();
        schema51_compatible["version"] = serde_json::json!(51);
        schema51_compatible["audio_manager"]
            .as_object_mut()
            .unwrap()
            .remove("timeline_streams");
        assert!(
            crate::player_state::PlayerStateArchive::from_json(
                &serde_json::to_vec(&schema51_compatible).unwrap()
            )
            .is_ok()
        );
        let mut invalid_cursor = serde_json::to_value(&archive).unwrap();
        invalid_cursor["audio_manager"]["timeline_streams"][0]["position_ms"] =
            serde_json::json!(-1.0);
        assert!(
            crate::player_state::PlayerStateArchive::from_json(
                &serde_json::to_vec(&invalid_cursor).unwrap()
            )
            .is_err()
        );
        let archive =
            crate::player_state::PlayerStateArchive::from_json(&archive.to_json().unwrap())
                .unwrap();
        drop(source);

        let restored_player = PlayerBuilder::new()
            .with_movie(movie)
            .with_audio(CheckpointAudioBackend::default())
            .build();
        let mut restored = restored_player.lock().unwrap();
        while !restored.preload(&mut ExecutionLimit::none()) {}
        restored.mutate_with_update_context(|context| context.stop_all_sounds());
        restored
            .restore_runtime_archive(&archive, &"f".repeat(64))
            .unwrap();
        let restored_position = restored.mutate_with_update_context(|context| {
            context
                .audio_manager
                .snapshot_timeline_streams(context.audio)
                .and_then(|streams| streams.first().map(|stream| stream.position_ms))
        });
        let restored_position = restored_position.expect("timeline stream should be active");
        assert!((saved_position - restored_position).abs() < 2.0);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn full_runtime_archive_cold_restores_open_context_menu() {
        let movie = crate::tag_utils::SwfMovieData::empty(10, None);
        let source_player = PlayerBuilder::new().with_movie(movie.clone()).build();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        let items = source.prepare_context_menu();
        assert!(!items.is_empty());
        assert_eq!(source.save_state_block_reason(), None);
        let archive = source.snapshot_runtime_archive(&"f".repeat(64)).unwrap();
        assert!(archive.current_context_menu.is_some());
        let archive =
            crate::player_state::PlayerStateArchive::from_json(&archive.to_json().unwrap())
                .unwrap();
        drop(source);

        let mut late_failure_json = serde_json::to_value(&archive).unwrap();
        late_failure_json["drag_object"] = serde_json::json!({
            "target": {
                "anchor": "stage",
                "segments": [{
                    "depth": 1234,
                    "name": null,
                    "kind": "movie_clip",
                }],
            },
            "target_node_id": null,
            "detached_root_state": null,
            "last_mouse_position_twips": [0, 0],
            "lock_center": false,
            "constraint_twips": [0, 0, 0, 0],
        });
        let late_failure_archive =
            PlayerStateArchive::from_json(&serde_json::to_vec(&late_failure_json).unwrap())
                .expect("missing drag target should fail after restoring the menu");
        let late_failure_player = PlayerBuilder::new().with_movie(movie.clone()).build();
        let mut late_failure_target = late_failure_player.lock().unwrap();
        while !late_failure_target.preload(&mut ExecutionLimit::none()) {}
        assert!(
            late_failure_target
                .mutate_with_update_context(|context| { context.current_context_menu.is_none() })
        );
        assert!(
            late_failure_target
                .restore_runtime_archive(&late_failure_archive, &"f".repeat(64))
                .is_err()
        );
        assert!(late_failure_target.mutate_with_update_context(|context| {
            context.current_context_menu.is_none()
                && context.avm1_shared_objects.is_empty()
                && context.avm2_shared_objects.is_empty()
                && context.action_queue.iter_actions().next().is_none()
        }));

        let restored_player = PlayerBuilder::new().with_movie(movie).build();
        let mut restored = restored_player.lock().unwrap();
        while !restored.preload(&mut ExecutionLimit::none()) {}
        restored
            .restore_runtime_archive(&archive, &"f".repeat(64))
            .unwrap();
        let restored_items = restored.mutate_with_update_context(|context| {
            context
                .current_context_menu
                .as_ref()
                .map(|menu| menu.info().clone())
        });
        assert_eq!(restored_items, Some(items));
        restored.run_context_menu_callback(0);
        assert_eq!(
            restored.mutate_with_update_context(|context| context.stage.quality()),
            ruffle_render::quality::StageQuality::Low
        );
    }

    #[cfg(all(feature = "audio", feature = "serde"))]
    #[test]
    fn full_runtime_archive_cold_restores_loaded_avm2_sound_object() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/button_nested/test.swf");
        let swf_hash = "b".repeat(64);
        let key = "localhost/test.swf/checkpoint-loaded-sound";
        let make_player = || {
            let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
            PlayerBuilder::new()
                .with_movie(movie)
                .with_audio(CheckpointAudioBackend::default())
                .with_autoplay(false)
                .build()
        };

        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        source.mutate_with_update_context(|context| {
            let sound_bytes = vec![0_u8; 16];
            let sound_handle = context
                .audio
                .register_sound(&crate::backend::audio::swf::Sound {
                    id: 777,
                    format: crate::backend::audio::swf::SoundFormat {
                        compression: crate::backend::audio::swf::AudioCompression::Uncompressed,
                        sample_rate: 44_100,
                        is_stereo: true,
                        is_16_bit: true,
                    },
                    num_samples: 2,
                    data: &sound_bytes,
                })
                .unwrap();
            let sound_class =
                crate::avm2::player_state::resolve_sound_object_class(context).unwrap();
            let sound = crate::avm2::object::SoundObject::from_snapshot_shell(
                context.gc_context,
                sound_class,
            );
            assert!(sound.set_restored_sound(context.gc_context, sound_handle));

            let domain = context.avm2.playerglobals_domain();
            let mut activation = crate::avm2::activation::Activation::from_domain(context, domain);
            let data = crate::avm2::object::ScriptObject::new_object(activation.context);
            let shared_object = crate::avm2::object::SharedObjectObject::from_data_and_name(
                &mut activation,
                data,
                key.to_string(),
            );
            let crate::avm2::Object::ScriptObject(data) = data else {
                panic!("SharedObject data should be a ScriptObject");
            };
            data.set_dynamic_property(
                AvmString::new_utf8(activation.gc(), "sound"),
                crate::avm2::Value::Object(sound.into()),
                activation.gc(),
            );
            activation
                .context
                .avm2_shared_objects
                .insert(key.to_string(), shared_object);
        });

        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        let sound_node = archive
            .nodes
            .iter()
            .find(|node| node.type_tag == crate::avm2::player_state::SOUND_OBJECT_TYPE_TAG)
            .expect("archive should preserve loaded AVM2 Sound object");
        assert_eq!(sound_node.payload["kind"], "loaded_sound");
        assert_eq!(
            sound_node.payload["asset"]["data"]
                .as_array()
                .unwrap()
                .len(),
            16
        );
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        let mut invalid_sound_asset = serde_json::to_value(&archive).unwrap();
        let sound_node = invalid_sound_asset["nodes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|node| node["type_tag"] == crate::avm2::player_state::SOUND_OBJECT_TYPE_TAG)
            .unwrap();
        sound_node["payload"]["asset"]["sample_rate"] = serde_json::json!(0);
        assert!(
            PlayerStateArchive::from_json(&serde_json::to_vec(&invalid_sound_asset).unwrap())
                .is_err()
        );
        drop(source);

        let restored_player = make_player();
        let mut restored = restored_player.lock().unwrap();
        while !restored.preload(&mut ExecutionLimit::none()) {}
        restored.set_is_playing(true);
        restored.run_frame();
        restored.set_is_playing(false);
        restored
            .restore_runtime_archive(&archive, &swf_hash)
            .unwrap();
        let loaded = restored.mutate_with_update_context(|context| {
            let Some(shared_object) = context.avm2_shared_objects.get(key).copied() else {
                return false;
            };
            let crate::avm2::Object::ScriptObject(data) = shared_object.data() else {
                return false;
            };
            let sound_key = crate::avm2::dynamic_map::DynamicKey::String(AvmString::new_utf8(
                context.gc_context,
                "sound",
            ));
            let Some(crate::avm2::Value::Object(crate::avm2::Object::SoundObject(sound))) = data
                .base()
                .values()
                .get(&sound_key)
                .map(|property| property.value)
            else {
                return false;
            };
            sound.sound_handle().is_some()
        });
        assert!(loaded);
    }

    #[cfg(all(feature = "audio", feature = "serde"))]
    #[test]
    fn runtime_archive_rejects_unsupported_looped_event_sound() {
        let player = PlayerBuilder::new()
            .with_audio(CheckpointAudioBackend::default())
            .build();
        let mut player = player.lock().unwrap();
        player.mutate_with_update_context(|context| {
            let data = vec![0_u8; 44_100 * 4];
            let sound = context
                .audio
                .register_sound(&crate::backend::audio::swf::Sound {
                    id: 1,
                    format: crate::backend::audio::swf::SoundFormat {
                        compression: crate::backend::audio::swf::AudioCompression::Uncompressed,
                        sample_rate: 44_100,
                        is_stereo: true,
                        is_16_bit: true,
                    },
                    num_samples: 44_100,
                    data: &data,
                })
                .unwrap();
            let settings = crate::backend::audio::swf::SoundInfo {
                event: crate::backend::audio::swf::SoundEvent::Event,
                in_sample: None,
                out_sample: None,
                num_loops: 2,
                envelope: None,
            };
            context
                .audio_manager
                .start_sound(context.audio, sound, &settings, None, None, None)
                .expect("looped event sound should start");
        });

        assert!(matches!(
            player.snapshot_runtime_archive(&"a".repeat(64)),
            Err(crate::player_state::PlayerStateOperationError::Graph(
                crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode
            ))
        ));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn loader_post_frame_callback_kinds_serialize_and_preserve_two_frame_delay() {
        let handle = crate::loader::LoaderHandle::default();
        let delayed = PostFrameCallbackKind::LoaderImageCompletionDelay {
            handle,
            status: 206,
            redirected: true,
        };
        let expected_next = PostFrameCallbackKind::LoaderImageComplete {
            handle,
            status: 206,
            redirected: true,
        };
        assert_eq!(delayed.next_frame(), Some(expected_next));
        for kind in [
            PostFrameCallbackKind::LoaderMovieComplete {
                handle,
                status: 0,
                redirected: false,
            },
            delayed,
            expected_next,
        ] {
            let bytes = serde_json::to_vec(&kind).unwrap();
            assert_eq!(
                serde_json::from_slice::<PostFrameCallbackKind>(&bytes).unwrap(),
                kind
            );
        }
    }

    #[test]
    fn runtime_archive_rejects_unarchived_load_manager_entries() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/attach_movie_stop/test.swf");
        let bytes = std::fs::read(&movie_path).unwrap();
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        player.set_is_playing(true);
        player.run_frame();
        player.set_is_playing(false);
        let load_manager_has_state = player.mutate_with_update_context(|context| {
            let root_clip = context.stage.root_clip().unwrap();
            let target_clip = root_clip
                .as_container()
                .unwrap()
                .iter_render_list()
                .find(|child| child.as_movie_clip().is_some())
                .unwrap();
            crate::loader::LoadManager::load_movie_into_clip_bytes(
                context,
                target_clip,
                bytes,
                "memory://checkpoint.swf".to_owned(),
                crate::loader::MovieLoaderVMData::Avm1 {
                    broadcaster: None,
                    base_clip: root_clip,
                },
            )
            .unwrap();
            !context.load_manager.is_empty()
        });
        assert!(load_manager_has_state);
        assert!(matches!(
            player.snapshot_runtime_archive(&"b".repeat(64)),
            Err(crate::player_state::PlayerStateOperationError::Graph(
                crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode
            ))
        ));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn loader_info_loaded_swf_stream_round_trips_stage_root_path() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/large_preload_from_bytes/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        player.set_is_playing(true);
        player.run_frame();
        player.set_is_playing(false);
        let header = player.snapshot_state_header().unwrap();

        player.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .expect("preloaded SWF should have a root MovieClip");
            let root_display: DisplayObject = root.into();
            let mut activation = Avm2Activation::from_nothing(context);
            let loader_info = crate::avm2::object::LoaderInfoObject::not_yet_loaded(
                &mut activation,
                root.movie(),
                None,
                None,
                false,
            )
            .unwrap();
            let gc = activation.gc();
            loader_info.set_loader_stream(
                crate::avm2::object::LoaderStream::Swf(root.movie(), root_display),
                gc,
            );

            let mut graph = PlayerStateGraphBuilder::new("b".repeat(64), header.clone());
            let info_node = crate::avm2::player_state::snapshot_object_root(
                loader_info.into(),
                activation.context,
                &mut graph,
            )
            .unwrap();
            graph.add_root(info_node);
            let archive = graph.finish().unwrap();
            let encoded = archive.to_json().unwrap();
            let archive = crate::player_state::PlayerStateArchive::from_json(&encoded).unwrap();
            assert_eq!(archive.nodes[0].payload["stream_kind"], "swf");

            let codecs =
                crate::avm2::player_state::player_state_node_codecs(activation.context, &archive)
                    .unwrap();
            let codec_refs = codecs
                .iter()
                .map(|codec| codec.as_ref())
                .collect::<Vec<_>>();
            let mut restore_shells = Vec::new();
            let gc = activation.gc();
            let restored_graph = crate::player_state::restore_player_state_graph(
                &archive,
                gc,
                &mut restore_shells,
                &codec_refs,
            )
            .unwrap();
            let restored_info =
                crate::avm2::player_state::restore_object_root(&restored_graph, info_node)
                    .unwrap()
                    .as_loader_info_object()
                    .expect("LoaderInfo node should restore");
            match restored_info.loader_stream() {
                crate::avm2::object::LoaderStream::Swf(_, restored_root) => {
                    assert!(DisplayObject::ptr_eq(restored_root, root_display));
                }
                crate::avm2::object::LoaderStream::NotYetLoaded(..) => {
                    panic!("loaded LoaderInfo stream should remain loaded")
                }
            }

            let mut deferred_archive = archive.clone();
            let info_record = deferred_archive
                .nodes
                .iter_mut()
                .find(|node| node.type_tag == "ruffle.avm2.loader_info_object.v1")
                .expect("loaded LoaderInfo node should be archived");
            info_record.payload["target_display_path"] = serde_json::json!({
                "anchor":"stage",
                "segments":[{
                    "depth":i32::MAX,
                    "name":null,
                    "kind":"movie_clip",
                }],
            });
            let deferred_codecs = crate::avm2::player_state::player_state_node_codecs(
                activation.context,
                &deferred_archive,
            )
            .unwrap();
            let deferred_codec_refs = deferred_codecs
                .iter()
                .map(|codec| codec.as_ref())
                .collect::<Vec<_>>();
            restore_shells.clear();
            let deferred_graph = crate::player_state::restore_player_state_graph(
                &deferred_archive,
                gc,
                &mut restore_shells,
                &deferred_codec_refs,
            )
            .expect("unattached completed roots should defer LoaderInfo stream binding");
            let deferred_info =
                crate::avm2::player_state::restore_object_root(&deferred_graph, info_node)
                    .unwrap()
                    .as_loader_info_object()
                    .expect("deferred LoaderInfo node should restore");
            assert!(matches!(
                deferred_info.loader_stream(),
                crate::avm2::object::LoaderStream::NotYetLoaded(_, None, false)
            ));
        });
    }

    #[cfg(feature = "serde")]
    #[test]
    fn runtime_archive_cold_restores_mixed_completed_and_pending_load_bytes_tree() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/large_preload_from_bytes/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie.clone())
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        player.set_is_playing(true);
        player.run_frame();
        player.set_is_playing(false);
        player.mutate_with_update_context(|context| {
            let completed = context
                .load_manager
                .loader_handles()
                .into_iter()
                .find(|handle| {
                    context
                        .load_manager
                        .get_loader(*handle)
                        .is_some_and(|loader| {
                            loader.status() == crate::loader::LoaderStatus::Succeeded
                        })
                })
                .expect("completed parent Loader should exist");
            let loader_info = context.load_manager.avm2_loader_info(completed).unwrap();
            let root = match loader_info.loader_stream() {
                crate::avm2::object::LoaderStream::Swf(_, root) => root,
                _ => panic!("completed LoaderInfo should expose its root"),
            }
            .as_movie_clip()
            .unwrap();
            let child = crate::display_object::MovieClip::new(root.movie(), context.gc_context);
            let child_object = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                child.into(),
                context.avm2.classes().movieclip,
            );
            child.set_object2(context, child_object);
            child.set_depth(100);
            child.stop(context);
            child.set_name(
                context.gc_context,
                AvmString::new_utf8(context.gc_context, "checkpointChild"),
            );
            child.set_visible(context, false);
            child.set_parent(context, Some(root.into()));
            child_object.set_dynamic_property(
                AvmString::new_utf8(context.gc_context, "scriptCreatedState"),
                crate::avm2::Value::Integer(731),
                context.gc_context,
            );
            child_object.set_dynamic_property(
                AvmString::new_utf8(context.gc_context, "selfReference"),
                crate::avm2::Value::Object(child_object.into()),
                context.gc_context,
            );
            let nested = crate::display_object::MovieClip::new(root.movie(), context.gc_context);
            let nested_object = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                nested.into(),
                context.avm2.classes().movieclip,
            );
            nested.set_object2(context, nested_object);
            nested.set_depth(200);
            nested.stop(context);
            nested.set_name(
                context.gc_context,
                AvmString::new_utf8(context.gc_context, "nestedCheckpointChild"),
            );
            nested.set_parent(context, Some(child.into()));
            nested_object.set_dynamic_property(
                AvmString::new_utf8(context.gc_context, "nestedState"),
                crate::avm2::Value::Integer(177),
                context.gc_context,
            );
            child.replace_at_depth(context, nested.into(), 200);
            root.replace_at_depth(context, child.into(), 100);
        });
        assert_eq!(player.save_state_block_reason(), None);
        let captured = player
            .snapshot_runtime_archive(&"b".repeat(64))
            .expect("supported AVM2 LoadBytes roots and MovieClip children should snapshot");
        assert_eq!(captured.movie_loaders.len(), 2);
        assert_eq!(captured.loader_infos.len(), 2);
        assert_eq!(captured.loader_callbacks.len(), 1);
        assert!(captured.movie_loaders.iter().any(|loader| {
            loader.status == crate::player_state::MovieLoaderArchiveStatus::Succeeded
        }));
        assert!(captured.movie_loaders.iter().any(|loader| {
            loader.status == crate::player_state::MovieLoaderArchiveStatus::Parsing
        }));
        assert!(
            captured
                .nodes
                .iter()
                .any(|node| node.type_tag == "ruffle.avm2.loader_stage_object.v1")
        );
        let movie_clip_child = captured
            .nodes
            .iter()
            .find(|node| node.type_tag == "ruffle.avm2.movie_clip_stage_object.v1")
            .expect("script-created MovieClip child state should be present");
        assert_eq!(movie_clip_child.payload["playing"].as_bool(), Some(false));
        assert_eq!(
            movie_clip_child.payload["children"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let completed_loader_root = captured
            .nodes
            .iter()
            .find(|node| {
                node.type_tag == "ruffle.avm2.loader_stage_object.v1"
                    && node.payload["has_load_bytes_content"].as_bool() == Some(true)
            })
            .expect("completed Loader should retain its exact content root marker");
        assert_eq!(
            completed_loader_root.payload["content_root_state"]["kind"].as_str(),
            Some("movie_clip")
        );
        assert!(
            completed_loader_root.payload["content_root_state"]["current_frame"]
                .as_u64()
                .is_some()
        );
        assert!(
            completed_loader_root.payload["content_root_state"]["playing"]
                .as_bool()
                .is_some()
        );
        assert!(
            completed_loader_root.payload["content_root_state"]["tag_stream_position"]
                .as_u64()
                .is_some()
        );
        assert!(
            completed_loader_root.payload["content_root_state"]["child_count"]
                .as_u64()
                .is_some()
        );
        let expected_frame = completed_loader_root.payload["content_root_state"]["current_frame"]
            .as_u64()
            .unwrap() as u16;
        let expected_playing = completed_loader_root.payload["content_root_state"]["playing"]
            .as_bool()
            .unwrap();
        let expected_tag_stream_position =
            completed_loader_root.payload["content_root_state"]["tag_stream_position"]
                .as_u64()
                .unwrap();
        let mut late_loader_failure_json = serde_json::to_value(&captured).unwrap();
        late_loader_failure_json["current_context_menu"] = serde_json::json!({
            "info": [{
                "enabled": true,
                "separatorBefore": false,
                "checked": false,
                "caption": "late restore failure",
            }],
            "callbacks": ["QualityLow"],
            "object": {
                "anchor": "stage",
                "segments": [{
                    "depth": 1234,
                    "name": null,
                    "kind": "movie_clip",
                }],
            },
        });
        let late_loader_failure_archive =
            PlayerStateArchive::from_json(&serde_json::to_vec(&late_loader_failure_json).unwrap())
                .expect("unresolved stage path is a post-graph restore failure");
        let late_loader_failure_player = PlayerBuilder::new()
            .with_movie(movie.clone())
            .with_autoplay(false)
            .build();
        let mut late_loader_failure_target = late_loader_failure_player.lock().unwrap();
        while !late_loader_failure_target.preload(&mut ExecutionLimit::none()) {}
        assert!(
            late_loader_failure_target
                .restore_runtime_archive(&late_loader_failure_archive, &"b".repeat(64))
                .is_err()
        );
        let loader_rollback = late_loader_failure_target.mutate_with_update_context(|context| {
            (
                context.load_manager.is_empty(),
                context.post_frame_callbacks.is_empty(),
            )
        });
        assert_eq!(loader_rollback, (true, true));

        let cold_player = PlayerBuilder::new()
            .with_movie(movie.clone())
            .with_autoplay(false)
            .build();
        let mut cold_player = cold_player.lock().unwrap();
        while !cold_player.preload(&mut ExecutionLimit::none()) {}
        let loadbytes_movie_ids = captured
            .movie_loaders
            .iter()
            .filter_map(|loader| loader.movie_data.map(|id| u64::from(id.get())))
            .collect::<Vec<_>>();
        let mut invalid_loadbytes_archive = captured.clone();
        let invalid_loadbytes_movie_clip = invalid_loadbytes_archive
            .nodes
            .iter_mut()
            .find(|node| {
                node.type_tag == "ruffle.avm2.movie_clip_stage_object.v1"
                    && node.payload["character_id"] == 0
                    && node.payload["movie_data"]
                        .as_u64()
                        .is_some_and(|id| loadbytes_movie_ids.contains(&id))
            })
            .expect("LoadBytes archive should include a runtime-created MovieClip");
        invalid_loadbytes_movie_clip.payload["character_id"] = serde_json::json!(u16::MAX);
        assert!(
            invalid_loadbytes_archive
                .validate_swf(&"b".repeat(64))
                .is_ok()
        );
        assert!(matches!(
            cold_player.preflight_target_display_characters(&invalid_loadbytes_archive),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        let target_before = cold_player.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip);
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles().len(),
                root.map(|root| (root.current_frame(), root.iter_render_list().count())),
            )
        });
        let invalid_loadbytes_result =
            cold_player.restore_runtime_archive(&invalid_loadbytes_archive, &"b".repeat(64));
        assert!(
            matches!(
                invalid_loadbytes_result,
                Err(crate::player_state::PlayerStateOperationError::Restore(
                    PlayerStateRestoreError::UnsupportedRuntimeNode
                ))
            ),
            "unexpected restore error: {invalid_loadbytes_result:?}"
        );
        let target_after = cold_player.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip);
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles().len(),
                root.map(|root| (root.current_frame(), root.iter_render_list().count())),
            )
        });
        assert_eq!(target_after, target_before);

        let mut invalid_display_tree_character_json = serde_json::to_value(&captured).unwrap();
        let tree = invalid_display_tree_character_json["avm1_runtime"]["display_tree"]
            .as_array_mut()
            .unwrap();
        let invalid_character = tree
            .iter_mut()
            .find(|node| {
                node["path"].as_array().is_some_and(|path| !path.is_empty())
                    && !node["movie_clip"].is_null()
            })
            .expect("LoadBytes tree should include a MovieClip display child");
        invalid_character["character_id"] = serde_json::json!(u16::MAX.to_string());
        let invalid_display_tree_character: PlayerStateArchive =
            serde_json::from_value(invalid_display_tree_character_json).unwrap();
        assert!(
            invalid_display_tree_character
                .validate_swf(&"b".repeat(64))
                .is_ok()
        );
        assert!(matches!(
            cold_player.preflight_target_display_characters(&invalid_display_tree_character),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        assert!(matches!(
            cold_player.restore_runtime_archive(&invalid_display_tree_character, &"b".repeat(64)),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        let after_invalid_display_tree_character =
            cold_player.mutate_with_update_context(|context| {
                let root = context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip);
                (
                    context.avm2.snapshot_domain_registry(context.gc_context),
                    context
                        .avm2
                        .snapshot_translation_unit_registry(context.gc_context),
                    context.load_manager.loader_handles().len(),
                    root.map(|root| (root.current_frame(), root.iter_render_list().count())),
                )
            });
        assert_eq!(
            after_invalid_display_tree_character, target_before,
            "missing AVM1 display-tree character must fail before target mutation"
        );

        let completed_loadbytes_movie_id = captured
            .nodes
            .iter()
            .filter(|node| node.type_tag == "ruffle.avm2.loader_stage_object.v1")
            .find(|node| {
                node.payload["content_root_state"]["children"]
                    .as_array()
                    .is_some_and(|children| {
                        children
                            .iter()
                            .any(|child| child["depth"].as_i64() == Some(100))
                    })
            })
            .and_then(|node| node.payload["movie_data"].as_u64())
            .and_then(|id| usize::try_from(id).ok())
            .expect("completed LoadBytes root should identify its exact source movie");
        let completed_loadbytes_definitions = Player::archived_swf_character_definitions(
            &captured.swf_movies[completed_loadbytes_movie_id],
        )
        .unwrap();
        assert!(!completed_loadbytes_definitions.contains(&(u16::MAX, "movie_clip")));
        let detached_loadbytes_character = 60_000_u16;
        let missing_detached_loadbytes_character = 60_001_u16;
        let mut detached_loadbytes_swf = Vec::new();
        swf::write::write_swf(
            &swf::Header::default_with_swf_version(10),
            &[
                swf::Tag::DefineSprite(swf::Sprite {
                    id: detached_loadbytes_character,
                    num_frames: 1,
                    tags: vec![swf::Tag::ShowFrame],
                }),
                swf::Tag::ShowFrame,
            ],
            &mut detached_loadbytes_swf,
        )
        .unwrap();
        let mut detached_loadbytes_json = serde_json::to_value(&captured).unwrap();
        let detached_loadbytes_movie_id = captured.swf_movies.len();
        let mut detached_loadbytes_movie_record = detached_loadbytes_json["swf_movies"][0].clone();
        detached_loadbytes_movie_record["swf_data"] = serde_json::json!(detached_loadbytes_swf);
        detached_loadbytes_json["swf_movies"]
            .as_array_mut()
            .unwrap()
            .push(detached_loadbytes_movie_record);
        let nodes = detached_loadbytes_json["nodes"].as_array_mut().unwrap();
        let mut loader_node = nodes
            .iter()
            .find(|node| {
                node["type_tag"] == "ruffle.avm2.loader_stage_object.v1"
                    && node["payload"]["has_load_bytes_content"] == true
            })
            .cloned()
            .expect("archive should have a completed LoadBytes Loader node");
        let next_node_id = nodes
            .iter()
            .filter_map(|node| node["id"].as_u64())
            .max()
            .and_then(|id| u32::try_from(id).ok())
            .and_then(|id| id.checked_add(1))
            .expect("archive should have room for a test loader node");
        loader_node["id"] = serde_json::json!(next_node_id);
        loader_node["payload"]["movie_data"] = serde_json::json!(detached_loadbytes_movie_id);
        loader_node["payload"]["display_path"] = serde_json::Value::Null;
        nodes.push(loader_node);
        detached_loadbytes_json["root_nodes"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!(next_node_id));
        let detached_runtime = &mut detached_loadbytes_json["avm1_runtime"];
        let mut detached_root = detached_runtime["display_tree"]
            .as_array()
            .and_then(|nodes| {
                nodes.iter().find(|node| {
                    node["path"].as_array().is_some_and(|path| !path.is_empty())
                        && !node["movie_clip"].is_null()
                })
            })
            .cloned()
            .expect("AVM1 runtime archive should have a MovieClip display child");
        detached_root["path"] = serde_json::json!([]);
        detached_root["character_id"] = serde_json::json!(detached_loadbytes_character.to_string());
        detached_root["depth"] = serde_json::json!("4242");
        detached_root["name"] = serde_json::Value::Null;
        detached_root["avm1_object"] = serde_json::Value::Null;
        let mut missing_loadbytes_child = detached_root.clone();
        missing_loadbytes_child["path"] = serde_json::json!([0]);
        missing_loadbytes_child["character_id"] =
            serde_json::json!(missing_detached_loadbytes_character.to_string());
        missing_loadbytes_child["depth"] = serde_json::json!("4243");
        missing_loadbytes_child["movie_clip"] = serde_json::Value::Null;
        let detached_exec_entries = detached_runtime["clip_exec_entries"]
            .as_array_mut()
            .expect("AVM1 clip-exec entries should be archived");
        detached_exec_entries.push(serde_json::json!({
            "DetachedClip": {"display_tree": [detached_root, missing_loadbytes_child]}
        }));
        let mut available_nested_json = detached_loadbytes_json.clone();
        let detached_tree = available_nested_json["avm1_runtime"]["clip_exec_entries"]
            .as_array_mut()
            .unwrap()
            .last_mut()
            .and_then(|entry| entry.get_mut("DetachedClip"))
            .and_then(|entry| entry["display_tree"].as_array_mut())
            .expect("test archive should contain its detached LoadBytes subtree");
        let available_nested_child = detached_tree
            .iter_mut()
            .find(|node| node["path"] == serde_json::json!([0]))
            .expect("detached LoadBytes subtree should contain a child");
        available_nested_child["character_id"] =
            serde_json::json!(detached_loadbytes_character.to_string());
        let mut orphaned_available_nested_json = available_nested_json.clone();
        orphaned_available_nested_json["root_nodes"]
            .as_array_mut()
            .unwrap()
            .retain(|node_id| node_id.as_u64() != Some(u64::from(next_node_id)));
        let orphaned_available_nested_archive: PlayerStateArchive =
            serde_json::from_value(orphaned_available_nested_json).unwrap();
        assert!(matches!(
            cold_player.preflight_target_display_characters(&orphaned_available_nested_archive),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        let available_nested_archive: PlayerStateArchive =
            serde_json::from_value(available_nested_json).unwrap();
        assert!(
            available_nested_archive
                .validate_swf(&"b".repeat(64))
                .is_ok()
        );
        assert!(
            cold_player
                .preflight_target_display_characters(&available_nested_archive)
                .is_ok()
        );
        let detached_loadbytes_archive: PlayerStateArchive =
            serde_json::from_value(detached_loadbytes_json).unwrap();
        assert!(
            detached_loadbytes_archive
                .validate_swf(&"b".repeat(64))
                .is_ok()
        );
        let detached_loadbytes_before = cold_player.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip);
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles().len(),
                context.post_frame_callbacks.len(),
                root.map(|root| (root.current_frame(), root.iter_render_list().count())),
            )
        });
        assert!(matches!(
            cold_player.preflight_target_display_characters(&detached_loadbytes_archive),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        assert!(matches!(
            cold_player.restore_runtime_archive(&detached_loadbytes_archive, &"b".repeat(64)),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        let detached_loadbytes_after = cold_player.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip);
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles().len(),
                context.post_frame_callbacks.len(),
                root.map(|root| (root.current_frame(), root.iter_render_list().count())),
            )
        });
        assert_eq!(detached_loadbytes_after, detached_loadbytes_before);

        let mut nested_loadbytes_swf = Vec::new();
        swf::write::write_swf(
            &swf::Header::default_with_swf_version(10),
            &[
                swf::Tag::DefineSprite(swf::Sprite {
                    id: 60_001,
                    num_frames: 1,
                    tags: vec![swf::Tag::ShowFrame],
                }),
                swf::Tag::ShowFrame,
            ],
            &mut nested_loadbytes_swf,
        )
        .unwrap();
        let mut nested_loader_json = serde_json::to_value(&detached_loadbytes_archive).unwrap();
        nested_loader_json["avm1_runtime"]["clip_exec_entries"]
            .as_array_mut()
            .unwrap()
            .pop();
        let nested_movie_data = nested_loader_json["swf_movies"].as_array().unwrap().len();
        let mut nested_movie_record = nested_loader_json["swf_movies"][0].clone();
        nested_movie_record["swf_data"] = serde_json::json!(nested_loadbytes_swf);
        nested_loader_json["swf_movies"]
            .as_array_mut()
            .unwrap()
            .push(nested_movie_record);
        let nested_loader_node_id = next_node_id + 1;
        let nested_loader_node = {
            let nodes = nested_loader_json["nodes"].as_array_mut().unwrap();
            let mut node = nodes
                .iter()
                .find(|node| {
                    node["type_tag"] == "ruffle.avm2.loader_stage_object.v1"
                        && node["payload"]["has_load_bytes_content"] == true
                })
                .cloned()
                .expect("archive should have a LoadBytes Loader node to model the nested one");
            node["id"] = serde_json::json!(nested_loader_node_id);
            node["payload"]["movie_data"] = serde_json::json!(nested_movie_data);
            node["payload"]["display_path"] = serde_json::json!({
                "anchor": "detached_root",
                "segments": [
                    {"depth": 4242, "name": null, "kind": "movie_clip"},
                    {"depth": 4243, "name": null, "kind": "loader_display"}
                ]
            });
            node["payload"]["content_root_state"] = serde_json::json!({
                "kind": "movie_clip",
                "current_frame": 1,
                "playing": false,
                "tag_stream_position": 0,
                "child_count": 0,
                "children": []
            });
            let loader_info = node["payload"]["loader_info"].clone();
            node["strong_refs"] = serde_json::json!([loader_info]);
            nodes.push(node.clone());
            node
        };
        nested_loader_json["root_nodes"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!(nested_loader_node_id));
        let nested_runtime = &mut nested_loader_json["avm1_runtime"];
        let mut nested_root = nested_runtime["display_tree"]
            .as_array()
            .and_then(|nodes| {
                nodes.iter().find(|node| {
                    node["path"].as_array().is_some_and(|path| !path.is_empty())
                        && !node["movie_clip"].is_null()
                })
            })
            .cloned()
            .expect("AVM1 runtime archive should have a MovieClip display child");
        nested_root["path"] = serde_json::json!([]);
        nested_root["character_id"] = serde_json::json!(detached_loadbytes_character.to_string());
        nested_root["depth"] = serde_json::json!("4242");
        nested_root["name"] = serde_json::Value::Null;
        nested_root["avm1_object"] = serde_json::Value::Null;
        let mut nested_loader_display = nested_root.clone();
        nested_loader_display["path"] = serde_json::json!([0]);
        nested_loader_display["character_id"] = serde_json::json!("0");
        nested_loader_display["depth"] = serde_json::json!("4243");
        nested_loader_display["movie_clip"] = serde_json::Value::Null;
        let mut nested_loader_child = nested_root.clone();
        nested_loader_child["path"] = serde_json::json!([0, 0]);
        nested_loader_child["character_id"] = serde_json::json!("60001");
        nested_loader_child["depth"] = serde_json::json!("4244");
        nested_runtime["clip_exec_entries"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "DetachedClip": {
                    "display_tree": [nested_root, nested_loader_display, nested_loader_child]
                }
            }));
        let nested_loader_archive: PlayerStateArchive =
            serde_json::from_value(nested_loader_json).unwrap();
        assert!(nested_loader_archive.validate_swf(&"b".repeat(64)).is_ok());
        let nested_loader_preflight =
            cold_player.preflight_target_display_characters(&nested_loader_archive);
        assert!(
            nested_loader_preflight.is_ok(),
            "nested LoaderDisplay children should resolve against that Loader's archived SWF: {nested_loader_preflight:?}"
        );
        let mut orphaned_nested_loader_json = serde_json::to_value(&nested_loader_archive).unwrap();
        orphaned_nested_loader_json["root_nodes"]
            .as_array_mut()
            .unwrap()
            .retain(|node_id| node_id.as_u64() != Some(u64::from(nested_loader_node_id)));
        let orphaned_nested_loader_archive: PlayerStateArchive =
            serde_json::from_value(orphaned_nested_loader_json).unwrap();
        assert!(matches!(
            cold_player.preflight_target_display_characters(&orphaned_nested_loader_archive),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));

        let mut missing_nested_loader_json = serde_json::to_value(&nested_loader_archive).unwrap();
        let nested_tree = missing_nested_loader_json["avm1_runtime"]["clip_exec_entries"]
            .as_array_mut()
            .unwrap()
            .last_mut()
            .and_then(|entry| entry.get_mut("DetachedClip"))
            .and_then(|entry| entry["display_tree"].as_array_mut())
            .unwrap();
        nested_tree
            .iter_mut()
            .find(|node| node["path"] == serde_json::json!([0, 0]))
            .expect("nested Loader subtree should contain its loaded child")["character_id"] =
            serde_json::json!("60002");
        let missing_nested_loader_archive: PlayerStateArchive =
            serde_json::from_value(missing_nested_loader_json).unwrap();
        assert!(
            missing_nested_loader_archive
                .validate_swf(&"b".repeat(64))
                .is_ok()
        );
        assert!(matches!(
            cold_player.preflight_target_display_characters(&missing_nested_loader_archive),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        assert!(
            cold_player
                .restore_runtime_archive(&missing_nested_loader_archive, &"b".repeat(64))
                .is_err()
        );

        let mut ambiguous_nested_loader_json =
            serde_json::to_value(&nested_loader_archive).unwrap();
        let ambiguous_movie_data = ambiguous_nested_loader_json["swf_movies"]
            .as_array()
            .unwrap()
            .len();
        let ambiguous_movie_record =
            ambiguous_nested_loader_json["swf_movies"][nested_movie_data].clone();
        ambiguous_nested_loader_json["swf_movies"]
            .as_array_mut()
            .unwrap()
            .push(ambiguous_movie_record);
        let ambiguous_loader_node_id = nested_loader_node_id + 1;
        let mut ambiguous_loader_node = nested_loader_node;
        ambiguous_loader_node["id"] = serde_json::json!(ambiguous_loader_node_id);
        ambiguous_loader_node["payload"]["movie_data"] = serde_json::json!(ambiguous_movie_data);
        ambiguous_nested_loader_json["nodes"]
            .as_array_mut()
            .unwrap()
            .push(ambiguous_loader_node);
        ambiguous_nested_loader_json["root_nodes"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!(ambiguous_loader_node_id));
        let ambiguous_nested_loader_archive: PlayerStateArchive =
            serde_json::from_value(ambiguous_nested_loader_json).unwrap();
        assert!(
            ambiguous_nested_loader_archive
                .validate_swf(&"b".repeat(64))
                .is_ok()
        );
        assert!(matches!(
            cold_player.preflight_target_display_characters(&ambiguous_nested_loader_archive),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));

        let mut ambiguous_root_json = serde_json::to_value(&nested_loader_archive).unwrap();
        let duplicate_root_movie_data = ambiguous_root_json["swf_movies"].as_array().unwrap().len();
        let duplicate_root_movie =
            ambiguous_root_json["swf_movies"][detached_loadbytes_movie_id].clone();
        ambiguous_root_json["swf_movies"]
            .as_array_mut()
            .unwrap()
            .push(duplicate_root_movie);
        let ambiguous_root_loader_id = nested_loader_node_id + 2;
        let mut ambiguous_root_loader = ambiguous_root_json["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["id"].as_u64() == Some(u64::from(next_node_id)))
            .cloned()
            .expect("archive should have the outer LoadBytes Loader node");
        ambiguous_root_loader["id"] = serde_json::json!(ambiguous_root_loader_id);
        ambiguous_root_loader["payload"]["movie_data"] =
            serde_json::json!(duplicate_root_movie_data);
        ambiguous_root_json["nodes"]
            .as_array_mut()
            .unwrap()
            .push(ambiguous_root_loader);
        ambiguous_root_json["root_nodes"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!(ambiguous_root_loader_id));
        let ambiguous_root_archive: PlayerStateArchive =
            serde_json::from_value(ambiguous_root_json).unwrap();
        assert!(ambiguous_root_archive.validate_swf(&"b".repeat(64)).is_ok());
        assert!(matches!(
            cold_player.preflight_target_display_characters(&ambiguous_root_archive),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        assert!(
            cold_player
                .restore_runtime_archive(&ambiguous_root_archive, &"b".repeat(64))
                .is_err()
        );
        let after_ambiguous_root = cold_player.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip);
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles().len(),
                context.post_frame_callbacks.len(),
                root.map(|root| (root.current_frame(), root.iter_render_list().count())),
            )
        });
        assert_eq!(after_ambiguous_root, detached_loadbytes_before);

        let mut other_movie = Vec::new();
        swf::write::write_swf(
            &swf::Header::default_with_swf_version(10),
            &[
                swf::Tag::DefineSprite(swf::Sprite {
                    id: u16::MAX,
                    num_frames: 1,
                    tags: vec![swf::Tag::ShowFrame],
                }),
                swf::Tag::ShowFrame,
            ],
            &mut other_movie,
        )
        .unwrap();
        let mut cross_movie_collision_json = serde_json::to_value(&captured).unwrap();
        let mut other_movie_record = cross_movie_collision_json["swf_movies"][0].clone();
        other_movie_record["swf_data"] = serde_json::json!(other_movie);
        cross_movie_collision_json["swf_movies"]
            .as_array_mut()
            .unwrap()
            .push(other_movie_record);
        let collision_node = cross_movie_collision_json["avm1_runtime"]["display_tree"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|node| {
                node["character_id"] == "0"
                    && node["depth"] == "100"
                    && node["movie_clip"].is_object()
            })
            .expect("LoadBytes runtime MovieClip child should exist at depth 100");
        collision_node["character_id"] = serde_json::json!(u16::MAX.to_string());
        let cross_movie_collision: PlayerStateArchive =
            serde_json::from_value(cross_movie_collision_json).unwrap();
        assert!(cross_movie_collision.validate_swf(&"b".repeat(64)).is_ok());
        assert!(
            Player::archived_swf_character_definitions(
                cross_movie_collision.swf_movies.last().unwrap()
            )
            .unwrap()
            .contains(&(u16::MAX, "movie_clip"))
        );
        let collision_node_types = cross_movie_collision
            .nodes
            .iter()
            .map(|node| (node.id, node.type_tag.as_str()))
            .collect::<HashMap<_, _>>();
        let collision_requirement = cross_movie_collision
            .avm1_runtime
            .as_ref()
            .unwrap()
            .display_tree_character_requirements(&collision_node_types)
            .unwrap()
            .into_iter()
            .find(|requirement| requirement.character_id == u16::MAX)
            .expect("mutated tree entry should require the colliding character");
        assert_eq!(
            cross_movie_collision
                .avm1_runtime
                .as_ref()
                .unwrap()
                .archived_movie_data_for_display_requirement(
                    &collision_requirement,
                    &cross_movie_collision.nodes,
                ),
            Some(completed_loadbytes_movie_id),
            "preflight should bind the character to its LoadBytes parent movie"
        );
        assert!(matches!(
            cold_player.preflight_target_display_characters(&cross_movie_collision),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        assert!(matches!(
            cold_player.restore_runtime_archive(&cross_movie_collision, &"b".repeat(64)),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        let after_cross_movie_collision = cold_player.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip);
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles().len(),
                root.map(|root| (root.current_frame(), root.iter_render_list().count())),
            )
        });
        assert_eq!(
            after_cross_movie_collision, target_before,
            "character defined only by another SWF must fail before target mutation"
        );

        let mut duplicate_child_depth_json = serde_json::to_value(&captured).unwrap();
        let loader_with_multiple_content_children = duplicate_child_depth_json["nodes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|node| {
                node["type_tag"] == "ruffle.avm2.loader_stage_object.v1"
                    && node["payload"]["content_root_state"]["children"]
                        .as_array()
                        .is_some_and(|children| children.len() > 1)
            })
            .expect("completed LoadBytes root should have multiple content children");
        let children =
            loader_with_multiple_content_children["payload"]["content_root_state"]["children"]
                .as_array_mut()
                .unwrap();
        children[1]["depth"] = children[0]["depth"].clone();
        let duplicate_child_depth_archive: PlayerStateArchive =
            serde_json::from_value(duplicate_child_depth_json).unwrap();
        assert!(
            duplicate_child_depth_archive
                .validate_swf(&"b".repeat(64))
                .is_ok()
        );
        assert!(matches!(
            cold_player.preflight_target_display_characters(&duplicate_child_depth_archive),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::InvalidNodeData
            ))
        ));
        assert!(matches!(
            cold_player.restore_runtime_archive(&duplicate_child_depth_archive, &"b".repeat(64)),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::InvalidNodeData
            ))
        ));
        let after_duplicate_child_depth = cold_player.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip);
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles().len(),
                root.map(|root| (root.current_frame(), root.iter_render_list().count())),
            )
        });
        assert_eq!(
            after_duplicate_child_depth, target_before,
            "duplicate child depths must fail before target mutation"
        );

        let mut mismatched_child_node_type_json = serde_json::to_value(&captured).unwrap();
        let loader_with_content_child = mismatched_child_node_type_json["nodes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|node| {
                node["type_tag"] == "ruffle.avm2.loader_stage_object.v1"
                    && node["payload"]["content_root_state"]["children"]
                        .as_array()
                        .is_some_and(|children| {
                            children
                                .iter()
                                .any(|child| child["depth"].as_i64() == Some(100))
                        })
            })
            .expect("completed LoadBytes content root should have the checkpoint child");
        let checkpoint_child_record =
            loader_with_content_child["payload"]["content_root_state"]["children"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|child| child["depth"].as_i64() == Some(100))
                .unwrap();
        checkpoint_child_record["display_kind"] = serde_json::json!("bitmap");
        let mismatched_child_node_type: PlayerStateArchive =
            serde_json::from_value(mismatched_child_node_type_json).unwrap();
        assert!(
            mismatched_child_node_type
                .validate_swf(&"b".repeat(64))
                .is_ok()
        );
        assert!(matches!(
            cold_player.preflight_target_display_characters(&mismatched_child_node_type),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::InvalidNodeData
            ))
        ));
        assert!(
            cold_player
                .restore_runtime_archive(&mismatched_child_node_type, &"b".repeat(64))
                .is_err()
        );
        let after_mismatched_child_node_type = cold_player.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip);
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles().len(),
                root.map(|root| (root.current_frame(), root.iter_render_list().count())),
            )
        });
        assert_eq!(
            after_mismatched_child_node_type, target_before,
            "child kind/node mismatches must fail before target mutation"
        );

        let mut invalid_loader_parent_path_json = serde_json::to_value(&captured).unwrap();
        let loader_node = invalid_loader_parent_path_json["nodes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|node| {
                node["type_tag"] == "ruffle.avm2.loader_stage_object.v1"
                    && node["payload"]["display_path"].is_object()
            })
            .expect("completed Loader should carry its stage display path");
        loader_node["payload"]["display_path"]["anchor"] = serde_json::json!("detached_root");
        let invalid_loader_parent_path: PlayerStateArchive =
            serde_json::from_value(invalid_loader_parent_path_json).unwrap();
        assert!(
            invalid_loader_parent_path
                .validate_swf(&"b".repeat(64))
                .is_ok()
        );
        assert!(matches!(
            cold_player.preflight_target_display_characters(&invalid_loader_parent_path),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        assert!(matches!(
            cold_player.restore_runtime_archive(&invalid_loader_parent_path, &"b".repeat(64)),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        let after_invalid_loader_parent_path = cold_player.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip);
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles().len(),
                root.map(|root| (root.current_frame(), root.iter_render_list().count())),
            )
        });
        assert_eq!(
            after_invalid_loader_parent_path, target_before,
            "unresolvable LoaderDisplay parent must fail before target mutation"
        );

        let mut invalid_zero_id_display_node_json = serde_json::to_value(&captured).unwrap();
        let display_tree = invalid_zero_id_display_node_json["avm1_runtime"]["display_tree"]
            .as_array_mut()
            .unwrap();
        let movie_clip_parent_paths = display_tree
            .iter()
            .filter(|node| node["movie_clip"].is_object())
            .filter_map(|node| node["path"].as_array().cloned())
            .collect::<Vec<_>>();
        let zero_id_display_node = display_tree
            .iter_mut()
            .find(|node| {
                let Some(path) = node["path"].as_array() else {
                    return false;
                };
                let parent_path = &path[..path.len().saturating_sub(1)];
                node["character_id"] == "0"
                    && node["movie_clip"].is_object()
                    && path.len() > 1
                    && movie_clip_parent_paths
                        .iter()
                        .any(|candidate| candidate.as_slice() == parent_path)
            })
            .expect("runtime-created nested MovieClip should be in the AVM1 display tree");
        zero_id_display_node["depth"] = serde_json::json!(i32::MAX.to_string());
        let invalid_zero_id_display_node: PlayerStateArchive =
            serde_json::from_value(invalid_zero_id_display_node_json).unwrap();
        assert!(
            invalid_zero_id_display_node
                .validate_swf(&"b".repeat(64))
                .is_ok()
        );
        assert!(matches!(
            cold_player.preflight_target_display_characters(&invalid_zero_id_display_node),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        assert!(matches!(
            cold_player.restore_runtime_archive(&invalid_zero_id_display_node, &"b".repeat(64)),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        let after_invalid_zero_id_display_node =
            cold_player.mutate_with_update_context(|context| {
                let root = context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip);
                (
                    context.avm2.snapshot_domain_registry(context.gc_context),
                    context
                        .avm2
                        .snapshot_translation_unit_registry(context.gc_context),
                    context.load_manager.loader_handles().len(),
                    root.map(|root| (root.current_frame(), root.iter_render_list().count())),
                )
            });
        assert_eq!(
            after_invalid_zero_id_display_node, target_before,
            "unmaterializable ID-0 MovieClip must fail before target mutation"
        );

        let restore_result = cold_player.restore_runtime_archive(&captured, &"b".repeat(64));
        restore_result
            .expect("completed parent and pending child Loader roots should cold-restore");
        cold_player.mutate_with_update_context(|context| {
            assert_eq!(context.load_manager.loader_handles().len(), 2);
            assert_eq!(context.post_frame_callbacks.len(), 1);
            let completed = context
                .load_manager
                .loader_handles()
                .into_iter()
                .find(|handle| {
                    context
                        .load_manager
                        .get_loader(*handle)
                        .is_some_and(|loader| {
                            loader.status() == crate::loader::LoaderStatus::Succeeded
                        })
                })
                .expect("completed parent Loader should have a fresh manager key");
            let loader_info = context.load_manager.avm2_loader_info(completed).unwrap();
            let root = match loader_info.loader_stream() {
                crate::avm2::object::LoaderStream::Swf(_, root) => root,
                _ => panic!("completed LoaderInfo should bind its loaded root"),
            }
            .as_movie_clip()
            .unwrap();
            assert_eq!(root.current_frame(), expected_frame);
            assert_eq!(root.tag_stream_position(), expected_tag_stream_position);
            assert_eq!(root.playing(), expected_playing);
            assert_eq!(root.iter_render_list().count(), 2);
            let restored_child = root
                .iter_render_list()
                .find(|child| {
                    child
                        .name()
                        .is_some_and(|name| name.as_wstr().to_utf8_lossy() == "checkpointChild")
                })
                .expect("script-created MovieClip child should be restored");
            assert!(matches!(restored_child, DisplayObject::MovieClip(_)));
            assert!(!restored_child.as_movie_clip().unwrap().playing());
            assert!(!restored_child.visible());
            let child_object = restored_child
                .object2()
                .expect("restored MovieClip should have its AVM2 StageObject");
            assert!(matches!(
                child_object.get_dynamic_property(AvmString::new_utf8(
                    context.gc_context,
                    "scriptCreatedState",
                )),
                Some(crate::avm2::Value::Integer(731))
            ));
            assert!(matches!(
                child_object.get_dynamic_property(AvmString::new_utf8(
                    context.gc_context,
                    "selfReference",
                )),
                Some(crate::avm2::Value::Object(back)) if Avm2Object::ptr_eq(back, child_object.into())
            ));
            let nested_child = restored_child
                .as_movie_clip()
                .unwrap()
                .iter_render_list()
                .next()
                .expect("nested runtime-created MovieClip child should be restored");
            assert!(matches!(nested_child, DisplayObject::MovieClip(_)));
            assert!(!nested_child.as_movie_clip().unwrap().playing());
            let nested_object = nested_child
                .object2()
                .expect("nested MovieClip should have its AVM2 StageObject");
            assert!(matches!(
                nested_object.get_dynamic_property(AvmString::new_utf8(
                    context.gc_context,
                    "nestedState",
                )),
                Some(crate::avm2::Value::Integer(177))
            ));
        });
        let header = player.snapshot_state_header().unwrap();
        let mut archive = crate::player_state::PlayerStateArchive::new("b".repeat(64), header);
        let root = crate::player_state::NodeId::from_u32(1).unwrap();
        archive.nodes.push(crate::player_state::RuntimeNodeRecord {
            id: root,
            type_tag: "test_root".to_owned(),
            payload: serde_json::Value::Null,
            strong_refs: Vec::new(),
            weak_refs: Vec::new(),
        });
        archive.root_nodes.push(root);
        let callback_kind = player.mutate_with_update_context(|context| {
            let callback_kind = context.post_frame_callbacks.first().unwrap().kind;
            let handle = match callback_kind {
                PostFrameCallbackKind::LoaderMovieComplete { handle, .. } => handle,
                other => panic!("unexpected loadBytes callback: {other:?}"),
            };
            let loader_info = context
                .load_manager
                .avm2_loader_info(handle)
                .expect("loadBytes should use the AVM2 LoaderInfo path");
            assert_eq!(
                context.load_manager.handle_for_loader_info(loader_info),
                Some(handle)
            );
            archive.avm2_domains = context.avm2.snapshot_domain_registry(context.gc_context);
            archive.avm2_translation_units = context
                .avm2
                .snapshot_translation_unit_registry(context.gc_context);
            context
                .load_manager
                .append_snapshot_records(context.avm2, context.gc_context, &[handle], &mut archive)
                .unwrap();
            assert!(!context.load_manager.is_empty());
            let movie_id = archive
                .movie_loaders
                .iter()
                .find(|loader| loader.handle == handle)
                .and_then(|loader| loader.movie_data)
                .expect("pending LoadBytes manager record retains its SWF movie");
            let loader_record = archive
                .movie_loaders
                .iter()
                .find(|loader| loader.handle == handle)
                .expect("pending LoadBytes manager record should be present");
            let movie_domain_id = loader_record
                .movie_domain_id
                .expect("parsed LoadBytes SWF retains its actual AVM2 domain");
            assert_eq!(
                archive.avm2_domains[movie_domain_id as usize].parent_id,
                loader_record.default_domain_id,
                "LoadBytes movie domain should retain its source parent identity"
            );
            let round_tripped = crate::player_state::PlayerStateArchive::from_json(
                &archive
                    .to_json()
                    .expect("schema-11 archive should serialize"),
            )
            .expect("schema-11 movie-domain identity should deserialize");
            assert_eq!(
                round_tripped.movie_loaders[0].movie_domain_id,
                Some(movie_domain_id)
            );
            let mut schema_9_json: serde_json::Value =
                serde_json::from_slice(&archive.to_json().unwrap()).unwrap();
            schema_9_json["version"] = serde_json::json!(9);
            schema_9_json["movie_loaders"][0]
                .as_object_mut()
                .unwrap()
                .remove("movie_domain_id");
            let schema_9 = crate::player_state::PlayerStateArchive::from_json(
                &serde_json::to_vec(&schema_9_json).unwrap(),
            )
            .expect("schema-9 archives without movie-domain IDs remain readable");
            assert_eq!(schema_9.movie_loaders[0].movie_domain_id, None);
            let movie_data = archive.restore_swf_movie_data(movie_id).unwrap();
            let movie = crate::tag_utils::SwfMovie::new(context.gc(), movie_data);
            let mut activation = Avm2Activation::from_nothing(context);
            let cold_loader_info = crate::avm2::object::LoaderInfoObject::not_yet_loaded(
                &mut activation,
                movie,
                None,
                None,
                false,
            )
            .unwrap();
            let loader_display =
                crate::display_object::LoaderDisplay::empty(&mut activation, movie);
            let loader_stage_object = crate::avm2::object::StageObject::for_display_object(
                activation.gc(),
                loader_display.into(),
                activation.avm2().classes().loader,
            );
            crate::display_object::TDisplayObject::set_object2(
                loader_display,
                activation.context,
                loader_stage_object,
            );
            assert!(cold_loader_info.bind_owner_loader(
                handle,
                loader_stage_object,
                activation.gc(),
            ));
            crate::avm2::object::TObject::set_slot(
                loader_stage_object,
                crate::avm2::globals::slots::flash_display_loader::_CONTENT_LOADER_INFO,
                cold_loader_info.into(),
                &mut activation,
            )
            .unwrap();
            drop(activation);
            assert_eq!(cold_loader_info.owner_loader_handle(), Some(handle));
            assert!(
                cold_loader_info
                    .loader()
                    .is_some_and(|loader| Gc::ptr_eq(loader.0, loader_stage_object.0))
            );
            let mut loader_graph =
                PlayerStateGraphBuilder::new("b".repeat(64), archive.header.clone());
            let loader_node = crate::avm2::player_state::snapshot_object_root(
                loader_stage_object.into(),
                context,
                &mut loader_graph,
            )
            .unwrap();
            loader_graph.add_root(loader_node);
            let loader_archive = loader_graph.finish().unwrap();
            let mut legacy_loader_archive_json = serde_json::to_value(&loader_archive).unwrap();
            for node in legacy_loader_archive_json["nodes"].as_array_mut().unwrap() {
                if node["type_tag"] == "ruffle.avm2.loader_stage_object.v1" {
                    node["payload"]
                        .as_object_mut()
                        .unwrap()
                        .remove("has_load_bytes_content");
                }
            }
            let loader_archive = crate::player_state::PlayerStateArchive::from_json(
                &serde_json::to_vec(&legacy_loader_archive_json).unwrap(),
            )
            .expect("schema-11 childless Loader nodes remain readable without the content marker");
            let loader_codecs =
                crate::avm2::player_state::player_state_node_codecs(context, &loader_archive)
                    .unwrap();
            let loader_codec_refs = loader_codecs
                .iter()
                .map(|codec| codec.as_ref())
                .collect::<Vec<_>>();
            let mut loader_shell_roots = Vec::new();
            let restored_loader_graph = crate::player_state::restore_player_state_graph(
                &loader_archive,
                context.gc_context,
                &mut loader_shell_roots,
                &loader_codec_refs,
            )
            .unwrap();
            let restored_loader =
                crate::avm2::player_state::restore_object_root(&restored_loader_graph, loader_node)
                    .unwrap()
                    .as_stage_object()
                    .expect("Loader StageObject should cold-restore through its typed codec");
            let restored_info = restored_loader
                .get_slot(crate::avm2::globals::slots::flash_display_loader::_CONTENT_LOADER_INFO)
                .as_object()
                .and_then(|object| object.as_loader_info_object())
                .expect("restored Loader keeps its contentLoaderInfo slot");
            assert_eq!(restored_info.owner_loader_handle(), Some(handle));
            assert!(
                restored_info
                    .loader()
                    .is_some_and(|loader| Gc::ptr_eq(loader.0, restored_loader.0))
            );
            let cold_target =
                crate::loader::reconstruct_load_bytes_target(context, movie, restored_info);
            assert!(crate::loader::attach_load_bytes_target(
                context,
                restored_info,
                cold_target.into(),
            ));
            assert!(DisplayObject::ptr_eq(
                restored_loader
                    .display_object()
                    .as_container()
                    .unwrap()
                    .child_by_index(0)
                    .expect("restored LoaderDisplay should own the dynamic root"),
                cold_target.into(),
            ));
            let source_target = context
                .post_frame_callbacks
                .first()
                .unwrap()
                .data
                .as_movie_clip()
                .expect("LoadBytes callback holds the detached MovieClip root");
            assert_eq!(cold_target.frames_loaded(), source_target.frames_loaded());
            assert_eq!(cold_target.current_frame(), source_target.current_frame());
            assert_eq!(
                cold_target.tag_stream_position(),
                source_target.tag_stream_position()
            );
            for callback in context.post_frame_callbacks.iter() {
                let display_path = crate::loader::snapshot_display_object_path(callback.data);
                assert_eq!(
                    display_path.anchor,
                    crate::player_state::DisplayObjectPathAnchor::DetachedRoot
                );
                let resolved = crate::loader::resolve_display_object_path(
                    &display_path,
                    DisplayObject::Stage(context.stage),
                    Some(callback.data),
                )
                .expect("callback display path should resolve against its tree anchor");
                assert!(DisplayObject::ptr_eq(resolved, callback.data));
                archive
                    .add_loader_callback(callback.kind.archive_record(None, Some(display_path)))
                    .unwrap();
            }
            callback_kind
        });
        assert_eq!(archive.loader_callbacks.len(), 1);
        assert!(!archive.loader_infos.is_empty());
        assert_eq!(
            archive.loader_callbacks[0].kind,
            crate::player_state::LoaderCallbackArchiveKind::MovieComplete
        );
        assert!(!archive.movie_loaders.is_empty());
        let callback_handle = match callback_kind {
            PostFrameCallbackKind::LoaderMovieComplete { handle, .. } => handle,
            other => panic!("unexpected loadBytes callback: {other:?}"),
        };
        let loader = *archive
            .movie_loaders
            .iter()
            .find(|loader| loader.handle == callback_handle)
            .expect("callback LoaderHandle is in the archived manager records");
        assert_eq!(loader.vm_kind, crate::player_state::MovieLoaderVmKind::Avm2);
        assert!(loader.default_domain_id.is_some());
        assert_eq!(
            loader.status,
            crate::player_state::MovieLoaderArchiveStatus::Parsing
        );
        let movie_id = loader
            .movie_data
            .expect("loadBytes SWF has parsed movie data");
        let loader_info = archive
            .loader_infos
            .iter()
            .find(|info| info.handle == loader.handle)
            .expect("LoaderInfo record is keyed by the callback's LoaderHandle");
        assert_eq!(loader_info.handle, loader.handle);
        assert_eq!(loader_info.movie_data, loader.movie_data);
        assert_eq!(
            loader_info.stream_kind,
            crate::player_state::LoaderInfoStreamKind::NotYetLoaded
        );
        assert!(loader_info.has_loader);
        assert!(loader_info.has_display_root);
        assert!(
            loader_info
                .target_display_path
                .as_ref()
                .is_some_and(|path| !path.segments.is_empty())
        );
        assert_eq!(
            loader_info.content_type,
            crate::player_state::LoaderInfoContentType::Swf
        );
        assert!(!loader_info.init_event_fired);
        assert!(!loader_info.complete_event_fired);
        assert!(!loader_info.errored);
        let encoded = archive.to_json().unwrap();
        let archive = crate::player_state::PlayerStateArchive::from_json(&encoded).unwrap();
        assert_eq!(archive.loader_callbacks.len(), 1);
        let restored_loader = archive
            .movie_loaders
            .iter()
            .find(|entry| entry.handle == loader.handle)
            .expect("serialized manager record retains its handle");
        assert_eq!(restored_loader.default_domain_id, loader.default_domain_id);
        assert_eq!(
            archive.loader_callbacks[0].kind,
            crate::player_state::LoaderCallbackArchiveKind::MovieComplete
        );
        assert_eq!(archive.loader_callbacks[0].handle, loader.handle);
        assert_eq!(archive.loader_callbacks[0].display_root, None);
        assert!(archive.loader_callbacks[0].display_path.is_some());
        let restored_loader_info = archive
            .loader_infos
            .iter()
            .find(|info| info.handle == loader.handle)
            .expect("serialized LoaderInfo record retains its LoaderHandle");
        assert_eq!(restored_loader_info.movie_data, Some(movie_id));
        assert_eq!(
            restored_loader_info.target_display_path,
            loader_info.target_display_path
        );
        let restored_movie = archive.restore_swf_movie_data(movie_id).unwrap();
        assert!(restored_movie.is_movie());
        assert!(restored_movie.is_from_bytes());
        let cold_root_movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let cold_root_player = PlayerBuilder::new()
            .with_movie(cold_root_movie)
            .with_autoplay(false)
            .build();
        let mut cold_root_player = cold_root_player.lock().unwrap();
        while !cold_root_player.preload(&mut ExecutionLimit::none()) {}
        let (dynamic_units, bootstrap_was_inert, restored_handle, callback_rebound) =
            cold_root_player.mutate_with_update_context(|context| {
                let _domain_roots =
                    crate::avm2::Avm2::restore_domain_registry(context, &archive.avm2_domains)
                        .unwrap();
                let root = context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .expect("cold root movie should be a MovieClip");
                let root_domain = context.avm2.stage_domain();
                context
                    .library
                    .library_for_movie_mut(root.movie())
                    .set_avm2_domain(root_domain);
                root.register_eager_abc_for_restore(context, root.current_frame())
                    .unwrap();
                let units_before_dynamic = context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context);

                let movie = crate::tag_utils::SwfMovie::new(
                    context.gc(),
                    archive.restore_swf_movie_data(movie_id).unwrap(),
                );
                let domain = context
                    .avm2
                    .domain_by_id(
                        context.gc_context,
                        loader
                            .movie_domain_id
                            .expect("dynamic movie domain was archived"),
                    )
                    .expect("archived dynamic movie domain should be reconstructed");
                let default_domain = context
                    .avm2
                    .domain_by_id(
                        context.gc_context,
                        loader
                            .default_domain_id
                            .expect("LoadBytes record has a caller domain"),
                    )
                    .expect("caller domain should be present in restored topology");
                let mut activation = Avm2Activation::from_nothing(context);
                let loader_info = crate::avm2::object::LoaderInfoObject::not_yet_loaded(
                    &mut activation,
                    movie,
                    None,
                    None,
                    false,
                )
                .unwrap();
                let dynamic_root = crate::loader::bootstrap_loader_movie_for_restore(
                    activation.context,
                    movie,
                    domain,
                    loader_info,
                )
                .unwrap();
                let gc = activation.gc();
                let dynamic_units = activation
                    .context
                    .avm2
                    .snapshot_translation_unit_registry(gc);
                let dynamic_units = (units_before_dynamic, dynamic_units);
                let bootstrap_was_inert = dynamic_root.current_frame() == 0
                    && activation.context.load_manager.is_empty()
                    && activation.context.post_frame_callbacks.is_empty();
                let loader_display =
                    crate::display_object::LoaderDisplay::empty(&mut activation, movie);
                let loader_stage_object = crate::avm2::object::StageObject::for_display_object(
                    activation.gc(),
                    loader_display.into(),
                    activation.avm2().classes().loader,
                );
                crate::display_object::TDisplayObject::set_object2(
                    loader_display,
                    activation.context,
                    loader_stage_object,
                );
                crate::avm2::object::TObject::set_slot(
                    loader_stage_object,
                    crate::avm2::globals::slots::flash_display_loader::_CONTENT_LOADER_INFO,
                    loader_info.into(),
                    &mut activation,
                )
                .unwrap();
                let stale_handle = activation
                    .context
                    .load_manager
                    .restore_load_bytes_entry(
                        loader_display.into(),
                        loader_info,
                        movie,
                        default_domain,
                        domain,
                    )
                    .unwrap();
                activation.context.load_manager.remove_loader(stale_handle);
                let restored_handle = activation
                    .context
                    .load_manager
                    .restore_load_bytes_entry(
                        loader_display.into(),
                        loader_info,
                        movie,
                        default_domain,
                        domain,
                    )
                    .expect("parsed LoadBytes movie should restore into LoadManager");
                assert!(loader_info.bind_owner_loader(
                    restored_handle,
                    loader_stage_object,
                    activation.gc(),
                ));
                activation
                    .context
                    .post_frame_callbacks
                    .push(PostFrameCallback {
                        kind: PostFrameCallbackKind::LoaderMovieComplete {
                            handle: restored_handle,
                            status: 0,
                            redirected: false,
                        },
                        data: dynamic_root.into(),
                    });
                let callback_rebound = activation
                    .context
                    .load_manager
                    .handle_for_loader_info(loader_info)
                    == Some(restored_handle)
                    && loader_info
                        .loader()
                        .is_some_and(|loader| Gc::ptr_eq(loader.0, loader_stage_object.0))
                    && matches!(
                        activation
                            .context
                            .post_frame_callbacks
                            .first()
                            .map(|callback| callback.kind),
                        Some(PostFrameCallbackKind::LoaderMovieComplete { handle, .. })
                            if handle == restored_handle
                    );
                activation.context.post_frame_callbacks.clear();
                activation
                    .context
                    .load_manager
                    .remove_loader(restored_handle);
                let completed_handle = activation
                    .context
                    .load_manager
                    .restore_completed_load_bytes_entry(
                        loader_display.into(),
                        loader_info,
                        movie,
                        default_domain,
                        domain,
                    )
                    .expect("completed LoadBytes movie should restore into LoadManager");
                let completed_entry_rebound = activation
                    .context
                    .load_manager
                    .handle_for_loader_info(loader_info)
                    == Some(completed_handle)
                    && activation
                        .context
                        .load_manager
                        .get_loader(completed_handle)
                        .is_some_and(|loader| {
                            loader.status() == crate::loader::LoaderStatus::Succeeded
                        })
                    && activation.context.post_frame_callbacks.is_empty();
                assert!(completed_entry_rebound);
                assert_ne!(completed_handle, restored_handle);
                (
                    dynamic_units,
                    bootstrap_was_inert,
                    restored_handle,
                    callback_rebound && completed_entry_rebound,
                )
            });
        let (units_before_dynamic, dynamic_units) = dynamic_units;
        let added = dynamic_units
            .iter()
            .filter(|unit| {
                !units_before_dynamic
                    .iter()
                    .any(|previous| previous.id == unit.id)
            })
            .collect::<Vec<_>>();
        assert!(!added.is_empty(), "dynamic SWF should register its ABC");
        assert!(
            added
                .iter()
                .all(|unit| unit.domain_id == loader.movie_domain_id)
        );
        assert!(bootstrap_was_inert);
        assert!(callback_rebound);
        assert_ne!(restored_handle, loader.handle);
        let before_second_restore = player.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .unwrap()
                    .current_frame(),
            )
        });
        let second_restore = player.restore_runtime_archive(&archive, &"b".repeat(64));
        assert!(
            matches!(
                second_restore,
                Err(crate::player_state::PlayerStateOperationError::Restore(
                    crate::player_state::PlayerStateRestoreError::UnsupportedRuntimeNode
                ))
            ),
            "second restore returned {second_restore:?}"
        );
        let after_second_restore = player.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .unwrap()
                    .current_frame(),
            )
        });
        assert_eq!(after_second_restore, before_second_restore);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn movie_clip_stage_object_cold_restores_timeline_character_and_cursor() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/from_shumway/timeline/timeline_loop/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        while !player.preload(&mut ExecutionLimit::none()) {}
        let header = player.snapshot_state_header().unwrap();
        player.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .expect("timeline test SWF should have a root MovieClip");
            let movie = root.movie();
            let template = (1..=u16::MAX)
                .find_map(|id| {
                    context
                        .library
                        .library_for_movie(movie)
                        .and_then(|library| library.character_by_id(id))
                        .and_then(|character| match character {
                            crate::character::Character::MovieClip(movie_clip) => Some(movie_clip),
                            _ => None,
                        })
                })
                .expect("timeline test SWF should contain a DefineSprite character");
            let character_id = template.id();
            let clip = template.instantiate(context.gc_context);
            clip.set_current_frame(1);
            clip.set_tag_stream_position(0);
            clip.stop(context);
            let stage_object = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                clip.into(),
                context.avm2.classes().movieclip,
            );
            clip.set_object2(context, stage_object);
            let nested = crate::display_object::MovieClip::new(movie, context.gc_context);
            let nested_object = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                nested.into(),
                context.avm2.classes().movieclip,
            );
            nested.set_object2(context, nested_object);
            nested.set_depth(10);
            nested.stop(context);
            nested.set_parent(context, Some(clip.into()));
            nested_object.set_dynamic_property(
                AvmString::new_utf8(context.gc_context, "timelineNestedValue"),
                crate::avm2::Value::Integer(73),
                context.gc_context,
            );
            clip.replace_at_depth(context, nested.into(), 10);
            let graphic_template = (1..=u16::MAX)
                .find_map(|id| {
                    context
                        .library
                        .library_for_movie(movie)
                        .and_then(|library| library.character_by_id(id))
                        .and_then(|character| match character {
                            crate::character::Character::Graphic(graphic) => Some(graphic),
                            _ => None,
                        })
                })
                .expect("timeline fixture should contain a character-backed Shape");
            let graphic = graphic_template.instantiate(context.gc_context);
            let graphic_object = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                graphic.into(),
                context.avm2.classes().shape,
            );
            graphic.set_object2(context, graphic_object);
            graphic.set_depth(20);
            graphic.set_visible(context, false);
            graphic.set_name(
                context.gc_context,
                AvmString::new_utf8(context.gc_context, "checkpointShape"),
            );
            graphic.set_parent(context, Some(clip.into()));
            clip.replace_at_depth(context, graphic.into(), 20);
            stage_object.set_dynamic_property(
                AvmString::new_utf8(context.gc_context, "timelineCheckpointValue"),
                crate::avm2::Value::Integer(991),
                context.gc_context,
            );

            let mut builder = PlayerStateGraphBuilder::new("c".repeat(64), header.clone());
            let root_node = crate::avm2::player_state::snapshot_object_root(
                stage_object.into(),
                context,
                &mut builder,
            )
            .unwrap();
            builder.add_root(root_node);
            let archive = builder.finish().unwrap();
            assert_eq!(
                archive.version,
                crate::player_state::PLAYER_STATE_ARCHIVE_VERSION
            );
            let timeline_node = archive
                .nodes
                .iter()
                .find(|node| node.type_tag == "ruffle.avm2.movie_clip_stage_object.v1")
                .expect("timeline StageObject should be archived");
            assert_eq!(
                timeline_node.payload["character_id"].as_u64(),
                Some(u64::from(character_id))
            );
            assert_eq!(timeline_node.payload["current_frame"].as_u64(), Some(1));

            let codecs =
                crate::avm2::player_state::player_state_node_codecs(context, &archive).unwrap();
            let codec_refs = codecs
                .iter()
                .map(|codec| codec.as_ref())
                .collect::<Vec<_>>();
            let mut restore_shells = Vec::new();
            let graph = restore_player_state_graph(
                &archive,
                context.gc_context,
                &mut restore_shells,
                &codec_refs,
            )
            .unwrap();
            let restored = crate::avm2::player_state::restore_object_root(&graph, root_node)
                .unwrap()
                .as_stage_object()
                .expect("timeline StageObject should cold-restore");
            let restored_clip = restored
                .display_object()
                .as_movie_clip()
                .expect("timeline character should restore as a MovieClip");
            assert_eq!(restored_clip.id(), character_id);
            assert_eq!(restored_clip.current_frame(), 1);
            assert_eq!(restored_clip.tag_stream_position(), 0);
            assert!(!restored_clip.playing());
            let timeline_record = archive
                .nodes
                .iter()
                .find(|node| node.id == root_node)
                .expect("timeline node should have a runtime record");
            let timeline_children = timeline_record.payload["children"]
                .as_array()
                .expect("schema-14 timeline children should be recorded");
            restore_display_child_records(
                context,
                restored.display_object(),
                timeline_children,
                &graph,
            )
            .unwrap();
            let nested = restored_clip
                .iter_render_list()
                .next()
                .expect("nested MovieClip child should be restored");
            assert!(matches!(nested, DisplayObject::MovieClip(_)));
            assert!(matches!(
                nested
                    .object2()
                    .unwrap()
                    .get_dynamic_property(AvmString::new_utf8(
                        context.gc_context,
                        "timelineNestedValue",
                    )),
                Some(crate::avm2::Value::Integer(73))
            ));
            let restored_graphic = restored_clip
                .iter_render_list()
                .find(|child| matches!(child, DisplayObject::Graphic(_)))
                .expect("static Shape child should be restored");
            assert!(!restored_graphic.visible());
            assert_eq!(
                restored_graphic
                    .name()
                    .map(|name| name.as_wstr().to_utf8_lossy())
                    .as_deref(),
                Some("checkpointShape")
            );
            assert!(restored_graphic.object2().is_some());
            assert!(matches!(
                restored.get_dynamic_property(AvmString::new_utf8(
                    context.gc_context,
                    "timelineCheckpointValue",
                )),
                Some(crate::avm2::Value::Integer(991))
            ));

            let mut legacy_archive = archive.clone();
            legacy_archive.version = 13;
            let legacy_node = legacy_archive
                .nodes
                .iter_mut()
                .find(|node| node.id == root_node)
                .unwrap();
            legacy_node.strong_refs.clear();
            let payload = legacy_node.payload.as_object_mut().unwrap();
            payload.remove("class");
            payload.remove("character_id");
            payload.remove("current_frame");
            payload.remove("tag_stream_position");
            payload.remove("children");
            legacy_archive.validate().unwrap();
            let legacy_codecs =
                crate::avm2::player_state::player_state_node_codecs(context, &legacy_archive)
                    .unwrap();
            let legacy_codec_refs = legacy_codecs
                .iter()
                .map(|codec| codec.as_ref())
                .collect::<Vec<_>>();
            restore_shells.clear();
            let legacy_graph = restore_player_state_graph(
                &legacy_archive,
                context.gc_context,
                &mut restore_shells,
                &legacy_codec_refs,
            )
            .unwrap();
            let legacy_clip =
                crate::avm2::player_state::restore_object_root(&legacy_graph, root_node)
                    .unwrap()
                    .as_stage_object()
                    .unwrap()
                    .display_object()
                    .as_movie_clip()
                    .unwrap();
            assert_eq!(legacy_clip.id(), 0);
            assert_eq!(legacy_clip.current_frame(), 0);
        });
    }

    #[cfg(feature = "serde")]
    #[test]
    fn movie_clip_stage_object_cold_restores_custom_symbol_class_without_constructor() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/movieclip_symbol_constr/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        player.set_is_playing(true);
        player.run_frame();
        player.set_is_playing(false);
        let header = player.snapshot_state_header().unwrap();
        player.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .expect("symbol-class test SWF should have a root MovieClip");
            let template = (1..=u16::MAX)
                .find_map(|id| {
                    context
                        .library
                        .library_for_movie(root.movie())
                        .and_then(|library| library.character_by_id(id))
                        .and_then(|character| match character {
                            crate::character::Character::MovieClip(movie_clip)
                                if movie_clip.avm2_class().is_some() =>
                            {
                                Some(movie_clip)
                            }
                            _ => None,
                        })
                })
                .expect("fixture should bind CustomClip to a MovieClip character");
            let class = template.avm2_class().unwrap();
            let clip = template.instantiate(context.gc_context);
            let stage_object = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                clip.into(),
                class,
            );
            clip.set_object2(context, stage_object);
            clip.set_avm2_class(context.gc_context, Some(class));
            clip.set_current_frame(1);
            clip.set_tag_stream_position(0);
            clip.stop(context);
            let mut builder = PlayerStateGraphBuilder::new("d".repeat(64), header.clone());
            let root_node = crate::avm2::player_state::snapshot_object_root(
                stage_object.into(),
                context,
                &mut builder,
            )
            .unwrap();
            builder.add_root(root_node);
            let archive = builder.finish().unwrap();
            let movie_clip_node = archive
                .nodes
                .iter()
                .find(|node| node.type_tag == "ruffle.avm2.movie_clip_stage_object.v1")
                .unwrap();
            assert_eq!(movie_clip_node.payload["class"]["kind"], "abc");
            let codecs =
                crate::avm2::player_state::player_state_node_codecs(context, &archive).unwrap();
            let codec_refs = codecs
                .iter()
                .map(|codec| codec.as_ref())
                .collect::<Vec<_>>();
            let mut restore_shells = Vec::new();
            let graph = restore_player_state_graph(
                &archive,
                context.gc_context,
                &mut restore_shells,
                &codec_refs,
            )
            .unwrap();
            let restored = crate::avm2::player_state::restore_object_root(&graph, root_node)
                .unwrap()
                .as_stage_object()
                .expect("custom MovieClip StageObject should cold-restore");
            let restored_clip = restored.display_object().as_movie_clip().unwrap();
            assert_eq!(restored_clip.id(), template.id());
            assert_eq!(
                restored.base().instance_class(),
                class.inner_class_definition()
            );
            assert_eq!(restored_clip.avm2_class(), Some(class));
        });
    }

    #[cfg(feature = "serde")]
    #[test]
    fn movie_clip_child_cold_restores_static_text_field_character() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/statictext_text/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        while !player.preload(&mut ExecutionLimit::none()) {}
        let header = player.snapshot_state_header().unwrap();
        player.mutate_with_update_context(|context| {
            let movie = context
                .stage
                .root_clip()
                .expect("static-text fixture should have a root MovieClip")
                .movie();
            let text_template = (1..=u16::MAX)
                .find_map(|id| {
                    context
                        .library
                        .library_for_movie(movie)
                        .and_then(|library| library.character_by_id(id))
                        .and_then(|character| match character {
                            crate::character::Character::Text(text) => Some(text),
                            _ => None,
                        })
                })
                .expect("static-text fixture should contain a static TextField character");
            let parent = crate::display_object::MovieClip::new(movie, context.gc_context);
            let parent_object = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                parent.into(),
                context.avm2.classes().movieclip,
            );
            parent.set_object2(context, parent_object);
            let text = text_template.instantiate(context.gc_context);
            let text_object = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                text.into(),
                context.avm2.classes().textfield,
            );
            text.set_object2(context, text_object);
            text.set_depth(12);
            text.set_visible(context, false);
            text.set_name(
                context.gc_context,
                AvmString::new_utf8(context.gc_context, "checkpointText"),
            );
            text.set_parent(context, Some(parent.into()));
            parent.replace_at_depth(context, text.into(), 12);

            let video =
                crate::display_object::Video::new(context.gc_context, movie, 192, 108, None);
            let video_object = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                video.into(),
                context.avm2.classes().video,
            );
            video.restore_avm2_stage_object(video_object, context.gc_context);
            video.set_depth(13);
            video.set_name(
                context.gc_context,
                AvmString::new_utf8(context.gc_context, "checkpointVideo"),
            );
            video.set_parent(context, Some(parent.into()));
            parent.replace_at_depth(context, video.into(), 13);

            let mut builder = PlayerStateGraphBuilder::new("e".repeat(64), header.clone());
            let root_node = crate::avm2::player_state::snapshot_object_root(
                parent_object.into(),
                context,
                &mut builder,
            )
            .unwrap();
            builder.add_root(root_node);
            let archive = builder.finish().unwrap();
            assert!(
                archive
                    .nodes
                    .iter()
                    .any(|node| node.type_tag == "ruffle.avm2.character_stage_object.v1")
            );
            assert!(archive.nodes.iter().any(|node| {
                node.type_tag == "ruffle.avm2.character_stage_object.v1"
                    && node.payload["display_kind"] == "video"
                    && node.payload["video_state"]
                        == serde_json::json!({"width":192,"height":108,"net_stream_node":null,"source_kind":"unconnected","swf_frame":null})
            }));
            let mut legacy_video_archive = archive.clone();
            legacy_video_archive.version = 62;
            for node in &mut legacy_video_archive.nodes {
                if node.payload["display_kind"] == "video" {
                    let video_state = node.payload["video_state"].as_object_mut().unwrap();
                    video_state.remove("source_kind");
                    video_state.remove("swf_frame");
                }
            }
            assert!(legacy_video_archive.validate().is_ok());
            let codecs =
                crate::avm2::player_state::player_state_node_codecs(context, &archive).unwrap();
            let codec_refs = codecs
                .iter()
                .map(|codec| codec.as_ref())
                .collect::<Vec<_>>();
            let mut restore_shells = Vec::new();
            let graph = restore_player_state_graph(
                &archive,
                context.gc_context,
                &mut restore_shells,
                &codec_refs,
            )
            .unwrap();
            let restored_parent = crate::avm2::player_state::restore_object_root(&graph, root_node)
                .unwrap()
                .as_stage_object()
                .unwrap()
                .display_object();
            let parent_children = archive
                .nodes
                .iter()
                .find(|node| node.id == root_node)
                .unwrap()
                .payload["children"]
                .as_array()
                .unwrap();
            assert!(
                crate::avm2::player_state::validate_display_child_records(parent_children).is_ok()
            );
            restore_display_child_records(context, restored_parent, parent_children, &graph)
                .unwrap();
            let restored_text = restored_parent
                .as_movie_clip()
                .unwrap()
                .iter_render_list()
                .next()
                .expect("static TextField child should be restored");
            assert!(matches!(restored_text, DisplayObject::Text(_)));
            assert_eq!(restored_text.id(), text_template.id());
            assert!(!restored_text.visible());
            assert_eq!(
                restored_text
                    .name()
                    .map(|name| name.as_wstr().to_utf8_lossy())
                    .as_deref(),
                Some("checkpointText")
            );
            assert!(restored_text.object2().is_some());
            let restored_video = restored_parent
                .as_movie_clip()
                .unwrap()
                .iter_render_list()
                .nth(1)
                .expect("unconnected Video child should be restored");
            let DisplayObject::Video(restored_video) = restored_video else {
                panic!("second child should be the restored Video");
            };
            assert_eq!(
                restored_video.snapshot_unconnected_state(),
                Some((192, 108))
            );
            assert_eq!(
                restored_video
                    .name()
                    .map(|name| name.as_wstr().to_utf8_lossy())
                    .as_deref(),
                Some("checkpointVideo")
            );
            let restored_video_stage = crate::avm2::player_state::restore_object_root(
                &graph,
                NodeId::from_u32(parent_children[1]["node_id"].as_u64().unwrap() as u32).unwrap(),
            )
            .unwrap()
            .as_stage_object()
            .unwrap();
            assert!(crate::avm2::object::Object::ptr_eq(
                restored_video.object2().unwrap(),
                restored_video_stage
            ));
        });
    }

    #[cfg(feature = "serde")]
    #[test]
    fn simple_button_cold_restores_state_children_and_identity() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/button_hittest/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        while !player.preload(&mut ExecutionLimit::none()) {}
        player.set_is_playing(true);
        player.run_frame();
        player.set_is_playing(false);
        let header = player.snapshot_state_header().unwrap();
        player.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .expect("button fixture should have a root MovieClip");
            let button = root
                .as_movie_clip()
                .expect("button fixture root should be a MovieClip")
                .iter_render_list()
                .find_map(|child| child.as_avm2_button())
                .expect("button fixture should place an AVM2 SimpleButton");
            button.set_state(context, crate::display_object::ButtonState::Over);
            button.set_button_tracking(crate::display_object::ButtonTracking::Menu);
            button.set_use_hand_cursor(false);
            let button_stage = button
                .object2()
                .expect("SimpleButton should have an AVM2 StageObject");
            assert!(button.is_restorable_state());
            assert_ne!(button.id(), 0);
            assert_eq!(
                button_stage.base().instance_class(),
                context.avm2.classes().simplebutton.inner_class_definition()
            );
            assert!(button_stage.base().proto().is_some_and(|prototype| {
                crate::avm2::object::Object::ptr_eq(
                    prototype,
                    context.avm2.classes().simplebutton.prototype(),
                )
            }));
            let mut builder = PlayerStateGraphBuilder::new("f".repeat(64), header.clone());
            let root_node = crate::avm2::player_state::snapshot_object_root(
                button_stage.into(),
                context,
                &mut builder,
            )
            .unwrap();
            builder.add_root(root_node);
            let archive = builder.finish().unwrap();
            assert_eq!(
                archive.version,
                crate::player_state::PLAYER_STATE_ARCHIVE_VERSION
            );
            let button_record = archive
                .nodes
                .iter()
                .find(|node| node.id == root_node)
                .expect("archive should contain its SimpleButton root");
            let state_child_kinds = ["up", "over", "down", "hit_test"]
                .into_iter()
                .filter_map(|field| button_record.payload["states"][field]["display_kind"].as_str())
                .collect::<Vec<_>>();
            assert!(
                state_child_kinds
                    .iter()
                    .any(|kind| matches!(*kind, "graphic" | "morph_shape")),
                "button fixture should exercise shape-backed state children: {state_child_kinds:?}"
            );
            assert!(
                crate::avm2::player_state::validate_simple_button_stage_object_edges(
                    &button_record.payload,
                    &button_record.strong_refs,
                    &button_record.weak_refs,
                )
            );
            let mut malformed_payload = button_record.payload.clone();
            malformed_payload["states"]["up"]["node_id"] = serde_json::json!(u32::MAX as u64 + 1);
            assert!(
                !crate::avm2::player_state::validate_simple_button_stage_object_edges(
                    &malformed_payload,
                    &button_record.strong_refs,
                    &button_record.weak_refs,
                )
            );
            let codecs =
                crate::avm2::player_state::player_state_node_codecs(context, &archive).unwrap();
            let codec_refs = codecs
                .iter()
                .map(|codec| codec.as_ref())
                .collect::<Vec<_>>();
            let mut restore_shells = Vec::new();
            let graph = restore_player_state_graph(
                &archive,
                context.gc_context,
                &mut restore_shells,
                &codec_refs,
            )
            .unwrap();
            let restored_button = crate::avm2::player_state::restore_object_root(&graph, root_node)
                .unwrap()
                .as_stage_object()
                .expect("SimpleButton should cold-restore as a StageObject");
            let restored_button_display = restored_button
                .display_object()
                .as_avm2_button()
                .expect("restored display object should be a SimpleButton");
            crate::avm2::player_state::restore_simple_button_stage_object_runtime_state(
                context,
                restored_button,
                &button_record.payload,
                &graph,
            )
            .unwrap();
            assert_eq!(
                restored_button_display.state(),
                crate::display_object::ButtonState::Over
            );
            assert_eq!(
                restored_button_display.button_tracking(),
                crate::display_object::ButtonTracking::Menu
            );
            assert!(restored_button_display.enabled());
            assert!(!restored_button_display.use_hand_cursor());
            for (field, state) in [
                ("up", swf::ButtonState::UP),
                ("over", swf::ButtonState::OVER),
                ("down", swf::ButtonState::DOWN),
                ("hit_test", swf::ButtonState::HIT_TEST),
            ] {
                let child_id = button_record.payload["states"][field]["node_id"]
                    .as_u64()
                    .and_then(|id| u32::try_from(id).ok())
                    .and_then(NodeId::from_u32)
                    .expect("button state should have an archived child node");
                let expected = crate::avm2::player_state::restore_object_root(&graph, child_id)
                    .unwrap()
                    .as_stage_object()
                    .expect("button state node should restore as a StageObject");
                let restored = restored_button_display
                    .get_state_child(state)
                    .and_then(|child| child.object2())
                    .expect("restored SimpleButton should retain each state child");
                assert!(crate::avm2::object::Object::ptr_eq(restored, expected));
                let restored_display = restored.display_object();
                let state_record = &button_record.payload["states"][field];
                assert_eq!(
                    restored_display.depth(),
                    state_record["depth"].as_i64().unwrap() as i32
                );
                assert_eq!(
                    restored_display.visible(),
                    state_record["visible"].as_bool().unwrap()
                );
                let restored_matrix = restored_display.base().matrix();
                let saved_matrix = state_record["matrix"].as_array().unwrap();
                assert_eq!(restored_matrix.a, saved_matrix[0].as_f64().unwrap() as f32);
                assert_eq!(restored_matrix.b, saved_matrix[1].as_f64().unwrap() as f32);
                assert_eq!(restored_matrix.c, saved_matrix[2].as_f64().unwrap() as f32);
                assert_eq!(restored_matrix.d, saved_matrix[3].as_f64().unwrap() as f32);
                assert_eq!(
                    restored_matrix.tx.get(),
                    saved_matrix[4].as_i64().unwrap() as i32
                );
                assert_eq!(
                    restored_matrix.ty.get(),
                    saved_matrix[5].as_i64().unwrap() as i32
                );
                if state == swf::ButtonState::OVER {
                    assert!(restored_display.parent().is_some_and(|parent| {
                        DisplayObject::ptr_eq(parent, restored_button_display.into())
                    }));
                }
            }
        });
    }

    #[cfg(feature = "serde")]
    #[test]
    fn full_runtime_archive_cold_restores_rooted_simple_button() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/button_hittest/test.swf");
        let swf_hash = "b".repeat(64);
        let make_player = || {
            let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
            PlayerBuilder::new()
                .with_movie(movie)
                .with_autoplay(false)
                .build()
        };

        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        let (unit_id, script_index) = source.mutate_with_update_context(|context| {
            let button = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .expect("button fixture should have a root MovieClip")
                .iter_render_list()
                .find_map(|child| child.as_avm2_button())
                .expect("button fixture should place an AVM2 SimpleButton");
            button.set_button_tracking(crate::display_object::ButtonTracking::Menu);
            button.set_enabled(context, false);
            button.set_state(context, crate::display_object::ButtonState::Over);
            button.set_use_hand_cursor(false);
            let button_stage = button
                .object2()
                .expect("SimpleButton should have an AVM2 StageObject");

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
                for script_index in 0..unit.abc().scripts.len() as u32 {
                    let Some(script) = unit.get_script(script_index as usize) else {
                        continue;
                    };
                    if script.domain().is_playerglobals_domain(&context.avm2) {
                        continue;
                    }
                    let Avm2Object::ScriptObject(global) = script.global_object_for_snapshot()
                    else {
                        continue;
                    };
                    global.set_dynamic_property(
                        AvmString::new_utf8(context.gc_context, "checkpointButton"),
                        crate::avm2::Value::Object(button_stage.into()),
                        context.gc_context,
                    );
                    return (unit_record.id, script_index);
                }
            }
            panic!("button fixture should expose an application Script global")
        });

        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        let button_record = archive
            .nodes
            .iter()
            .find(|node| node.type_tag == "ruffle.avm2.simple_button_stage_object.v1")
            .expect("full Player archive should include its rooted SimpleButton");
        assert_eq!(button_record.payload["state"], "over");
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        drop(source);

        let mut late_display_failure_json = serde_json::to_value(&archive).unwrap();
        late_display_failure_json["drag_object"] = serde_json::json!({
            "target": {
                "anchor": "stage",
                "segments": [{
                    "depth": 1234,
                    "name": null,
                    "kind": "movie_clip",
                }],
            },
            "target_node_id": null,
            "detached_root_state": null,
            "last_mouse_position_twips": [0, 0],
            "lock_center": false,
            "constraint_twips": [0, 0, 0, 0],
        });
        let late_display_failure_archive =
            PlayerStateArchive::from_json(&serde_json::to_vec(&late_display_failure_json).unwrap())
                .expect("missing drag target should fail after display-tree restore");
        let late_failure_player = make_player();
        let mut late_failure_target = late_failure_player.lock().unwrap();
        while !late_failure_target.preload(&mut ExecutionLimit::none()) {}
        let (root_handle, root_frame, root_tag_position, root_playing) = late_failure_target
            .mutate_with_update_context(|context| {
                let root = context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .expect("preloaded target should have a root MovieClip");
                assert_eq!(root.num_children(), 0);
                (
                    crate::display_object::MovieClipHandle::stash(context, root),
                    root.current_frame(),
                    root.tag_stream_position(),
                    root.playing(),
                )
            });
        assert!(
            late_failure_target
                .restore_runtime_archive(&late_display_failure_archive, &swf_hash)
                .is_err()
        );
        assert!(late_failure_target.mutate_with_update_context(|context| {
            let root = root_handle.fetch(context);
            context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .is_some_and(|restored_root| {
                    std::ptr::eq(restored_root.as_ptr(), root.as_ptr())
                        && restored_root.num_children() == 0
                        && restored_root.current_frame() == root_frame
                        && restored_root.tag_stream_position() == root_tag_position
                        && restored_root.playing() == root_playing
                })
        }));

        let restored_player = make_player();
        let mut restored = restored_player.lock().unwrap();
        while !restored.preload(&mut ExecutionLimit::none()) {}
        restored.set_is_playing(true);
        restored.run_frame();
        restored.set_is_playing(false);
        let mut invalid_button_archive = archive.clone();
        let invalid_button = invalid_button_archive
            .nodes
            .iter_mut()
            .find(|node| node.type_tag == "ruffle.avm2.simple_button_stage_object.v1")
            .expect("archive should contain its SimpleButton node");
        invalid_button.payload["character_id"] = serde_json::json!(u16::MAX);
        assert!(invalid_button_archive.validate_swf(&swf_hash).is_ok());
        assert!(restored.mutate_with_update_context(|context| {
            let movie = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .unwrap()
                .movie();
            context
                .library
                .library_for_movie(movie)
                .and_then(|library| library.character_by_id(u16::MAX))
                .is_none()
        }));
        let target_before = restored.mutate_with_update_context(|context| {
            let unit = context
                .avm2
                .translation_unit_by_id(context.gc_context, unit_id)
                .expect("target application TranslationUnit should be present");
            let script = unit
                .get_script(script_index as usize)
                .expect("target application Script should be present");
            let Avm2Object::ScriptObject(global) = script.global_object_for_snapshot() else {
                panic!("target application Script global should be a ScriptObject");
            };
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .unwrap()
                    .current_frame(),
                global
                    .get_dynamic_property(AvmString::new_utf8(
                        context.gc_context,
                        "checkpointButton",
                    ))
                    .is_some(),
            )
        });
        assert!(!target_before.3);
        let invalid_button_result =
            restored.restore_runtime_archive(&invalid_button_archive, &swf_hash);
        assert!(
            matches!(
                invalid_button_result,
                Err(crate::player_state::PlayerStateOperationError::Restore(
                    PlayerStateRestoreError::UnsupportedRuntimeNode
                ))
            ),
            "unexpected restore error: {invalid_button_result:?}"
        );
        let target_after = restored.mutate_with_update_context(|context| {
            let unit = context
                .avm2
                .translation_unit_by_id(context.gc_context, unit_id)
                .expect("target application TranslationUnit should remain present");
            let script = unit
                .get_script(script_index as usize)
                .expect("target application Script should remain present");
            let Avm2Object::ScriptObject(global) = script.global_object_for_snapshot() else {
                panic!("target application Script global should remain a ScriptObject");
            };
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .unwrap()
                    .current_frame(),
                global
                    .get_dynamic_property(AvmString::new_utf8(
                        context.gc_context,
                        "checkpointButton",
                    ))
                    .is_some(),
            )
        });
        assert_eq!(target_after, target_before);
        let mut invalid_character_archive = archive.clone();
        let invalid_character = invalid_character_archive
            .nodes
            .iter_mut()
            .find(|node| {
                node.type_tag == "ruffle.avm2.character_stage_object.v1"
                    && node.payload["display_kind"] != "video"
            })
            .expect("button fixture should include a character-backed state child");
        invalid_character.payload["character_id"] = serde_json::json!(u16::MAX);
        assert!(invalid_character_archive.validate_swf(&swf_hash).is_ok());
        assert!(matches!(
            restored.preflight_target_display_characters(&invalid_character_archive),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        let invalid_character_result =
            restored.restore_runtime_archive(&invalid_character_archive, &swf_hash);
        assert!(
            matches!(
                invalid_character_result,
                Err(crate::player_state::PlayerStateOperationError::Restore(
                    PlayerStateRestoreError::UnsupportedRuntimeNode
                ))
            ),
            "unexpected restore error: {invalid_character_result:?}"
        );
        let target_after_character = restored.mutate_with_update_context(|context| {
            let unit = context
                .avm2
                .translation_unit_by_id(context.gc_context, unit_id)
                .expect("target application TranslationUnit should remain present");
            let script = unit
                .get_script(script_index as usize)
                .expect("target application Script should remain present");
            let Avm2Object::ScriptObject(global) = script.global_object_for_snapshot() else {
                panic!("target application Script global should remain a ScriptObject");
            };
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .unwrap()
                    .current_frame(),
                global
                    .get_dynamic_property(AvmString::new_utf8(
                        context.gc_context,
                        "checkpointButton",
                    ))
                    .is_some(),
            )
        });
        assert_eq!(target_after_character, target_before);
        restored
            .restore_runtime_archive(&archive, &swf_hash)
            .expect("full Player restore should retain the rooted SimpleButton graph");

        let restored_button_checks_pass = restored.mutate_with_update_context(|context| {
            let unit = context
                .avm2
                .translation_unit_by_id(context.gc_context, unit_id)
                .expect("restored application TranslationUnit should be present");
            let script = unit
                .get_script(script_index as usize)
                .expect("restored application Script should be present");
            let Avm2Object::ScriptObject(global) = script.global_object_for_snapshot() else {
                panic!("restored application Script global should be a ScriptObject");
            };
            let Some(crate::avm2::Value::Object(button_object)) = global
                .get_dynamic_property(AvmString::new_utf8(context.gc_context, "checkpointButton"))
            else {
                panic!("restored Script global should retain the SimpleButton reference");
            };
            let button_stage = button_object
                .as_stage_object()
                .expect("global reference should restore as a StageObject");
            let button = button_stage
                .display_object()
                .as_avm2_button()
                .expect("global reference should restore as a SimpleButton");
            assert_eq!(button.state(), crate::display_object::ButtonState::Over);
            assert_eq!(
                button.button_tracking(),
                crate::display_object::ButtonTracking::Menu
            );
            assert!(!button.enabled());
            assert!(!button.use_hand_cursor());
            for state in [
                swf::ButtonState::UP,
                swf::ButtonState::OVER,
                swf::ButtonState::DOWN,
                swf::ButtonState::HIT_TEST,
            ] {
                let child = button
                    .get_state_child(state)
                    .expect("restored SimpleButton should retain every state child");
                assert!(child.object2().is_some());
                if state == swf::ButtonState::OVER {
                    assert!(child.parent().is_some_and(|parent| {
                        DisplayObject::ptr_eq(parent, button_stage.display_object())
                    }));
                }
            }
            button.is_restorable_state()
        });
        assert!(restored_button_checks_pass);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn full_runtime_archive_cold_restores_custom_simple_button_subclass() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/simplebutton_symbolclass/test.swf");
        let swf_hash = "d".repeat(64);
        let make_player = || {
            PlayerBuilder::new()
                .with_movie(crate::tag_utils::movie_from_path(&movie_path, None).unwrap())
                .with_autoplay(false)
                .build()
        };
        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        source.mutate_with_update_context(|context| {
            let button = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .unwrap()
                .iter_render_list()
                .find_map(|child| child.as_avm2_button())
                .expect("SymbolClass fixture should place its custom SimpleButton");
            let stage_object = button.object2().unwrap();
            let class = stage_object.base().instance_class();
            assert!(
                class.has_class_in_chain(
                    context.avm2.classes().simplebutton.inner_class_definition()
                )
            );
            assert_ne!(
                class,
                context.avm2.classes().simplebutton.inner_class_definition()
            );
        });
        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        let button_record = archive
            .nodes
            .iter()
            .find(|node| node.type_tag == "ruffle.avm2.simple_button_stage_object.v1")
            .expect("archive should contain its custom SimpleButton");
        assert_eq!(button_record.payload["class"]["kind"], "abc");
        assert_eq!(
            button_record.strong_refs.first().copied(),
            button_record.payload["class"]["node_id"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
        );
        let mut malformed_class = archive.clone();
        let malformed_button = malformed_class
            .nodes
            .iter_mut()
            .find(|node| node.type_tag == "ruffle.avm2.simple_button_stage_object.v1")
            .unwrap();
        malformed_button.payload["class"]["node_id"] = serde_json::json!(u32::MAX);
        assert!(
            !crate::avm2::player_state::validate_simple_button_stage_object_edges(
                &malformed_button.payload,
                &malformed_button.strong_refs,
                &malformed_button.weak_refs,
            )
        );
        for field in ["up", "over", "down", "hit_test"] {
            let child_id = button_record.payload["states"][field]["node_id"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
                .unwrap_or_else(|| panic!("custom button should archive its {field} child"));
            assert!(archive.nodes.iter().any(|node| node.id == child_id));
        }
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        drop(source);

        let restored_player = make_player();
        let mut restored = restored_player.lock().unwrap();
        while !restored.preload(&mut ExecutionLimit::none()) {}
        restored
            .restore_runtime_archive(&archive, &swf_hash)
            .unwrap();
    }

    #[cfg(feature = "serde")]
    #[test]
    fn movie_clip_child_cold_restores_static_bitmap_character() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/bitmap_timeline/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        while !player.preload(&mut ExecutionLimit::none()) {}
        let header = player.snapshot_state_header().unwrap();
        player.mutate_with_update_context(|context| {
            let movie = context
                .stage
                .root_clip()
                .expect("bitmap fixture should have a root MovieClip")
                .movie();
            let (character_id, template) = (1..=u16::MAX)
                .find_map(|id| {
                    context
                        .library
                        .library_for_movie(movie)
                        .and_then(|library| library.character_by_id(id))
                        .and_then(|character| match character {
                            crate::character::Character::Bitmap(bitmap) => Some((id, bitmap)),
                            _ => None,
                        })
                })
                .expect("bitmap fixture should contain a Bitmap character");
            let parent = crate::display_object::MovieClip::new(movie, context.gc_context);
            let parent_object = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                parent.into(),
                context.avm2.classes().movieclip,
            );
            parent.set_object2(context, parent_object);
            let bitmap = crate::display_object::Bitmap::new(
                context.gc_context,
                character_id,
                template.compressed().decode().unwrap(),
                movie,
            );
            bitmap.set_avm2_bitmapdata_class(context.gc_context, template.avm2_class());
            bitmap.set_smoothing(false);
            bitmap.set_pixel_snapping(ruffle_render::bitmap::PixelSnapping::Never);
            let bitmap_object = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                bitmap.into(),
                context.avm2.classes().bitmap,
            );
            bitmap.set_object2(context, bitmap_object);
            bitmap.set_depth(7);
            bitmap.set_visible(context, false);
            bitmap.set_name(
                context.gc_context,
                AvmString::new_utf8(context.gc_context, "checkpointBitmap"),
            );
            bitmap.set_parent(context, Some(parent.into()));
            parent.replace_at_depth(context, bitmap.into(), 7);

            let mut builder = PlayerStateGraphBuilder::new("d".repeat(64), header.clone());
            let root_node = crate::avm2::player_state::snapshot_object_root(
                parent_object.into(),
                context,
                &mut builder,
            )
            .unwrap();
            builder.add_root(root_node);
            let archive = builder.finish().unwrap();
            let bitmap_node = archive
                .nodes
                .iter()
                .find(|node| {
                    node.type_tag == "ruffle.avm2.character_stage_object.v1"
                        && node.payload["display_kind"] == "bitmap"
                })
                .expect("Bitmap node should be present in the runtime graph");
            assert_eq!(
                archive.version,
                crate::player_state::PLAYER_STATE_ARCHIVE_VERSION
            );
            assert!(crate::avm2::player_state::validate_bitmap_runtime_state(
                &bitmap_node.payload["bitmap_state"]
            ));
            let mut malformed_bitmap_state = bitmap_node.payload["bitmap_state"].clone();
            malformed_bitmap_state["pixel_snapping"] = serde_json::Value::String("invalid".into());
            assert!(!crate::avm2::player_state::validate_bitmap_runtime_state(
                &malformed_bitmap_state
            ));
            let codecs =
                crate::avm2::player_state::player_state_node_codecs(context, &archive).unwrap();
            let codec_refs = codecs
                .iter()
                .map(|codec| codec.as_ref())
                .collect::<Vec<_>>();
            let mut restore_shells = Vec::new();
            let graph = restore_player_state_graph(
                &archive,
                context.gc_context,
                &mut restore_shells,
                &codec_refs,
            )
            .unwrap();
            let restored_parent = crate::avm2::player_state::restore_object_root(&graph, root_node)
                .unwrap()
                .as_stage_object()
                .unwrap()
                .display_object();
            let parent_children = archive
                .nodes
                .iter()
                .find(|node| node.id == root_node)
                .unwrap()
                .payload["children"]
                .as_array()
                .unwrap();
            restore_display_child_records(context, restored_parent, parent_children, &graph)
                .unwrap();
            let restored_display = restored_parent
                .as_movie_clip()
                .unwrap()
                .iter_render_list()
                .next()
                .expect("Bitmap child should be restored");
            let bitmap_stage = restored_display
                .object2()
                .expect("restored Bitmap should have an AVM2 StageObject");
            crate::avm2::player_state::restore_character_stage_object_runtime_state(
                context,
                bitmap_stage,
                &bitmap_node.payload,
                &graph,
            )
            .unwrap();
            let restored_bitmap = match bitmap_stage.display_object() {
                DisplayObject::Bitmap(bitmap) => bitmap,
                _ => panic!("restored character should be a Bitmap"),
            };
            assert_eq!(restored_bitmap.id(), character_id);
            assert!(!restored_bitmap.smoothing());
            assert_eq!(
                restored_bitmap.pixel_snapping(),
                ruffle_render::bitmap::PixelSnapping::Never
            );
            let source_bitmap_data = bitmap.bitmap_data();
            let source_pixels = source_bitmap_data
                .read_area(
                    ruffle_render::bitmap::PixelRegion::for_whole_size(
                        source_bitmap_data.width(),
                        source_bitmap_data.height(),
                    ),
                    context.renderer,
                )
                .pixels()
                .to_vec();
            let restored_bitmap_data = restored_bitmap.bitmap_data();
            let restored_pixels = restored_bitmap_data
                .read_area(
                    ruffle_render::bitmap::PixelRegion::for_whole_size(
                        restored_bitmap_data.width(),
                        restored_bitmap_data.height(),
                    ),
                    context.renderer,
                )
                .pixels()
                .to_vec();
            assert_eq!(restored_pixels, source_pixels);
            assert!(!DisplayObject::Bitmap(restored_bitmap).visible());
            assert!(DisplayObject::Bitmap(restored_bitmap).object2().is_some());
            assert_eq!(
                DisplayObject::Bitmap(restored_bitmap)
                    .name()
                    .map(|name| name.as_wstr().to_utf8_lossy())
                    .as_deref(),
                Some("checkpointBitmap")
            );
            let changed_bitmap_data = crate::bitmap::bitmap_data::BitmapData::new(
                context.gc_context,
                1,
                1,
                true,
                0xff00ff00,
            );
            bitmap.set_bitmap_data(context, changed_bitmap_data);
            let mut rejected_builder = PlayerStateGraphBuilder::new("f".repeat(64), header.clone());
            assert!(matches!(
                crate::avm2::player_state::snapshot_object_root(
                    parent_object.into(),
                    context,
                    &mut rejected_builder
                ),
                Err(crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode)
            ));
        });
    }

    #[cfg(feature = "serde")]
    #[test]
    fn movie_clip_child_cold_restores_edit_text_value() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/edittext_width_height/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        while !player.preload(&mut ExecutionLimit::none()) {}
        let header = player.snapshot_state_header().unwrap();
        player.mutate_with_update_context(|context| {
            let movie = context
                .stage
                .root_clip()
                .expect("edit-text fixture should have a root MovieClip")
                .movie();
            let template = (1..=u16::MAX)
                .find_map(|id| {
                    context
                        .library
                        .library_for_movie(movie)
                        .and_then(|library| library.character_by_id(id))
                        .and_then(|character| match character {
                            crate::character::Character::EditText(edit_text) => Some(edit_text),
                            _ => None,
                        })
                })
                .expect("edit-text fixture should contain an EditText character");
            let parent = crate::display_object::MovieClip::new(movie, context.gc_context);
            let parent_object = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                parent.into(),
                context.avm2.classes().movieclip,
            );
            parent.set_object2(context, parent_object);
            let edit_text = template.instantiate(context.gc_context);
            edit_text.set_is_html(true);
            edit_text.set_text(
                crate::string::WStr::from_units(b"checkpoint value"),
                context,
            );
            let mut default_text_format = crate::html::TextFormat::empty();
            default_text_format.italic = Some(true);
            edit_text.set_new_text_format(default_text_format);
            let mut bold_text_format = crate::html::TextFormat::empty();
            bold_text_format.bold = Some(true);
            bold_text_format.color = Some(swf::Color::RED);
            edit_text.set_text_format(2, 8, bold_text_format, context);
            let mut underline_text_format = crate::html::TextFormat::empty();
            underline_text_format.underline = Some(true);
            underline_text_format.color = Some(swf::Color::BLUE);
            edit_text.set_text_format(9, 14, underline_text_format, context);
            edit_text.set_editable(false);
            edit_text.set_multiline(true, context);
            edit_text.set_has_background(true);
            edit_text.set_background_color(swf::Color::RED);
            edit_text.set_max_chars(128);
            edit_text.set_width(context, 240.0);
            edit_text.set_height(context, 48.0);
            edit_text.set_selection(Some(crate::display_object::TextSelection::for_range(2, 5)));
            let edit_text_object = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                edit_text.into(),
                context.avm2.classes().textfield,
            );
            edit_text.set_object2(context, edit_text_object);
            edit_text.set_depth(9);
            edit_text.set_parent(context, Some(parent.into()));
            parent.replace_at_depth(context, edit_text.into(), 9);

            let mut builder = PlayerStateGraphBuilder::new("e".repeat(64), header.clone());
            let root_node = crate::avm2::player_state::snapshot_object_root(
                parent_object.into(),
                context,
                &mut builder,
            )
            .unwrap();
            builder.add_root(root_node);
            let archive = builder.finish().unwrap();
            let edit_text_node = archive
                .nodes
                .iter()
                .find(|node| {
                    node.type_tag == "ruffle.avm2.character_stage_object.v1"
                        && node.payload["display_kind"] == "edit_text"
                })
                .expect("EditText node should be present in the runtime graph");
            assert!(
                edit_text_node.payload["edit_text_state"]["span_formats"]
                    .as_array()
                    .is_some_and(|spans| spans.len() >= 3)
            );
            assert!(crate::avm2::player_state::validate_edit_text_runtime_state(
                &edit_text_node.payload["edit_text_state"]
            ));
            let mut malformed_edit_state = edit_text_node.payload["edit_text_state"].clone();
            malformed_edit_state["width"] = serde_json::Value::Null;
            assert!(
                !crate::avm2::player_state::validate_edit_text_runtime_state(&malformed_edit_state)
            );
            let mut malformed_format_state = edit_text_node.payload["edit_text_state"].clone();
            malformed_format_state["span_formats"][0]["format"]["size"] =
                serde_json::Value::String("invalid".to_owned());
            assert!(
                !crate::avm2::player_state::validate_edit_text_runtime_state(
                    &malformed_format_state
                )
            );
            let mut schema16_edit_state = edit_text_node.payload["edit_text_state"].clone();
            schema16_edit_state
                .as_object_mut()
                .unwrap()
                .remove("new_text_format");
            schema16_edit_state
                .as_object_mut()
                .unwrap()
                .remove("span_formats");
            assert!(crate::avm2::player_state::validate_edit_text_runtime_state(
                &schema16_edit_state
            ));
            let mut non_finite_text_format = crate::html::TextFormat::empty();
            non_finite_text_format.size = Some(f64::NAN);
            edit_text.set_new_text_format(non_finite_text_format);
            let mut rejected_builder = PlayerStateGraphBuilder::new("f".repeat(64), header.clone());
            assert!(matches!(
                crate::avm2::player_state::snapshot_object_root(
                    parent_object.into(),
                    context,
                    &mut rejected_builder
                ),
                Err(crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode)
            ));
            let codecs =
                crate::avm2::player_state::player_state_node_codecs(context, &archive).unwrap();
            let codec_refs = codecs
                .iter()
                .map(|codec| codec.as_ref())
                .collect::<Vec<_>>();
            let mut restore_shells = Vec::new();
            let graph = restore_player_state_graph(
                &archive,
                context.gc_context,
                &mut restore_shells,
                &codec_refs,
            )
            .unwrap();
            let restored_edit_text = crate::avm2::player_state::restore_object_root(
                &graph,
                NodeId::from_u32(edit_text_node.id.get()).unwrap(),
            )
            .unwrap()
            .as_stage_object()
            .unwrap();
            crate::avm2::player_state::restore_character_stage_object_runtime_state(
                context,
                restored_edit_text,
                &edit_text_node.payload,
                &graph,
            )
            .unwrap();
            let DisplayObject::EditText(restored_edit_text) = restored_edit_text.display_object()
            else {
                panic!("restored node should be an EditText");
            };
            assert_eq!(
                restored_edit_text.text().as_wstr(),
                crate::string::WStr::from_units(b"checkpoint value")
            );
            assert!(restored_edit_text.is_html());
            assert_eq!(restored_edit_text.new_text_format().italic, Some(true));
            let bold_format = restored_edit_text.text_format(2, 8);
            assert_eq!(bold_format.bold, Some(true));
            assert_eq!(bold_format.color, Some(swf::Color::RED));
            let underline_format = restored_edit_text.text_format(9, 14);
            assert_eq!(underline_format.underline, Some(true));
            assert_eq!(underline_format.color, Some(swf::Color::BLUE));
            assert!(!restored_edit_text.is_editable());
            assert!(restored_edit_text.is_multiline());
            assert!(restored_edit_text.has_background());
            assert_eq!(restored_edit_text.background_color(), swf::Color::RED);
            assert_eq!(restored_edit_text.max_chars(), 128);
            assert_eq!(restored_edit_text.width(), 240.0);
            assert_eq!(restored_edit_text.height(), 48.0);
            let selection = restored_edit_text.selection().unwrap();
            assert_eq!((selection.from(), selection.to()), (2, 5));
        });
    }

    #[cfg(feature = "serde")]
    #[test]
    fn stylesheet_object_cold_restores_rule_state() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/edittext_stylesheet/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let cold_movie = movie.clone();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        player.set_is_playing(true);
        player.run_frame();
        player.set_is_playing(false);
        let header = player.snapshot_state_header().unwrap();
        player.mutate_with_update_context(|context| {
            let root = context.stage.root_clip().unwrap();
            let root_object = root
                .object2()
                .expect("AVM2 stylesheet fixture should have a root StageObject");
            let base = root_object.base();
            let style_sheet = (0..base.vtable().slot_count())
                .find_map(|slot| match base.get_slot(slot) {
                    crate::avm2::Value::Object(object) => object.as_style_sheet(),
                    _ => None,
                })
                .expect("fixture root should keep its StyleSheet in a class slot");
            let selector = crate::string::WStr::from_units(b".classRed");
            let mut format = crate::html::TextFormat::empty();
            format.color = Some(swf::Color {
                r: 255,
                g: 0,
                b: 0,
                a: 255,
            });
            style_sheet
                .style_sheet()
                .set_style(selector.to_owned(), format);
            assert!(style_sheet.style_sheet().get_style(selector).is_some());

            let mut builder = PlayerStateGraphBuilder::new("e".repeat(64), header);
            let root_node = crate::avm2::player_state::snapshot_object_root(
                style_sheet.into(),
                context,
                &mut builder,
            )
            .expect("StyleSheet runtime state should be serializable");
            builder.add_root(root_node);
            let archive = builder.finish().unwrap();
            let sheet_record = archive
                .nodes
                .iter()
                .find(|record| record.id == root_node)
                .unwrap();
            assert_eq!(sheet_record.type_tag, "ruffle.avm2.stylesheet_object.v1");
            let mut malformed_sheet = sheet_record.payload.clone();
            malformed_sheet["rules"][0]["selector"] =
                serde_json::Value::Number(serde_json::Number::from(7));
            assert!(
                !crate::avm2::player_state::validate_style_sheet_object_state(&malformed_sheet)
            );
            assert!(
                crate::avm2::player_state::validate_style_sheet_object_edges(
                    &sheet_record.payload,
                    &sheet_record.strong_refs,
                    &sheet_record.weak_refs,
                )
            );
            let mut malformed_edges = sheet_record.strong_refs.clone();
            malformed_edges.push(NodeId::from_u32(u32::MAX).unwrap());
            assert!(
                !crate::avm2::player_state::validate_style_sheet_object_edges(
                    &sheet_record.payload,
                    &malformed_edges,
                    &sheet_record.weak_refs,
                )
            );
            let codecs =
                crate::avm2::player_state::player_state_node_codecs(context, &archive).unwrap();
            let codec_refs = codecs
                .iter()
                .map(|codec| codec.as_ref())
                .collect::<Vec<_>>();
            let mut restore_shells = Vec::new();
            let graph = restore_player_state_graph(
                &archive,
                context.gc_context,
                &mut restore_shells,
                &codec_refs,
            )
            .unwrap();
            let restored = crate::avm2::player_state::restore_object_root(&graph, root_node)
                .unwrap()
                .as_style_sheet()
                .expect("restored object should retain its StyleSheet class");
            assert!(
                restored
                    .style_sheet()
                    .get_style(crate::string::WStr::from_units(b".classRed"))
                    .is_some()
            );
        });

        let swf_hash = "e".repeat(64);
        let archive = player
            .snapshot_runtime_archive(&swf_hash)
            .expect("full Player archive should include the root StyleSheet");
        let cold_player = PlayerBuilder::new()
            .with_movie(cold_movie)
            .with_autoplay(false)
            .build();
        let mut cold_player = cold_player.lock().unwrap();
        while !cold_player.preload(&mut ExecutionLimit::none()) {}
        cold_player.set_is_playing(true);
        cold_player.run_frame();
        cold_player.set_is_playing(false);
        cold_player
            .restore_runtime_archive(&archive, &swf_hash)
            .expect("full Player restore should validate StyleSheet graph edges");
    }

    #[cfg(feature = "serde")]
    #[test]
    fn detached_text_line_stage_object_cold_restores_fte_fallback() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/textblock_releaselines/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        while !player.preload(&mut ExecutionLimit::none()) {}
        let header = player.snapshot_state_header().unwrap();
        player.mutate_with_update_context(|context| {
            let movie = context.stage.root_clip().unwrap().movie();
            let fallback =
                crate::display_object::EditText::new_fte(context, movie, 0.0, 0.0, 80.0, 16.0);
            fallback.set_text(crate::string::WStr::from_units(b"checkpoint"), context);
            let text_line = crate::display_object::TextLine::new(context, movie, fallback);
            text_line.set_specified_width(80.0);
            text_line.set_raw_text_length(10);
            text_line.set_begin_index(0);
            text_line.set_end_index(10);
            text_line.set_line_index(2);
            text_line.set_validity(
                crate::fte::TextLineValidity::UserInvalid(crate::string::AvmString::new_utf8(
                    context.gc_context,
                    "checkpoint state",
                )),
                context.gc_context,
            );
            let stage_object = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                text_line.into(),
                context.avm2.classes().textline,
            );
            text_line.set_object2(context, stage_object);

            let mut builder = PlayerStateGraphBuilder::new("f".repeat(64), header.clone());
            let root_node = crate::avm2::player_state::snapshot_object_root(
                stage_object.into(),
                context,
                &mut builder,
            )
            .expect("detached FTE TextLine should have a typed snapshot");
            builder.add_root(root_node);
            let archive = builder.finish().unwrap();
            let record = archive
                .nodes
                .iter()
                .find(|node| node.id == root_node)
                .unwrap();
            assert_eq!(record.type_tag, "ruffle.avm2.text_line_stage_object.v1");
            assert!(
                crate::avm2::player_state::validate_text_line_stage_object_edges(
                    &record.payload,
                    &record.strong_refs,
                    &record.weak_refs,
                )
            );
            let mut malformed = record.payload.clone();
            malformed["fallback_format"]["size"] = serde_json::Value::String("bad".into());
            assert!(!crate::avm2::player_state::validate_text_line_stage_object_state(&malformed));

            let codecs =
                crate::avm2::player_state::player_state_node_codecs(context, &archive).unwrap();
            let codec_refs = codecs
                .iter()
                .map(|codec| codec.as_ref())
                .collect::<Vec<_>>();
            let mut restore_shells = Vec::new();
            let graph = restore_player_state_graph(
                &archive,
                context.gc_context,
                &mut restore_shells,
                &codec_refs,
            )
            .unwrap();
            let restored_stage = crate::avm2::player_state::restore_object_root(&graph, root_node)
                .unwrap()
                .as_stage_object()
                .unwrap();
            crate::avm2::player_state::restore_text_line_stage_object_runtime_state(
                context,
                restored_stage,
                &record.payload,
            )
            .unwrap();
            let DisplayObject::TextLine(restored_line) = restored_stage.display_object() else {
                panic!("restored StageObject should be a TextLine");
            };
            assert!(restored_line.fallback().is_fte());
            assert_eq!(
                restored_line.fallback().text().as_wstr(),
                crate::string::WStr::from_units(b"checkpoint")
            );
            assert_eq!(restored_line.fallback().width(), 80.0);
            assert_eq!(restored_line.fallback().height(), 16.0);
            assert_eq!(restored_line.specified_width(), 80.0);
            assert_eq!(restored_line.line_index(), 2);
            assert!(matches!(
                restored_line.validity(),
                crate::fte::TextLineValidity::UserInvalid(value)
                    if value.as_wstr() == crate::string::WStr::from_units(b"checkpoint state")
            ));
        });
    }

    #[cfg(feature = "serde")]
    #[test]
    fn text_block_content_element_graph_cold_restores_in_two_passes() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/text_engine_groupelement/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        while !player.preload(&mut ExecutionLimit::none()) {}
        player.set_is_playing(true);
        player.run_frame();
        player.set_is_playing(false);
        let header = player.snapshot_state_header().unwrap();
        player.mutate_with_update_context(|context| {
            let text_class =
                crate::avm2::player_state::resolve_fte_playerglobal_class(context, "TextElement")
                    .unwrap();
            let group_class =
                crate::avm2::player_state::resolve_fte_playerglobal_class(context, "GroupElement")
                    .unwrap();
            let block_class =
                crate::avm2::player_state::resolve_fte_playerglobal_class(context, "TextBlock")
                    .unwrap();
            let font_description_class = crate::avm2::player_state::resolve_fte_playerglobal_class(
                context,
                "FontDescription",
            )
            .unwrap();
            let element_format_class =
                crate::avm2::player_state::resolve_fte_playerglobal_class(context, "ElementFormat")
                    .unwrap();
            let tab_stop_class =
                crate::avm2::player_state::resolve_fte_playerglobal_class(context, "TabStop")
                    .unwrap();
            let justifier_class =
                crate::avm2::player_state::resolve_fte_playerglobal_class(
                    context,
                    "SpaceJustifier",
                )
                .unwrap();
            let east_asian_justifier_class =
                crate::avm2::player_state::resolve_fte_playerglobal_class(
                    context,
                    "EastAsianJustifier",
                )
                .unwrap();
            let graphic_element_class =
                crate::avm2::player_state::resolve_fte_playerglobal_class(
                    context,
                    "GraphicElement",
                )
                .unwrap();
            let tab_stop = crate::avm2::object::TabStopObject::snapshot_shell(
                context.gc_context,
                tab_stop_class,
            );
            tab_stop.set_alignment(crate::fte::TabAlignmentValue::Decimal);
            tab_stop.set_position(42.5);
            tab_stop.set_decimal_alignment_token(
                crate::string::AvmString::new_utf8(context.gc_context, ","),
                context.gc_context,
            );
            let tab_stop_definition = tab_stop_class.inner_class_definition();
            let generic_vector = context.avm2.class_defs().generic_vector;
            let domain = context.avm2.playerglobals_domain();
            let event_dispatcher_class = context.avm2.classes().eventdispatcher;
            let mut activation = crate::avm2::activation::Activation::from_domain(context, domain);
            activation.set_outer(crate::avm2::ScopeChain::new(domain));
            let tab_stops_class = generic_vector
                .class_object()
                .expect("Vector.<*> should have a class object")
                .parametrize(&mut activation, Some(tab_stop_definition));
            let tab_stops = crate::avm2::object::VectorObject::new_for_snapshot(
                activation.gc(),
                tab_stops_class,
                Some(tab_stop_definition),
            );
            *tab_stops.storage_mut(activation.gc()) =
                crate::avm2::vector::VectorStorage::from_values(
                    vec![crate::avm2::Value::Object(crate::avm2::Object::TabStopObject(
                        tab_stop,
                    ))],
                    false,
                    Some(tab_stop_definition),
                );
            let locale = crate::string::AvmString::new_utf8(activation.gc(), "fr-CA");
            let justification = crate::string::AvmString::new_utf8(activation.gc(), "allButLast");
            let justifier = justifier_class
                .construct(
                    &mut activation,
                    &[
                        crate::avm2::Value::String(locale),
                        crate::avm2::Value::String(justification),
                        crate::avm2::Value::Bool(true),
                    ],
                )
                .unwrap()
                .as_object()
                .unwrap();
            let event_mirror = event_dispatcher_class
                .construct(&mut activation, &[])
                .unwrap()
                .as_object()
                .unwrap();
            let listener_method = event_dispatcher_class
                .inner_class_definition()
                .instance_init()
                .expect("EventDispatcher should have a callable constructor method");
            let listener = crate::avm2::object::FunctionObject::from_method(
                activation.context,
                listener_method,
                crate::avm2::ScopeChain::new(domain),
                None,
                None,
            );
            let event_name = crate::string::AvmString::new_utf8(activation.gc(), "checkpoint");
            let listener_args = [
                crate::avm2::Value::String(event_name),
                crate::avm2::Value::Object(listener.into()),
                crate::avm2::Value::Bool(true),
                crate::avm2::Value::Integer(7),
                crate::avm2::Value::Bool(false),
            ];
            crate::avm2::globals::flash::events::event_dispatcher::add_event_listener(
                &mut activation,
                crate::avm2::Value::Object(event_mirror),
                crate::avm2::FunctionArgs::from_slice(&listener_args),
            )
            .expect("EventDispatcher listener registration should succeed");
            let source_justifier = justifier.as_script_object().unwrap();
            let source_justifier_slots = (0..source_justifier.base().vtable().slot_count())
                .map(|index| source_justifier.base().get_slot(index))
                .collect::<Vec<_>>();
            let east_asian_justifier = east_asian_justifier_class
                .construct(&mut activation, &[])
                .unwrap()
                .as_object()
                .unwrap();
            let source_east_asian = east_asian_justifier.as_script_object().unwrap();
            let source_east_asian_slots = (0..source_east_asian.base().vtable().slot_count())
                .map(|index| source_east_asian.base().get_slot(index))
                .collect::<Vec<_>>();
            let graphic_element = graphic_element_class
                .construct(
                    &mut activation,
                    &[
                        crate::avm2::Value::Null,
                        crate::avm2::Value::Number(23.5),
                        crate::avm2::Value::Number(11.25),
                    ],
                )
                .unwrap()
                .as_object()
                .unwrap()
                .as_content_element_object()
                .unwrap();
            assert_eq!(graphic_element.element_width(), Some(23.5));
            assert_eq!(graphic_element.element_height(), Some(11.25));
            drop(activation);
            let east_asian_block = crate::avm2::object::TextBlockObject::snapshot_shell(
                context.gc_context,
                block_class,
            );
            east_asian_block.set_text_justifier(east_asian_justifier, context.gc_context);
            let font_description = crate::avm2::object::FontDescriptionObject::snapshot_shell(
                context.gc_context,
                font_description_class,
            );
            font_description.set_font_name(
                crate::string::AvmString::new_utf8(context.gc_context, "Checkpoint Sans"),
                context.gc_context,
            );
            font_description.set_font_weight(crate::fte::FontWeightValue::Bold);
            font_description.set_font_posture(crate::fte::FontPostureValue::Italic);
            font_description.set_font_lookup(crate::fte::FontLookupValue::EmbeddedCFF);
            font_description.set_rendering_mode(crate::fte::RenderingModeValue::Normal);
            font_description.set_cff_hinting(crate::fte::CffHintingValue::None);
            font_description.set_locked(true);
            let element_format = crate::avm2::object::ElementFormatObject::snapshot_shell(
                context.gc_context,
                element_format_class,
            );
            element_format.set_font_description(font_description, context.gc_context);
            element_format.set_alignment_baseline(crate::fte::TextBaselineValue::Ascent);
            element_format.set_alpha(0.625);
            element_format.set_baseline_shift(-2.5);
            element_format.set_break_opportunity(crate::fte::BreakOpportunityValue::Any);
            element_format.set_color(swf::Color {
                r: 0x12,
                g: 0x34,
                b: 0x56,
                a: 0x78,
            });
            element_format.set_digit_case(crate::fte::DigitCaseValue::OldStyle);
            element_format.set_digit_width(crate::fte::DigitWidthValue::Tabular);
            element_format.set_dominant_baseline(crate::fte::TextBaselineValue::IdeographicCenter);
            element_format.set_font_size(19.5);
            element_format.set_kerning(crate::fte::KerningValue::Off);
            element_format.set_ligature_level(crate::fte::LigatureLevelValue::Exotic);
            element_format.set_locale(
                crate::string::AvmString::new_utf8(context.gc_context, "fr-CA"),
                context.gc_context,
            );
            element_format.set_text_rotation(crate::fte::TextRotationValue::Rotate180);
            element_format.set_tracking_left(-0.75);
            element_format.set_tracking_right(1.25);
            element_format.set_typographic_case(crate::fte::TypographicCaseValue::Uppercase);
            element_format.set_locked(true);
            let first = crate::avm2::object::ContentElementObject::snapshot_shell(
                context.gc_context,
                text_class,
            );
            first.restore_text(
                Some(crate::string::AvmString::new_utf8(
                    context.gc_context,
                    "left",
                )),
                context.gc_context,
            );
            first.set_event_mirror(Some(event_mirror), context.gc_context);
            first.set_element_format(Some(element_format), context.gc_context);
            let second = crate::avm2::object::ContentElementObject::snapshot_shell(
                context.gc_context,
                text_class,
            );
            second.restore_text(
                Some(crate::string::AvmString::new_utf8(
                    context.gc_context,
                    "right",
                )),
                context.gc_context,
            );
            let group = crate::avm2::object::ContentElementObject::snapshot_shell(
                context.gc_context,
                group_class,
            );
            group.restore_group(vec![first, second], context.gc_context);
            group.set_text_rotation(crate::fte::TextRotationValue::Rotate90);
            let block = crate::avm2::object::TextBlockObject::snapshot_shell(
                context.gc_context,
                block_class,
            );
            block.set_content(Some(group), context.gc_context);
            block.set_baseline_font_description(Some(font_description), context.gc_context);
            block.set_tab_stops(Some(tab_stops), context.gc_context);
            block.set_text_justifier(justifier, context.gc_context);
            block.set_apply_non_linear_font_scaling(true);
            block.set_baseline_font_size(18.5);
            block.set_bidi_level(1);
            block.set_line_rotation(crate::fte::TextRotationValue::Rotate270);
            block.set_text_line_creation_result(Some(
                crate::fte::TextLineCreationResultValue::Emergency,
            ));
            let movie = context.stage.root_clip().unwrap().movie();
            let first_fallback =
                crate::display_object::EditText::new_fte(context, movie, 0.0, 0.0, 80.0, 16.0);
            first_fallback.set_text(crate::string::WStr::from_units(b"left"), context);
            first_fallback.set_text_format(
                0,
                4,
                crate::html::TextFormat {
                    color: Some(swf::Color {
                        r: 0xAA,
                        g: 0xBB,
                        b: 0xCC,
                        a: 0xFF,
                    }),
                    size: Some(20.0),
                    ..Default::default()
                },
                context,
            );
            let first_line = crate::display_object::TextLine::new(context, movie, first_fallback);
            let first_stage = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                first_line.into(),
                context.avm2.classes().textline,
            );
            first_line.set_object2(context, first_stage);
            first_line.set_text_block(Some(block), context.gc_context);
            first_line.set_begin_index(0);
            first_line.set_end_index(4);
            first_line.set_line_index(0);
            graphic_element.set_graphic(Some(crate::avm2::Object::StageObject(first_stage)), context.gc_context);
            group.restore_group(vec![first, second, graphic_element], context.gc_context);

            let second_fallback =
                crate::display_object::EditText::new_fte(context, movie, 0.0, 0.0, 80.0, 16.0);
            second_fallback.set_text(crate::string::WStr::from_units(b"right"), context);
            let second_line = crate::display_object::TextLine::new(context, movie, second_fallback);
            let second_stage = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                second_line.into(),
                context.avm2.classes().textline,
            );
            second_line.set_object2(context, second_stage);
            second_line.set_text_block(Some(block), context.gc_context);
            second_line.set_previous_line(Some(first_line), context.gc_context);
            second_line.set_begin_index(4);
            second_line.set_end_index(9);
            second_line.set_line_index(1);
            first_line.set_next_line(Some(second_line), context.gc_context);
            block.set_first_line(Some(first_line), context.gc_context);

            let mut builder = PlayerStateGraphBuilder::new("b".repeat(64), header.clone());
            let root_node = crate::avm2::player_state::snapshot_object_root(
                crate::avm2::Object::TextBlockObject(block),
                context,
                &mut builder,
            )
            .expect("TextBlock with a TextElement/GroupElement tree should snapshot");
            builder.add_root(root_node);
            let east_asian_block_node = crate::avm2::player_state::snapshot_object_root(
                crate::avm2::Object::TextBlockObject(east_asian_block),
                context,
                &mut builder,
            )
            .expect("TextBlock with EastAsianJustifier should snapshot");
            builder.add_root(east_asian_block_node);
            let archive = builder.finish().unwrap();
            let block_record = archive
                .nodes
                .iter()
                .find(|node| node.id == root_node)
                .unwrap();
            assert_eq!(block_record.type_tag, "ruffle.avm2.text_block_object.v1");
            assert_eq!(block_record.strong_refs.len(), 5);
            assert!(
                archive
                    .nodes
                    .iter()
                    .any(|node| node.type_tag == "ruffle.avm2.tab_stop_object.v1")
            );
            assert_eq!(
                archive
                    .nodes
                    .iter()
                    .filter(|node| node.type_tag == "ruffle.avm2.text_justifier_object.v1")
                    .count(),
                2
            );
            assert!(
                archive
                    .nodes
                    .iter()
                    .any(|node| node.type_tag == "ruffle.avm2.element_format_object.v1")
            );
            assert!(
                archive
                    .nodes
                    .iter()
                    .any(|node| node.type_tag == "ruffle.avm2.font_description_object.v1")
            );
            assert!(archive.nodes.iter().any(|node| {
                node.type_tag == "ruffle.avm2.content_element_object.v1"
                    && node.payload["element_kind"] == "group"
            }));
            assert!(archive.nodes.iter().any(|node| {
                node.type_tag == "ruffle.avm2.content_element_object.v1"
                    && node.payload["element_kind"] == "graphic"
                    && node.payload["graphic"].is_u64()
                    && node.payload["element_width"] == 23.5
                    && node.payload["element_height"] == 11.25
            }));
            let event_mirror_node = archive
                .nodes
                .iter()
                .find(|node| node.type_tag == "ruffle.avm2.event_dispatcher.v1")
                .expect("ContentElement event mirror should be in the typed graph");
            let dispatch_node = archive
                .nodes
                .iter()
                .find(|node| node.type_tag == "ruffle.avm2.dispatch_object.v1")
                .expect("EventDispatcher listener list should be in the typed graph");
            assert_eq!(dispatch_node.payload["entries"][0]["priority"], 7);
            assert_eq!(dispatch_node.payload["entries"][0]["use_capture"], true);
            for record in archive
                .nodes
                .iter()
                .filter(|node| node.type_tag == "ruffle.avm2.content_element_object.v1")
            {
                assert!(
                    crate::avm2::player_state::validate_content_element_object_state(
                        &record.payload,
                    ),
                    "invalid content-element state {}: {}",
                    record.id.get(),
                    record.payload,
                );
                assert!(
                    crate::avm2::player_state::validate_content_element_object_edges(
                        &record.payload,
                        &record.strong_refs,
                        &record.weak_refs,
                    ),
                    "invalid content-element record {}: {} refs={:?}",
                    record.id.get(),
                    record.payload,
                    record.strong_refs,
                );
            }
            let codecs =
                crate::avm2::player_state::player_state_node_codecs(context, &archive).unwrap();
            let codec_refs = codecs
                .iter()
                .map(|codec| codec.as_ref())
                .collect::<Vec<_>>();
            let mut restore_shells = Vec::new();
            let graph = restore_player_state_graph(
                &archive,
                context.gc_context,
                &mut restore_shells,
                &codec_refs,
            )
            .unwrap();
            let restored = crate::avm2::player_state::restore_object_root(&graph, root_node)
                .unwrap()
                .as_text_block_object()
                .unwrap();
            for record in archive
                .nodes
                .iter()
                .filter(|node| node.type_tag == "ruffle.avm2.text_line_stage_object.v1")
            {
                let stage_object =
                    crate::avm2::player_state::restore_object_root(&graph, record.id)
                        .unwrap()
                        .as_stage_object()
                        .unwrap();
                crate::avm2::player_state::restore_text_line_stage_object_runtime_state(
                    context,
                    stage_object,
                    &record.payload,
                )
                .unwrap();
            }
            assert!(restored.apply_non_linear_font_scaling());
            assert_eq!(restored.baseline_font_size(), 18.5);
            assert_eq!(restored.bidi_level(), 1);
            let restored_tab_stops = restored.tab_stops().expect("tab stops should restore");
            assert!(matches!(
                restored_tab_stops.storage().get_optional(0),
                Some(crate::avm2::Value::Object(crate::avm2::Object::TabStopObject(restored_tab_stop)))
                    if restored_tab_stop.alignment() == crate::fte::TabAlignmentValue::Decimal
                        && restored_tab_stop.position() == 42.5
                        && restored_tab_stop.decimal_alignment_token().to_utf8_lossy() == ","
            ));
            let restored_justifier = restored.text_justifier().unwrap().as_script_object().unwrap();
            assert_eq!(
                restored_justifier.base().instance_class(),
                justifier_class.inner_class_definition()
            );
            assert_eq!(
                restored_justifier.base().vtable().slot_count(),
                source_justifier_slots.len()
            );
            for (index, source) in source_justifier_slots.iter().enumerate() {
                let restored = restored_justifier.base().get_slot(index);
                let matches = match (*source, restored) {
                    (crate::avm2::Value::Undefined, crate::avm2::Value::Undefined)
                    | (crate::avm2::Value::Null, crate::avm2::Value::Null) => true,
                    (crate::avm2::Value::Bool(left), crate::avm2::Value::Bool(right)) => left == right,
                    (crate::avm2::Value::Integer(left), crate::avm2::Value::Integer(right)) => left == right,
                    (crate::avm2::Value::Number(left), crate::avm2::Value::Number(right)) => left.to_bits() == right.to_bits(),
                    (crate::avm2::Value::String(left), crate::avm2::Value::String(right)) => left == right,
                    _ => false,
                };
                assert!(matches, "TextJustifier slot {index} should restore exactly");
            }
            let restored_east_asian = crate::avm2::player_state::restore_object_root(
                &graph,
                east_asian_block_node,
            )
            .unwrap()
            .as_text_block_object()
            .unwrap()
            .text_justifier()
            .unwrap()
            .as_script_object()
            .unwrap();
            assert_eq!(
                restored_east_asian.base().instance_class(),
                east_asian_justifier_class.inner_class_definition()
            );
            for (index, source) in source_east_asian_slots.iter().enumerate() {
                let restored = restored_east_asian.base().get_slot(index);
                let matches = match (*source, restored) {
                    (crate::avm2::Value::Undefined, crate::avm2::Value::Undefined)
                    | (crate::avm2::Value::Null, crate::avm2::Value::Null) => true,
                    (crate::avm2::Value::Bool(left), crate::avm2::Value::Bool(right)) => {
                        left == right
                    }
                    (crate::avm2::Value::Integer(left), crate::avm2::Value::Integer(right)) => {
                        left == right
                    }
                    (crate::avm2::Value::Number(left), crate::avm2::Value::Number(right)) => {
                        left.to_bits() == right.to_bits()
                    }
                    (crate::avm2::Value::String(left), crate::avm2::Value::String(right)) => {
                        left == right
                    }
                    _ => false,
                };
                assert!(matches, "EastAsianJustifier slot {index} should restore exactly");
            }
            assert_eq!(
                restored.text_line_creation_result(),
                Some(crate::fte::TextLineCreationResultValue::Emergency)
            );
            let group = restored.content().unwrap();
            let elements = match &*group.element_data() {
                crate::avm2::object::ElementData::Group { elements } => elements.clone(),
                _ => panic!("restored content should remain a GroupElement"),
            };
            assert_eq!(elements.len(), 3);
            let text = |element: crate::avm2::object::ContentElementObject<'_>| match &*element
                .element_data()
            {
                crate::avm2::object::ElementData::Text { text } => text
                    .map(|text| text.to_utf8_lossy().into_owned())
                    .unwrap_or_default(),
                _ => String::new(),
            };
            assert_eq!(text(elements[0]), "left");
            assert_eq!(text(elements[1]), "right");
            let restored_event_mirror = elements[0]
                .event_mirror()
                .expect("ContentElement event mirror should restore");
            assert!(crate::avm2::Object::ptr_eq(
                restored_event_mirror,
                crate::avm2::player_state::restore_object_root(&graph, event_mirror_node.id)
                    .unwrap()
            ));
            let mut restored_activation =
                crate::avm2::activation::Activation::from_domain(context, domain);
            let restored_event_name =
                crate::string::AvmString::new_utf8(restored_activation.gc(), "checkpoint");
            let restored_event_args =
                [crate::avm2::Value::String(restored_event_name)];
            assert!(matches!(
                crate::avm2::globals::flash::events::event_dispatcher::has_event_listener(
                    &mut restored_activation,
                    crate::avm2::Value::Object(restored_event_mirror),
                    crate::avm2::FunctionArgs::from_slice(&restored_event_args),
                ),
                Ok(crate::avm2::Value::Bool(true))
            ));
            let restored_dispatch = crate::avm2::player_state::restore_object_root(
                &graph,
                dispatch_node.id,
            )
            .unwrap()
            .as_dispatch_object()
            .expect("restored dispatch-list node should retain its internal type");
            let mut restored_dispatch_list =
                restored_dispatch.dispatch_mut(restored_activation.gc());
            assert_eq!(
                restored_dispatch_list
                    .iter_event_handlers(restored_event_name, true)
                    .count(),
                1
            );
            assert_eq!(
                restored_dispatch_list
                    .iter_event_handlers(restored_event_name, false)
                    .count(),
                0
            );
            let restored_format = elements[0]
                .element_format()
                .expect("ElementFormat should restore on TextElement");
            let restored_font = restored
                .baseline_font_description()
                .expect("TextBlock baseline FontDescription should restore");
            assert!(gc_arena::Gc::ptr_eq(
                restored_font.0,
                restored_format.font_description().0,
            ));
            assert_eq!(restored_font.font_name().to_utf8_lossy(), "Checkpoint Sans");
            assert_eq!(
                restored_font.font_weight(),
                crate::fte::FontWeightValue::Bold
            );
            assert_eq!(
                restored_font.font_posture(),
                crate::fte::FontPostureValue::Italic
            );
            assert_eq!(
                restored_font.font_lookup(),
                crate::fte::FontLookupValue::EmbeddedCFF
            );
            assert_eq!(
                restored_font.rendering_mode(),
                crate::fte::RenderingModeValue::Normal
            );
            assert_eq!(
                restored_font.cff_hinting(),
                crate::fte::CffHintingValue::None
            );
            assert!(restored_font.locked());
            assert_eq!(restored_format.alpha(), 0.625);
            assert_eq!(restored_format.baseline_shift(), -2.5);
            assert_eq!(
                restored_format.color(),
                swf::Color {
                    r: 0x12,
                    g: 0x34,
                    b: 0x56,
                    a: 0x78,
                }
            );
            assert_eq!(restored_format.font_size(), 19.5);
            assert_eq!(restored_format.locale().to_utf8_lossy(), "fr-CA");
            assert_eq!(restored_format.tracking_left(), -0.75);
            assert_eq!(restored_format.tracking_right(), 1.25);
            assert_eq!(
                restored_format.text_rotation(),
                crate::fte::TextRotationValue::Rotate180
            );
            assert!(restored_format.locked());
            let restored_first = restored
                .first_line()
                .expect("first TextLine should restore");
            let restored_graphic_stage = match &*elements[2].element_data() {
                crate::avm2::object::ElementData::Graphic {
                    graphic: Some(crate::avm2::Object::StageObject(stage)),
                    element_width,
                    element_height,
                } => {
                    assert_eq!(*element_width, 23.5);
                    assert_eq!(*element_height, 11.25);
                    *stage
                }
                _ => panic!("restored GraphicElement should retain its graphic and dimensions"),
            };
            let restored_first_stage = restored_first
                .object2()
                .expect("the GraphicElement target TextLine should retain its wrapper");
            assert!(gc_arena::Gc::ptr_eq(
                restored_graphic_stage.0,
                restored_first_stage.0,
            ));
            let restored_fallback = restored_first.fallback();
            let restored_spans = restored_fallback.spans();
            let restored_span = restored_spans
                .iter_spans()
                .find(|(start, _, _, _)| *start == 0)
                .expect("first generated line should preserve its explicit style span");
            let restored_span_format = restored_span.3.get_text_format();
            assert_eq!(restored_span_format.size, Some(20.0));
            assert_eq!(
                restored_span_format.color,
                Some(swf::Color {
                    r: 0xAA,
                    g: 0xBB,
                    b: 0xCC,
                    a: 0xFF,
                })
            );
            assert_eq!(restored_first.line_index(), 0);
            assert!(gc_arena::Gc::ptr_eq(
                restored_first.text_block().unwrap().0,
                restored.0,
            ));
            let restored_second = restored_first
                .next_line()
                .expect("next TextLine should restore");
            assert_eq!(restored_second.line_index(), 1);
            assert!(crate::display_object::DisplayObject::ptr_eq::<
                crate::display_object::TextLine<'_>,
            >(
                restored_second.previous_line().unwrap(), restored_first,
            ));
            assert!(gc_arena::Gc::ptr_eq(
                restored_second.text_block().unwrap().0,
                restored.0,
            ));
        });
    }

    #[cfg(feature = "serde")]
    #[test]
    fn movie_clip_child_cold_restores_runtime_edit_text_state() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/textfield_variable/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        while !player.preload(&mut ExecutionLimit::none()) {}
        let header = player.snapshot_state_header().unwrap();
        player.mutate_with_update_context(|context| {
            let movie = context.stage.root_clip().unwrap().movie();
            let (character_id, template) = (1..=u16::MAX)
                .find_map(|id| {
                    context
                        .library
                        .library_for_movie(movie)
                        .and_then(|library| library.character_by_id(id))
                        .and_then(|character| match character {
                            crate::character::Character::EditText(edit_text)
                                if edit_text.variable().is_some() =>
                            {
                                Some((id, edit_text))
                            }
                            _ => None,
                        })
                })
                .expect("variable fixture should contain a bound EditText character");
            let root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .unwrap();
            let bound_edit_text = template.instantiate(context.gc_context);
            bound_edit_text.set_text(
                crate::string::WStr::from_units(b"saved bound display text"),
                context,
            );
            bound_edit_text.set_depth(30000);
            bound_edit_text.set_parent(context, Some(root.into()));
            root.replace_at_depth(context, bound_edit_text.into(), 30000);
            context.unbound_text_fields.push(bound_edit_text);
            rebind_restored_text_field_variables(context);
            assert_eq!(
                bound_edit_text.text().as_wstr(),
                crate::string::WStr::from_units(b"saved bound display text")
            );
            let mut activation = Activation::from_nothing(
                context,
                ActivationIdentifier::root("restored variable binding test"),
                DisplayObject::MovieClip(root),
            );
            root.object1()
                .unwrap()
                .set(
                    template.variable().unwrap(),
                    Value::String(AvmString::new_utf8(
                        activation.gc(),
                        "updated through restored binding",
                    )),
                    &mut activation,
                )
                .unwrap();
            assert_eq!(
                bound_edit_text.text().as_wstr(),
                crate::string::WStr::from_units(b"updated through restored binding")
            );
            let parent = crate::display_object::MovieClip::new(movie, context.gc_context);
            let parent_object = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                parent.into(),
                context.avm2.classes().movieclip,
            );
            parent.set_object2(context, parent_object);
            let edit_text = template.instantiate(context.gc_context);
            edit_text.set_text(
                crate::string::WStr::from_units(b"checkpoint bound value"),
                context,
            );
            let style_sheet = crate::avm2::object::StyleSheetObject::snapshot_shell(
                context.gc_context,
                context.avm2.classes().stylesheet,
            );
            let mut style = crate::html::TextFormat::empty();
            style.color = Some(swf::Color {
                r: 20,
                g: 40,
                b: 60,
                a: 255,
            });
            style_sheet.set_style(
                crate::string::WStr::from_units(b".checkpoint").to_owned(),
                style,
            );
            edit_text.set_style_sheet_avm2(context, Some(style_sheet));
            edit_text.restore_variable_path(
                Some(crate::string::AvmString::new(
                    context.gc_context,
                    crate::string::WStr::from_units(b"runtimeVariable").to_owned(),
                )),
                context.gc_context,
            );
            let edit_text_object = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                edit_text.into(),
                context.avm2.classes().textfield,
            );
            edit_text.set_object2(context, edit_text_object);
            edit_text.set_depth(4);
            edit_text.set_parent(context, Some(parent.into()));
            parent.replace_at_depth(context, edit_text.into(), 4);

            let mut builder = PlayerStateGraphBuilder::new("b".repeat(64), header.clone());
            let root_node = crate::avm2::player_state::snapshot_object_root(
                parent_object.into(),
                context,
                &mut builder,
            )
            .expect("SWF-bound EditText should be serializable");
            builder.add_root(root_node);
            let archive = builder.finish().unwrap();
            let edit_text_node = archive
                .nodes
                .iter()
                .find(|node| {
                    node.type_tag == "ruffle.avm2.character_stage_object.v1"
                        && node.payload["character_id"] == character_id
                })
                .expect("bound EditText node should be present");
            assert!(crate::avm2::player_state::validate_edit_text_runtime_state(
                &edit_text_node.payload["edit_text_state"]
            ));
            let mut malformed_binding_state = edit_text_node.payload["edit_text_state"].clone();
            malformed_binding_state["variable"] =
                serde_json::Value::Number(serde_json::Number::from(7));
            assert!(
                !crate::avm2::player_state::validate_edit_text_runtime_state(
                    &malformed_binding_state
                )
            );
            assert_eq!(
                edit_text_node.payload["edit_text_state"]["variable"],
                crate::player_state::SnapshotString::from_wstr(crate::string::WStr::from_units(
                    b"runtimeVariable"
                ))
                .to_json_value()
            );
            let codecs =
                crate::avm2::player_state::player_state_node_codecs(context, &archive).unwrap();
            let codec_refs = codecs
                .iter()
                .map(|codec| codec.as_ref())
                .collect::<Vec<_>>();
            let mut restore_shells = Vec::new();
            let graph = restore_player_state_graph(
                &archive,
                context.gc_context,
                &mut restore_shells,
                &codec_refs,
            )
            .unwrap();
            let restored_parent = crate::avm2::player_state::restore_object_root(&graph, root_node)
                .unwrap()
                .as_stage_object()
                .unwrap()
                .display_object();
            let parent_record = archive
                .nodes
                .iter()
                .find(|node| node.id == root_node)
                .unwrap();
            let children = parent_record.payload["children"].as_array().unwrap();
            restore_display_child_records(context, restored_parent, children, &graph).unwrap();
            let restored_edit_text = restored_parent
                .as_movie_clip()
                .unwrap()
                .iter_render_list()
                .next()
                .unwrap()
                .object2()
                .unwrap();
            let mut mismatched_variable_payload = edit_text_node.payload.clone();
            mismatched_variable_payload["edit_text_state"]["variable"] =
                crate::player_state::SnapshotString::from_wstr(crate::string::WStr::from_units(
                    b"otherRuntimeVariable",
                ))
                .to_json_value();
            crate::avm2::player_state::restore_character_stage_object_runtime_state(
                context,
                restored_edit_text,
                &mismatched_variable_payload,
                &graph,
            )
            .unwrap();
            let DisplayObject::EditText(mismatched_edit_text) = restored_edit_text.display_object()
            else {
                panic!("restored node should be an EditText");
            };
            assert_eq!(
                mismatched_edit_text.variable().unwrap().as_wstr(),
                crate::string::WStr::from_units(b"otherRuntimeVariable")
            );
            crate::avm2::player_state::restore_character_stage_object_runtime_state(
                context,
                restored_edit_text,
                &edit_text_node.payload,
                &graph,
            )
            .unwrap();
            let DisplayObject::EditText(restored_edit_text) = restored_edit_text.display_object()
            else {
                panic!("restored node should be an EditText");
            };
            assert_eq!(
                restored_edit_text.variable().unwrap().as_wstr(),
                crate::string::WStr::from_units(b"runtimeVariable")
            );
            assert!(
                restored_edit_text
                    .style_sheet_avm2()
                    .and_then(|style_sheet| style_sheet
                        .style_sheet()
                        .get_style(crate::string::WStr::from_units(b".checkpoint")))
                    .is_some_and(|format| {
                        format.color
                            == Some(swf::Color {
                                r: 20,
                                g: 40,
                                b: 60,
                                a: 255,
                            })
                    })
            );
            assert_eq!(
                restored_edit_text.text().as_wstr(),
                crate::string::WStr::from_units(b"checkpoint bound value\r")
            );
        });
    }

    #[cfg(feature = "serde")]
    #[test]
    fn runtime_archive_cold_restores_empty_completed_load_bytes_root() {
        let host_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/loader_loadbytes_events/test.swf");
        let host_movie = crate::tag_utils::movie_from_path(&host_path, None).unwrap();
        let source = PlayerBuilder::new()
            .with_movie(host_movie.clone())
            .with_autoplay(false)
            .build();
        let mut source = source.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}

        source.mutate_with_update_context(|context| {
            let parent_movie = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .unwrap()
                .movie();
            // A one-frame, empty FWS gives this regression a completed root
            // whose current display tree can be rebuilt without replaying code.
            let body = [
                0x08, 0x00, 0x00, // zero-sized stage RECT
                0x18, 0x00, // 24 fps
                0x01, 0x00, // one frame
                0x40, 0x00, // ShowFrame
                0x00, 0x00, // End
            ];
            let mut bytes = b"FWS".to_vec();
            bytes.push(10);
            bytes.extend_from_slice(&((body.len() + 8) as u32).to_le_bytes());
            bytes.extend_from_slice(&body);
            let movie_data = crate::tag_utils::SwfMovieData::from_data(
                &bytes,
                "file:///empty-loadbytes.swf".to_owned(),
                Some("file:///host.swf".to_owned()),
                Some(ruffle_common::tag_utils::LoadBytesInfo {
                    loader_sandbox_type: parent_movie.sandbox_type(),
                }),
            )
            .unwrap();
            let loaded_movie = crate::tag_utils::SwfMovie::new(context.gc(), movie_data);
            let mut activation = Avm2Activation::from_nothing(context);
            let loader_info = crate::avm2::object::LoaderInfoObject::not_yet_loaded(
                &mut activation,
                loaded_movie,
                None,
                None,
                false,
            )
            .unwrap();
            let domain = activation.avm2().stage_domain();
            let root = crate::loader::bootstrap_loader_movie_for_restore(
                activation.context,
                loaded_movie,
                domain,
                loader_info,
            )
            .unwrap();
            root.goto_frame(
                activation.context,
                crate::display_object::GotoInfo {
                    frame: 1,
                    stop_or_play: crate::display_object::StopOrPlay::Stop,
                },
            );
            root.play();
            assert_eq!(root.iter_render_list().count(), 0);
            loader_info.restore_snapshot_state(
                activation.gc(),
                crate::avm2::object::LoaderStream::Swf(loaded_movie, root.into()),
                None,
                loader_info.shared_events(),
                loader_info.uncaught_error_events(),
                true,
                true,
                crate::loader::ContentType::Swf,
                true,
                false,
                None,
            );
            let loader_display =
                crate::display_object::LoaderDisplay::empty(&mut activation, loaded_movie);
            let loader_object = crate::avm2::object::StageObject::for_display_object(
                activation.gc(),
                loader_display.into(),
                activation.avm2().classes().loader,
            );
            crate::display_object::TDisplayObject::set_object2(
                loader_display,
                activation.context,
                loader_object,
            );
            crate::avm2::object::TObject::set_slot(
                loader_object,
                crate::avm2::globals::slots::flash_display_loader::_CONTENT_LOADER_INFO,
                loader_info.into(),
                &mut activation,
            )
            .unwrap();
            let handle = activation
                .context
                .load_manager
                .restore_completed_load_bytes_entry(
                    loader_display.into(),
                    loader_info,
                    loaded_movie,
                    domain,
                    domain,
                )
                .unwrap();
            assert!(loader_info.bind_owner_loader(handle, loader_object, activation.gc()));
            assert!(crate::loader::attach_load_bytes_target(
                activation.context,
                loader_info,
                root.into(),
            ));
        });

        let archive = source
            .snapshot_runtime_archive(&"b".repeat(64))
            .expect("empty completed LoadBytes root should snapshot");
        assert_eq!(archive.movie_loaders.len(), 1);
        assert!(archive.loader_callbacks.is_empty());
        assert!(!archive.avm2_orphan_roots.is_empty());
        let mut invalid_orphan_root = serde_json::to_value(&archive).unwrap();
        invalid_orphan_root["avm2_orphan_roots"][0] = serde_json::json!(u32::MAX);
        assert!(
            PlayerStateArchive::from_json(&serde_json::to_vec(&invalid_orphan_root).unwrap())
                .is_err()
        );
        assert_eq!(
            archive.movie_loaders[0].status,
            crate::player_state::MovieLoaderArchiveStatus::Succeeded
        );
        let expected_tag_stream_position = archive
            .nodes
            .iter()
            .find(|node| node.type_tag == "ruffle.avm2.loader_stage_object.v1")
            .unwrap()
            .payload["content_root_state"]["tag_stream_position"]
            .as_u64()
            .unwrap();

        let cold = PlayerBuilder::new()
            .with_movie(host_movie)
            .with_autoplay(false)
            .build();
        let mut cold = cold.lock().unwrap();
        while !cold.preload(&mut ExecutionLimit::none()) {}
        cold.restore_runtime_archive(&archive, &"b".repeat(64))
            .expect("empty completed Loader root should cold-restore");
        cold.mutate_with_update_context(|context| {
            let handle = context.load_manager.loader_handles()[0];
            let loader = context.load_manager.get_loader(handle).unwrap();
            assert_eq!(loader.status(), crate::loader::LoaderStatus::Succeeded);
            let loader_info = context.load_manager.avm2_loader_info(handle).unwrap();
            assert!(loader_info.complete_event_fired());
            let root = match loader_info.loader_stream() {
                crate::avm2::object::LoaderStream::Swf(_, root) => root,
                _ => panic!("completed LoaderInfo should bind its Swf root"),
            };
            let root = root.as_movie_clip().unwrap();
            assert_eq!(root.current_frame(), 1);
            assert_eq!(root.tag_stream_position(), expected_tag_stream_position);
            assert!(root.playing());
            assert_eq!(root.iter_render_list().count(), 0);
            assert_eq!(context.post_frame_callbacks.len(), 0);
            assert!(context.orphan_manager.has_orphans());
            let loader_display = loader_info.loader().unwrap().display_object();
            let child = loader_display
                .as_container()
                .unwrap()
                .iter_render_list()
                .next()
                .unwrap();
            assert!(DisplayObject::ptr_eq(child, root.into()));
        });
    }

    #[cfg(feature = "serde")]
    #[test]
    fn runtime_archive_rejects_shifted_single_pending_load_bytes_unit_before_mutation() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/loader_loadbytes_events/test.swf");
        let loadable_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/loader_loadbytes_events/loadable.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let source = PlayerBuilder::new()
            .with_movie(movie.clone())
            .with_autoplay(false)
            .build();
        let mut source = source.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.mutate_with_update_context(|context| {
            let root_movie = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .unwrap()
                .movie();
            let movie_data = crate::tag_utils::SwfMovieData::from_data(
                &std::fs::read(&loadable_path).unwrap(),
                "file:///loadable.swf".to_owned(),
                Some("file:///test.swf".to_owned()),
                Some(ruffle_common::tag_utils::LoadBytesInfo {
                    loader_sandbox_type: root_movie.sandbox_type(),
                }),
            )
            .unwrap();
            let loaded_movie = crate::tag_utils::SwfMovie::new(context.gc(), movie_data);
            let mut activation = Avm2Activation::from_nothing(context);
            let loader_info = crate::avm2::object::LoaderInfoObject::not_yet_loaded(
                &mut activation,
                loaded_movie,
                None,
                None,
                false,
            )
            .unwrap();
            let domain = activation.avm2().stage_domain();
            let loaded_root = crate::loader::bootstrap_loader_movie_for_restore(
                activation.context,
                loaded_movie,
                domain,
                loader_info,
            )
            .unwrap();
            let loader_display =
                crate::display_object::LoaderDisplay::empty(&mut activation, loaded_movie);
            let loader_object = crate::avm2::object::StageObject::for_display_object(
                activation.gc(),
                loader_display.into(),
                activation.avm2().classes().loader,
            );
            crate::display_object::TDisplayObject::set_object2(
                loader_display,
                activation.context,
                loader_object,
            );
            crate::avm2::object::TObject::set_slot(
                loader_object,
                crate::avm2::globals::slots::flash_display_loader::_CONTENT_LOADER_INFO,
                loader_info.into(),
                &mut activation,
            )
            .unwrap();
            let handle = activation
                .context
                .load_manager
                .restore_load_bytes_entry(
                    loader_display.into(),
                    loader_info,
                    loaded_movie,
                    domain,
                    domain,
                )
                .unwrap();
            assert!(loader_info.bind_owner_loader(handle, loader_object, activation.gc()));
            activation
                .context
                .post_frame_callbacks
                .push(PostFrameCallback {
                    kind: PostFrameCallbackKind::LoaderMovieComplete {
                        handle,
                        status: 0,
                        redirected: false,
                    },
                    data: loaded_root.into(),
                });
        });

        let archive = source
            .snapshot_runtime_archive(&"b".repeat(64))
            .expect("single pending AVM2 LoadBytes entry should snapshot");
        assert_eq!(archive.movie_loaders.len(), 1);
        assert_eq!(archive.loader_callbacks.len(), 1);
        assert_eq!(
            archive.movie_loaders[0].status,
            crate::player_state::MovieLoaderArchiveStatus::Parsing
        );

        let mut malformed_archive = archive.clone();
        let loader_info_node = malformed_archive
            .nodes
            .iter_mut()
            .find(|node| node.type_tag == "ruffle.avm2.loader_info_object.v1")
            .unwrap();
        loader_info_node.payload["complete_event_fired"] = serde_json::json!("invalid");
        let malformed_target = PlayerBuilder::new()
            .with_movie(movie.clone())
            .with_autoplay(false)
            .build();
        let mut malformed_target = malformed_target.lock().unwrap();
        while !malformed_target.preload(&mut ExecutionLimit::none()) {}
        let before_failure = malformed_target.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .unwrap()
                    .current_frame(),
            )
        });
        let mut invalid_callback_path_archive = archive.clone();
        invalid_callback_path_archive.loader_callbacks[0]
            .display_path
            .as_mut()
            .unwrap()
            .segments
            .push(crate::player_state::DisplayObjectPathSegment {
                depth: 1,
                name: None,
                kind: crate::player_state::DisplayObjectPathKind::MovieClip,
            });
        assert!(matches!(
            malformed_target
                .restore_runtime_archive(&invalid_callback_path_archive, &"b".repeat(64)),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                crate::player_state::PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        let after_callback_path_failure = malformed_target.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .unwrap()
                    .current_frame(),
            )
        });
        assert_eq!(after_callback_path_failure, before_failure);

        let mut invalid_avm1_root_archive = archive.clone();
        let avm1_root = invalid_avm1_root_archive
            .avm1_runtime
            .as_ref()
            .unwrap()
            .root_node_ids()
            .next()
            .unwrap();
        invalid_avm1_root_archive
            .nodes
            .iter_mut()
            .find(|node| node.id == avm1_root)
            .unwrap()
            .type_tag = "ruffle.avm2.date_object.v1".to_owned();
        assert!(matches!(
            malformed_target.restore_runtime_archive(&invalid_avm1_root_archive, &"b".repeat(64)),
            Err(crate::player_state::PlayerStateOperationError::Archive(
                crate::player_state::PlayerStateArchiveError::InvalidSwfMovieData
            ))
        ));
        let after_avm1_root_failure = malformed_target.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .unwrap()
                    .current_frame(),
            )
        });
        assert_eq!(after_avm1_root_failure, before_failure);

        let mut invalid_loader_domain_archive = archive.clone();
        invalid_loader_domain_archive.movie_loaders[0].movie_domain_id = Some(u32::MAX);
        assert!(invalid_loader_domain_archive.validate().is_err());
        assert!(
            malformed_target
                .restore_runtime_archive(&invalid_loader_domain_archive, &"b".repeat(64))
                .is_err()
        );
        let after_loader_domain_failure = malformed_target.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .unwrap()
                    .current_frame(),
            )
        });
        assert_eq!(after_loader_domain_failure, before_failure);
        let mut invalid_loader_default_domain_archive = archive.clone();
        invalid_loader_default_domain_archive.movie_loaders[0].default_domain_id = Some(u32::MAX);
        assert!(invalid_loader_default_domain_archive.validate().is_err());
        assert!(
            malformed_target
                .restore_runtime_archive(&invalid_loader_default_domain_archive, &"b".repeat(64))
                .is_err()
        );
        let after_default_domain_failure = malformed_target.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .unwrap()
                    .current_frame(),
            )
        });
        assert_eq!(after_default_domain_failure, before_failure);
        let mut invalid_loader_parent_archive = archive.clone();
        invalid_loader_parent_archive
            .avm2_domains
            .push(crate::player_state::Avm2DomainRecord {
                id: 2,
                parent_id: Some(0),
                live: true,
            });
        invalid_loader_parent_archive.movie_loaders[0].movie_domain_id = Some(2);
        assert!(invalid_loader_parent_archive.validate().is_err());
        assert!(
            malformed_target
                .restore_runtime_archive(&invalid_loader_parent_archive, &"b".repeat(64))
                .is_err()
        );
        let after_parent_domain_failure = malformed_target.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .unwrap()
                    .current_frame(),
            )
        });
        assert_eq!(after_parent_domain_failure, before_failure);
        assert!(matches!(
            malformed_target.restore_runtime_archive(&malformed_archive, &"b".repeat(64)),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                crate::player_state::PlayerStateRestoreError::InvalidNodeData
            ))
        ));
        let after_failure = malformed_target.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .unwrap()
                    .current_frame(),
            )
        });
        assert_eq!(after_failure, before_failure);

        let mut malformed_edge_archive = archive.clone();
        let loader_stage_node = malformed_edge_archive
            .nodes
            .iter_mut()
            .find(|node| node.type_tag == "ruffle.avm2.loader_stage_object.v1")
            .unwrap();
        loader_stage_node.payload["loader_info"] = serde_json::json!(u32::MAX);
        assert!(matches!(
            malformed_target.restore_runtime_archive(&malformed_edge_archive, &"b".repeat(64)),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                crate::player_state::PlayerStateRestoreError::InvalidNodeData
            ))
        ));
        let after_edge_failure = malformed_target.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .unwrap()
                    .current_frame(),
            )
        });
        assert_eq!(after_edge_failure, before_failure);

        let mut invalid_tag_stream_position_archive = archive.clone();
        let loader_stage_node = invalid_tag_stream_position_archive
            .nodes
            .iter_mut()
            .find(|node| node.type_tag == "ruffle.avm2.loader_stage_object.v1")
            .unwrap();
        loader_stage_node.payload["has_load_bytes_content"] = serde_json::json!(true);
        loader_stage_node.payload["content_root_state"] = serde_json::json!({
            "kind":"movie_clip",
            "current_frame":1,
            "playing":true,
            "tag_stream_position":u64::MAX,
        });
        assert!(matches!(
            malformed_target
                .restore_runtime_archive(&invalid_tag_stream_position_archive, &"b".repeat(64)),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                crate::player_state::PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        let after_tag_stream_position_failure =
            malformed_target.mutate_with_update_context(|context| {
                (
                    context.avm2.snapshot_domain_registry(context.gc_context),
                    context
                        .avm2
                        .snapshot_translation_unit_registry(context.gc_context),
                    context.load_manager.loader_handles(),
                    context.post_frame_callbacks.len(),
                    context
                        .stage
                        .root_clip()
                        .and_then(DisplayObject::as_movie_clip)
                        .unwrap()
                        .current_frame(),
                )
            });
        assert_eq!(after_tag_stream_position_failure, before_failure);

        let mut malformed_content_state_archive = archive.clone();
        let loader_stage_node = malformed_content_state_archive
            .nodes
            .iter_mut()
            .find(|node| node.type_tag == "ruffle.avm2.loader_stage_object.v1")
            .unwrap();
        loader_stage_node.payload["has_load_bytes_content"] = serde_json::json!(true);
        loader_stage_node.payload["content_root_state"] = serde_json::json!({
            "kind":"movie_clip",
            "current_frame":u64::from(u16::MAX) + 1,
            "playing":true,
        });
        assert!(matches!(
            malformed_target
                .restore_runtime_archive(&malformed_content_state_archive, &"b".repeat(64)),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                crate::player_state::PlayerStateRestoreError::InvalidNodeData
            ))
        ));
        let after_content_state_failure = malformed_target.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .unwrap()
                    .current_frame(),
            )
        });
        assert_eq!(after_content_state_failure, before_failure);

        let cold = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut cold = cold.lock().unwrap();
        while !cold.preload(&mut ExecutionLimit::none()) {}
        let frame_before_restore = cold.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .unwrap()
                    .current_frame(),
            )
        });
        let restore_result = cold.restore_runtime_archive(&archive, &"b".repeat(64));
        assert!(matches!(
            restore_result,
            Err(PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        let after_restore = cold.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .unwrap()
                    .current_frame(),
            )
        });
        assert_eq!(after_restore, frame_before_restore);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn avm2_translation_units_and_loadbytes_statuses_restore_without_initializers() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/loader_loadbytes_events/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        while !player.preload(&mut ExecutionLimit::none()) {}

        let (before, after, frame, manager_empty, callback_count) = player
            .mutate_with_update_context(|context| {
                let root = context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .expect("preloaded AVM2 root is a MovieClip");
                let frame = root.current_frame();
                let before = context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context);
                let manager_empty = context.load_manager.is_empty();
                let callback_count = context.post_frame_callbacks.len();

                root.register_eager_abc_for_restore(context, frame)
                    .expect("eager ABC tags register without executing their scripts");

                let after = context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context);
                (
                    before,
                    after,
                    root.current_frame(),
                    manager_empty == context.load_manager.is_empty(),
                    callback_count == context.post_frame_callbacks.len(),
                )
            });
        assert!(
            after.len() > before.len(),
            "ABC tags should add stable units"
        );
        assert_eq!(frame, 0, "registry bootstrap must not advance the root");
        assert!(
            manager_empty,
            "registry bootstrap must not run LoadBytes code"
        );
        assert!(
            callback_count,
            "registry bootstrap must not queue callbacks"
        );
        player.run_frame();
        let eager_initializer_ran =
            player.mutate_with_update_context(|context| !context.load_manager.is_empty());
        assert!(
            eager_initializer_ran,
            "the first normal frame must run the deferred LoadBytes initializer"
        );
    }

    #[test]
    fn combined_archive_restores_detached_clip_without_execution_ordinal() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/attach_movie_stop/test.swf");
        let make_player = || {
            let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
            PlayerBuilder::new()
                .with_movie(movie)
                .with_autoplay(false)
                .build()
        };
        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        let detached = source.mutate_with_update_context(|context| {
            let root = context.stage.root_clip()?;
            let mut container = root.as_container()?;
            let child = container
                .iter_render_list()
                .find(|child| child.as_movie_clip().is_some())?;
            container.remove_child(context, child);
            Some(())
        });
        assert!(
            detached.is_some(),
            "fixture should expose an AVM1 child clip"
        );

        let swf_hash = "e".repeat(64);
        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        let bytes = archive.to_json().unwrap();
        let json = String::from_utf8(bytes).unwrap();
        assert!(
            json.contains("DetachedClip"),
            "archive should store a detached subtree"
        );
        assert!(
            !json.contains("ExistingOrdinal"),
            "new saves must not use target ordinals"
        );

        let mut invalid_detached_root_json: serde_json::Value =
            serde_json::from_str(&json).unwrap();
        let detached_clip_tree = invalid_detached_root_json["avm1_runtime"]["clip_exec_entries"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find_map(|entry| entry.get_mut("DetachedClip"))
            .and_then(|entry| entry["display_tree"].as_array_mut())
            .expect("archive should contain the detached clip display tree");
        let detached_root = detached_clip_tree
            .iter_mut()
            .find(|node| node["path"].as_array().is_some_and(Vec::is_empty))
            .expect("detached clip display tree should have a root");
        detached_root["character_id"] = serde_json::json!(u16::MAX.to_string());
        let invalid_detached_root = PlayerStateArchive::from_json(
            &serde_json::to_vec(&invalid_detached_root_json).unwrap(),
        )
        .unwrap();
        assert!(invalid_detached_root.validate_swf(&swf_hash).is_ok());
        let invalid_target_player = make_player();
        let mut invalid_target = invalid_target_player.lock().unwrap();
        while !invalid_target.preload(&mut ExecutionLimit::none()) {}
        let invalid_target_before = invalid_target.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip);
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles().len(),
                context.post_frame_callbacks.len(),
                root.map(|root| (root.current_frame(), root.iter_render_list().count())),
            )
        });
        assert!(matches!(
            invalid_target.preflight_target_display_characters(&invalid_detached_root),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        assert!(
            invalid_target
                .restore_runtime_archive(&invalid_detached_root, &swf_hash)
                .is_err()
        );
        let invalid_target_after = invalid_target.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip);
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles().len(),
                context.post_frame_callbacks.len(),
                root.map(|root| (root.current_frame(), root.iter_render_list().count())),
            )
        });
        assert_eq!(
            invalid_target_after, invalid_target_before,
            "an unavailable detached-clip root must reject before mutation"
        );

        let mut invalid_detached_child_json: serde_json::Value =
            serde_json::from_str(&json).unwrap();
        let detached_tree = invalid_detached_child_json["avm1_runtime"]["clip_exec_entries"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find_map(|entry| entry.get_mut("DetachedClip"))
            .and_then(|entry| entry["display_tree"].as_array_mut())
            .expect("archive should contain the detached clip display tree");
        let mut detached_child = detached_tree
            .iter()
            .find(|node| node["path"].as_array().is_some_and(Vec::is_empty))
            .expect("detached clip display tree should have a root")
            .clone();
        detached_child["path"] = serde_json::json!([u32::MAX]);
        detached_tree.push(detached_child);
        let invalid_detached_child: PlayerStateArchive =
            serde_json::from_value(invalid_detached_child_json).unwrap();
        assert!(matches!(
            invalid_detached_child.validate_swf(&swf_hash),
            Err(crate::player_state::PlayerStateArchiveError::InvalidSwfMovieData)
        ));
        assert!(
            invalid_target
                .restore_runtime_archive(&invalid_detached_child, &swf_hash)
                .is_err()
        );
        let invalid_detached_child_after = invalid_target.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip);
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles().len(),
                context.post_frame_callbacks.len(),
                root.map(|root| (root.current_frame(), root.iter_render_list().count())),
            )
        });
        assert_eq!(invalid_detached_child_after, invalid_target_before);

        let mut invalid_nested_character_json: serde_json::Value =
            serde_json::from_str(&json).unwrap();
        let detached_tree = invalid_nested_character_json["avm1_runtime"]["clip_exec_entries"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find_map(|entry| entry.get_mut("DetachedClip"))
            .and_then(|entry| entry["display_tree"].as_array_mut())
            .expect("archive should contain the detached clip display tree");
        let mut missing_child = detached_tree
            .iter()
            .find(|node| node["path"].as_array().is_some_and(Vec::is_empty))
            .expect("detached clip display tree should have a root")
            .clone();
        missing_child["path"] = serde_json::json!([0]);
        missing_child["character_id"] = serde_json::json!(u16::MAX.to_string());
        missing_child["depth"] = serde_json::json!("9001");
        missing_child["avm1_object"] = serde_json::Value::Null;
        missing_child["movie_clip"] = serde_json::Value::Null;
        missing_child["name"] = serde_json::Value::Null;
        detached_tree.push(missing_child);
        let invalid_nested_character: PlayerStateArchive =
            serde_json::from_value(invalid_nested_character_json).unwrap();
        assert!(invalid_nested_character.validate_swf(&swf_hash).is_ok());
        assert!(matches!(
            invalid_target.preflight_target_display_characters(&invalid_nested_character),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        assert!(
            invalid_target
                .restore_runtime_archive(&invalid_nested_character, &swf_hash)
                .is_err()
        );
        let invalid_nested_character_after = invalid_target.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip);
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles().len(),
                context.post_frame_callbacks.len(),
                root.map(|root| (root.current_frame(), root.iter_render_list().count())),
            )
        });
        assert_eq!(invalid_nested_character_after, invalid_target_before);
        drop(invalid_target);

        let target_player = make_player();
        let mut target = target_player.lock().unwrap();
        while !target.preload(&mut ExecutionLimit::none()) {}
        let decoded = PlayerStateArchive::from_json(json.as_bytes()).unwrap();
        target.restore_runtime_archive(&decoded, &swf_hash).unwrap();

        let mut legacy_json: serde_json::Value = serde_json::from_str(&json).unwrap();
        legacy_json["version"] = serde_json::json!(5);
        legacy_json.as_object_mut().unwrap().remove("timers");
        legacy_json["avm1_runtime"]["clip_exec_entries"][0] =
            serde_json::json!({"ExistingOrdinal": 0});
        let legacy = PlayerStateArchive::from_json(&serde_json::to_vec(&legacy_json).unwrap())
            .expect("schema-5 ordinal archives remain readable");
        let legacy_target_player = make_player();
        let mut legacy_target = legacy_target_player.lock().unwrap();
        while !legacy_target.preload(&mut ExecutionLimit::none()) {}
        legacy_target
            .restore_runtime_archive(&legacy, &swf_hash)
            .unwrap();
    }

    #[test]
    fn player_round_trips_runtime_archive_with_display_object_nodes() {
        let player = PlayerBuilder::new().build();
        let mut player = player.lock().unwrap();
        let swf_hash = "b".repeat(64);

        let archive = player.snapshot_avm1_runtime_archive(&swf_hash).unwrap();
        assert!(
            archive
                .nodes
                .iter()
                .any(|node| node.payload["native"] == "movie_clip")
        );
        let encoded = archive.to_json().unwrap();
        let decoded = PlayerStateArchive::from_json(&encoded).unwrap();
        player
            .restore_avm1_runtime_archive(&decoded, &swf_hash)
            .unwrap();
    }

    #[test]
    fn runtime_archive_round_trips_avm1_function_scopes_and_native_aliases() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/define_function2/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut source = player.lock().unwrap();
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        source.enter_arena_mut(|mc, root, _| {
            let clip = root
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .expect("test movie should have a root MovieClip");
            clip.object1()
                .expect("AVM1 root has an object wrapper")
                .set_snapshot_property(
                    mc,
                    AvmString::new_utf8(mc, "checkpointMutation"),
                    Value::Number(43.25),
                    Attribute::empty(),
                );
        });

        let swf_hash = "d".repeat(64);
        let archive = source.snapshot_avm1_runtime_archive(&swf_hash).unwrap();
        assert!(
            archive
                .nodes
                .iter()
                .any(|node| { node.type_tag == "avm1.function_object.v1" })
        );
        assert!(
            archive
                .nodes
                .iter()
                .any(|node| { node.type_tag == "avm1.external_function.v1" })
        );
        let encoded = archive.to_json().unwrap();
        let decoded = PlayerStateArchive::from_json(&encoded).unwrap();

        let movie = crate::tag_utils::movie_from_path(movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut restored = player.lock().unwrap();
        let mut invalid_display_root_json = serde_json::to_value(&decoded).unwrap();
        invalid_display_root_json["avm1_runtime"]["display_tree"][0]["character_id"] =
            serde_json::json!("different-root");
        let invalid_display_root: PlayerStateArchive =
            serde_json::from_value(invalid_display_root_json).unwrap();
        let before_invalid_display_root = restored.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|root| root.current_frame()),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
            )
        });
        assert!(matches!(
            restored.restore_avm1_runtime_archive(&invalid_display_root, &swf_hash),
            Err(PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        let after_invalid_display_root = restored.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|root| root.current_frame()),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
            )
        });
        assert_eq!(after_invalid_display_root, before_invalid_display_root);

        let mut invalid_callable_path_json = serde_json::to_value(&decoded).unwrap();
        invalid_callable_path_json["avm1_runtime"]["external_callable_bindings"][0]["path"] = serde_json::json!([{
            "wide": false,
            "units": [95, 110, 111, 83, 117, 99, 104, 67, 97, 108, 108, 97, 98, 108, 101, 71, 108, 111, 98, 97, 108]
        }]);
        let invalid_callable_path: PlayerStateArchive =
            serde_json::from_value(invalid_callable_path_json).unwrap();
        let before_invalid_callable_path = restored.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|root| root.current_frame()),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
            )
        });
        assert!(matches!(
            restored.restore_avm1_runtime_archive(&invalid_callable_path, &swf_hash),
            Err(PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        let after_invalid_callable_path = restored.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|root| root.current_frame()),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
            )
        });
        assert_eq!(after_invalid_callable_path, before_invalid_callable_path);

        let mut invalid_clip_exec_path_json = serde_json::to_value(&decoded).unwrap();
        let clip_exec_entries = invalid_clip_exec_path_json["avm1_runtime"]["clip_exec_entries"]
            .as_array_mut()
            .unwrap();
        let display_path = clip_exec_entries
            .iter_mut()
            .find_map(|entry| entry.get_mut("DisplayPath"))
            .expect("root clip should have a display-path execution entry");
        *display_path = serde_json::json!([u32::MAX]);
        let invalid_clip_exec_path: PlayerStateArchive =
            serde_json::from_value(invalid_clip_exec_path_json).unwrap();
        let before_invalid_clip_exec_path = restored.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|root| root.current_frame()),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
            )
        });
        assert!(matches!(
            restored.restore_avm1_runtime_archive(&invalid_clip_exec_path, &swf_hash),
            Err(PlayerStateOperationError::Archive(
                crate::player_state::PlayerStateArchiveError::InvalidSwfMovieData
            ))
        ));
        let after_invalid_clip_exec_path = restored.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|root| root.current_frame()),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
            )
        });
        assert_eq!(after_invalid_clip_exec_path, before_invalid_clip_exec_path);

        let mut invalid_display_child_path_json = serde_json::to_value(&decoded).unwrap();
        let display_tree = invalid_display_child_path_json["avm1_runtime"]["display_tree"]
            .as_array_mut()
            .unwrap();
        let child_path = display_tree
            .iter_mut()
            .find_map(|node| {
                node.get_mut("path")
                    .and_then(serde_json::Value::as_array_mut)
                    .filter(|path| !path.is_empty())
            })
            .expect("root MovieClip should have a child path");
        child_path[0] = serde_json::json!(u32::MAX);
        let exec_path = invalid_display_child_path_json["avm1_runtime"]["clip_exec_entries"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find_map(|entry| entry.get_mut("DisplayPath"))
            .expect("root MovieClip should have a clip-exec path");
        *exec_path = serde_json::json!([u32::MAX]);
        let invalid_display_child_path: PlayerStateArchive =
            serde_json::from_value(invalid_display_child_path_json).unwrap();
        assert!(matches!(
            restored.restore_avm1_runtime_archive(&invalid_display_child_path, &swf_hash),
            Err(PlayerStateOperationError::Archive(
                crate::player_state::PlayerStateArchiveError::InvalidSwfMovieData
            ))
        ));
        let after_invalid_display_child_path = restored.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|root| root.current_frame()),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
            )
        });
        assert_eq!(
            after_invalid_display_child_path,
            before_invalid_clip_exec_path
        );

        let mut invalid_action_target_json = serde_json::to_value(&decoded).unwrap();
        invalid_action_target_json["avm1_runtime"]["action_queue"] = serde_json::json!([{
            "clip_target": {"ClipExecIndex": u32::MAX},
            "action_type": {"Normal": {"bytecode": [], "name": "MovieClipAction"}},
            "is_unload": false,
        }]);
        let invalid_action_target: PlayerStateArchive =
            serde_json::from_value(invalid_action_target_json).unwrap();
        assert!(matches!(
            restored.restore_avm1_runtime_archive(&invalid_action_target, &swf_hash),
            Err(PlayerStateOperationError::Archive(
                crate::player_state::PlayerStateArchiveError::InvalidSwfMovieData
            ))
        ));
        let after_invalid_action_target = restored.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|root| root.current_frame()),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
            )
        });
        assert_eq!(after_invalid_action_target, before_invalid_clip_exec_path);

        let mut invalid_function_root_json = serde_json::to_value(&decoded).unwrap();
        let external_function_node_id = invalid_function_root_json["nodes"]
            .as_array()
            .and_then(|nodes| {
                nodes
                    .iter()
                    .find(|node| node["type_tag"] == "avm1.external_function.v1")
            })
            .and_then(|node| node.get("id"))
            .cloned()
            .expect("archive should contain an external function node");
        invalid_function_root_json["avm1_runtime"]["function_object_ids"][0] =
            external_function_node_id;
        let invalid_function_root: PlayerStateArchive =
            serde_json::from_value(invalid_function_root_json).unwrap();
        assert!(matches!(
            restored.restore_avm1_runtime_archive(&invalid_function_root, &swf_hash),
            Err(PlayerStateOperationError::Archive(
                crate::player_state::PlayerStateArchiveError::InvalidSwfMovieData
            ))
        ));
        let after_invalid_function_root = restored.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|root| root.current_frame()),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
            )
        });
        assert_eq!(after_invalid_function_root, before_invalid_clip_exec_path);

        let mut invalid_callable_alias_json = serde_json::to_value(&decoded).unwrap();
        let function_node_id = invalid_callable_alias_json["avm1_runtime"]["function_object_ids"]
            .as_array()
            .and_then(|ids| ids.first())
            .cloned()
            .expect("archive should have a function object node");
        let native_alias = invalid_callable_alias_json["avm1_runtime"]["native_callable_aliases"]
            .as_array_mut()
            .expect("archive should contain native callable aliases");
        native_alias.push(serde_json::json!({
            "node_id": function_node_id,
            "code_node": function_node_id,
        }));
        let invalid_callable_alias: PlayerStateArchive =
            serde_json::from_value(invalid_callable_alias_json).unwrap();
        assert!(matches!(
            restored.restore_avm1_runtime_archive(&invalid_callable_alias, &swf_hash),
            Err(PlayerStateOperationError::Archive(
                crate::player_state::PlayerStateArchiveError::InvalidSwfMovieData
            ))
        ));
        let after_invalid_callable_alias = restored.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|root| root.current_frame()),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
            )
        });
        assert_eq!(after_invalid_callable_alias, before_invalid_clip_exec_path);

        restored
            .restore_avm1_runtime_archive(&decoded, &swf_hash)
            .unwrap();
        let property_and_call_restored = restored.update(|context| {
            let clip = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .expect("restored test movie should have a root MovieClip");
            let object = clip
                .object1()
                .expect("restored AVM1 root has an object wrapper");
            let property = object.get_snapshot_property(AvmString::new_utf8(
                context.gc_context,
                "checkpointMutation",
            ));
            let property_restored =
                matches!(property, Some(Value::Number(value)) if value == 43.25);
            let function =
                object.get_snapshot_property(AvmString::new_utf8(context.gc_context, "f"));
            let Some(Value::Object(function)) = function else {
                return false;
            };
            let mut activation = Activation::from_nothing(
                context,
                ActivationIdentifier::root("restored checkpoint function"),
                DisplayObject::MovieClip(clip),
            );
            property_restored
                && function
                    .call("f", &mut activation, object.into(), &[])
                    .is_ok()
        });
        assert!(property_and_call_restored);
    }

    #[test]
    fn avm2_object_archive_cold_restores_object_array_cycle() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/array_holes/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut source = player.lock().unwrap();
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);

        let first_translation_unit_id = source.mutate_with_update_context(|context| {
            let unit = context.avm2.translation_unit_by_id(context.gc_context, 0)?;
            context.avm2.translation_unit_id(context.gc_context, unit)
        });
        assert_eq!(first_translation_unit_id, Some(0));
        let source_method_key = source.mutate_with_update_context(|context| {
            let method =
                crate::avm2::Avm2::resolve_method_by_snapshot_id(context, 0, 0, false).unwrap()?;
            Some((
                context
                    .avm2
                    .translation_unit_id(context.gc_context, method.translation_unit())?,
                method.abc_method_index(),
                method.is_function(),
            ))
        });
        assert_eq!(source_method_key, Some((0, 0, false)));

        let root_handle = source.mutate_with_update_context(|context| {
            let root = crate::avm2::object::ScriptObject::new_object(context);
            let array = ArrayObject::empty(context);
            root.set_dynamic_property(
                AvmString::new_utf8(context.gc_context, "items"),
                array.into(),
                context.gc_context,
            );
            root.set_dynamic_property(
                AvmString::new_utf8(context.gc_context, "marker"),
                crate::avm2::Value::Number(43.25),
                context.gc_context,
            );
            let event_dispatcher_class = context.avm2.classes().eventdispatcher;
            let shared_events = crate::avm2::object::ScriptObject::custom_object(
                context.gc_context,
                event_dispatcher_class.inner_class_definition(),
                Some(event_dispatcher_class.prototype()),
                event_dispatcher_class.instance_vtable(),
            );
            root.set_dynamic_property(
                AvmString::new_utf8(context.gc_context, "sharedEvents"),
                shared_events.into(),
                context.gc_context,
            );
            let root_movie = *context.root_swf;
            let mut activation = Avm2Activation::from_nothing(context);
            let loader_info = crate::avm2::object::LoaderInfoObject::not_yet_loaded(
                &mut activation,
                root_movie,
                None,
                None,
                true,
            )
            .unwrap();
            loader_info.set_content_type(crate::loader::ContentType::Swf);
            loader_info.set_expose_content();
            drop(activation);
            root.set_dynamic_property(
                AvmString::new_utf8(context.gc_context, "loaderInfo"),
                loader_info.into(),
                context.gc_context,
            );
            let custom_proto = crate::avm2::object::ScriptObject::new_object(context);
            custom_proto.set_dynamic_property(
                AvmString::new_utf8(context.gc_context, "prototypeMarker"),
                crate::avm2::Value::Integer(73),
                context.gc_context,
            );
            root.set_proto(context.gc_context, custom_proto);
            array.base().set_proto_option(context.gc_context, None);
            array
                .storage_mut(context.gc_context)
                .set(0, crate::avm2::Value::Object(root));
            array.storage_mut(context.gc_context).set(
                2,
                crate::avm2::Value::String(AvmString::new_utf8(context.gc_context, "tail")),
            );
            Avm2ObjectHandle::stash(context, root)
        });
        let swf_hash = "e".repeat(64);
        let archive = source
            .snapshot_avm2_object_archive(&root_handle, &swf_hash)
            .unwrap();
        assert!(
            archive
                .nodes
                .iter()
                .any(|node| node.type_tag == "ruffle.avm2.script_object.v1")
        );
        assert!(
            archive
                .nodes
                .iter()
                .any(|node| node.type_tag == "ruffle.avm2.array_object.v1")
        );
        assert!(
            archive
                .nodes
                .iter()
                .any(|node| node.type_tag == "ruffle.avm2.event_dispatcher.v1")
        );
        assert!(
            archive
                .nodes
                .iter()
                .any(|node| node.type_tag == "ruffle.avm2.loader_info_object.v1")
        );
        assert!(
            archive
                .nodes
                .iter()
                .any(|node| node.type_tag == "ruffle.avm2.uncaught_error_events.v1")
        );
        assert_eq!(
            archive.avm2_domains,
            vec![
                crate::player_state::Avm2DomainRecord {
                    id: 0,
                    parent_id: None,
                    live: true,
                },
                crate::player_state::Avm2DomainRecord {
                    id: 1,
                    parent_id: Some(0),
                    live: true,
                },
            ]
        );
        assert!(!archive.avm2_translation_units.is_empty());
        assert!(
            archive
                .avm2_translation_units
                .iter()
                .enumerate()
                .all(|(id, unit)| unit.id == id as u32 && unit.live)
        );
        let mut invalid_domains = archive.clone();
        invalid_domains.avm2_domains[1].parent_id = Some(1);
        assert_eq!(
            invalid_domains.validate(),
            Err(crate::player_state::PlayerStateArchiveError::InvalidDomainRegistry)
        );
        let mut invalid_units = archive.clone();
        invalid_units.avm2_translation_units[0].domain_id = Some(u32::MAX);
        assert_eq!(
            invalid_units.validate(),
            Err(crate::player_state::PlayerStateArchiveError::InvalidTranslationUnitRegistry)
        );
        let encoded = archive.to_json().unwrap();
        let decoded = PlayerStateArchive::from_json(&encoded).unwrap();

        let movie = crate::tag_utils::movie_from_path(movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut restored = player.lock().unwrap();
        restored.set_is_playing(true);
        restored.run_frame();
        restored.set_is_playing(false);
        let target_method_key = restored.mutate_with_update_context(|context| {
            let method =
                crate::avm2::Avm2::resolve_method_by_snapshot_id(context, 0, 0, false).unwrap()?;
            Some((
                context
                    .avm2
                    .translation_unit_id(context.gc_context, method.translation_unit())?,
                method.abc_method_index(),
                method.is_function(),
            ))
        });
        assert_eq!(target_method_key, source_method_key);
        let mut mismatched_domains = decoded.clone();
        mismatched_domains
            .avm2_domains
            .push(crate::player_state::Avm2DomainRecord {
                id: 2,
                parent_id: Some(1),
                live: true,
            });
        assert!(matches!(
            restored.restore_avm2_object_archive(&mismatched_domains, &swf_hash),
            Err(PlayerStateOperationError::Restore(
                crate::player_state::PlayerStateRestoreError::InvalidNodeData
            ))
        ));
        let mut mismatched_units = decoded.clone();
        let next_unit_id = mismatched_units.avm2_translation_units.len() as u32;
        mismatched_units.avm2_translation_units.push(
            crate::player_state::Avm2TranslationUnitRecord {
                id: next_unit_id,
                domain_id: Some(0),
                live: true,
                class_count: Some(0),
                abc_sha256: Some("0".repeat(64)),
            },
        );
        assert!(matches!(
            restored.restore_avm2_object_archive(&mismatched_units, &swf_hash),
            Err(PlayerStateOperationError::Restore(
                crate::player_state::PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        let restored_handle = restored
            .restore_avm2_object_archive(&decoded, &swf_hash)
            .unwrap();
        let graph_matches = restored.mutate_with_update_context(|context| {
            let root = restored_handle.fetch(context);
            let Some(crate::avm2::Value::Object(items)) =
                root.get_dynamic_property(AvmString::new_utf8(context.gc_context, "items"))
            else {
                return false;
            };
            let Avm2Object::ArrayObject(items) = items else {
                return false;
            };
            let cycle_matches = matches!(items.storage().get(0),
                Some(crate::avm2::Value::Object(back)) if Avm2Object::ptr_eq(back, root));
            let hole_matches = items.storage().length() == 3 && items.storage().get(1).is_none();
            let tail_matches = matches!(items.storage().get(2),
                Some(crate::avm2::Value::String(value)) if value.to_utf8_lossy() == "tail");
            let marker_matches = matches!(root.get_dynamic_property(AvmString::new_utf8(
                context.gc_context,
                "marker",
            )), Some(crate::avm2::Value::Number(value)) if value == 43.25);
            let shared_events_matches = matches!(
                root.get_dynamic_property(AvmString::new_utf8(
                    context.gc_context,
                    "sharedEvents",
                )),
                Some(crate::avm2::Value::Object(crate::avm2::Object::ScriptObject(dispatcher)))
                    if dispatcher.base().instance_class()
                        == context.avm2.classes().eventdispatcher.inner_class_definition()
            );
            let loader_info_matches = match root.get_dynamic_property(AvmString::new_utf8(
                context.gc_context,
                "loaderInfo",
            )) {
                Some(crate::avm2::Value::Object(crate::avm2::Object::LoaderInfoObject(info))) => {
                    info.content_type_for_snapshot() == crate::loader::ContentType::Swf
                        && info.expose_content()
                        && !info.init_event_fired()
                        && !info.complete_event_fired()
                        && matches!(
                            info.loader_stream(),
                            crate::avm2::object::LoaderStream::NotYetLoaded(
                                _,
                                None,
                                true
                            )
                        )
                        && matches!(
                            info.shared_events(),
                            crate::avm2::Object::ScriptObject(dispatcher)
                                if dispatcher.base().instance_class()
                                    == context.avm2.classes().eventdispatcher.inner_class_definition()
                        )
                        && matches!(
                            info.uncaught_error_events(),
                            crate::avm2::Object::ScriptObject(dispatcher)
                                if dispatcher.base().instance_class()
                                    == context.avm2.classes().uncaughterrorevents.inner_class_definition()
                        )
                }
                _ => false,
            };
            let prototype_matches = root.proto().is_some_and(|proto| {
                matches!(
                    proto.get_dynamic_property(AvmString::new_utf8(
                        context.gc_context,
                        "prototypeMarker",
                    )),
                    Some(crate::avm2::Value::Integer(73))
                )
            });
            cycle_matches
                && hole_matches
                && tail_matches
                && marker_matches
                && shared_events_matches
                && loader_info_matches
                && prototype_matches
                && items.base().proto().is_none()
        });
        assert!(graph_matches);
    }

    #[test]
    fn avm2_custom_class_archive_cold_restores_slots_and_prototype() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/amf_vector/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut source = player.lock().unwrap();
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        let avm1_archive = source
            .snapshot_avm1_runtime_archive(&"d".repeat(64))
            .expect("AVM1 clip execution roots should survive detached display children");
        assert!(avm1_archive.avm1_runtime.is_some());

        let (object_handle, class_key, slot_count, global_key) =
            source.mutate_with_update_context(|context| {
                let unit_count = context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context)
                    .len();
                let mut found = None;
                'units: for unit_id in 0..unit_count as u32 {
                    let Some(unit) = context
                        .avm2
                        .translation_unit_by_id(context.gc_context, unit_id)
                    else {
                        continue;
                    };
                    for class_index in 0..unit.abc().instances.len() as u32 {
                        let domain = unit.domain();
                        let mut activation =
                            crate::avm2::activation::Activation::from_domain(context, domain);
                        activation.set_outer(ScopeChain::new(domain));
                        let loaded = unit.load_class(class_index, &mut activation);
                        drop(activation);
                        let Ok(class) = loaded else {
                            continue;
                        };
                        if class.name().local_name().to_utf8_lossy() != "NoAliasClass" {
                            continue;
                        }
                        let Some(class_object) = class.class_object() else {
                            continue;
                        };
                        let mut global_key = None;
                        for script_index in 0..unit.abc().scripts.len() as u32 {
                            let Some(script) = unit.get_script(script_index as usize) else {
                                continue;
                            };
                            if script.domain().is_playerglobals_domain(&context.avm2) {
                                continue;
                            }
                            let Avm2Object::ScriptObject(global) =
                                script.global_object_for_snapshot()
                            else {
                                continue;
                            };
                            global.set_dynamic_property(
                                AvmString::new_utf8(context.gc_context, "checkpointDomainGlobal"),
                                crate::avm2::Value::Integer(109),
                                context.gc_context,
                            );
                            global_key = Some((unit_id, script_index));
                            break;
                        }
                        let global_key = global_key
                            .expect("fixture should expose an application Script global object");
                        let instance = ScriptObject(gc_arena::Gc::new(
                            context.gc_context,
                            ScriptObjectData::new(class_object),
                        ));
                        let slot_count = instance.base().vtable().slot_count();
                        if slot_count == 0 {
                            continue;
                        }
                        instance.base().set_slot(
                            0,
                            crate::avm2::Value::String(AvmString::new_utf8(
                                context.gc_context,
                                "checkpoint slot",
                            )),
                            context.gc_context,
                        );
                        instance.set_dynamic_property(
                            AvmString::new_utf8(context.gc_context, "checkpointDynamic"),
                            crate::avm2::Value::Integer(83),
                            context.gc_context,
                        );
                        let custom_proto = ScriptObject::new_object(context);
                        custom_proto.set_dynamic_property(
                            AvmString::new_utf8(context.gc_context, "customClassProtoMarker"),
                            crate::avm2::Value::Integer(97),
                            context.gc_context,
                        );
                        instance.base().set_proto(context.gc_context, custom_proto);
                        let unit_id = context
                            .avm2
                            .translation_unit_id(context.gc_context, unit)
                            .expect("loaded class must belong to a registered TranslationUnit");
                        found = Some((
                            Avm2ObjectHandle::stash(context, instance.into()),
                            (unit_id, class_index),
                            slot_count,
                            global_key,
                        ));
                        break 'units;
                    }
                }
                found.expect("fixture should expose a slotted NoAliasClass ABC instance")
            });
        let swf_hash = "f".repeat(64);
        let archive = source
            .snapshot_avm2_object_archive(&object_handle, &swf_hash)
            .unwrap();
        let custom_node = archive
            .nodes
            .iter()
            .find(|node| node.type_tag == "ruffle.avm2.custom_script_object.v1")
            .expect("custom ABC instance should have a typed archive node");
        assert!(
            archive
                .nodes
                .iter()
                .any(|node| node.type_tag == "ruffle.avm2.script_global.v1")
        );
        assert!(
            archive
                .nodes
                .iter()
                .any(|node| node.type_tag == "ruffle.avm2.class_object.v1")
        );
        assert_eq!(
            custom_node.payload["class"]["unit_id"].as_u64(),
            Some(class_key.0 as u64)
        );
        assert_eq!(
            custom_node.payload["class"]["class_index"].as_u64(),
            Some(class_key.1 as u64)
        );
        let decoded = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        let mut schema_28_archive = decoded.clone();
        schema_28_archive.version = 28;
        for unit in &mut schema_28_archive.avm2_translation_units {
            unit.class_count = None;
            unit.abc_sha256 = None;
        }
        let schema_28_json = schema_28_archive.to_json().unwrap();
        let schema_28_decoded = PlayerStateArchive::from_json(&schema_28_json).unwrap();
        assert!(schema_28_decoded.validate().is_ok());
        assert!(
            schema_28_decoded
                .avm2_translation_units
                .iter()
                .all(|unit| unit.class_count.is_none())
        );
        let schema_28_movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let schema_28_player = PlayerBuilder::new()
            .with_movie(schema_28_movie)
            .with_autoplay(false)
            .build();
        let mut schema_28_target = schema_28_player.lock().unwrap();
        schema_28_target.set_is_playing(true);
        schema_28_target.run_frame();
        schema_28_target.set_is_playing(false);
        schema_28_target
            .restore_avm2_object_archive(&schema_28_decoded, &swf_hash)
            .expect("schema-28 archives without class counts remain readable");

        let mut schema_29_archive = decoded.clone();
        schema_29_archive.version = 29;
        for unit in &mut schema_29_archive.avm2_translation_units {
            unit.abc_sha256 = None;
        }
        let schema_29_decoded =
            PlayerStateArchive::from_json(&schema_29_archive.to_json().unwrap()).unwrap();
        assert!(schema_29_decoded.validate().is_ok());
        assert!(
            schema_29_decoded
                .avm2_translation_units
                .iter()
                .filter(|unit| unit.live)
                .all(|unit| unit.class_count.is_some() && unit.abc_sha256.is_none())
        );
        let schema_29_movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let schema_29_player = PlayerBuilder::new()
            .with_movie(schema_29_movie)
            .with_autoplay(false)
            .build();
        let mut schema_29_target = schema_29_player.lock().unwrap();
        schema_29_target.set_is_playing(true);
        schema_29_target.run_frame();
        schema_29_target.set_is_playing(false);
        schema_29_target
            .restore_avm2_object_archive(&schema_29_decoded, &swf_hash)
            .expect("schema-29 archives without ABC hashes remain readable");

        let mut invalid_class_archive = decoded.clone();
        invalid_class_archive
            .nodes
            .iter_mut()
            .find(|node| node.type_tag == "ruffle.avm2.custom_script_object.v1")
            .expect("custom ABC instance should remain addressable after decode")
            .payload["class"]["unit_id"] = serde_json::Value::from(u32::MAX);
        let invalid_target_movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let invalid_target_player = PlayerBuilder::new()
            .with_movie(invalid_target_movie)
            .with_autoplay(false)
            .build();
        let mut invalid_target = invalid_target_player.lock().unwrap();
        invalid_target.set_is_playing(true);
        invalid_target.run_frame();
        invalid_target.set_is_playing(false);
        assert!(invalid_target.mutate_with_update_context(|context| {
            context
                .avm2
                .translation_unit_by_id(context.gc_context, class_key.0)
                .is_some()
        }));
        let target_before = invalid_target.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|root| root.current_frame()),
            )
        });
        let class_preflight =
            invalid_target.preflight_runtime_unit_dependencies(&invalid_class_archive);
        assert!(
            matches!(
                class_preflight,
                Err(PlayerStateOperationError::Restore(
                    PlayerStateRestoreError::InvalidNodeData
                ))
            ),
            "class preflight returned {class_preflight:?}"
        );
        let mut invalid_class_index_archive = decoded.clone();
        invalid_class_index_archive
            .nodes
            .iter_mut()
            .find(|node| node.type_tag == "ruffle.avm2.custom_script_object.v1")
            .expect("custom ABC instance should remain addressable after decode")
            .payload["class"]["class_index"] = serde_json::Value::from(u32::MAX);
        assert!(matches!(
            invalid_target.preflight_runtime_unit_dependencies(&invalid_class_index_archive),
            Err(PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        let mut mismatched_class_count_archive = decoded.clone();
        mismatched_class_count_archive.avm2_translation_units[class_key.0 as usize].class_count =
            Some(u32::MAX);
        assert!(matches!(
            invalid_target.preflight_runtime_unit_dependencies(&mismatched_class_count_archive),
            Err(PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));

        let mut bootstrap_class_archive = decoded.clone();
        let bootstrap_domain_id = bootstrap_class_archive.avm2_translation_units
            [class_key.0 as usize]
            .domain_id
            .expect("custom class TranslationUnit has an owning domain");
        let root_movie_snapshot = invalid_target.mutate_with_update_context(|context| {
            context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .expect("cold target has a root movie")
                .movie()
                .snapshot()
                .unwrap()
        });
        let bootstrap_movie_id = bootstrap_class_archive
            .add_swf_movie_data(root_movie_snapshot)
            .unwrap();
        let bootstrap_unit_id =
            u32::try_from(bootstrap_class_archive.avm2_translation_units.len()).unwrap();
        let bootstrap_class_count = bootstrap_class_archive.avm2_translation_units
            [class_key.0 as usize]
            .class_count
            .expect("new archive stores exact ABC class counts");
        let bootstrap_abc_sha256 = bootstrap_class_archive.avm2_translation_units
            [class_key.0 as usize]
            .abc_sha256
            .clone()
            .expect("new archive stores canonical ABC hashes");
        bootstrap_class_archive.avm2_translation_units.push(
            crate::player_state::Avm2TranslationUnitRecord {
                id: bootstrap_unit_id,
                domain_id: Some(bootstrap_domain_id),
                live: true,
                class_count: Some(bootstrap_class_count),
                abc_sha256: Some(bootstrap_abc_sha256.clone()),
            },
        );
        bootstrap_class_archive
            .add_movie_loader(crate::player_state::MovieLoaderArchiveRecord {
                handle: crate::loader::LoaderHandle::default(),
                movie_data: Some(bootstrap_movie_id),
                status: crate::player_state::MovieLoaderArchiveStatus::Parsing,
                vm_kind: crate::player_state::MovieLoaderVmKind::Avm2,
                default_domain_id: Some(bootstrap_domain_id),
                movie_domain_id: Some(bootstrap_domain_id),
            })
            .unwrap();
        {
            let bootstrap_class_node = bootstrap_class_archive
                .nodes
                .iter_mut()
                .find(|node| node.type_tag == "ruffle.avm2.custom_script_object.v1")
                .expect("custom ABC instance should remain addressable after decode");
            bootstrap_class_node.payload["class"]["unit_id"] =
                serde_json::Value::from(bootstrap_unit_id);
            bootstrap_class_node.payload["class"]["class_index"] =
                serde_json::Value::from(class_key.1);
        }
        let bootstrap_class_preflight =
            invalid_target.preflight_runtime_unit_dependencies(&bootstrap_class_archive);
        assert!(
            bootstrap_class_preflight.is_ok(),
            "valid bootstrap-only class index returned {bootstrap_class_preflight:?}"
        );
        {
            let bootstrap_class_node = bootstrap_class_archive
                .nodes
                .iter_mut()
                .find(|node| node.type_tag == "ruffle.avm2.custom_script_object.v1")
                .expect("custom ABC instance should remain addressable after decode");
            bootstrap_class_node.payload["class"]["unit_id"] =
                serde_json::Value::from(bootstrap_unit_id);
            bootstrap_class_node.payload["class"]["class_index"] =
                serde_json::Value::from(u32::MAX);
        }
        assert!(matches!(
            invalid_target.preflight_runtime_unit_dependencies(&bootstrap_class_archive),
            Err(PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));

        let root_abc_sha256 = bootstrap_abc_sha256.clone();
        let mut load_bytes_candidate = None;
        for relative_path in [
            "../tests/tests/swfs/avm2/large_preload_from_bytes/test.swf",
            "../tests/tests/swfs/avm2/key_input_numpad/test.swf",
            "../tests/tests/swfs/avm2/textblock_properties/test.swf",
            "../tests/tests/swfs/avm2/loaderinfo_quine/test.swf",
        ] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(relative_path);
            let movie = crate::tag_utils::movie_from_path(path, None).unwrap();
            let snapshot = movie.snapshot().unwrap();
            if let Some(signature) = Player::archived_swf_abc_signatures(&snapshot, 0)
                .unwrap()
                .into_iter()
                .find(|(count, _, _, abc_sha256)| {
                    *count > class_key.1 as usize && abc_sha256 != &root_abc_sha256
                })
            {
                load_bytes_candidate = Some((snapshot, signature));
                break;
            }
        }
        let (load_bytes_snapshot, (load_bytes_class_count, _, _, load_bytes_abc_sha256)) =
            load_bytes_candidate.expect("an AVM2 SWF should provide a distinct Loader ABC");
        let mut shifted_unit_archive = decoded.clone();
        let load_bytes_movie_id = shifted_unit_archive
            .add_swf_movie_data(load_bytes_snapshot)
            .unwrap();
        let shifted_unit_id = class_key.0;
        shifted_unit_archive.avm2_translation_units[shifted_unit_id as usize].class_count =
            Some(u32::try_from(load_bytes_class_count).unwrap());
        shifted_unit_archive.avm2_translation_units[shifted_unit_id as usize].abc_sha256 =
            Some(load_bytes_abc_sha256);
        shifted_unit_archive
            .add_movie_loader(crate::player_state::MovieLoaderArchiveRecord {
                handle: crate::loader::LoaderHandle::default(),
                movie_data: Some(load_bytes_movie_id),
                status: crate::player_state::MovieLoaderArchiveStatus::Parsing,
                vm_kind: crate::player_state::MovieLoaderVmKind::Avm2,
                default_domain_id: Some(bootstrap_domain_id),
                movie_domain_id: Some(bootstrap_domain_id),
            })
            .unwrap();
        let cold_movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let cold_player = PlayerBuilder::new()
            .with_movie(cold_movie)
            .with_autoplay(false)
            .build();
        let mut cold_target = cold_player.lock().unwrap();
        while !cold_target.preload(&mut ExecutionLimit::none()) {}
        let cold_before = cold_target.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|root| root.current_frame()),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
            )
        });
        assert_eq!(cold_before.1.len(), shifted_unit_id as usize);
        let shifted_class_preflight =
            cold_target.preflight_runtime_unit_dependencies(&shifted_unit_archive);
        assert!(matches!(
            shifted_class_preflight,
            Err(PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        let cold_after = cold_target.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|root| root.current_frame()),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
            )
        });
        assert_eq!(cold_after, cold_before);
        assert!(matches!(
            invalid_target.restore_avm2_object_archive(&invalid_class_archive, &swf_hash),
            Err(PlayerStateOperationError::Restore(_))
        ));
        let target_after = invalid_target.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|root| root.current_frame()),
            )
        });
        assert_eq!(target_after, target_before);

        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut restored = player.lock().unwrap();
        restored.set_is_playing(true);
        restored.run_frame();
        restored.set_is_playing(false);
        let restored_handle = restored
            .restore_avm2_object_archive(&decoded, &swf_hash)
            .unwrap();
        let graph_matches = restored.mutate_with_update_context(|context| {
            let Avm2Object::ScriptObject(instance) = restored_handle.fetch(context) else {
                return false;
            };
            let class = instance.base().instance_class();
            let class_matches = class.abc_class_index() == Some(class_key.1)
                && class.translation_unit().is_some_and(|unit| {
                    context.avm2.translation_unit_id(context.gc_context, unit) == Some(class_key.0)
                });
            let slot_matches = instance.base().vtable().slot_count() == slot_count
                && matches!(
                    instance.base().get_slot(0),
                    crate::avm2::Value::String(value)
                        if value.to_utf8_lossy() == "checkpoint slot"
                );
            let dynamic_matches = matches!(
                instance.get_dynamic_property(AvmString::new_utf8(
                    context.gc_context,
                    "checkpointDynamic",
                )),
                Some(crate::avm2::Value::Integer(83))
            );
            let prototype_matches = instance.base().proto().is_some_and(|prototype| {
                matches!(
                    prototype.get_dynamic_property(AvmString::new_utf8(
                        context.gc_context,
                        "customClassProtoMarker",
                    )),
                    Some(crate::avm2::Value::Integer(97))
                )
            });
            let global_matches = context
                .avm2
                .translation_unit_by_id(context.gc_context, global_key.0)
                .and_then(|unit| unit.get_script(global_key.1 as usize))
                .is_some_and(|script| {
                    matches!(
                        script.global_object_for_snapshot().get_dynamic_property(
                            AvmString::new_utf8(context.gc_context, "checkpointDomainGlobal",),
                        ),
                        Some(crate::avm2::Value::Integer(109))
                    )
                });
            class_matches && slot_matches && dynamic_matches && prototype_matches && global_matches
        });
        assert!(graph_matches);
    }

    #[test]
    fn avm2_scope_chain_snapshot_preserves_domain_values_and_with_flags() {
        let player = PlayerBuilder::new().build();
        let mut player = player.lock().unwrap();
        let header = player.snapshot_state_header().unwrap();
        let swf_hash = "f".repeat(64);

        let scope_restored = player.mutate_with_update_context_and_shells(|context, shells| {
            let object = crate::avm2::object::ScriptObject::new_object(context);
            object.set_dynamic_property(
                AvmString::new_utf8(context.gc_context, "captured"),
                crate::avm2::Value::Integer(71),
                context.gc_context,
            );
            let _object_root = Avm2ObjectHandle::stash(context, object.into());
            let chain = ScopeChain::new(context.avm2.playerglobals_domain()).chain(
                context.gc_context,
                &[
                    Scope::new(crate::avm2::Value::Object(object.into())),
                    Scope::new_with(crate::avm2::Value::Integer(9)),
                ],
            );

            let mut graph = PlayerStateGraphBuilder::new(&swf_hash, header);
            let scope_snapshot =
                crate::avm2::player_state::snapshot_scope_chain(chain, context, &mut graph)
                    .unwrap();
            for id in scope_snapshot.root_node_ids() {
                graph.add_root(id);
            }
            let mut archive = graph.finish().unwrap();
            archive.avm2_domains = context.avm2.snapshot_domain_registry(context.gc_context);
            let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
            let scope_snapshot = serde_json::from_slice::<
                crate::avm2::player_state::ScopeChainSnapshot,
            >(&serde_json::to_vec(&scope_snapshot).unwrap())
            .unwrap();

            let codecs =
                crate::avm2::player_state::player_state_node_codecs(context, &archive).unwrap();
            let codec_refs = codecs
                .iter()
                .map(|codec| codec.as_ref())
                .collect::<Vec<_>>();
            let restored_graph =
                restore_player_state_graph(&archive, context.gc_context, shells, &codec_refs)
                    .unwrap();
            let domains = archive
                .avm2_domains
                .iter()
                .filter_map(|record| {
                    context
                        .avm2
                        .domain_by_id(context.gc_context, record.id)
                        .map(|domain| (record.id, domain))
                })
                .collect::<std::collections::HashMap<_, _>>();
            let restored_chain = crate::avm2::player_state::restore_scope_chain(
                &scope_snapshot,
                context.gc_context,
                &domains,
                &restored_graph,
            )
            .unwrap();
            let Some(entries) = restored_chain.scope_entries() else {
                return false;
            };
            if entries.len() != 2
                || entries[0].with()
                || !entries[1].with()
                || context
                    .avm2
                    .domain_id(context.gc_context, restored_chain.domain())
                    != Some(0)
                || !matches!(entries[1].values(), crate::avm2::Value::Integer(9))
            {
                return false;
            }
            let crate::avm2::Value::Object(restored_object) = entries[0].values() else {
                return false;
            };
            matches!(
                restored_object
                    .get_dynamic_property(AvmString::new_utf8(context.gc_context, "captured",)),
                Some(crate::avm2::Value::Integer(71))
            )
        });

        assert!(scope_restored);
    }

    #[test]
    fn runtime_restore_backups_reinstate_nested_avm1_avm2_object_state() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/array_holes/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        while !player.preload(&mut ExecutionLimit::none()) {}
        player.set_is_playing(true);
        player.run_frame();
        player.set_is_playing(false);

        let nested_state_restored = player.mutate_with_update_context(|context| {
            let mc = context.gc_context;

            let avm1_date =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let date_cell = gc_arena::Gc::new(
                mc,
                std::cell::Cell::new(crate::avm1::globals::date::Date::from_raw_time(125.0)),
            );
            assert!(avm1_date.set_native(mc, crate::avm1::NativeObject::Date(date_cell)));

            let avm1_color_transform =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let color_transform = gc_arena::Gc::new(
                mc,
                crate::avm1::globals::color_transform::ColorTransformObject::identity(),
            );
            let color_transform_baseline = color_transform.snapshot_bits();
            assert!(avm1_color_transform.set_native(
                mc,
                crate::avm1::NativeObject::ColorTransform(color_transform),
            ));

            let avm1_text_format =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let text_format = gc_arena::Gc::new(
                mc,
                std::cell::RefCell::new(crate::html::TextFormat::empty()),
            );
            assert!(
                avm1_text_format
                    .set_native(mc, crate::avm1::NativeObject::TextFormat(text_format),)
            );

            let avm1_shared_object =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let shared_object = gc_arena::Gc::new(
                mc,
                std::cell::RefCell::new(
                    crate::avm1::globals::shared_object::SharedObject::default(),
                ),
            );
            shared_object
                .as_ref()
                .borrow_mut()
                .set_name("baseline".to_owned());
            assert!(
                avm1_shared_object
                    .set_native(mc, crate::avm1::NativeObject::SharedObject(shared_object),)
            );

            let avm1_sound =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let sound = crate::avm1::globals::sound::Sound::empty(mc, None);
            sound.set_position(17);
            sound.set_duration(Some(93));
            assert!(avm1_sound.set_native(mc, crate::avm1::NativeObject::Sound(sound)));

            let avm1_blur_filter =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let blur_filter = crate::avm1::globals::blur_filter::BlurFilter::from_filter(
                mc,
                swf::BlurFilter {
                    blur_x: swf::Fixed16::from_f64(2.0),
                    blur_y: swf::Fixed16::from_f64(3.0),
                    flags: swf::BlurFilterFlags::from_passes(1),
                },
            );
            let blur_filter_baseline = blur_filter.filter();
            assert!(avm1_blur_filter.set_native(
                mc,
                crate::avm1::NativeObject::BlurFilter(blur_filter),
            ));

            let avm1_color_matrix_filter =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let color_matrix_baseline = swf::ColorMatrixFilter {
                matrix: std::array::from_fn(|index| {
                    if index % 6 == 0 { 1.0 } else { 0.0 }
                }),
            };
            let color_matrix_filter = crate::avm1::globals::color_matrix_filter::ColorMatrixFilter::from_filter(
                mc,
                color_matrix_baseline.clone(),
            );
            assert!(avm1_color_matrix_filter.set_native(
                mc,
                crate::avm1::NativeObject::ColorMatrixFilter(color_matrix_filter),
            ));

            let avm1_glow_filter =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let glow_filter_baseline = swf::GlowFilter {
                color: swf::Color::RED,
                blur_x: swf::Fixed16::from_f64(2.5),
                blur_y: swf::Fixed16::from_f64(3.5),
                strength: swf::Fixed8::from_f64(1.5),
                flags: swf::GlowFilterFlags::COMPOSITE_SOURCE
                    | swf::GlowFilterFlags::from_passes(3),
            };
            let glow_filter = crate::avm1::globals::glow_filter::GlowFilter::from_filter(
                mc,
                glow_filter_baseline.clone(),
            );
            assert!(avm1_glow_filter.set_native(
                mc,
                crate::avm1::NativeObject::GlowFilter(glow_filter),
            ));

            let avm1_bevel_filter_object =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let bevel_filter_baseline = swf::BevelFilter {
                shadow_color: swf::Color {
                    r: 0x21,
                    g: 0x43,
                    b: 0x65,
                    a: 0x87,
                },
                highlight_color: swf::Color {
                    r: 0x98,
                    g: 0xBA,
                    b: 0xDC,
                    a: 0xFE,
                },
                blur_x: swf::Fixed16::from_f64(2.5),
                blur_y: swf::Fixed16::from_f64(3.5),
                angle: swf::Fixed16::from_f64(0.75),
                distance: swf::Fixed16::from_f64(4.25),
                strength: swf::Fixed8::from_f64(1.5),
                flags: swf::BevelFilterFlags::COMPOSITE_SOURCE
                    | swf::BevelFilterFlags::INNER_SHADOW
                    | swf::BevelFilterFlags::from_passes(3),
            };
            let bevel_filter = crate::avm1::globals::bevel_filter::BevelFilter::from_filter(
                mc,
                bevel_filter_baseline.clone(),
            );
            assert!(avm1_bevel_filter_object.set_native(
                mc,
                crate::avm1::NativeObject::BevelFilter(bevel_filter),
            ));

            let gradient_filter_baseline = swf::GradientFilter {
                colors: vec![
                    swf::GradientRecord {
                        ratio: 12,
                        color: swf::Color {
                            r: 0x12,
                            g: 0x34,
                            b: 0x56,
                            a: 0x78,
                        },
                    },
                    swf::GradientRecord {
                        ratio: 128,
                        color: swf::Color {
                            r: 0x9A,
                            g: 0xBC,
                            b: 0xDE,
                            a: 0xF0,
                        },
                    },
                    swf::GradientRecord {
                        ratio: 241,
                        color: swf::Color {
                            r: 0xFE,
                            g: 0xDC,
                            b: 0xBA,
                            a: 0x98,
                        },
                    },
                ],
                blur_x: swf::Fixed16::from_f64(2.25),
                blur_y: swf::Fixed16::from_f64(3.75),
                angle: swf::Fixed16::from_f64(0.625),
                distance: swf::Fixed16::from_f64(4.5),
                strength: swf::Fixed8::from_f64(1.25),
                flags: swf::GradientFilterFlags::COMPOSITE_SOURCE
                    | swf::GradientFilterFlags::INNER_SHADOW
                    | swf::GradientFilterFlags::from_passes(4),
            };
            let avm1_gradient_bevel_filter_object =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let gradient_bevel_filter =
                crate::avm1::globals::gradient_filter::GradientFilter::from_filter(
                    mc,
                    gradient_filter_baseline.clone(),
                );
            assert!(avm1_gradient_bevel_filter_object.set_native(
                mc,
                crate::avm1::NativeObject::GradientBevelFilter(gradient_bevel_filter),
            ));
            let avm1_gradient_glow_filter_object =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let gradient_glow_filter =
                crate::avm1::globals::gradient_filter::GradientFilter::from_filter(
                    mc,
                    gradient_filter_baseline.clone(),
                );
            assert!(avm1_gradient_glow_filter_object.set_native(
                mc,
                crate::avm1::NativeObject::GradientGlowFilter(gradient_glow_filter),
            ));

            let drop_shadow_filter_baseline = swf::DropShadowFilter {
                color: swf::Color {
                    r: 0x32,
                    g: 0x54,
                    b: 0x76,
                    a: 0x98,
                },
                blur_x: swf::Fixed16::from_f64(2.75),
                blur_y: swf::Fixed16::from_f64(3.25),
                angle: swf::Fixed16::from_f64(0.875),
                distance: swf::Fixed16::from_f64(5.25),
                strength: swf::Fixed8::from_f64(1.75),
                flags: swf::DropShadowFilterFlags::COMPOSITE_SOURCE
                    | swf::DropShadowFilterFlags::INNER_SHADOW
                    | swf::DropShadowFilterFlags::from_passes(3),
            };
            let avm1_drop_shadow_filter_object =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let drop_shadow_filter =
                crate::avm1::globals::drop_shadow_filter::DropShadowFilter::from_filter(
                    mc,
                    drop_shadow_filter_baseline.clone(),
                );
            assert!(avm1_drop_shadow_filter_object.set_native(
                mc,
                crate::avm1::NativeObject::DropShadowFilter(drop_shadow_filter),
            ));

            let convolution_filter_baseline = swf::ConvolutionFilter {
                num_matrix_rows: 2,
                num_matrix_cols: 2,
                matrix: vec![0.25, -1.0, 1.5, 2.75],
                divisor: 3.25,
                bias: -0.5,
                default_color: swf::Color {
                    r: 0x23,
                    g: 0x45,
                    b: 0x67,
                    a: 0x89,
                },
                flags: swf::ConvolutionFilterFlags::PRESERVE_ALPHA,
            };
            let avm1_convolution_filter_object =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let convolution_filter =
                crate::avm1::globals::convolution_filter::ConvolutionFilter::from_filter(
                    mc,
                    convolution_filter_baseline.clone(),
                );
            assert!(avm1_convolution_filter_object.set_native(
                mc,
                crate::avm1::NativeObject::ConvolutionFilter(convolution_filter),
            ));

            let avm1_xml_socket_object =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let xml_socket = crate::avm1::globals::xml_socket::XmlSocket::new(mc);
            let xml_socket_timeout_baseline = xml_socket.timeout();
            assert!(avm1_xml_socket_object.set_native(
                mc,
                crate::avm1::NativeObject::XmlSocket(xml_socket),
            ));
            let avm1_file_reference_object =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let file_reference = crate::avm1::globals::file_reference::FileReferenceObject::new(mc);
            assert!(avm1_file_reference_object.set_native(
                mc,
                crate::avm1::NativeObject::FileReference(file_reference),
            ));
            let avm1_net_connection_object =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let net_connection = crate::avm1::globals::netconnection::NetConnection::new(mc);
            let net_connection_handle =
                <crate::net_connection::NetConnectionHandle as slotmap::Key>::null();
            net_connection.set_handle(Some(net_connection_handle));
            assert!(avm1_net_connection_object.set_native(
                mc,
                crate::avm1::NativeObject::NetConnection(net_connection),
            ));

            let avm1_bitmap_data_object =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let avm1_bitmap_data = crate::bitmap::bitmap_data::BitmapData::new(
                mc,
                2,
                1,
                true,
                0xFF12_3456,
            );
            let bitmap_pixel_before = crate::bitmap::operations::get_pixel32(
                avm1_bitmap_data,
                context.renderer,
                0,
                0,
            );
            assert!(avm1_bitmap_data_object.set_native(
                mc,
                crate::avm1::NativeObject::BitmapData(avm1_bitmap_data),
            ));

            let displacement_map_bitmap = crate::bitmap::bitmap_data::BitmapData::new(
                mc,
                1,
                1,
                true,
                0xFF24_68AC,
            );
            let displacement_map_pixel_before = crate::bitmap::operations::get_pixel32(
                displacement_map_bitmap,
                context.renderer,
                0,
                0,
            );
            let displacement_map_bitmap_object =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            assert!(displacement_map_bitmap_object.set_native(
                mc,
                crate::avm1::NativeObject::BitmapData(displacement_map_bitmap),
            ));
            let replacement_map_bitmap = crate::bitmap::bitmap_data::BitmapData::new(
                mc,
                1,
                1,
                true,
                0xFF11_2233,
            );
            let replacement_map_bitmap_object =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            assert!(replacement_map_bitmap_object.set_native(
                mc,
                crate::avm1::NativeObject::BitmapData(replacement_map_bitmap),
            ));
            let avm1_displacement_filter_object =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let displacement_filter_baseline =
                ruffle_render::filters::DisplacementMapFilter {
                    color: swf::Color {
                        r: 0x12,
                        g: 0x34,
                        b: 0x56,
                        a: 0x78,
                    },
                    component_x: 1,
                    component_y: 2,
                    map_bitmap: None,
                    map_point: (3, 4),
                    mode: ruffle_render::filters::DisplacementMapFilterMode::Clamp,
                    scale_x: 5.5,
                    scale_y: 6.5,
                    viewscale_x: 1.0,
                    viewscale_y: 1.0,
                };
            let displacement_filter =
                crate::avm1::globals::displacement_map_filter::DisplacementMapFilter::from_filter(
                    mc,
                    displacement_filter_baseline.clone(),
                );
            assert!(avm1_displacement_filter_object.set_native(
                mc,
                crate::avm1::NativeObject::DisplacementMapFilter(displacement_filter),
            ));
            let root_clip = context
                .stage
                .root_clip()
                .expect("the restore regression player has a root clip");
            let mut displacement_activation = crate::avm1::Activation::from_nothing(
                context,
                crate::avm1::ActivationIdentifier::root("displacement rollback setup"),
                root_clip,
            );
            crate::avm1::globals::displacement_map_filter::method(
                &mut displacement_activation,
                avm1_displacement_filter_object,
                &[crate::avm1::Value::Object(displacement_map_bitmap_object)],
                crate::avm1::globals::displacement_map_filter::method::SET_MAP_BITMAP,
            )
            .expect("DisplacementMapFilter mapBitmap setter should succeed");
            drop(displacement_activation);

            let avm1_style_sheet =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let style_sheet = crate::avm1::globals::style_sheet::StyleSheetObject::new(mc);
            let mut baseline_style = crate::html::TextFormat::empty();
            baseline_style.bold = Some(true);
            style_sheet.set_style(crate::string::WString::from_utf8("p"), baseline_style);
            assert!(
                avm1_style_sheet
                    .set_native(mc, crate::avm1::NativeObject::StyleSheet(style_sheet),)
            );

            let avm1_xml =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let xml =
                crate::avm1::globals::xml::Xml::empty_for_restore_test(&context.strings, avm1_xml);
            let xml_decl_before = crate::string::AvmString::new_utf8(mc, "<?xml version='1.0'?>");
            let doctype_before = crate::string::AvmString::new_utf8(mc, "<!DOCTYPE before>");
            xml.set_restore_test_state(
                crate::avm1::globals::xml::XmlStatus::NoError,
                Some(xml_decl_before),
                Some(doctype_before),
                Some(false),
                mc,
            );
            let xml_root = xml.root();
            let xml_text = crate::avm1::XmlNode::new(
                mc,
                crate::avm1::TEXT_NODE,
                Some(crate::string::AvmString::new_utf8(mc, "before")),
            );
            let xml_text_object =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            assert!(xml_text_object.set_native(mc, crate::avm1::NativeObject::XmlNode(xml_text),));
            xml_text.introduce_script_object(mc, xml_text_object);
            xml_root.append_child(mc, xml_text);
            let xml_attribute_name = crate::string::AvmString::new_utf8(mc, "id");
            xml_root.attributes().set_snapshot_property(
                mc,
                xml_attribute_name,
                crate::avm1::Value::String(crate::string::AvmString::new_utf8(mc, "preserved")),
                crate::avm1::Attribute::empty(),
            );

            let avm1_backup = crate::avm1::ObjectStateRestoreBackup::capture_reachable([
                avm1_date,
                avm1_color_transform,
                avm1_text_format,
                avm1_shared_object,
                avm1_sound,
                avm1_blur_filter,
                avm1_color_matrix_filter,
                avm1_glow_filter,
                avm1_bevel_filter_object,
                avm1_gradient_bevel_filter_object,
                avm1_gradient_glow_filter_object,
                avm1_drop_shadow_filter_object,
                avm1_convolution_filter_object,
                avm1_xml_socket_object,
                avm1_file_reference_object,
                avm1_net_connection_object,
                avm1_bitmap_data_object,
                avm1_displacement_filter_object,
                avm1_style_sheet,
                avm1_xml,
                xml_text_object,
            ], context.renderer);
            date_cell.set(crate::avm1::globals::date::Date::from_raw_time(250.0));
            color_transform.restore_snapshot_bits([2.0f64.to_bits(); 8]);
            text_format.as_ref().borrow_mut().bold = Some(true);
            shared_object
                .as_ref()
                .borrow_mut()
                .set_name("mutated".to_owned());
            sound.set_position(55);
            sound.set_duration(None);
            let root_clip = context
                .stage
                .root_clip()
                .expect("the restore regression player has a root clip");
            let mut avm1_activation = crate::avm1::Activation::from_nothing(
                context,
                crate::avm1::ActivationIdentifier::root("nested rollback regression"),
                root_clip,
            );
            for (method, value) in [
                (crate::avm1::globals::blur_filter::method::SET_BLUR_X, 64.0),
                (crate::avm1::globals::blur_filter::method::SET_BLUR_Y, 65.0),
                (crate::avm1::globals::blur_filter::method::SET_QUALITY, 6.0),
            ] {
                crate::avm1::globals::blur_filter::method(
                    &mut avm1_activation,
                    avm1_blur_filter,
                    &[crate::avm1::Value::Number(value)],
                    method,
                )
                .expect("AVM1 BlurFilter setter should succeed");
            }
            let replacement_matrix = crate::avm1::ArrayBuilder::new(&mut avm1_activation)
                .with((0..20).map(|index| {
                    crate::avm1::Value::Number(if index == 4 { 72.0 } else { 0.0 })
                }))
                .into();
            crate::avm1::globals::color_matrix_filter::method(
                &mut avm1_activation,
                avm1_color_matrix_filter,
                &[replacement_matrix],
                crate::avm1::globals::color_matrix_filter::method::SET_MATRIX,
            )
            .expect("AVM1 ColorMatrixFilter setter should succeed");
            for (method, value) in [
                (crate::avm1::globals::glow_filter::method::SET_BLUR_X, 70.0),
                (crate::avm1::globals::glow_filter::method::SET_STRENGTH, 8.0),
                (crate::avm1::globals::glow_filter::method::SET_QUALITY, 9.0),
            ] {
                crate::avm1::globals::glow_filter::method(
                    &mut avm1_activation,
                    avm1_glow_filter,
                    &[crate::avm1::Value::Number(value)],
                    method,
                )
                .expect("AVM1 GlowFilter setter should succeed");
            }
            for (method, value) in [
                (crate::avm1::globals::bevel_filter::method::SET_DISTANCE, 12.25),
                (crate::avm1::globals::bevel_filter::method::SET_ANGLE, 137.0),
                (
                    crate::avm1::globals::bevel_filter::method::SET_HIGHLIGHT_COLOR,
                    0x112233 as f64,
                ),
                (
                    crate::avm1::globals::bevel_filter::method::SET_HIGHLIGHT_ALPHA,
                    0.25,
                ),
                (
                    crate::avm1::globals::bevel_filter::method::SET_SHADOW_COLOR,
                    0x445566 as f64,
                ),
                (
                    crate::avm1::globals::bevel_filter::method::SET_SHADOW_ALPHA,
                    0.5,
                ),
                (crate::avm1::globals::bevel_filter::method::SET_BLUR_X, 7.25),
                (crate::avm1::globals::bevel_filter::method::SET_BLUR_Y, 8.25),
                (crate::avm1::globals::bevel_filter::method::SET_STRENGTH, 2.75),
                (crate::avm1::globals::bevel_filter::method::SET_QUALITY, 9.0),
            ] {
                crate::avm1::globals::bevel_filter::method(
                    &mut avm1_activation,
                    avm1_bevel_filter_object,
                    &[crate::avm1::Value::Number(value)],
                    method,
                )
                .expect("AVM1 BevelFilter scalar setter should succeed");
            }
            crate::avm1::globals::bevel_filter::method(
                &mut avm1_activation,
                avm1_bevel_filter_object,
                &[crate::avm1::Value::Bool(true)],
                crate::avm1::globals::bevel_filter::method::SET_KNOCKOUT,
            )
            .expect("AVM1 BevelFilter knockout setter should succeed");
            crate::avm1::globals::bevel_filter::method(
                &mut avm1_activation,
                avm1_bevel_filter_object,
                &[crate::avm1::Value::String(crate::string::AvmString::new_utf8(
                    mc, "outer",
                ))],
                crate::avm1::globals::bevel_filter::method::SET_TYPE,
            )
            .expect("AVM1 BevelFilter type setter should succeed");
            for (method, value) in [
                (
                    crate::avm1::globals::gradient_filter::method::SET_DISTANCE,
                    16.25,
                ),
                (
                    crate::avm1::globals::gradient_filter::method::SET_ANGLE,
                    151.0,
                ),
                (
                    crate::avm1::globals::gradient_filter::method::SET_BLUR_X,
                    17.5,
                ),
                (
                    crate::avm1::globals::gradient_filter::method::SET_BLUR_Y,
                    18.5,
                ),
                (
                    crate::avm1::globals::gradient_filter::method::SET_STRENGTH,
                    2.25,
                ),
                (
                    crate::avm1::globals::gradient_filter::method::SET_QUALITY,
                    7.0,
                ),
            ] {
                crate::avm1::globals::gradient_filter::method(
                    &mut avm1_activation,
                    avm1_gradient_bevel_filter_object,
                    &[crate::avm1::Value::Number(value)],
                    method,
                )
                .expect("AVM1 GradientFilter scalar setter should succeed");
            }
            let changed_gradient_colors = crate::avm1::ArrayBuilder::new(&mut avm1_activation)
                .with([0x010203u32, 0xA0B0C0].map(|color| {
                    crate::avm1::Value::Number(color as f64)
                }))
                .into();
            crate::avm1::globals::gradient_filter::method(
                &mut avm1_activation,
                avm1_gradient_bevel_filter_object,
                &[changed_gradient_colors],
                crate::avm1::globals::gradient_filter::method::SET_COLORS,
            )
            .expect("AVM1 GradientFilter colors setter should succeed");
            let changed_gradient_alphas = crate::avm1::ArrayBuilder::new(&mut avm1_activation)
                .with([0.2, 0.4].map(crate::avm1::Value::Number))
                .into();
            crate::avm1::globals::gradient_filter::method(
                &mut avm1_activation,
                avm1_gradient_bevel_filter_object,
                &[changed_gradient_alphas],
                crate::avm1::globals::gradient_filter::method::SET_ALPHAS,
            )
            .expect("AVM1 GradientFilter alphas setter should succeed");
            let changed_gradient_ratios = crate::avm1::ArrayBuilder::new(&mut avm1_activation)
                .with([33.0].map(crate::avm1::Value::Number))
                .into();
            crate::avm1::globals::gradient_filter::method(
                &mut avm1_activation,
                avm1_gradient_bevel_filter_object,
                &[changed_gradient_ratios],
                crate::avm1::globals::gradient_filter::method::SET_RATIOS,
            )
            .expect("AVM1 GradientFilter ratios setter should succeed");
            crate::avm1::globals::gradient_filter::method(
                &mut avm1_activation,
                avm1_gradient_bevel_filter_object,
                &[crate::avm1::Value::Bool(true)],
                crate::avm1::globals::gradient_filter::method::SET_KNOCKOUT,
            )
            .expect("AVM1 GradientFilter knockout setter should succeed");
            crate::avm1::globals::gradient_filter::method(
                &mut avm1_activation,
                avm1_gradient_bevel_filter_object,
                &[crate::avm1::Value::String(crate::string::AvmString::new_utf8(
                    mc, "outer",
                ))],
                crate::avm1::globals::gradient_filter::method::SET_TYPE,
            )
            .expect("AVM1 GradientFilter type setter should succeed");
            crate::avm1::globals::gradient_filter::method(
                &mut avm1_activation,
                avm1_gradient_glow_filter_object,
                &[crate::avm1::Value::Number(63.0)],
                crate::avm1::globals::gradient_filter::method::SET_DISTANCE,
            )
            .expect("AVM1 GradientGlowFilter setter should succeed");
            for (method, value) in [
                (
                    crate::avm1::globals::drop_shadow_filter::method::SET_DISTANCE,
                    21.25,
                ),
                (
                    crate::avm1::globals::drop_shadow_filter::method::SET_ANGLE,
                    217.0,
                ),
                (
                    crate::avm1::globals::drop_shadow_filter::method::SET_COLOR,
                    0xABCDEF as f64,
                ),
                (
                    crate::avm1::globals::drop_shadow_filter::method::SET_ALPHA,
                    0.3,
                ),
                (
                    crate::avm1::globals::drop_shadow_filter::method::SET_BLUR_X,
                    22.5,
                ),
                (
                    crate::avm1::globals::drop_shadow_filter::method::SET_BLUR_Y,
                    23.5,
                ),
                (
                    crate::avm1::globals::drop_shadow_filter::method::SET_STRENGTH,
                    2.5,
                ),
                (
                    crate::avm1::globals::drop_shadow_filter::method::SET_QUALITY,
                    6.0,
                ),
            ] {
                crate::avm1::globals::drop_shadow_filter::method(
                    &mut avm1_activation,
                    avm1_drop_shadow_filter_object,
                    &[crate::avm1::Value::Number(value)],
                    method,
                )
                .expect("AVM1 DropShadowFilter scalar setter should succeed");
            }
            for method in [
                crate::avm1::globals::drop_shadow_filter::method::SET_INNER,
                crate::avm1::globals::drop_shadow_filter::method::SET_KNOCKOUT,
                crate::avm1::globals::drop_shadow_filter::method::SET_HIDE_OBJECT,
            ] {
                crate::avm1::globals::drop_shadow_filter::method(
                    &mut avm1_activation,
                    avm1_drop_shadow_filter_object,
                    &[crate::avm1::Value::Bool(true)],
                    method,
                )
                .expect("AVM1 DropShadowFilter boolean setter should succeed");
            }
            for (method, value) in [
                (
                    crate::avm1::globals::convolution_filter::method::SET_MATRIX_X,
                    3.0,
                ),
                (
                    crate::avm1::globals::convolution_filter::method::SET_MATRIX_Y,
                    1.0,
                ),
                (
                    crate::avm1::globals::convolution_filter::method::SET_DIVISOR,
                    5.5,
                ),
                (
                    crate::avm1::globals::convolution_filter::method::SET_BIAS,
                    2.25,
                ),
                (
                    crate::avm1::globals::convolution_filter::method::SET_COLOR,
                    0xABCDEF as f64,
                ),
                (
                    crate::avm1::globals::convolution_filter::method::SET_ALPHA,
                    0.35,
                ),
            ] {
                crate::avm1::globals::convolution_filter::method(
                    &mut avm1_activation,
                    avm1_convolution_filter_object,
                    &[crate::avm1::Value::Number(value)],
                    method,
                )
                .expect("AVM1 ConvolutionFilter scalar setter should succeed");
            }
            for (method, value) in [
                (
                    crate::avm1::globals::convolution_filter::method::SET_PRESERVE_ALPHA,
                    false,
                ),
                (
                    crate::avm1::globals::convolution_filter::method::SET_CLAMP,
                    true,
                ),
            ] {
                crate::avm1::globals::convolution_filter::method(
                    &mut avm1_activation,
                    avm1_convolution_filter_object,
                    &[crate::avm1::Value::Bool(value)],
                    method,
                )
                .expect("AVM1 ConvolutionFilter flag setter should succeed");
            }
            let changed_convolution_matrix = crate::avm1::ArrayBuilder::new(&mut avm1_activation)
                .with([8.5, -7.25, 6.0].map(crate::avm1::Value::Number))
                .into();
            crate::avm1::globals::convolution_filter::method(
                &mut avm1_activation,
                avm1_convolution_filter_object,
                &[changed_convolution_matrix],
                crate::avm1::globals::convolution_filter::method::SET_MATRIX,
            )
            .expect("AVM1 ConvolutionFilter matrix setter should succeed");
            xml_socket.set_timeout(4321);
            xml_socket.read_buffer().extend([0x11, 0x22, 0x33]);
            crate::avm1::globals::file_reference::set_post_data(
                &mut avm1_activation,
                avm1_file_reference_object,
                &[crate::avm1::Value::String(crate::string::AvmString::new_utf8(
                    mc, "mutated-post-data",
                ))],
            )
            .expect("AVM1 FileReference postData setter should succeed");
            net_connection.set_handle(None);
            let changed_map_point = crate::avm1::Object::new(
                avm1_activation.strings(),
                None::<crate::avm1::Value<'_>>,
            );
            changed_map_point.set_snapshot_property(
                mc,
                crate::string::AvmString::new_utf8(mc, "x"),
                crate::avm1::Value::Number(31.0),
                crate::avm1::Attribute::empty(),
            );
            changed_map_point.set_snapshot_property(
                mc,
                crate::string::AvmString::new_utf8(mc, "y"),
                crate::avm1::Value::Number(32.0),
                crate::avm1::Attribute::empty(),
            );
            crate::avm1::globals::displacement_map_filter::method(
                &mut avm1_activation,
                avm1_displacement_filter_object,
                &[crate::avm1::Value::Object(replacement_map_bitmap_object)],
                crate::avm1::globals::displacement_map_filter::method::SET_MAP_BITMAP,
            )
            .expect("DisplacementMapFilter mapBitmap setter should succeed");
            crate::avm1::globals::displacement_map_filter::method(
                &mut avm1_activation,
                avm1_displacement_filter_object,
                &[crate::avm1::Value::Object(changed_map_point)],
                crate::avm1::globals::displacement_map_filter::method::SET_MAP_POINT,
            )
            .expect("DisplacementMapFilter mapPoint setter should succeed");
            for (method, value) in [
                (
                    crate::avm1::globals::displacement_map_filter::method::SET_COMPONENT_X,
                    41.0,
                ),
                (
                    crate::avm1::globals::displacement_map_filter::method::SET_COMPONENT_Y,
                    42.0,
                ),
                (
                    crate::avm1::globals::displacement_map_filter::method::SET_SCALE_X,
                    43.0,
                ),
                (
                    crate::avm1::globals::displacement_map_filter::method::SET_SCALE_Y,
                    44.0,
                ),
                (
                    crate::avm1::globals::displacement_map_filter::method::SET_COLOR,
                    0xAB_CDEF as f64,
                ),
                (
                    crate::avm1::globals::displacement_map_filter::method::SET_ALPHA,
                    0.25,
                ),
            ] {
                crate::avm1::globals::displacement_map_filter::method(
                    &mut avm1_activation,
                    avm1_displacement_filter_object,
                    &[crate::avm1::Value::Number(value)],
                    method,
                )
                .expect("DisplacementMapFilter scalar setter should succeed");
            }
            crate::avm1::globals::displacement_map_filter::method(
                &mut avm1_activation,
                avm1_displacement_filter_object,
                &[crate::avm1::Value::String(crate::string::AvmString::new_utf8(
                    mc, "color",
                ))],
                crate::avm1::globals::displacement_map_filter::method::SET_MODE,
            )
            .expect("DisplacementMapFilter mode setter should succeed");
            drop(avm1_activation);
            crate::bitmap::operations::set_pixel32(
                mc,
                context.renderer,
                avm1_bitmap_data,
                0,
                0,
                0xFFAB_CDEF,
            );
            avm1_bitmap_data.dispose(mc);
            crate::bitmap::operations::set_pixel32(
                mc,
                context.renderer,
                displacement_map_bitmap,
                0,
                0,
                0xFFDE_CBA9,
            );
            displacement_map_bitmap.dispose(mc);
            style_sheet.style_sheet().clear();
            style_sheet.set_style(
                crate::string::WString::from_utf8(".mutated"),
                crate::html::TextFormat::empty(),
            );
            xml_text.set_node_value(mc, crate::string::AvmString::new_utf8(mc, "mutated"));
            xml_text.remove_node(mc);
            xml_root.append_child(
                mc,
                crate::avm1::XmlNode::new(
                    mc,
                    crate::avm1::TEXT_NODE,
                    Some(crate::string::AvmString::new_utf8(mc, "replacement")),
                ),
            );
            xml_root.attributes().set_snapshot_property(
                mc,
                xml_attribute_name,
                crate::avm1::Value::String(crate::string::AvmString::new_utf8(mc, "mutated")),
                crate::avm1::Attribute::empty(),
            );
            xml.set_restore_test_state(
                crate::avm1::globals::xml::XmlStatus::MismatchedStart,
                Some(crate::string::AvmString::new_utf8(mc, "<?xml changed?>")),
                Some(crate::string::AvmString::new_utf8(mc, "<!DOCTYPE changed>")),
                Some(true),
                mc,
            );
            for object in avm1_backup {
                object.restore(mc);
            }
            let xml_node_restored = xml.root().children_len() == 1
                && xml.root().get_child_by_index(0).is_some_and(|node| {
                    node.has_same_identity(xml_text)
                        && node
                            .node_value()
                            .is_some_and(|value| value.to_utf8_lossy() == "before")
                })
                && xml_text.parent().is_some()
                && matches!(
                    xml_root
                        .attributes()
                        .get_own_stored_property(xml_attribute_name),
                    Some(crate::avm1::Value::String(value))
                        if value.to_utf8_lossy() == "preserved"
                )
                && matches!(
                    xml_text_object.native(),
                    crate::avm1::NativeObject::XmlNode(node)
                        if node.node_value().is_some_and(|value| value.to_utf8_lossy() == "before")
                )
                && xml.restore_test_state_matches(
                    crate::avm1::globals::xml::XmlStatus::NoError,
                    Some(xml_decl_before),
                    Some(doctype_before),
                    Some(false),
                );
            let avm1_restored = date_cell.get().time().to_bits() == 125.0f64.to_bits()
                && color_transform.snapshot_bits() == color_transform_baseline
                && text_format.as_ref().borrow().bold.is_none()
                && shared_object.as_ref().borrow().name() == "baseline"
                && sound.position() == 17
                && sound.duration() == Some(93)
                && blur_filter.filter() == blur_filter_baseline
                && color_matrix_filter.filter() == color_matrix_baseline
                && glow_filter.filter() == glow_filter_baseline
                && bevel_filter.filter() == bevel_filter_baseline
                && gradient_bevel_filter.filter() == gradient_filter_baseline
                && gradient_glow_filter.filter() == gradient_filter_baseline
                && drop_shadow_filter.filter() == drop_shadow_filter_baseline
                && convolution_filter.filter() == convolution_filter_baseline
                && xml_socket.timeout() == xml_socket_timeout_baseline
                && xml_socket.read_buffer().is_empty()
                && file_reference.post_data().is_none()
                && net_connection.handle() == Some(net_connection_handle)
                && !avm1_bitmap_data.disposed()
                && avm1_bitmap_data.width() == 2
                && avm1_bitmap_data.height() == 1
                && crate::bitmap::operations::get_pixel32(
                    avm1_bitmap_data,
                    context.renderer,
                    0,
                    0,
                ) == bitmap_pixel_before
                && displacement_filter
                    .map_bitmap_data()
                    .is_some_and(|bitmap| bitmap.ptr_eq(displacement_map_bitmap))
                && !displacement_map_bitmap.disposed()
                && crate::bitmap::operations::get_pixel32(
                    displacement_map_bitmap,
                    context.renderer,
                    0,
                    0,
                ) == displacement_map_pixel_before
                && {
                    let filter = displacement_filter.filter(context);
                    filter.map_point == displacement_filter_baseline.map_point
                        && filter.component_x == displacement_filter_baseline.component_x
                        && filter.component_y == displacement_filter_baseline.component_y
                        && filter.scale_x.to_bits() == displacement_filter_baseline.scale_x.to_bits()
                        && filter.scale_y.to_bits() == displacement_filter_baseline.scale_y.to_bits()
                        && filter.mode == displacement_filter_baseline.mode
                        && filter.color == displacement_filter_baseline.color
                }
                && style_sheet.style_sheet().selectors().len() == 1
                && style_sheet
                    .style_sheet()
                    .get_style(ruffle_wstr::WStr::from_units(b"p"))
                    .is_some_and(|format| format.bold == Some(true))
                && xml_node_restored;

            let script = context
                .avm2
                .snapshot_translation_unit_registry(mc)
                .into_iter()
                .filter(|unit| unit.live)
                .filter_map(|unit| context.avm2.translation_unit_by_id(mc, unit.id))
                .flat_map(|unit| {
                    (0..unit.abc().scripts.len()).filter_map(move |index| unit.get_script(index))
                })
                .find(|script| !script.domain().is_playerglobals_domain(&context.avm2))
                .expect("the fixture should have an application Script");
            let crate::avm2::Object::ScriptObject(global) = script.global_object_for_snapshot()
            else {
                return false;
            };
            let parent = crate::avm2::object::ScriptObject::new_object(context);
            let child = crate::avm2::object::ScriptObject::new_object(context);
            let array = crate::avm2::object::ArrayObject::from_iter(
                context,
                [crate::avm2::Value::Integer(23)],
            );
            let crate::avm2::Object::DateObject(date) =
                crate::avm2::object::DateObject::from_date_time(
                    context,
                    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(123_456).unwrap(),
                )
            else {
                return false;
            };
            let regexp = crate::avm2::object::RegExpObject::new_for_snapshot(
                mc,
                context.avm2.classes().regexp,
            );
            regexp.regexp_mut(mc).set_last_index(5);
            let byte_array_storage =
                crate::avm2::bytearray::ByteArrayStorage::from_vec(context, vec![11, 22, 33]);
            let byte_array =
                crate::avm2::object::ByteArrayObject::from_storage(context, byte_array_storage);
            let avm2_shared_data = crate::avm2::object::ScriptObject::new_object(context);
            avm2_shared_data.set_dynamic_property(
                AvmString::new_utf8(mc, "checkpointData"),
                crate::avm2::Value::Integer(31),
                mc,
            );
            let avm2_matrix3d = crate::avm2::object::Matrix3DObject::new(
                context,
                ruffle_render::matrix3d::Matrix3D::translate(1.0, 2.0, 3.0),
            );
            let sound_transform_class = context.avm2.classes().soundtransform;
            let style_sheet_class = context.avm2.classes().stylesheet;
            let mut avm2_activation = crate::avm2::activation::Activation::from_nothing(context);
            let avm2_sound_transform = crate::avm2::object::sound_transform_allocator(
                sound_transform_class,
                &mut avm2_activation,
            )
            .expect("SoundTransformObject allocation should succeed");
            let crate::avm2::Object::SoundTransformObject(avm2_sound_transform) =
                avm2_sound_transform
            else {
                panic!("SoundTransformObject allocator returned another object kind");
            };
            avm2_sound_transform.set_left_to_left(0.1);
            avm2_sound_transform.set_left_to_right(0.2);
            avm2_sound_transform.set_right_to_left(0.3);
            avm2_sound_transform.set_right_to_right(0.4);
            avm2_sound_transform.set_volume(0.5);
            let avm2_style_sheet = crate::avm2::object::style_sheet_allocator(
                style_sheet_class,
                &mut avm2_activation,
            )
            .expect("AVM2 StyleSheet allocation should succeed");
            let crate::avm2::Object::StyleSheetObject(avm2_style_sheet) = avm2_style_sheet else {
                panic!("StyleSheet allocator returned another object kind");
            };
            let mut avm2_style = crate::html::TextFormat::empty();
            avm2_style.bold = Some(true);
            avm2_style_sheet.set_style(crate::string::WString::from_utf8("p"), avm2_style);
            let avm2_text_format =
                crate::avm2::object::TextFormatObject::from_text_format(
                    &mut avm2_activation,
                    crate::html::TextFormat {
                        bold: Some(true),
                        ..Default::default()
                    },
                )
                .expect("TextFormatObject allocation should succeed");
            let crate::avm2::Object::TextFormatObject(avm2_text_format) = avm2_text_format else {
                panic!("TextFormatObject allocator returned another object kind");
            };
            let avm2_shared_object =
                crate::avm2::object::SharedObjectObject::from_data_and_name(
                    &mut avm2_activation,
                    avm2_shared_data.into(),
                    "rollback-test".to_owned(),
                );
            let xml_root = crate::avm2::E4XNode::element(
                mc,
                None,
                AvmString::new_utf8(mc, "root"),
                None,
            );
            let xml_child = crate::avm2::E4XNode::text(
                mc,
                AvmString::new_utf8(mc, "xml before"),
                Some(xml_root),
            );
            xml_root.insert_at(mc, 0, xml_child);
            let avm2_xml = crate::avm2::object::XmlObject::new(xml_root, &mut avm2_activation);
            let avm2_xml_list = crate::avm2::object::XmlListObject::new_with_children(
                &mut avm2_activation,
                vec![crate::avm2::object::E4XOrXml::E4X(xml_child)],
                Some(avm2_xml.into()),
                None,
            );
            drop(avm2_activation);
            child.set_dynamic_property(
                AvmString::new_utf8(mc, "checkpointValue"),
                crate::avm2::Value::Integer(77),
                mc,
            );
            parent.set_dynamic_property(
                AvmString::new_utf8(mc, "child"),
                crate::avm2::Value::Object(child),
                mc,
            );
            parent.set_dynamic_property(
                AvmString::new_utf8(mc, "array"),
                crate::avm2::Value::Object(array.into()),
                mc,
            );
            parent.set_dynamic_property(
                AvmString::new_utf8(mc, "date"),
                crate::avm2::Value::Object(date.into()),
                mc,
            );
            parent.set_dynamic_property(
                AvmString::new_utf8(mc, "regexp"),
                crate::avm2::Value::Object(regexp.into()),
                mc,
            );
            parent.set_dynamic_property(
                AvmString::new_utf8(mc, "byteArray"),
                crate::avm2::Value::Object(byte_array.into()),
                mc,
            );
            parent.set_dynamic_property(
                AvmString::new_utf8(mc, "xml"),
                crate::avm2::Value::Object(avm2_xml.into()),
                mc,
            );
            parent.set_dynamic_property(
                AvmString::new_utf8(mc, "xmlList"),
                crate::avm2::Value::Object(avm2_xml_list.into()),
                mc,
            );
            parent.set_dynamic_property(
                AvmString::new_utf8(mc, "sharedObject"),
                crate::avm2::Value::Object(avm2_shared_object.into()),
                mc,
            );
            parent.set_dynamic_property(
                AvmString::new_utf8(mc, "textFormat"),
                crate::avm2::Value::Object(avm2_text_format.into()),
                mc,
            );
            parent.set_dynamic_property(
                AvmString::new_utf8(mc, "matrix3d"),
                crate::avm2::Value::Object(avm2_matrix3d.into()),
                mc,
            );
            parent.set_dynamic_property(
                AvmString::new_utf8(mc, "soundTransform"),
                crate::avm2::Value::Object(avm2_sound_transform.into()),
                mc,
            );
            parent.set_dynamic_property(
                AvmString::new_utf8(mc, "styleSheet"),
                crate::avm2::Value::Object(avm2_style_sheet.into()),
                mc,
            );
            global.set_dynamic_property(
                AvmString::new_utf8(mc, "checkpointParent"),
                crate::avm2::Value::Object(parent),
                mc,
            );

            let avm2_backup = context.avm2.registry_backup(mc);
            avm2_shared_data.set_dynamic_property(
                AvmString::new_utf8(mc, "checkpointData"),
                crate::avm2::Value::Integer(89),
                mc,
            );
            avm2_shared_object.reset_data(context);
            avm2_text_format.text_format_mut().bold = Some(false);
            avm2_matrix3d.replace_matrix(ruffle_render::matrix3d::Matrix3D::translate(
                9.0, 8.0, 7.0,
            ));
            avm2_sound_transform.set_left_to_left(1.1);
            avm2_sound_transform.set_left_to_right(1.2);
            avm2_sound_transform.set_right_to_left(1.3);
            avm2_sound_transform.set_right_to_right(1.4);
            avm2_sound_transform.set_volume(1.5);
            avm2_style_sheet.clear();
            avm2_style_sheet.set_style(
                crate::string::WString::from_utf8(".changed"),
                crate::html::TextFormat::empty(),
            );
            child.set_dynamic_property(
                AvmString::new_utf8(mc, "checkpointValue"),
                crate::avm2::Value::Integer(99),
                mc,
            );
            array
                .storage_mut(mc)
                .set(0, crate::avm2::Value::Integer(99));
            date.set_date(crate::avm2::date::Date::INVALID);
            regexp.regexp_mut(mc).set_last_index(9);
            byte_array.storage_mut().set_position(2);
            let replacement_root = crate::avm2::E4XNode::element(
                mc,
                None,
                AvmString::new_utf8(mc, "replacement"),
                None,
            );
            let replacement_child = crate::avm2::E4XNode::text(
                mc,
                AvmString::new_utf8(mc, "xml changed"),
                Some(replacement_root),
            );
            replacement_root.insert_at(mc, 0, replacement_child);
            xml_root.set_local_name(AvmString::new_utf8(mc, "changedRoot"), mc);
            *xml_child.kind_mut(mc) = crate::avm2::E4XNodeKind::Text(AvmString::new_utf8(
                mc,
                "xml changed",
            ));
            xml_root.remove_child(mc, xml_child);
            xml_root.insert_at(mc, 0, replacement_child);
            avm2_xml.set_node(mc, replacement_root);
            avm2_xml_list.set_children(
                mc,
                vec![crate::avm2::object::E4XOrXml::E4X(replacement_child)],
            );
            avm2_xml_list.set_dirty_flag();
            context.avm2.restore_registry_backup(mc, avm2_backup);

            let Some(crate::avm2::Value::Object(restored_parent)) =
                global.get_dynamic_property(AvmString::new_utf8(mc, "checkpointParent"))
            else {
                return false;
            };
            let Some(crate::avm2::Value::Object(
                crate::avm2::Object::TextFormatObject(restored_text_format),
            )) = restored_parent.get_dynamic_property(AvmString::new_utf8(mc, "textFormat"))
            else {
                return false;
            };
            let Some(crate::avm2::Value::Object(
                crate::avm2::Object::Matrix3DObject(restored_matrix3d),
            )) = restored_parent.get_dynamic_property(AvmString::new_utf8(mc, "matrix3d"))
            else {
                return false;
            };
            let Some(crate::avm2::Value::Object(
                crate::avm2::Object::SoundTransformObject(restored_sound_transform),
            )) = restored_parent.get_dynamic_property(AvmString::new_utf8(mc, "soundTransform"))
            else {
                return false;
            };
            let Some(crate::avm2::Value::Object(
                crate::avm2::Object::StyleSheetObject(restored_style_sheet),
            )) = restored_parent.get_dynamic_property(AvmString::new_utf8(mc, "styleSheet"))
            else {
                return false;
            };
            let style_selector = crate::string::WString::from_utf8("p");
            let changed_style_selector = crate::string::WString::from_utf8(".changed");
            let Some(crate::avm2::Value::Object(restored_child)) =
                restored_parent.get_dynamic_property(AvmString::new_utf8(mc, "child"))
            else {
                return false;
            };
            let Some(crate::avm2::Value::Object(crate::avm2::Object::ArrayObject(restored_array))) =
                restored_parent.get_dynamic_property(AvmString::new_utf8(mc, "array"))
            else {
                return false;
            };
            let Some(crate::avm2::Value::Object(crate::avm2::Object::DateObject(restored_date))) =
                restored_parent.get_dynamic_property(AvmString::new_utf8(mc, "date"))
            else {
                return false;
            };
            let Some(crate::avm2::Value::Object(crate::avm2::Object::RegExpObject(
                restored_regexp,
            ))) = restored_parent.get_dynamic_property(AvmString::new_utf8(mc, "regexp"))
            else {
                return false;
            };
            let Some(crate::avm2::Value::Object(crate::avm2::Object::ByteArrayObject(
                restored_byte_array,
            ))) = restored_parent.get_dynamic_property(AvmString::new_utf8(mc, "byteArray"))
            else {
                return false;
            };
            let Some(crate::avm2::Value::Object(crate::avm2::Object::XmlObject(restored_xml))) =
                restored_parent.get_dynamic_property(AvmString::new_utf8(mc, "xml"))
            else {
                return false;
            };
            let Some(crate::avm2::Value::Object(crate::avm2::Object::XmlListObject(
                restored_xml_list,
            ))) = restored_parent.get_dynamic_property(AvmString::new_utf8(mc, "xmlList"))
            else {
                return false;
            };
            let Some(crate::avm2::Value::Object(
                crate::avm2::Object::SharedObjectObject(restored_shared_object),
            )) = restored_parent.get_dynamic_property(AvmString::new_utf8(mc, "sharedObject"))
            else {
                return false;
            };
            avm1_restored
                && matches!(
                    restored_child.get_dynamic_property(AvmString::new_utf8(mc, "checkpointValue")),
                    Some(crate::avm2::Value::Integer(77))
                )
                && matches!(
                    restored_array.storage().get(0),
                    Some(crate::avm2::Value::Integer(23))
                )
                && restored_date.date().time() == 123_456.0
                && restored_regexp.regexp().last_index() == 5
                && restored_byte_array.storage().position() == 0
                && crate::avm2::E4XNode::ptr_eq(restored_xml.node(), xml_root)
                && restored_xml.node().length() == Some(1)
                && restored_xml
                    .node()
                    .local_name()
                    .is_some_and(|name| name.to_utf8_lossy() == "root")
                && matches!(
                    &*xml_root.kind(),
                    crate::avm2::E4XNodeKind::Element { children, .. }
                        if children.len() == 1
                            && crate::avm2::E4XNode::ptr_eq(children[0], xml_child)
                            && matches!(&*children[0].kind(), crate::avm2::E4XNodeKind::Text(value) if value.to_utf8_lossy() == "xml before")
                )
                && xml_child
                    .parent()
                    .is_some_and(|parent| crate::avm2::E4XNode::ptr_eq(parent, xml_root))
                && restored_xml_list.node_child(0).is_some_and(|node| {
                    crate::avm2::E4XNode::ptr_eq(node, xml_child)
                })
                && matches!(
                    restored_xml_list.children().first(),
                    Some(crate::avm2::object::E4XOrXml::E4X(node))
                        if crate::avm2::E4XNode::ptr_eq(*node, xml_child)
                )
                && restored_xml_list.restore_test_is_clean()
                && restored_xml_list.restore_test_target_is(restored_xml.into())
                && crate::avm2::Object::ptr_eq(restored_shared_object.data(), avm2_shared_data.into())
                && matches!(
                    avm2_shared_data.get_dynamic_property(AvmString::new_utf8(mc, "checkpointData")),
                    Some(crate::avm2::Value::Integer(31))
                )
                && restored_text_format.text_format().bold == Some(true)
                && restored_matrix3d.matrix()
                    == ruffle_render::matrix3d::Matrix3D::translate(1.0, 2.0, 3.0)
                && restored_sound_transform.left_to_left() == 0.1
                && restored_sound_transform.left_to_right() == 0.2
                && restored_sound_transform.right_to_left() == 0.3
                && restored_sound_transform.right_to_right() == 0.4
                && restored_sound_transform.volume() == 0.5
                && restored_style_sheet
                    .style_sheet()
                    .get_style(&style_selector)
                    .is_some_and(|style| style.bold == Some(true))
                && restored_style_sheet
                    .style_sheet()
                    .get_style(&changed_style_selector)
                    .is_none()
        });

        assert!(nested_state_restored);
    }

    #[test]
    fn runtime_restore_backups_reinstate_avm1_local_connection_registration() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/array_holes/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        while !player.preload(&mut ExecutionLimit::none()) {}
        player.set_is_playing(true);
        player.run_frame();
        player.set_is_playing(false);

        let local_connection_restored = player.mutate_with_update_context(|context| {
            let root_clip = context
                .stage
                .root_clip()
                .expect("the restore regression player has a root clip");
            let mut activation = crate::avm1::Activation::from_nothing(
                context,
                crate::avm1::ActivationIdentifier::root("local connection rollback regression"),
                root_clip,
            );
            let object =
                crate::avm1::Object::new(activation.strings(), None::<crate::avm1::Value<'_>>);
            let local_connection =
                crate::avm1::globals::local_connection::LocalConnection::new(activation.gc());
            assert!(object.set_native(
                activation.gc(),
                crate::avm1::NativeObject::LocalConnection(local_connection),
            ));
            let name = crate::string::AvmString::new_utf8(activation.gc(), "rollback-check");
            assert!(local_connection.connect(&mut activation, name, object));

            let mut object_backup = crate::avm1::ObjectStateRestoreBackup::capture_reachable(
                [object],
                activation.context.renderer,
            );
            let runtime_backup = RuntimeStateRestoreBackup::capture(activation.context);
            local_connection.disconnect(&mut activation);
            assert!(!local_connection.is_connected());
            assert!(!activation.context.local_connections.has_runtime_state());

            runtime_backup.restore(activation.context);
            object_backup.remove(0).restore(activation.gc());
            local_connection.is_connected()
                && activation.context.local_connections.has_runtime_state()
        });

        assert!(local_connection_restored);
    }

    #[test]
    fn runtime_restore_backups_reinstate_avm2_local_connection_and_queue() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/array_holes/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        while !player.preload(&mut ExecutionLimit::none()) {}
        player.set_is_playing(true);
        player.run_frame();
        player.set_is_playing(false);

        let local_connection_restored = player.mutate_with_update_context(|context| {
            let domain = context.avm2.playerglobals_domain();
            let class = crate::avm2::player_state::resolve_fte_playerglobal_class(
                context,
                "LocalConnection",
            )
            .expect("LocalConnection class should resolve without initialization");
            let mut activation = crate::avm2::Activation::from_domain(context, domain);
            let local_connection = crate::avm2::object::LocalConnectionObject::from_snapshot_shell(
                activation.gc(),
                class,
            );
            let name = crate::string::AvmString::new_utf8(activation.gc(), "_rollback-avm2");
            assert!(local_connection.connect(&mut activation, name));
            let domain_name = crate::local_connection::LocalConnections::get_domain(
                activation.context.root_swf.url(),
            );
            activation.context.local_connections.send(
                &domain_name,
                (activation.domain(), local_connection),
                name,
                crate::string::AvmString::new_utf8(activation.gc(), "dispatch"),
                vec![flash_lso::types::Value::Number(17.0)],
            );

            let runtime_backup = RuntimeStateRestoreBackup::capture(activation.context);
            *activation.context.local_connections = crate::local_connection::LocalConnections::empty();
            assert!(!activation.context.local_connections.has_runtime_state());
            runtime_backup.restore(activation.context);

            let registrations = activation
                .context
                .local_connections
                .avm2_registration_states();
            let messages = activation.context.local_connections.queued_message_states();
            local_connection.is_connected()
                && registrations.is_some_and(|registrations| registrations.len() == 1)
                && matches!(
                    messages.as_slice(),
                    [crate::local_connection::QueuedMessageArchiveState::Message {
                        source: crate::local_connection::LocalConnectionKind::Avm2(_, source),
                        arguments,
                        ..
                    }] if source.is_connected()
                        && matches!(arguments.as_slice(), [flash_lso::types::Value::Number(value)] if *value == 17.0)
                )
        });

        assert!(local_connection_restored);
    }

    #[test]
    fn runtime_restore_backups_reinstate_avm1_net_stream_decoder_and_manager() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/array_holes/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let decode_count = std::sync::Arc::new(AtomicUsize::new(0));
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .with_video(CheckpointVideoBackend::new(decode_count.clone()))
            .build();
        let mut player = player.lock().unwrap();
        while !player.preload(&mut ExecutionLimit::none()) {}
        player.set_is_playing(true);
        player.run_frame();
        player.set_is_playing(false);

        let net_stream_restored = player.mutate_with_update_context(|context| {
            let root_clip = context
                .stage
                .root_clip()
                .expect("the restore regression player has a root clip");
            let mut activation = crate::avm1::Activation::from_nothing(
                context,
                crate::avm1::ActivationIdentifier::root("NetStream rollback regression"),
                root_clip,
            );
            let object =
                crate::avm1::Object::new(activation.strings(), None::<crate::avm1::Value<'_>>);
            let net_stream = crate::streams::NetStream::new_avm1(activation.gc(), object);
            assert!(object.set_native(
                activation.gc(),
                crate::avm1::NativeObject::NetStream(net_stream),
            ));

            let mut flv = vec![
                0x46, 0x4c, 0x56, 1, 4, 0, 0, 0, 9, // FLV header
                0, 0, 0, 0, // PreviousTagSize0
                9, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, // video tag header
                0x12, 0xaa, // keyframe, H.263, one byte of frame data
                0, 0, 0, 13, // PreviousTagSize
            ];
            net_stream.load_buffer(activation.context, &mut flv);
            net_stream.play(activation.context, None);
            for _ in 0..3 {
                net_stream.tick(activation.context, FloatDuration::from_millis(100.0));
            }
            let original_bitmap = net_stream
                .last_decoded_bitmap()
                .expect("the initial FLV frame was decoded");
            assert_eq!(decode_count.load(Ordering::SeqCst), 1);

            let manager_active_at_checkpoint =
                activation.context.stream_manager.has_active_streams();
            let mut object_backup = crate::avm1::ObjectStateRestoreBackup::capture_reachable(
                [object],
                activation.context.renderer,
            );
            let runtime_backup = RuntimeStateRestoreBackup::capture(activation.context);
            net_stream.set_buffer_time(2.5);
            let mut changed_state_json = net_stream.cold_archive_state().unwrap().to_json_value();
            changed_state_json["video_stream"]["frame_id"] = serde_json::json!(2);
            changed_state_json["video_stream"]["events"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "kind": "frame",
                    "codec": VideoCodec::H263 as u8,
                    "frame_id": 1,
                    "data": [0x12, 0xbb],
                }));
            let changed_state =
                crate::streams::NetStreamArchiveState::from_json_value(&changed_state_json)
                    .expect("the appended frame is a valid decoder checkpoint");
            net_stream.restore_cold_archive_state(activation.gc(), changed_state);
            net_stream.tick(activation.context, FloatDuration::ZERO);
            let changed_bitmap = net_stream
                .last_decoded_bitmap()
                .expect("the changed decoder checkpoint was replayed");
            assert_ne!(changed_bitmap.width, original_bitmap.width);
            assert_eq!(decode_count.load(Ordering::SeqCst), 3);
            assert!(activation.context.stream_manager.has_active_streams());

            runtime_backup.restore(activation.context);
            object_backup.remove(0).restore(activation.gc());
            assert_eq!(net_stream.buffer_time(), 0.1, "buffer time rollback");
            assert_eq!(net_stream.bytes_loaded(), 30, "buffer source rollback");
            assert_eq!(
                net_stream.last_decoded_bitmap().unwrap().width,
                original_bitmap.width,
                "decoded bitmap rollback"
            );
            assert_eq!(
                activation.context.stream_manager.has_active_streams(),
                manager_active_at_checkpoint,
                "stream-manager membership rollback"
            );

            net_stream.tick(activation.context, FloatDuration::ZERO);
            assert_eq!(
                decode_count.load(Ordering::SeqCst),
                4,
                "rollback rebuilds the decoder from the saved frame history"
            );
            assert_eq!(
                net_stream.last_decoded_bitmap().unwrap().width,
                original_bitmap.width,
                "the original decoded frame is active after decoder replay"
            );
            true
        });

        assert!(net_stream_restored);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn full_runtime_restore_late_failure_reinstates_attached_avm2_video_and_nested_aliases() {
        fn install_class_graph(context: &mut UpdateContext<'_>, marker: i32) -> bool {
            let Some(root) = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
            else {
                return false;
            };
            let Some(root_object) = root.object2() else {
                return false;
            };
            let class = root_object.base().instance_class();
            let Some(class_object) = class.class_object() else {
                return false;
            };
            let Some(peer_class_object) = root
                .iter_render_list()
                .find_map(|child| child.as_avm2_button())
                .and_then(|button| button.object2())
                .and_then(|object| object.base().instance_class().class_object())
            else {
                return false;
            };
            if class.abc_class_index().is_none()
                || root
                    .iter_render_list()
                    .find_map(|child| child.as_avm2_button())
                    .and_then(|button| button.object2())
                    .is_none_or(|object| object.base().instance_class().abc_class_index().is_none())
            {
                return false;
            }

            let Some(global) = context
                .avm2
                .snapshot_translation_unit_registry(context.gc_context)
                .into_iter()
                .filter(|unit| unit.live)
                .filter_map(|unit| {
                    context
                        .avm2
                        .translation_unit_by_id(context.gc_context, unit.id)
                })
                .flat_map(|unit| {
                    (0..unit.abc().scripts.len()).filter_map(move |index| unit.get_script(index))
                })
                .find(|script| !script.domain().is_playerglobals_domain(&context.avm2))
                .and_then(|script| match script.global_object_for_snapshot() {
                    crate::avm2::Object::ScriptObject(global) => Some(global),
                    _ => None,
                })
            else {
                return false;
            };

            let mc = context.gc_context;
            class_object.set_dynamic_property(
                AvmString::new_utf8(mc, "rollbackPeer"),
                crate::avm2::Value::Object(peer_class_object.into()),
                mc,
            );
            peer_class_object.set_dynamic_property(
                AvmString::new_utf8(mc, "nestedRollbackMarker"),
                crate::avm2::Value::Integer(marker),
                mc,
            );
            let nested_array = crate::avm2::object::ArrayObject::from_iter(
                context,
                [crate::avm2::Value::Integer(marker)],
            );
            peer_class_object.set_dynamic_property(
                AvmString::new_utf8(mc, "nestedRollbackArray"),
                crate::avm2::Value::Object(nested_array.into()),
                mc,
            );
            let avm1_sound_object =
                crate::avm1::Object::new(&context.strings, None::<crate::avm1::Value<'_>>);
            let avm1_sound = crate::avm1::globals::sound::Sound::empty(
                mc,
                Some(AvmString::new_utf8(mc, "_root.rollbackSound")),
            );
            avm1_sound.set_position(marker as u32);
            avm1_sound.set_duration(Some(marker as u32 + 1));
            if !avm1_sound_object.set_native(mc, crate::avm1::NativeObject::Sound(avm1_sound)) {
                return false;
            }
            context
                .avm1
                .global_scope(10)
                .locals_cell()
                .set_snapshot_property(
                    mc,
                    AvmString::new_utf8(mc, "lateRollbackSound"),
                    crate::avm1::Value::Object(avm1_sound_object),
                    crate::avm1::Attribute::empty(),
                );
            global.set_dynamic_property(
                AvmString::new_utf8(mc, "rollbackClassRoot"),
                crate::avm2::Value::Object(class_object.into()),
                mc,
            );
            true
        }

        fn install_decoded_attached_video<'gc>(
            context: &mut UpdateContext<'gc>,
            frame_marker: u8,
        ) -> Option<(
            crate::streams::NetStreamHandle,
            DisplayObjectIdentityHandle,
            Avm2ObjectIdentityHandle,
            u32,
        )> {
            let mut activation = Avm2Activation::from_nothing(context);
            let package = activation
                .strings()
                .intern_static(ruffle_wstr::WStr::from_units(b"flash.net"));
            let class_name = activation
                .strings()
                .intern_static(ruffle_wstr::WStr::from_units(b"NetStream"));
            let namespace = crate::avm2::Namespace::package(
                package,
                crate::avm2::api_version::ApiVersion::VM_INTERNAL,
                activation.strings(),
            );
            let class = activation
                .context
                .avm2
                .playerglobals_domain()
                .get_defined_value(
                    &mut activation,
                    crate::avm2::QName::new(namespace, class_name),
                )
                .ok()?
                .as_object()
                .and_then(crate::avm2::Object::as_class_object)?;
            let stream_object =
                crate::avm2::object::NetStreamObject::from_snapshot_shell(activation.gc(), class);
            let net_stream = stream_object.netstream();
            let mut bytes = vec![
                0x46,
                0x4c,
                0x56,
                1,
                4,
                0,
                0,
                0,
                9, // FLV header
                0,
                0,
                0,
                0, // PreviousTagSize0
                9,
                0,
                0,
                2,
                0,
                0,
                0,
                0,
                0,
                0,
                0, // video tag header
                0x12,
                frame_marker, // keyframe, H.263, test marker
                0,
                0,
                0,
                13, // PreviousTagSize
            ];
            net_stream.set_expected_length(bytes.len() + 1);
            net_stream.load_buffer(activation.context, &mut bytes);
            if !net_stream.sniff_stream_type(activation.context) {
                return None;
            }
            crate::streams::StreamManager::activate(activation.context, net_stream);

            let root = activation.context.stage.root_clip()?;
            let video =
                crate::display_object::Video::new(activation.gc(), root.movie(), 192, 108, None);
            let stage_object = crate::avm2::object::StageObject::for_display_object(
                activation.gc(),
                video.into(),
                activation.context.avm2.classes().video,
            );
            video.restore_avm2_stage_object(stage_object, activation.gc());
            video.attach_netstream(activation.context, net_stream);
            video.set_depth(1001);
            video.set_name(
                activation.gc(),
                AvmString::new_utf8(activation.gc(), "rollbackVideo"),
            );
            video.set_parent(activation.context, Some(root.into()));
            root.as_movie_clip()?
                .replace_at_depth(activation.context, video.into(), 1001);
            net_stream.resume(activation.context);
            net_stream.tick(activation.context, FloatDuration::from_millis(100.0));
            let bitmap_width = net_stream.last_decoded_bitmap()?.width;
            let video_object = video.object2()?;

            Some((
                crate::streams::NetStreamHandle::stash(activation.context, net_stream),
                DisplayObjectIdentityHandle::stash(activation.context, video.into()),
                Avm2ObjectIdentityHandle::stash(activation.context, video_object.into()),
                bitmap_width,
            ))
        }

        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/simplebutton_symbolclass/test.swf");
        let swf_hash = "e".repeat(64);
        let make_player = |decode_count, stream_count, stream_handles| {
            PlayerBuilder::new()
                .with_movie(crate::tag_utils::movie_from_path(&movie_path, None).unwrap())
                .with_autoplay(false)
                .with_video(CheckpointVideoBackend::with_stream_count(
                    decode_count,
                    stream_count,
                    stream_handles,
                ))
                .build()
        };

        let source_decode_count = std::sync::Arc::new(AtomicUsize::new(0));
        let source_stream_count = std::sync::Arc::new(AtomicUsize::new(0));
        let source_stream_handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let source_player = make_player(
            source_decode_count.clone(),
            source_stream_count.clone(),
            source_stream_handles.clone(),
        );
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        assert!(source.mutate_with_update_context(|context| install_class_graph(context, 344)));
        let source_video = source
            .mutate_with_update_context(|context| install_decoded_attached_video(context, 0xaa));
        assert!(
            source_video.is_some(),
            "source AVM2 Video is attached and decoded"
        );
        assert_eq!(source_stream_count.load(Ordering::SeqCst), 1);
        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        assert_eq!(archive.active_net_stream_roots.len(), 1);
        assert!(
            archive
                .nodes
                .iter()
                .filter(|node| { node.type_tag == "ruffle.avm2.class_object.v1" })
                .count()
                >= 2
        );
        assert!(archive.nodes.iter().any(|node| {
            node.type_tag == "ruffle.avm2.character_stage_object.v1"
                && node.payload["display_kind"] == "video"
                && node.payload["video_state"]["source_kind"] == "net_stream"
        }));
        drop(source);

        let mut malformed_json = serde_json::to_value(&archive).unwrap();
        malformed_json["header"]["player_version"] = serde_json::json!({
            "major": 10,
            "minor": 5,
            "build": 0,
            "internal_build": 0,
        });
        malformed_json["drag_object"] = serde_json::json!({
            "target": {
                "anchor": "stage",
                "segments": [{
                    "depth": 1234,
                    "name": null,
                    "kind": "movie_clip",
                }],
            },
            "target_node_id": null,
            "detached_root_state": null,
            "last_mouse_position_twips": [0, 0],
            "lock_center": false,
            "constraint_twips": [0, 0, 0, 0],
        });
        let late_failure_archive =
            PlayerStateArchive::from_json(&serde_json::to_vec(&malformed_json).unwrap())
                .expect("the missing drag target should fail after class graph restore");

        let target_decode_count = std::sync::Arc::new(AtomicUsize::new(0));
        let target_stream_count = std::sync::Arc::new(AtomicUsize::new(0));
        let target_stream_handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let target_player = make_player(
            target_decode_count.clone(),
            target_stream_count.clone(),
            target_stream_handles.clone(),
        );
        let mut target = target_player.lock().unwrap();
        while !target.preload(&mut ExecutionLimit::none()) {}
        target.set_is_playing(true);
        target.run_frame();
        target.set_is_playing(false);
        assert!(target.mutate_with_update_context(|context| install_class_graph(context, 877)));
        let target_video = target
            .mutate_with_update_context(|context| install_decoded_attached_video(context, 0xbb));
        let (target_stream, target_display, target_wrapper, target_bitmap_width) =
            target_video.expect("target AVM2 Video is attached and decoded");
        assert_eq!(target_stream_count.load(Ordering::SeqCst), 1);
        assert_eq!(target_decode_count.load(Ordering::SeqCst), 1);
        let target_decoder_handle = *target_stream_handles
            .lock()
            .unwrap()
            .first()
            .expect("the target frame owns a backend decoder");
        assert!(
            target
                .restore_runtime_archive(&late_failure_archive, &swf_hash)
                .is_err()
        );
        assert_eq!(target.player_version, crate::DEFAULT_PLAYER_VERSION);
        assert_eq!(
            target.mutate_with_update_context(|context| context.avm1.player_version()),
            crate::DEFAULT_PLAYER_VERSION
        );
        let restored_video_state = target.mutate_with_update_context(|context| {
            let expected_stream = target_stream.fetch(context);
            let expected_display = target_display.fetch(context.dynamic_root);
            let expected_wrapper = target_wrapper.fetch(context.dynamic_root);
            let root = context.stage.root_clip()?;
            let (display, video) = root
                .as_movie_clip()?
                .iter_render_list()
                .find_map(|display| display.as_video().map(|video| (display, video)))?;
            let wrapper = video.object2()?;
            let state = video.snapshot_archive_state()?;
            let crate::display_object::VideoArchiveSource::NetStream(video_stream) = state.source
            else {
                return None;
            };
            let roots = context.stream_manager.archive_roots()?;
            let manager_has_stream = roots.iter().any(|root| match root {
                crate::streams::NetStreamArchiveRoot::Avm2(object) => {
                    object.netstream() == expected_stream
                }
                crate::streams::NetStreamArchiveRoot::Avm1(_) => false,
            });
            let frame_data = [0x12, 0xcc];
            let preload_frame = ruffle_video::frame::EncodedFrame {
                codec: VideoCodec::H263,
                data: &frame_data,
                frame_id: 1,
            };
            if context
                .video
                .preload_video_stream_frame(target_decoder_handle, preload_frame)
                .is_err()
            {
                return Some(false);
            }
            let decode_frame = ruffle_video::frame::EncodedFrame {
                codec: VideoCodec::H263,
                data: &frame_data,
                frame_id: 1,
            };
            let Some(decoded_frame) = context
                .video
                .decode_video_stream_frame(target_decoder_handle, decode_frame, context.renderer)
                .ok()
            else {
                return Some(false);
            };
            Some(
                crate::display_object::DisplayObject::ptr_eq(expected_display, display)
                    && crate::avm2::Object::ptr_eq(wrapper.into(), expected_wrapper)
                    && video_stream == expected_stream
                    && manager_has_stream
                    && expected_stream.last_decoded_bitmap()?.width == target_bitmap_width
                    && decoded_frame.width == 0xcc_u32,
            )
        });
        assert_eq!(restored_video_state, Some(true));
        assert_eq!(target_stream_count.load(Ordering::SeqCst), 1);
        assert_eq!(target_decode_count.load(Ordering::SeqCst), 2);
        assert_eq!(
            target_stream_handles.lock().unwrap().as_slice(),
            &[target_decoder_handle],
            "late failure must not leak or replace the target backend decoder"
        );
        let nested_marker_restored = target.mutate_with_update_context(|context| {
            let avm1_sound_restored = match context
                .avm1
                .global_scope(10)
                .locals_cell()
                .get_snapshot_property(AvmString::new_utf8(context.gc_context, "lateRollbackSound"))
            {
                Some(crate::avm1::Value::Object(sound_object)) => match sound_object.native() {
                    crate::avm1::NativeObject::Sound(sound) => {
                        sound.position() == 877 && sound.duration() == Some(878)
                    }
                    _ => false,
                },
                _ => false,
            };
            let Some(root) = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
            else {
                return avm1_sound_restored;
            };
            let Some(peer_class_object) = root
                .iter_render_list()
                .find_map(|child| child.as_avm2_button())
                .and_then(|button| button.object2())
                .and_then(|object| object.base().instance_class().class_object())
            else {
                return avm1_sound_restored;
            };
            let marker_restored = matches!(
                peer_class_object.get_dynamic_property(AvmString::new_utf8(
                    context.gc_context,
                    "nestedRollbackMarker",
                )),
                Some(crate::avm2::Value::Integer(877))
            );
            let array_restored = matches!(
                peer_class_object.get_dynamic_property(AvmString::new_utf8(
                    context.gc_context,
                    "nestedRollbackArray",
                )),
                Some(crate::avm2::Value::Object(crate::avm2::Object::ArrayObject(array)))
                    if matches!(array.storage().get(0), Some(crate::avm2::Value::Integer(877)))
            );
            avm1_sound_restored && marker_restored && array_restored
        });
        assert!(
            nested_marker_restored,
            "late failure must restore nested AVM1 Sound and AVM2 intrinsic state"
        );
    }

    #[test]
    fn full_runtime_archive_cold_restores_avm1_and_avm2_script_globals() {
        fn archived_marker_is_present(context: &mut UpdateContext<'_>) -> bool {
            let marker = AvmString::new_utf8(context.gc_context, "fullRuntimeMarker");
            for unit_record in context
                .avm2
                .snapshot_translation_unit_registry(context.gc_context)
            {
                let Some(unit) = context
                    .avm2
                    .translation_unit_by_id(context.gc_context, unit_record.id)
                else {
                    continue;
                };
                for index in 0..unit.abc().scripts.len() {
                    let Some(script) = unit.get_script(index) else {
                        continue;
                    };
                    if let crate::avm2::Object::ScriptObject(global) =
                        script.global_object_for_snapshot()
                        && global.get_dynamic_property(marker).is_some()
                    {
                        return true;
                    }
                }
            }
            false
        }

        fn avm1_marker_is_present(context: &mut UpdateContext<'_>) -> bool {
            context
                .avm1
                .global_scope(10)
                .locals_cell()
                .get_snapshot_property(AvmString::new_utf8(
                    context.gc_context,
                    "fullRuntimeAvm1Marker",
                ))
                .is_some()
        }

        fn avm1_nested_marker_is_present(context: &mut UpdateContext<'_>) -> bool {
            let globals = context.avm1.global_scope(10).locals_cell();
            let Some(crate::avm1::Value::Object(math)) =
                globals.get_snapshot_property(AvmString::new_utf8(context.gc_context, "Math"))
            else {
                return false;
            };
            let Some(crate::avm1::Value::Object(sin)) =
                math.get_snapshot_property(AvmString::new_utf8(context.gc_context, "sin"))
            else {
                return false;
            };
            sin.get_snapshot_property(AvmString::new_utf8(
                context.gc_context,
                "lateRestoreNestedMarker",
            ))
            .is_some()
        }

        fn archive_has_snapshot_string(value: &serde_json::Value, expected: &str) -> bool {
            let expected_units = expected.bytes().map(u16::from).collect::<Vec<_>>();
            match value {
                serde_json::Value::Object(fields) => {
                    let matches = fields.get("wide").and_then(serde_json::Value::as_bool)
                        == Some(false)
                        && fields.get("units").and_then(serde_json::Value::as_array)
                            == Some(
                                &expected_units
                                    .iter()
                                    .copied()
                                    .map(serde_json::Value::from)
                                    .collect::<Vec<_>>(),
                            );
                    matches
                        || fields
                            .values()
                            .any(|value| archive_has_snapshot_string(value, expected))
                }
                serde_json::Value::Array(values) => values
                    .iter()
                    .any(|value| archive_has_snapshot_string(value, expected)),
                _ => false,
            }
        }

        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/array_holes/test.swf");
        let make_player = || {
            let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
            PlayerBuilder::new()
                .with_movie(movie)
                .with_autoplay(false)
                .build()
        };
        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        let cleanup_queue_drained = source.mutate_with_update_context(|context| {
            let Some(root_clip) = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
            else {
                return false;
            };
            context.frame_script_cleanup_queue.push_back(root_clip);
            run_all_phases_avm2(context);
            context.frame_script_cleanup_queue.is_empty()
                && *context.frame_phase == FramePhase::Idle
        });
        assert!(cleanup_queue_drained);
        source.mutate_with_update_context(|context| {
            context.post_frame_callbacks.push(PostFrameCallback {
                kind: PostFrameCallbackKind::LoaderMovieComplete {
                    handle: crate::loader::LoaderHandle::default(),
                    status: 0,
                    redirected: false,
                },
                data: DisplayObject::Stage(context.stage),
            });
        });
        assert!(matches!(
            source.snapshot_runtime_archive(&"a".repeat(64)),
            Err(crate::player_state::PlayerStateOperationError::Graph(
                crate::player_state::PlayerStateGraphError::UnsupportedRuntimeNode
            ))
        ));
        source.mutate_with_update_context(|context| context.post_frame_callbacks.clear());
        let global_key = source.mutate_with_update_context(|context| {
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
                for script_index in 0..unit.abc().scripts.len() as u32 {
                    let Some(script) = unit.get_script(script_index as usize) else {
                        continue;
                    };
                    if script.domain().is_playerglobals_domain(&context.avm2) {
                        continue;
                    }
                    let crate::avm2::object::Object::ScriptObject(global) =
                        script.global_object_for_snapshot()
                    else {
                        continue;
                    };
                    global.set_dynamic_property(
                        AvmString::new_utf8(context.gc_context, "fullRuntimeMarker"),
                        crate::avm2::Value::Integer(731),
                        context.gc_context,
                    );
                    let date = crate::avm2::object::DateObject::new_for_snapshot(
                        context.gc_context,
                        context.avm2.classes().date,
                    );
                    date.set_date(crate::avm2::date::Date::from_millis_unclipped(123_456.75));
                    let date = crate::avm2::Object::DateObject(date);
                    date.set_dynamic_property(
                        AvmString::new_utf8(context.gc_context, "checkpointNote"),
                        crate::avm2::Value::Integer(842),
                        context.gc_context,
                    );
                    global.set_dynamic_property(
                        AvmString::new_utf8(context.gc_context, "dateMarker"),
                        crate::avm2::Value::Object(date),
                        context.gc_context,
                    );
                    let regexp = crate::avm2::object::RegExpObject::new_for_snapshot(
                        context.gc_context,
                        context.avm2.classes().regexp,
                    );
                    {
                        let mut state = regexp.regexp_mut(context.gc_context);
                        state.set_source(AvmString::new_utf8(context.gc_context, "[a-z]+"));
                        state.set_flags(
                            crate::avm2::object::RegExpFlags::GLOBAL
                                | crate::avm2::object::RegExpFlags::IGNORE_CASE,
                        );
                        state.set_last_index(3);
                    }
                    regexp.set_dynamic_property(
                        AvmString::new_utf8(context.gc_context, "checkpointNote"),
                        crate::avm2::Value::Integer(943),
                        context.gc_context,
                    );
                    global.set_dynamic_property(
                        AvmString::new_utf8(context.gc_context, "regexpMarker"),
                        crate::avm2::Value::Object(regexp.into()),
                        context.gc_context,
                    );
                    let dictionary = crate::avm2::object::DictionaryObject::new_for_snapshot(
                        context.gc_context,
                        context.avm2.classes().dictionary,
                    );
                    let object_key = crate::avm2::object::ScriptObject::new_object(context);
                    dictionary.set_property_by_object(
                        object_key,
                        crate::avm2::Value::Integer(1054),
                        context.gc_context,
                    );
                    dictionary.set_property_by_object(
                        crate::avm2::Object::DictionaryObject(dictionary),
                        crate::avm2::Value::Object(object_key),
                        context.gc_context,
                    );
                    dictionary.set_dynamic_property(
                        AvmString::new_utf8(context.gc_context, "checkpointNote"),
                        crate::avm2::Value::Integer(1155),
                        context.gc_context,
                    );
                    global.set_dynamic_property(
                        AvmString::new_utf8(context.gc_context, "dictionaryMarker"),
                        crate::avm2::Value::Object(crate::avm2::Object::DictionaryObject(
                            dictionary,
                        )),
                        context.gc_context,
                    );
                    let mut bytearray_storage = crate::avm2::bytearray::ByteArrayStorage::from_vec(
                        context,
                        vec![0x11, 0x22, 0x33, 0x44],
                    );
                    bytearray_storage.set_position(2);
                    bytearray_storage.set_endian(crate::avm2::bytearray::Endian::Little);
                    bytearray_storage
                        .set_object_encoding(crate::avm2::bytearray::ObjectEncoding::Amf3);
                    let bytearray = crate::avm2::object::ByteArrayObject::from_storage(
                        context,
                        bytearray_storage,
                    );
                    global.set_dynamic_property(
                        AvmString::new_utf8(context.gc_context, "byteArrayMarker"),
                        crate::avm2::Value::Object(crate::avm2::Object::ByteArrayObject(bytearray)),
                        context.gc_context,
                    );
                    let namespace = crate::avm2::Namespace::package(
                        AvmString::new_utf8(context.gc_context, "org.nsr.checkpoint"),
                        crate::avm2::api_version::ApiVersion::SWF_13,
                        &mut context.strings,
                    );
                    let namespace_object = crate::avm2::object::NamespaceObject::new_for_snapshot(
                        context.gc_context,
                        context.avm2.classes().namespace,
                        namespace,
                        Some(AvmString::new_utf8(context.gc_context, "ckpt")),
                    );
                    global.set_dynamic_property(
                        AvmString::new_utf8(context.gc_context, "namespaceMarker"),
                        crate::avm2::Value::Object(crate::avm2::Object::NamespaceObject(
                            namespace_object,
                        )),
                        context.gc_context,
                    );
                    let class_defs = context.avm2.class_defs();
                    let generic_vector = class_defs.generic_vector;
                    let int_class = class_defs.int;
                    let int_vector_class = crate::avm2::Class::with_type_param(
                        context,
                        generic_vector,
                        Some(int_class),
                    );
                    let int_vector_class_object = int_vector_class
                        .class_object()
                        .expect("Vector.<int> should have an applied class object");
                    let int_vector = crate::avm2::object::VectorObject::new_for_snapshot(
                        context.gc_context,
                        int_vector_class_object,
                        Some(int_class),
                    );
                    *int_vector.storage_mut(context.gc_context) =
                        crate::avm2::vector::VectorStorage::from_values(
                            vec![
                                crate::avm2::Value::Integer(73),
                                crate::avm2::Value::Integer(84),
                            ],
                            true,
                            Some(int_class),
                        );
                    global.set_dynamic_property(
                        AvmString::new_utf8(context.gc_context, "intVectorMarker"),
                        crate::avm2::Value::Object(crate::avm2::Object::VectorObject(int_vector)),
                        context.gc_context,
                    );
                    let wildcard_vector_class =
                        crate::avm2::Class::with_type_param(context, generic_vector, None);
                    let wildcard_vector_class_object = wildcard_vector_class
                        .class_object()
                        .expect("Vector.<*> should have an applied class object");
                    let wildcard_vector = crate::avm2::object::VectorObject::new_for_snapshot(
                        context.gc_context,
                        wildcard_vector_class_object,
                        None,
                    );
                    *wildcard_vector.storage_mut(context.gc_context) =
                        crate::avm2::vector::VectorStorage::from_values(
                            vec![crate::avm2::Value::Object(date)],
                            false,
                            None,
                        );
                    global.set_dynamic_property(
                        AvmString::new_utf8(context.gc_context, "wildcardVectorMarker"),
                        crate::avm2::Value::Object(crate::avm2::Object::VectorObject(
                            wildcard_vector,
                        )),
                        context.gc_context,
                    );
                    context.timers.add_timer_with_id(
                        context.gc_context,
                        crate::timer::TimerCallback::Avm2Callback {
                            closure: None,
                            params: vec![crate::avm2::Value::Integer(997)],
                        },
                        257,
                        false,
                    );
                    let queued_clip = DisplayObject::Stage(context.stage);
                    context.action_queue.queue_action(
                        queued_clip,
                        crate::context::ActionType::Normal {
                            bytecode: crate::tag_utils::SwfSlice::from_bytes(vec![0x11], 10),
                            name: "[MovieClip action]",
                        },
                        false,
                    );
                    context.action_queue.queue_action(
                        queued_clip,
                        crate::context::ActionType::Initialize {
                            bytecode: crate::tag_utils::SwfSlice::from_bytes(vec![0x22], 10),
                            name: "[MovieClip initialize]",
                        },
                        false,
                    );
                    context.action_queue.queue_action(
                        queued_clip,
                        crate::context::ActionType::Normal {
                            bytecode: crate::tag_utils::SwfSlice::from_bytes(vec![0x33], 10),
                            name: "[MovieClip action]",
                        },
                        false,
                    );
                    return (unit_record.id, script_index);
                }
            }
            panic!("fixture should expose an application Script global")
        });

        let swf_hash = "a".repeat(64);
        source.mutate_with_update_context(|context| {
            let globals = context.avm1.global_scope(10).locals_cell();
            globals.set_snapshot_property(
                context.gc_context,
                AvmString::new_utf8(context.gc_context, "fullRuntimeAvm1Marker"),
                crate::avm1::Value::Number(564.0),
                crate::avm1::Attribute::empty(),
            );
            let Some(crate::avm1::Value::Object(math)) =
                globals.get_snapshot_property(AvmString::new_utf8(context.gc_context, "Math"))
            else {
                panic!("the AVM1 global environment should include Math")
            };
            let Some(crate::avm1::Value::Object(sin)) =
                math.get_snapshot_property(AvmString::new_utf8(context.gc_context, "sin"))
            else {
                panic!("the AVM1 Math object should include sin")
            };
            sin.set_snapshot_property(
                context.gc_context,
                AvmString::new_utf8(context.gc_context, "lateRestoreNestedMarker"),
                crate::avm1::Value::Number(1212.0),
                crate::avm1::Attribute::empty(),
            );
        });
        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        assert!(archive.avm1_runtime.is_some());
        assert!(
            archive_has_snapshot_string(
                &serde_json::to_value(&archive).unwrap(),
                "lateRestoreNestedMarker",
            ),
            "the AVM1 native callable's nested property must be archived"
        );
        assert!(
            archive
                .nodes
                .iter()
                .any(|node| node.type_tag == "ruffle.avm2.script_global.v1")
        );
        assert!(
            archive
                .nodes
                .iter()
                .any(|node| node.type_tag == "ruffle.avm2.date_object.v1")
        );
        assert!(
            archive
                .nodes
                .iter()
                .any(|node| node.type_tag == "ruffle.avm2.regexp_object.v1")
        );
        assert!(archive.nodes.iter().any(|node| {
            node.type_tag == "ruffle.avm2.dictionary_object.v1"
                && node.payload["weak_keys"] == false
        }));
        assert!(
            archive
                .nodes
                .iter()
                .any(|node| node.type_tag == "ruffle.avm2.bytearray_object.v1")
        );
        assert!(
            archive
                .nodes
                .iter()
                .any(|node| node.type_tag == "ruffle.avm2.namespace_object.v1")
        );
        assert_eq!(
            archive
                .nodes
                .iter()
                .filter(|node| node.type_tag == "ruffle.avm2.vector_object.v1")
                .count(),
            2
        );
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        let mut legacy_archive_json = serde_json::to_value(&archive).unwrap();
        legacy_archive_json["version"] = serde_json::Value::from(77);
        for legacy_date_node in legacy_archive_json["nodes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .filter(|node| node["type_tag"] == "ruffle.avm2.date_object.v1")
        {
            let timestamp = f64::from_bits(
                legacy_date_node["payload"]["timestamp_bits"]
                    .as_u64()
                    .expect("schema-78 Date stores timestamp bits"),
            );
            legacy_date_node["payload"]["timestamp_ms"] = if timestamp.is_finite() {
                serde_json::json!(timestamp as i64)
            } else {
                serde_json::Value::Null
            };
            legacy_date_node["payload"]
                .as_object_mut()
                .unwrap()
                .remove("timestamp_bits");
        }
        let legacy_archive =
            PlayerStateArchive::from_json(&serde_json::to_vec(&legacy_archive_json).unwrap())
                .unwrap();

        let date_node_id = archive
            .nodes
            .iter()
            .find(|node| node.type_tag == "ruffle.avm2.date_object.v1")
            .expect("the Script global should retain its Date node")
            .id
            .get();
        let mut invalid_timer_callback_edge = serde_json::to_value(&archive).unwrap();
        invalid_timer_callback_edge["timers"]["timers"][0]["callback"]["Avm2Callback"]["closure"] =
            serde_json::json!(date_node_id);
        let invalid_timer_callback_edge = serde_json::to_vec(&invalid_timer_callback_edge).unwrap();
        assert!(matches!(
            PlayerStateArchive::from_json(&invalid_timer_callback_edge),
            Err(crate::player_state::PlayerStateArchiveError::InvalidSwfMovieData)
        ));

        let mut late_timer_failure_json = serde_json::to_value(&archive).unwrap();
        let archived_domains = late_timer_failure_json["avm2_domains"]
            .as_array_mut()
            .expect("the runtime archive should carry its domain registry");
        let next_domain_id = u32::try_from(archived_domains.len()).unwrap();
        archived_domains.push(serde_json::json!({
            "id": next_domain_id,
            "parent_id": 1,
            "live": true,
        }));
        late_timer_failure_json["drag_object"] = serde_json::json!({
            "target": {
                "anchor": "stage",
                "segments": [{
                    "depth": 1234,
                    "name": null,
                    "kind": "movie_clip",
                }],
            },
            "target_node_id": null,
            "detached_root_state": null,
            "last_mouse_position_twips": [0, 0],
            "lock_center": false,
            "constraint_twips": [0, 0, 0, 0],
        });
        let late_timer_failure_archive =
            PlayerStateArchive::from_json(&serde_json::to_vec(&late_timer_failure_json).unwrap())
                .expect("missing drag target is a post-timer restore failure");
        assert!(
            serde_json::to_value(&archive).unwrap()["timers"]["timers"]
                .as_array()
                .is_some_and(|timers| !timers.is_empty()),
            "the restore should install a timer before reaching the failing drag target"
        );
        let timer_failure_player = make_player();
        let mut timer_failure_target = timer_failure_player.lock().unwrap();
        while !timer_failure_target.preload(&mut ExecutionLimit::none()) {}
        timer_failure_target.set_is_playing(true);
        timer_failure_target.run_frame();
        timer_failure_target.set_is_playing(false);
        assert!(timer_failure_target.mutate_with_update_context(|context| {
            context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .is_some_and(|root| root.iter_render_list().next().is_none())
        }));
        let global_marker_before_failure =
            timer_failure_target.mutate_with_update_context(archived_marker_is_present);
        let avm1_marker_before_failure =
            timer_failure_target.mutate_with_update_context(avm1_marker_is_present);
        let avm1_nested_marker_before_failure =
            timer_failure_target.mutate_with_update_context(avm1_nested_marker_is_present);
        assert!(!global_marker_before_failure);
        assert!(!avm1_marker_before_failure);
        assert!(!avm1_nested_marker_before_failure);
        let (
            domains_before_failure,
            translation_units_before_failure,
            stage_definitions_before_failure,
        ) = timer_failure_target.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                format!("{:?}", context.avm2.stage_domain().get_defined_names()),
            )
        });
        assert!(
            archive.avm2_translation_units.len() >= translation_units_before_failure.len(),
            "the target should not have more TranslationUnits than the archive"
        );
        assert!(
            timer_failure_target
                .restore_runtime_archive(&late_timer_failure_archive, &swf_hash)
                .is_err()
        );
        assert!(
            timer_failure_target.mutate_with_update_context(|context| context.timers.is_empty())
        );
        assert_eq!(
            timer_failure_target.mutate_with_update_context(archived_marker_is_present),
            global_marker_before_failure,
            "a late failure must restore existing AVM2 Script global properties"
        );
        assert_eq!(
            timer_failure_target.mutate_with_update_context(avm1_marker_is_present),
            avm1_marker_before_failure,
            "a late failure must restore both AVM1 global environments"
        );
        assert_eq!(
            timer_failure_target.mutate_with_update_context(avm1_nested_marker_is_present),
            avm1_nested_marker_before_failure,
            "a late failure must restore nested AVM1 native-object properties"
        );
        assert_eq!(
            timer_failure_target.mutate_with_update_context(|context| {
                context.avm2.snapshot_domain_registry(context.gc_context)
            }),
            domains_before_failure
        );
        assert_eq!(
            timer_failure_target.mutate_with_update_context(|context| {
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context)
            }),
            translation_units_before_failure
        );
        assert_eq!(
            timer_failure_target.mutate_with_update_context(|context| {
                format!("{:?}", context.avm2.stage_domain().get_defined_names())
            }),
            stage_definitions_before_failure
        );

        let mut weak_keys_archive = archive.clone();
        let dictionary_node = weak_keys_archive
            .nodes
            .iter_mut()
            .find(|node| node.type_tag == "ruffle.avm2.dictionary_object.v1")
            .expect("the Script global should retain its Dictionary node");
        dictionary_node.payload["weak_keys"] = serde_json::Value::Bool(true);
        let weak_keys_player = make_player();
        let mut weak_keys_player = weak_keys_player.lock().unwrap();
        weak_keys_player.set_is_playing(true);
        weak_keys_player.run_frame();
        weak_keys_player.set_is_playing(false);
        assert!(matches!(
            weak_keys_player.restore_runtime_archive(&weak_keys_archive, &swf_hash),
            Err(crate::player_state::PlayerStateOperationError::Restore(
                crate::player_state::PlayerStateRestoreError::InvalidNodeData
            ))
        ));

        let restored_player = make_player();
        let mut restored = restored_player.lock().unwrap();
        restored.set_is_playing(true);
        restored.run_frame();
        restored.set_is_playing(false);
        let mut invalid_script_archive = archive.clone();
        invalid_script_archive
            .nodes
            .iter_mut()
            .find(|node| node.type_tag == "ruffle.avm2.script_global.v1")
            .expect("Script global node should be archived")
            .payload["script_index"] = serde_json::Value::from(u32::MAX);
        let before_invalid_script = restored.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|root| root.current_frame()),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
            )
        });
        assert!(matches!(
            restored.preflight_runtime_unit_dependencies(&invalid_script_archive),
            Err(PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        let after_invalid_script = restored.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|root| root.current_frame()),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
            )
        });
        assert_eq!(after_invalid_script, before_invalid_script);

        let mut invalid_action_path_json = serde_json::to_value(&archive).unwrap();
        let actions = invalid_action_path_json["avm1_runtime"]["action_queue"]
            .as_array_mut()
            .unwrap();
        let action_path = actions
            .iter_mut()
            .find_map(|action| {
                action
                    .get_mut("clip_target")
                    .and_then(|target| target.get_mut("DisplayPath"))
            })
            .expect("queued stage actions should have a display-path target");
        *action_path = serde_json::json!([u32::MAX]);
        let invalid_action_path: PlayerStateArchive =
            serde_json::from_value(invalid_action_path_json).unwrap();
        assert!(matches!(
            restored.restore_runtime_archive(&invalid_action_path, &swf_hash),
            Err(PlayerStateOperationError::Archive(
                crate::player_state::PlayerStateArchiveError::InvalidSwfMovieData
            ))
        ));
        let after_invalid_action_path = restored.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|root| root.current_frame()),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
            )
        });
        assert_eq!(after_invalid_action_path, before_invalid_script);

        restored
            .restore_runtime_archive(&archive, &swf_hash)
            .unwrap();
        let queue_continuation_matches = restored.mutate_with_update_context(|context| {
            let expected = [("initialize", 0x22), ("normal", 0x11), ("normal", 0x33)];
            expected.into_iter().all(|(kind, byte)| {
                let Some(action) = context.action_queue.pop_action() else {
                    return false;
                };
                if !DisplayObject::ptr_eq(action.clip, DisplayObject::Stage(context.stage)) {
                    return false;
                }
                match (kind, action.action_type) {
                    ("initialize", crate::context::ActionType::Initialize { bytecode, .. }) => {
                        bytecode.as_ref() == [byte]
                    }
                    ("normal", crate::context::ActionType::Normal { bytecode, .. }) => {
                        bytecode.as_ref() == [byte]
                    }
                    _ => false,
                }
            }) && context.action_queue.pop_action().is_none()
        });
        assert!(queue_continuation_matches);
        let restored_timers = restored.mutate_with_update_context(|context| {
            let mut graph = PlayerStateGraphBuilder::new(&swf_hash, archive.header.clone());
            crate::timer::snapshot_timers(context, &mut graph).unwrap()
        });
        assert!(
            archive
                .timers
                .as_ref()
                .is_some_and(|timers| timers.same_scheduler_state(&restored_timers))
        );
        let global_matches = restored.mutate_with_update_context(|context| {
            context
                .avm2
                .translation_unit_by_id(context.gc_context, global_key.0)
                .and_then(|unit| unit.get_script(global_key.1 as usize))
                .is_some_and(|script| {
                    let marker_matches = matches!(
                        script.global_object_for_snapshot().get_dynamic_property(
                            AvmString::new_utf8(context.gc_context, "fullRuntimeMarker"),
                        ),
                        Some(crate::avm2::Value::Integer(731))
                    );
                    let date_matches = matches!(
                        script.global_object_for_snapshot().get_dynamic_property(
                            AvmString::new_utf8(context.gc_context, "dateMarker"),
                        ),
                        Some(crate::avm2::Value::Object(
                            crate::avm2::Object::DateObject(date)
                        )) if date.date().time() == 123_456.75
                            && matches!(
                                date.get_dynamic_property(AvmString::new_utf8(
                                    context.gc_context,
                                    "checkpointNote",
                                )),
                                Some(crate::avm2::Value::Integer(842))
                            )
                    );
                    let regexp_matches = matches!(
                        script.global_object_for_snapshot().get_dynamic_property(
                            AvmString::new_utf8(context.gc_context, "regexpMarker"),
                        ),
                        Some(crate::avm2::Value::Object(
                            crate::avm2::Object::RegExpObject(regexp)
                        )) if regexp.regexp().source().to_utf8_lossy() == "[a-z]+"
                            && regexp.regexp().last_index() == 3
                            && regexp.regexp().flags().contains(
                                crate::avm2::object::RegExpFlags::GLOBAL
                                    | crate::avm2::object::RegExpFlags::IGNORE_CASE
                            )
                            && matches!(
                                regexp.get_dynamic_property(AvmString::new_utf8(
                                    context.gc_context,
                                    "checkpointNote",
                                )),
                                Some(crate::avm2::Value::Integer(943))
                            )
                    );
                    let dictionary_matches =
                        match script.global_object_for_snapshot().get_dynamic_property(
                            AvmString::new_utf8(context.gc_context, "dictionaryMarker"),
                        ) {
                            Some(crate::avm2::Value::Object(
                                crate::avm2::Object::DictionaryObject(dictionary),
                            )) => {
                                let dictionary_key =
                                    crate::avm2::Object::DictionaryObject(dictionary);
                                match dictionary.get_property_by_object(dictionary_key) {
                                    crate::avm2::Value::Object(object_key) => {
                                        matches!(
                                            dictionary.get_property_by_object(object_key),
                                            crate::avm2::Value::Integer(1054)
                                        ) && matches!(
                                            dictionary.get_dynamic_property(AvmString::new_utf8(
                                                context.gc_context,
                                                "checkpointNote",
                                            )),
                                            Some(crate::avm2::Value::Integer(1155))
                                        )
                                    }
                                    _ => false,
                                }
                            }
                            _ => false,
                        };
                    let bytearray_matches = matches!(
                        script.global_object_for_snapshot().get_dynamic_property(
                            AvmString::new_utf8(context.gc_context, "byteArrayMarker"),
                        ),
                        Some(crate::avm2::Value::Object(
                            crate::avm2::Object::ByteArrayObject(bytearray)
                        )) if bytearray.storage().bytes() == [0x11, 0x22, 0x33, 0x44]
                            && bytearray.storage().position() == 2
                            && bytearray.storage().endian()
                                == crate::avm2::bytearray::Endian::Little
                            && bytearray.storage().object_encoding()
                                == crate::avm2::bytearray::ObjectEncoding::Amf3
                    );
                    let namespace_matches =
                        match script.global_object_for_snapshot().get_dynamic_property(
                            AvmString::new_utf8(context.gc_context, "namespaceMarker"),
                        ) {
                            Some(crate::avm2::Value::Object(
                                crate::avm2::Object::NamespaceObject(namespace_object),
                            )) => {
                                namespace_object
                                    .namespace()
                                    .snapshot_parts(&mut context.strings)
                                    .is_some_and(|(kind, version, uri)| {
                                        kind == 1
                                            && version
                                                == crate::avm2::api_version::ApiVersion::SWF_13
                                                    as u8
                                            && uri.as_wstr() == b"org.nsr.checkpoint"
                                    })
                                    && namespace_object
                                        .prefix()
                                        .is_some_and(|prefix| prefix.as_wstr() == b"ckpt")
                            }
                            _ => false,
                        };
                    let int_vector_matches =
                        match script.global_object_for_snapshot().get_dynamic_property(
                            AvmString::new_utf8(context.gc_context, "intVectorMarker"),
                        ) {
                            Some(crate::avm2::Value::Object(
                                crate::avm2::Object::VectorObject(vector),
                            )) => {
                                let storage = vector.storage();
                                storage.is_fixed()
                                    && storage.value_type() == Some(context.avm2.class_defs().int)
                                    && storage.length() == 2
                                    && matches!(
                                        storage.get_optional(0),
                                        Some(crate::avm2::Value::Integer(73))
                                    )
                                    && matches!(
                                        storage.get_optional(1),
                                        Some(crate::avm2::Value::Integer(84))
                                    )
                            }
                            _ => false,
                        };
                    let wildcard_vector_matches =
                        match script.global_object_for_snapshot().get_dynamic_property(
                            AvmString::new_utf8(context.gc_context, "wildcardVectorMarker"),
                        ) {
                            Some(crate::avm2::Value::Object(
                                crate::avm2::Object::VectorObject(vector),
                            )) => {
                                let storage = vector.storage();
                                storage.value_type().is_none()
                                    && !storage.is_fixed()
                                    && storage.length() == 1
                                    && matches!(
                                        storage.get_optional(0),
                                        Some(crate::avm2::Value::Object(object))
                                            if matches!(object,
                                                crate::avm2::Object::DateObject(_))
                                    )
                            }
                            _ => false,
                        };
                    let date_object = match script
                        .global_object_for_snapshot()
                        .get_dynamic_property(AvmString::new_utf8(context.gc_context, "dateMarker"))
                    {
                        Some(crate::avm2::Value::Object(object)) => Some(object),
                        _ => None,
                    };
                    let wildcard_vector_aliases_date = match (
                        date_object,
                        script.global_object_for_snapshot().get_dynamic_property(
                            AvmString::new_utf8(context.gc_context, "wildcardVectorMarker"),
                        ),
                    ) {
                        (
                            Some(date_object),
                            Some(crate::avm2::Value::Object(crate::avm2::Object::VectorObject(
                                vector,
                            ))),
                        ) => matches!(
                            vector.storage().get_optional(0),
                            Some(crate::avm2::Value::Object(object))
                                if crate::avm2::Object::ptr_eq(object, date_object)
                        ),
                        _ => false,
                    };
                    marker_matches
                        && date_matches
                        && regexp_matches
                        && dictionary_matches
                        && bytearray_matches
                        && namespace_matches
                        && int_vector_matches
                        && wildcard_vector_matches
                        && wildcard_vector_aliases_date
                })
        });
        assert!(global_matches);

        restored
            .restore_runtime_archive(&legacy_archive, &swf_hash)
            .unwrap();
        let legacy_date_time = restored.mutate_with_update_context(|context| {
            context
                .avm2
                .translation_unit_by_id(context.gc_context, global_key.0)
                .and_then(|unit| unit.get_script(global_key.1 as usize))
                .and_then(|script| {
                    match script
                        .global_object_for_snapshot()
                        .get_dynamic_property(AvmString::new_utf8(context.gc_context, "dateMarker"))
                    {
                        Some(crate::avm2::Value::Object(crate::avm2::Object::DateObject(date))) => {
                            Some(date.date().time())
                        }
                        _ => None,
                    }
                })
        });
        assert_eq!(legacy_date_time, Some(123_456.0));
    }

    #[test]
    fn display_tree_restore_backup_preserves_child_identity_and_movie_clip_cursor() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/array_holes/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        while !player.preload(&mut ExecutionLimit::none()) {}

        let restored = player.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .expect("preloaded movie should have a root clip");
            let original_child =
                crate::display_object::MovieClip::new(root.movie(), context.gc_context);
            root.replace_at_depth(context, original_child.into(), 77);
            root.set_tag_stream_position(19);
            root.restore_playing_state(false);
            let original_frame = root.current_frame();
            let original_position = root.tag_stream_position();
            let original_playing = root.playing();

            *context.restore_display_tree_backup =
                Some(DisplayTreeRestoreBackup::capture(context.stage));
            let replacement =
                crate::display_object::MovieClip::new(root.movie(), context.gc_context);
            root.replace_at_depth(context, replacement.into(), 77);
            root.set_current_frame(original_frame.wrapping_add(1));
            root.set_tag_stream_position(original_position + 5);
            root.restore_playing_state(!original_playing);

            context
                .restore_display_tree_backup
                .take()
                .expect("display backup should stay GC-rooted during mutation")
                .restore(context);

            (
                root.child_by_depth(77)
                    .is_some_and(|child| DisplayObject::ptr_eq(child, original_child.into())),
                original_child
                    .parent()
                    .is_some_and(|parent| DisplayObject::ptr_eq(parent, root.into())),
                replacement.parent().is_none(),
                root.current_frame() == original_frame,
                root.tag_stream_position() == original_position,
                root.playing() == original_playing,
            )
        });

        assert_eq!(restored, (true, true, true, true, true, true));
    }

    #[test]
    fn avm2_function_archive_cold_restores_method_scope_receiver_and_prototype_cycle() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/function_unbound_this/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut source = player.lock().unwrap();
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);

        let function_handle = source.mutate_with_update_context(|context| {
            let unit_count = context
                .avm2
                .snapshot_translation_unit_registry(context.gc_context)
                .len();
            let mut method = None;
            for unit_id in 0..unit_count as u32 {
                let Some(unit) = context
                    .avm2
                    .translation_unit_by_id(context.gc_context, unit_id)
                else {
                    continue;
                };
                for method_index in 0..unit.abc().methods.len() as u32 {
                    if let Ok(Some(resolved)) = crate::avm2::Avm2::resolve_method_by_snapshot_id(
                        context,
                        unit_id,
                        method_index,
                        true,
                    ) {
                        method = Some(resolved);
                        break;
                    }
                }
                if method.is_some() {
                    break;
                }
            }
            let method = method.expect("fixture should load a closure method");
            let captured = crate::avm2::object::ScriptObject::new_object(context);
            captured.set_dynamic_property(
                AvmString::new_utf8(context.gc_context, "capturedValue"),
                crate::avm2::Value::Integer(29),
                context.gc_context,
            );
            let custom_proto = crate::avm2::object::ScriptObject::new_object(context);
            custom_proto.set_dynamic_property(
                AvmString::new_utf8(context.gc_context, "prototypeMarker"),
                crate::avm2::Value::Integer(73),
                context.gc_context,
            );
            captured.set_proto(context.gc_context, custom_proto);
            let scope = ScopeChain::new(context.avm2.playerglobals_domain()).chain(
                context.gc_context,
                &[Scope::new(crate::avm2::Value::Object(captured.into()))],
            );
            let function = crate::avm2::object::FunctionObject::from_method(
                context,
                method,
                scope,
                Some(crate::avm2::Value::Object(captured.into())),
                None,
            );
            let function_base_proto = crate::avm2::object::ScriptObject::new_object(context);
            function_base_proto.set_dynamic_property(
                AvmString::new_utf8(context.gc_context, "functionBasePrototypeMarker"),
                crate::avm2::Value::Integer(101),
                context.gc_context,
            );
            function
                .base()
                .set_proto(context.gc_context, function_base_proto);
            function.set_executable(
                crate::avm2::BoundMethod::from_method(
                    method,
                    scope,
                    Some(crate::avm2::Value::Object(captured.into())),
                    Some(context.avm2.classes().object),
                ),
                context.gc_context,
            );
            Avm2ObjectHandle::stash(context, function.into())
        });
        let swf_hash = "a".repeat(64);
        let archive = source
            .snapshot_avm2_object_archive(&function_handle, &swf_hash)
            .unwrap();
        let function_node = archive
            .nodes
            .iter()
            .find(|node| node.type_tag == "ruffle.avm2.function_object.v1")
            .expect("FunctionObject node should be archived");
        let method_key = (
            function_node.payload["method"]["unit_id"].as_u64().unwrap() as u32,
            function_node.payload["method"]["method_index"]
                .as_u64()
                .unwrap() as u32,
            function_node.payload["method"]["is_function"]
                .as_bool()
                .unwrap(),
        );
        assert!(!function_node.payload["bound_superclass"].is_null());
        let encoded = archive.to_json().unwrap();
        let decoded = PlayerStateArchive::from_json(&encoded).unwrap();

        let movie = crate::tag_utils::movie_from_path(movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut restored = player.lock().unwrap();
        restored.set_is_playing(true);
        restored.run_frame();
        restored.set_is_playing(false);
        let mut invalid_method_archive = decoded.clone();
        invalid_method_archive
            .nodes
            .iter_mut()
            .find(|node| node.type_tag == "ruffle.avm2.function_object.v1")
            .expect("FunctionObject node should be archived")
            .payload["method"]["method_index"] = serde_json::Value::from(u32::MAX);
        let before_invalid_method = restored.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|root| root.current_frame()),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
            )
        });
        assert!(matches!(
            restored.preflight_runtime_unit_dependencies(&invalid_method_archive),
            Err(PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        let after_invalid_method = restored.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|root| root.current_frame()),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
            )
        });
        assert_eq!(after_invalid_method, before_invalid_method);
        let restored_handle = restored
            .restore_avm2_object_archive(&decoded, &swf_hash)
            .unwrap();
        let function_matches = restored.mutate_with_update_context(|context| {
            let crate::avm2::Object::FunctionObject(function) = restored_handle.fetch(context)
            else {
                return false;
            };
            let executable = function.executable();
            let method = executable.as_method();
            let method_matches = context
                .avm2
                .translation_unit_id(context.gc_context, method.translation_unit())
                == Some(method_key.0)
                && method.abc_method_index() == method_key.1
                && method.is_function() == method_key.2;
            let superclass_matches = executable
                .bound_superclass()
                .is_some_and(|superclass| superclass == context.avm2.classes().object);
            let Some(scope) = executable.scope_chain().scope_entries() else {
                return false;
            };
            let crate::avm2::Value::Object(scope_object) = scope[0].values() else {
                return false;
            };
            let receiver_matches = matches!(
                executable.bound_receiver(),
                Some(crate::avm2::Value::Object(receiver))
                    if Avm2Object::ptr_eq(receiver, scope_object)
            );
            let value_matches = matches!(
                scope_object
                    .get_dynamic_property(
                        AvmString::new_utf8(context.gc_context, "capturedValue",)
                    ),
                Some(crate::avm2::Value::Integer(29))
            );
            let custom_prototype_matches = scope_object.proto().is_some_and(|prototype| {
                matches!(
                    prototype.get_dynamic_property(AvmString::new_utf8(
                        context.gc_context,
                        "prototypeMarker",
                    )),
                    Some(crate::avm2::Value::Integer(73))
                )
            });
            let function_base_prototype_matches =
                function.base().proto().is_some_and(|prototype| {
                    matches!(
                        prototype.get_dynamic_property(AvmString::new_utf8(
                            context.gc_context,
                            "functionBasePrototypeMarker",
                        )),
                        Some(crate::avm2::Value::Integer(101))
                    )
                });
            let prototype_matches = function.prototype().is_some_and(|prototype| {
                matches!(
                    prototype.get_dynamic_property(AvmString::new_utf8(
                        context.gc_context,
                        "constructor",
                    )),
                    Some(crate::avm2::Value::Object(constructor))
                        if Avm2Object::ptr_eq(constructor, Avm2Object::FunctionObject(function))
                )
            });
            method_matches
                && superclass_matches
                && receiver_matches
                && value_matches
                && custom_prototype_matches
                && function_base_prototype_matches
                && prototype_matches
        });
        assert!(function_matches);
    }

    #[test]
    fn avm2_domain_registry_assigns_stable_parent_aware_ids() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/array_holes/test.swf");
        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        player.set_is_playing(true);
        player.run_frame();
        player.set_is_playing(false);
        let source_domains = player.mutate_with_update_context(|context| {
            let first = crate::avm2::Domain::movie_domain(context, context.avm2.stage_domain());
            let _second = crate::avm2::Domain::movie_domain(context, first);
            context.avm2.snapshot_domain_registry(context.gc_context)
        });
        assert_eq!(source_domains.len(), 4);
        assert_eq!(source_domains[2].parent_id, Some(1));
        assert_eq!(source_domains[3].parent_id, Some(2));

        let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut restored_player = player.lock().unwrap();
        let restored_domains = restored_player.mutate_with_update_context(|context| {
            let _domain_roots =
                crate::avm2::Avm2::restore_domain_registry(context, &source_domains).unwrap();
            context.avm2.snapshot_domain_registry(context.gc_context)
        });
        assert_eq!(restored_domains, source_domains);
    }

    #[test]
    fn object_archive_restores_movie_clip_instance_properties() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/has_own_property/test.swf");
        let movie = crate::tag_utils::movie_from_path(movie_path, None).unwrap();
        let player = PlayerBuilder::new()
            .with_movie(movie)
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        let swf_hash = "c".repeat(64);
        let property_name = "checkpointInstanceValue";
        let header = player.snapshot_state_header().unwrap();

        let archive = player.enter_arena(|mc, root, _| {
            let clip = root
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .expect("test movie should have a root MovieClip");
            let object = clip.object1().expect("AVM1 root has an object wrapper");
            object.set_snapshot_property(
                mc,
                AvmString::new_utf8(mc, property_name),
                Value::Number(43.25),
                Attribute::empty(),
            );
            let mut graph = PlayerStateGraphBuilder::new(&swf_hash, header);
            let object_id = object.snapshot_node(mc, &mut graph).unwrap();
            graph.add_root(object_id);
            graph.finish().unwrap()
        });
        assert!(
            archive
                .nodes
                .iter()
                .any(|node| node.payload["native"] == "movie_clip")
        );
        let encoded = archive.to_json().unwrap();
        let decoded = PlayerStateArchive::from_json(&encoded).unwrap();

        player.enter_arena_mut(|mc, root, _| {
            let clip = root
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .unwrap();
            clip.object1().unwrap().set_snapshot_property(
                mc,
                AvmString::new_utf8(mc, property_name),
                Value::Number(-1.0),
                Attribute::empty(),
            );
        });
        let restored_handles = player
            .restore_avm1_object_archive(&decoded, &swf_hash)
            .expect("MovieClip own properties should restore");
        player.enter_arena_mut(|mc, root, _| {
            let clip = root
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .unwrap();
            let restored_object = restored_handles[0].fetch_from_root_set(&root.dynamic_root);
            restored_object.restore_display_object_prototype(mc, clip.object1().unwrap());
            restored_object.set_native(mc, crate::avm1::NativeObject::MovieClip(clip));
            clip.restore_object1(mc, restored_object);
        });

        let restored_matches = player.enter_arena(|mc, root, _| {
            let clip = root
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .unwrap();
            matches!(
                clip.object1()
                    .unwrap()
                    .get_snapshot_property(AvmString::new_utf8(mc, property_name)),
                Some(Value::Number(43.25))
            )
        });
        assert!(restored_matches);
    }

    #[test]
    fn full_runtime_archive_cold_restores_avm1_shared_object_registry() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/button_nested/test.swf");
        let swf_hash = "e".repeat(64);
        let key = "localhost/test.swf/checkpoint";
        let marker = "pendingSharedObjectValue";
        let make_player = || {
            let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
            PlayerBuilder::new()
                .with_movie(movie)
                .with_autoplay(false)
                .build()
        };

        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        source.mutate_with_update_context(|context| {
            let data = Object::new(&context.strings, None::<Value<'_>>);
            data.define_value(
                context.gc_context,
                AvmString::new_utf8(context.gc_context, "checkpoint"),
                Value::String(AvmString::new_utf8(context.gc_context, marker)),
                Attribute::empty(),
            );
            let shared_object = Object::new(&context.strings, None::<Value<'_>>);
            shared_object.set_native(
                context.gc_context,
                crate::avm1::NativeObject::SharedObject(Gc::new(
                    context.gc_context,
                    std::cell::RefCell::new(Default::default()),
                )),
            );
            if let crate::avm1::NativeObject::SharedObject(native) = shared_object.native() {
                native.borrow_mut().set_name(key.to_string());
            }
            shared_object.define_value(
                context.gc_context,
                AvmString::new_utf8(context.gc_context, "data"),
                Value::Object(data),
                Attribute::DONT_DELETE,
            );
            context
                .avm1_shared_objects
                .insert(key.to_string(), shared_object);
        });

        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        assert_eq!(archive.avm1_shared_objects.len(), 1);
        assert_eq!(archive.avm1_shared_objects[0].key, key);
        let shared_node = archive
            .nodes
            .iter()
            .find(|node| node.payload["native"] == "shared_object")
            .expect("archive should preserve the SharedObject native wrapper");
        assert_eq!(shared_node.payload["native_value"]["name"], key);
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        let mut invalid_shared_object = serde_json::to_value(&archive).unwrap();
        invalid_shared_object["avm1_shared_objects"][0]["node_id"] = serde_json::json!(u32::MAX);
        assert!(
            PlayerStateArchive::from_json(&serde_json::to_vec(&invalid_shared_object).unwrap())
                .is_err()
        );
        let mut mismatched_shared_object_key = serde_json::to_value(&archive).unwrap();
        mismatched_shared_object_key["avm1_shared_objects"][0]["key"] =
            serde_json::json!("localhost/test.swf/other");
        assert!(
            PlayerStateArchive::from_json(
                &serde_json::to_vec(&mismatched_shared_object_key).unwrap()
            )
            .is_err()
        );
        drop(source);

        let restored_player = make_player();
        let mut restored = restored_player.lock().unwrap();
        while !restored.preload(&mut ExecutionLimit::none()) {}
        restored.set_is_playing(true);
        restored.run_frame();
        restored.set_is_playing(false);
        restored
            .restore_runtime_archive(&archive, &swf_hash)
            .unwrap();
        let restored_matches = restored.mutate_with_update_context(|context| {
            let Some(object) = context.avm1_shared_objects.get(key).copied() else {
                return false;
            };
            if !matches!(object.native(), crate::avm1::NativeObject::SharedObject(_)) {
                return false;
            }
            let Some(Value::Object(data)) =
                object.get_snapshot_property(AvmString::new_utf8(context.gc_context, "data"))
            else {
                return false;
            };
            matches!(
                data.get_snapshot_property(AvmString::new_utf8(
                    context.gc_context,
                    "checkpoint",
                )),
                Some(Value::String(value)) if value.to_utf8_lossy() == marker
            )
        });
        assert!(restored_matches);
    }

    #[test]
    fn full_runtime_archive_cold_restores_avm2_shared_object_registry() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/button_nested/test.swf");
        let swf_hash = "f".repeat(64);
        let key = "localhost/test.swf/checkpoint-avm2";
        let marker = "pendingAvm2SharedObjectValue";
        let make_player = || {
            let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
            PlayerBuilder::new()
                .with_movie(movie)
                .with_autoplay(false)
                .build()
        };

        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        source.mutate_with_update_context(|context| {
            let domain = context.avm2.playerglobals_domain();
            let mut activation = Avm2Activation::from_domain(context, domain);
            activation.set_outer(ScopeChain::new(domain));
            let data = ScriptObject::new_object(activation.context);
            let shared_object =
                SharedObjectObject::from_data_and_name(&mut activation, data, key.to_string());
            let Avm2Object::ScriptObject(data_object) = data else {
                panic!("SharedObject data should be a ScriptObject");
            };
            let checkpoint_key = AvmString::new_utf8(activation.gc(), "checkpoint");
            let owner_key = AvmString::new_utf8(activation.gc(), "owner");
            let marker_value =
                crate::avm2::Value::String(AvmString::new_utf8(activation.gc(), marker));
            let owner_value = crate::avm2::Value::Object(shared_object.into());
            {
                let data_base = data_object.base();
                let mut values = data_base.values_mut(activation.gc());
                values.insert(
                    crate::avm2::dynamic_map::DynamicKey::String(checkpoint_key),
                    marker_value,
                );
                values.insert(
                    crate::avm2::dynamic_map::DynamicKey::String(owner_key),
                    owner_value,
                );
            }
            let wrapper_key = AvmString::new_utf8(activation.gc(), "wrapperMarker");
            ScriptObjectWrapper(shared_object.gc_base())
                .values_mut(activation.gc())
                .insert(
                    crate::avm2::dynamic_map::DynamicKey::String(wrapper_key),
                    crate::avm2::Value::Bool(true),
                );
            activation
                .context
                .avm2_shared_objects
                .insert(key.to_string(), shared_object);
        });

        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        assert_eq!(archive.avm2_shared_objects.len(), 1);
        assert_eq!(archive.avm2_shared_objects[0].key, key);
        let shared_node = archive
            .nodes
            .iter()
            .find(|node| node.type_tag == "ruffle.avm2.shared_object.v1")
            .expect("archive should preserve the AVM2 SharedObject wrapper");
        assert_eq!(shared_node.payload["name"], key);
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        let mut invalid_shared_object = serde_json::to_value(&archive).unwrap();
        invalid_shared_object["avm2_shared_objects"][0]["node_id"] = serde_json::json!(u32::MAX);
        assert!(
            PlayerStateArchive::from_json(&serde_json::to_vec(&invalid_shared_object).unwrap())
                .is_err()
        );
        let mut mismatched_shared_object_key = serde_json::to_value(&archive).unwrap();
        mismatched_shared_object_key["avm2_shared_objects"][0]["key"] =
            serde_json::json!("localhost/test.swf/other-avm2");
        assert!(
            PlayerStateArchive::from_json(
                &serde_json::to_vec(&mismatched_shared_object_key).unwrap()
            )
            .is_err()
        );
        drop(source);

        let restored_player = make_player();
        let mut restored = restored_player.lock().unwrap();
        while !restored.preload(&mut ExecutionLimit::none()) {}
        restored.set_is_playing(true);
        restored.run_frame();
        restored.set_is_playing(false);
        restored
            .restore_runtime_archive(&archive, &swf_hash)
            .unwrap();
        let restored_matches = restored.mutate_with_update_context(|context| {
            let Some(shared_object) = context.avm2_shared_objects.get(key).copied() else {
                return false;
            };
            if shared_object.name() != key {
                return false;
            }
            let Avm2Object::ScriptObject(data) = shared_object.data() else {
                return false;
            };
            let data_base = data.base();
            let values = data_base.values();
            let checkpoint = crate::avm2::dynamic_map::DynamicKey::String(AvmString::new_utf8(
                context.gc_context,
                "checkpoint",
            ));
            let owner = crate::avm2::dynamic_map::DynamicKey::String(AvmString::new_utf8(
                context.gc_context,
                "owner",
            ));
            let wrapper_marker = crate::avm2::dynamic_map::DynamicKey::String(AvmString::new_utf8(
                context.gc_context,
                "wrapperMarker",
            ));
            matches!(
                values.get(&checkpoint).map(|property| property.value),
                Some(crate::avm2::Value::String(value)) if value.to_utf8_lossy() == marker
            ) && matches!(
                values.get(&owner).map(|property| property.value),
                Some(crate::avm2::Value::Object(owner_object))
                    if Avm2Object::ptr_eq(owner_object, shared_object.into())
            ) && ScriptObjectWrapper(shared_object.gc_base())
                .values()
                .get(&wrapper_marker)
                .is_some_and(|property| matches!(property.value, crate::avm2::Value::Bool(true)))
        });
        assert!(restored_matches);
    }

    #[test]
    fn full_runtime_archive_rejects_active_stream_manager_state() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/button_nested/test.swf");
        let player = PlayerBuilder::new()
            .with_movie(crate::tag_utils::movie_from_path(&movie_path, None).unwrap())
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        player.mutate_with_update_context(|context| {
            let stream = crate::streams::NetStream::new_avm2(context.gc());
            crate::streams::StreamManager::activate(context, stream);
        });

        assert!(player.save_state_block_reason().is_some());
        assert!(player.snapshot_runtime_archive(&"f".repeat(64)).is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn full_runtime_archive_cold_restores_unprocessed_active_avm1_net_stream() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/button_nested/test.swf");
        let swf_hash = "f".repeat(64);
        let make_player = || {
            PlayerBuilder::new()
                .with_movie(crate::tag_utils::movie_from_path(&movie_path, None).unwrap())
                .with_autoplay(false)
                .build()
        };
        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        source.mutate_with_update_context(|context| {
            let root_clip = context.stage.root_clip().expect("root clip");
            let mut activation = crate::avm1::Activation::from_nothing(
                context,
                crate::avm1::ActivationIdentifier::root("cold NetStream archive test"),
                root_clip,
            );
            let object =
                crate::avm1::Object::new(activation.strings(), None::<crate::avm1::Value<'_>>);
            let net_stream = crate::streams::NetStream::new_avm1(activation.gc(), object);
            assert!(object.set_native(
                activation.gc(),
                crate::avm1::NativeObject::NetStream(net_stream),
            ));
            net_stream.set_buffer_time(2.5);
            let mut bytes = vec![0x46, 0x4c, 0x56, 1, 2, 3];
            net_stream.load_buffer(activation.context, &mut bytes);
            assert_eq!(net_stream.bytes_loaded(), 6);
        });

        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        assert_eq!(
            archive.version,
            crate::player_state::PLAYER_STATE_ARCHIVE_VERSION
        );
        assert_eq!(archive.active_net_stream_roots.len(), 1);
        assert_eq!(source.save_state_block_reason(), None);
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        drop(source);

        let mut unsupported_video_archive = archive.clone();
        let net_stream_node = unsupported_video_archive
            .nodes
            .iter_mut()
            .find(|node| node.payload["native"] == "net_stream")
            .expect("archive contains the AVM1 NetStream");
        let stream_state = &mut net_stream_node.payload["native_value"];
        stream_state["offset"] = serde_json::json!(6);
        stream_state["preload_offset"] = serde_json::json!(6);
        stream_state["flv_header"] = serde_json::json!({
            "version":1,
            "type_flags":flv_rs::TypeFlags::HAS_VIDEO.bits(),
            "data_offset":6,
        });
        stream_state["video_stream"] = serde_json::json!({
            "num_frames":1,
            "width":8,
            "height":8,
            "codec":VideoCodec::H263 as u8,
            "deblocking":swf::VideoDeblocking::UseVideoPacketValue as u8,
            "frame_id":0,
            "events":[],
        });
        let unsupported_video_archive =
            PlayerStateArchive::from_json(&unsupported_video_archive.to_json().unwrap()).unwrap();
        let unsupported_player = make_player();
        let mut unsupported = unsupported_player.lock().unwrap();
        while !unsupported.preload(&mut ExecutionLimit::none()) {}
        assert!(
            unsupported
                .restore_runtime_archive(&unsupported_video_archive, &swf_hash)
                .is_err()
        );
        drop(unsupported);

        let target_player = make_player();
        let mut target = target_player.lock().unwrap();
        while !target.preload(&mut ExecutionLimit::none()) {}
        target.set_is_playing(true);
        target.run_frame();
        target.set_is_playing(false);
        target.restore_runtime_archive(&archive, &swf_hash).unwrap();
        let restored_state = target.mutate_with_update_context(|context| {
            let roots = context.stream_manager.archive_roots()?;
            if roots.len() != 1 {
                return None;
            }
            let crate::streams::NetStreamArchiveRoot::Avm1(object) = roots[0] else {
                return None;
            };
            match object.native() {
                crate::avm1::NativeObject::NetStream(net_stream) => {
                    Some((net_stream.bytes_loaded(), net_stream.buffer_time()))
                }
                _ => None,
            }
        });
        assert_eq!(restored_state, Some((6, 2.5)));
        assert_eq!(target.save_state_block_reason(), None);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn full_runtime_archive_replays_consumed_net_stream_video_decoder_state() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/button_nested/test.swf");
        let swf_hash = "f".repeat(64);
        let decode_count = std::sync::Arc::new(AtomicUsize::new(0));
        let make_player = || {
            PlayerBuilder::new()
                .with_movie(crate::tag_utils::movie_from_path(&movie_path, None).unwrap())
                .with_autoplay(false)
                .with_video(CheckpointVideoBackend::new(decode_count.clone()))
                .build()
        };
        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.mutate_with_update_context(|context| {
            let root_clip = context.stage.root_clip().expect("root clip");
            let mut activation = crate::avm1::Activation::from_nothing(
                context,
                crate::avm1::ActivationIdentifier::root("NetStream video checkpoint test"),
                root_clip,
            );
            let object =
                crate::avm1::Object::new(activation.strings(), None::<crate::avm1::Value<'_>>);
            let net_stream = crate::streams::NetStream::new_avm1(activation.gc(), object);
            assert!(object.set_native(
                activation.gc(),
                crate::avm1::NativeObject::NetStream(net_stream),
            ));
            let mut flv = vec![
                b'F', b'L', b'V', 1, 4, 0, 0, 0, 9, 0, 0, 0, 0, 9, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0,
                0x12, 0xaa, 0, 0, 0, 13,
            ];
            net_stream.load_buffer(activation.context, &mut flv);
            net_stream.play(activation.context, None);
            for _ in 0..3 {
                net_stream.tick(activation.context, FloatDuration::from_millis(100.0));
            }
            assert!(net_stream.last_decoded_bitmap().is_some());
        });

        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        let video_state = archive
            .nodes
            .iter()
            .find(|node| node.payload["native"] == "net_stream")
            .map(|node| &node.payload["native_value"]["video_stream"])
            .expect("archive contains NetStream video decoder state");
        assert_eq!(video_state["events"].as_array().unwrap().len(), 1);
        assert_eq!(decode_count.load(Ordering::SeqCst), 1);
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        drop(source);

        let target_player = make_player();
        let mut target = target_player.lock().unwrap();
        while !target.preload(&mut ExecutionLimit::none()) {}
        target.restore_runtime_archive(&archive, &swf_hash).unwrap();
        target.mutate_with_update_context(|context| {
            let roots = context.stream_manager.archive_roots().unwrap();
            let crate::streams::NetStreamArchiveRoot::Avm1(object) = roots[0] else {
                panic!("archived stream is AVM1");
            };
            let crate::avm1::NativeObject::NetStream(net_stream) = object.native() else {
                panic!("archived native object is NetStream");
            };
            net_stream.tick(context, FloatDuration::ZERO);
        });
        assert_eq!(decode_count.load(Ordering::SeqCst), 2);
        let restored_bitmap = target.mutate_with_update_context(|context| {
            let roots = context.stream_manager.archive_roots()?;
            let crate::streams::NetStreamArchiveRoot::Avm1(object) = *roots.first()? else {
                return None;
            };
            let crate::avm1::NativeObject::NetStream(net_stream) = object.native() else {
                return None;
            };
            Some(net_stream.last_decoded_bitmap().is_some())
        });
        assert_eq!(restored_bitmap, Some(true));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn full_runtime_archive_replays_h264_video_history_with_no_output_frames() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/button_nested/test.swf");
        let swf_hash = "f".repeat(64);
        let decode_count = std::sync::Arc::new(AtomicUsize::new(0));
        let make_player = || {
            PlayerBuilder::new()
                .with_movie(crate::tag_utils::movie_from_path(&movie_path, None).unwrap())
                .with_autoplay(false)
                .with_video(CheckpointVideoBackend::new(decode_count.clone()))
                .build()
        };
        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.mutate_with_update_context(|context| {
            let root_clip = context.stage.root_clip().expect("root clip");
            let mut activation = crate::avm1::Activation::from_nothing(
                context,
                crate::avm1::ActivationIdentifier::root("H.264 no-output checkpoint test"),
                root_clip,
            );
            let object =
                crate::avm1::Object::new(activation.strings(), None::<crate::avm1::Value<'_>>);
            let net_stream = crate::streams::NetStream::new_avm1(activation.gc(), object);
            assert!(object.set_native(
                activation.gc(),
                crate::avm1::NativeObject::NetStream(net_stream),
            ));
            let mut flv = vec![b'F', b'L', b'V', 1, 4, 0, 0, 0, 9];
            let mut previous_tag_size = 0_u32;
            for payload in [
                vec![0x17, 0, 0, 0, 0, 1],
                vec![0x17, 1, 0, 0, 0, 0xA0],
                vec![0x27, 1, 0, 0, 0, 0x11],
            ] {
                flv.extend_from_slice(&previous_tag_size.to_be_bytes());
                flv.push(9);
                flv.extend_from_slice(&[0, 0, payload.len() as u8, 0, 0, 0, 0, 0, 0, 0]);
                flv.extend_from_slice(&payload);
                previous_tag_size = 11 + payload.len() as u32;
            }
            net_stream.load_buffer(activation.context, &mut flv);
            net_stream.play(activation.context, None);
            for _ in 0..3 {
                net_stream.tick(activation.context, FloatDuration::from_millis(100.0));
            }
            assert!(net_stream.last_decoded_bitmap().is_some());
        });

        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        let video_state = archive
            .nodes
            .iter()
            .find(|node| node.payload["native"] == "net_stream")
            .map(|node| &node.payload["native_value"]["video_stream"])
            .expect("archive contains NetStream video decoder state");
        assert_eq!(video_state["events"].as_array().unwrap().len(), 3);
        assert_eq!(decode_count.load(Ordering::SeqCst), 1);
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        drop(source);

        let target_player = make_player();
        let mut target = target_player.lock().unwrap();
        while !target.preload(&mut ExecutionLimit::none()) {}
        target.restore_runtime_archive(&archive, &swf_hash).unwrap();
        target.mutate_with_update_context(|context| {
            let roots = context.stream_manager.archive_roots().unwrap();
            let crate::streams::NetStreamArchiveRoot::Avm1(object) = roots[0] else {
                panic!("archived stream is AVM1");
            };
            let crate::avm1::NativeObject::NetStream(net_stream) = object.native() else {
                panic!("archived native object is NetStream");
            };
            net_stream.tick(context, FloatDuration::ZERO);
        });
        assert_eq!(decode_count.load(Ordering::SeqCst), 2);
        let restored_bitmap = target.mutate_with_update_context(|context| {
            let roots = context.stream_manager.archive_roots()?;
            let crate::streams::NetStreamArchiveRoot::Avm1(object) = *roots.first()? else {
                return None;
            };
            let crate::avm1::NativeObject::NetStream(net_stream) = object.native() else {
                return None;
            };
            Some(net_stream.last_decoded_bitmap().is_some())
        });
        assert_eq!(restored_bitmap, Some(true));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn full_runtime_archive_cold_restores_consumed_attached_avm2_net_stream_video_state() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/button_nested/test.swf");
        let swf_hash = "f".repeat(64);
        let decode_count = std::sync::Arc::new(AtomicUsize::new(0));
        let make_player = || {
            PlayerBuilder::new()
                .with_movie(crate::tag_utils::movie_from_path(&movie_path, None).unwrap())
                .with_autoplay(false)
                .with_video(CheckpointVideoBackend::new(decode_count.clone()))
                .build()
        };
        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        source.mutate_with_update_context(|context| {
            let mut activation = Avm2Activation::from_nothing(context);
            let package = activation
                .strings()
                .intern_static(ruffle_wstr::WStr::from_units(b"flash.net"));
            let class_name = activation
                .strings()
                .intern_static(ruffle_wstr::WStr::from_units(b"NetStream"));
            let namespace = crate::avm2::Namespace::package(
                package,
                crate::avm2::api_version::ApiVersion::VM_INTERNAL,
                activation.strings(),
            );
            let domain = activation.context.avm2.playerglobals_domain();
            let class = domain
                .get_defined_value(
                    &mut activation,
                    crate::avm2::QName::new(namespace, class_name),
                )
                .unwrap()
                .as_object()
                .and_then(crate::avm2::Object::as_class_object)
                .expect("playerglobal NetStream class");
            let object =
                crate::avm2::object::NetStreamObject::from_snapshot_shell(activation.gc(), class);
            let net_stream = object.netstream();
            net_stream.set_buffer_time(1.75);
            let mut bytes = vec![
                0x46, 0x4c, 0x56, 1, 5, 0, 0, 0, 9, // FLV header
                0, 0, 0, 0, // PreviousTagSize0
                9, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, // video tag header
                0x12, 0xaa, // keyframe, H.263, one byte of frame data
                0, 0, 0, 13, // PreviousTagSize
            ];
            net_stream.set_expected_length(bytes.len() + 1);
            net_stream.load_buffer(activation.context, &mut bytes);
            assert_eq!(net_stream.bytes_loaded(), 30);
            assert!(net_stream.sniff_stream_type(activation.context));
            crate::streams::StreamManager::activate(activation.context, net_stream);
            let root = activation.context.stage.root_clip().expect("root clip");
            let video =
                crate::display_object::Video::new(activation.gc(), root.movie(), 192, 108, None);
            let video_object = crate::avm2::object::StageObject::for_display_object(
                activation.gc(),
                video.into(),
                activation.context.avm2.classes().video,
            );
            video.restore_avm2_stage_object(video_object, activation.gc());
            video.attach_netstream(activation.context, net_stream);
            video.set_depth(1001);
            video.set_name(
                activation.gc(),
                AvmString::new_utf8(activation.gc(), "predecodeVideo"),
            );
            video.set_parent(activation.context, Some(root.into()));
            root.as_movie_clip()
                .expect("root is a MovieClip")
                .replace_at_depth(activation.context, video.into(), 1001);
            net_stream.resume(activation.context);
            net_stream.tick(activation.context, FloatDuration::from_millis(100.0));
            assert!(net_stream.last_decoded_bitmap().is_some());
        });

        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        assert_eq!(archive.active_net_stream_roots.len(), 1);
        assert_eq!(source.save_state_block_reason(), None);
        let saved_video_events = archive
            .nodes
            .iter()
            .find(|node| node.payload["kind"] == "net_stream")
            .map(|node| &node.payload["stream_state"]["video_stream"]["events"])
            .expect("archive stores the attached NetStream video decoder history");
        assert_eq!(saved_video_events.as_array().unwrap().len(), 1);
        assert!(archive.nodes.iter().any(|node| {
            node.type_tag == "ruffle.avm2.character_stage_object.v1"
                && node.payload["display_kind"] == "video"
                && node.payload["video_state"]["source_kind"] == "net_stream"
                && node.payload["video_state"]["swf_frame"].is_null()
        }));
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        drop(source);

        let target_player = make_player();
        let mut target = target_player.lock().unwrap();
        while !target.preload(&mut ExecutionLimit::none()) {}
        target.set_is_playing(true);
        target.run_frame();
        target.set_is_playing(false);
        target.restore_runtime_archive(&archive, &swf_hash).unwrap();
        assert_eq!(decode_count.load(Ordering::SeqCst), 1);
        target.mutate_with_update_context(|context| {
            let roots = context.stream_manager.archive_roots().unwrap();
            let crate::streams::NetStreamArchiveRoot::Avm2(object) = roots[0] else {
                panic!("archived stream is AVM2");
            };
            object.netstream().tick(context, FloatDuration::ZERO);
        });
        assert_eq!(decode_count.load(Ordering::SeqCst), 2);
        let restored_state = target.mutate_with_update_context(|context| {
            let root = context.stage.root_clip()?;
            root.as_movie_clip()?
                .iter_render_list()
                .find_map(|display| {
                    let video = display.as_video()?;
                    let state = video.snapshot_archive_state()?;
                    let crate::display_object::VideoArchiveSource::NetStream(stream) = state.source
                    else {
                        return None;
                    };
                    Some((
                        state.width,
                        state.height,
                        stream.bytes_loaded(),
                        stream.buffer_time(),
                        !stream.sniff_stream_type(context),
                        stream.last_decoded_bitmap().is_some(),
                    ))
                })
        });
        assert_eq!(restored_state, Some((192, 108, 30, 1.75, true, true)));
        assert_eq!(target.save_state_block_reason(), None);
        let restored_archive = target.snapshot_runtime_archive(&swf_hash).unwrap();
        assert_eq!(restored_archive.active_net_stream_roots.len(), 1);
    }

    #[cfg(all(feature = "serde", feature = "audio"))]
    #[test]
    fn full_runtime_archive_cold_restores_attached_avm2_net_stream_audio_cursor() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/button_nested/test.swf");
        let swf_hash = "a".repeat(64);
        let make_player = || {
            PlayerBuilder::new()
                .with_movie(crate::tag_utils::movie_from_path(&movie_path, None).unwrap())
                .with_audio(CheckpointAudioBackend::default())
                .with_autoplay(false)
                .build()
        };
        let make_flv = || {
            let mut bytes = vec![0x46, 0x4c, 0x56, 1, 1, 0, 0, 0, 9];
            bytes.extend_from_slice(&0_u32.to_le_bytes());
            let mut audio_payload = vec![0x0e]; // 44.1 kHz, 16-bit mono PCM
            for sample in 0..44_100_i32 {
                audio_payload.extend_from_slice(&(sample as i16).to_le_bytes());
            }
            let tag_size = audio_payload.len() as u32;
            bytes.push(8);
            bytes.extend_from_slice(&[
                (tag_size >> 16) as u8,
                (tag_size >> 8) as u8,
                tag_size as u8,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
            ]);
            bytes.extend_from_slice(&audio_payload);
            bytes.extend_from_slice(&(11_u32 + tag_size).to_le_bytes());
            bytes
        };

        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        source.mutate_with_update_context(|context| {
            assert!(context.audio.supports_substream_checkpoints());
            let mut activation = Avm2Activation::from_nothing(context);
            let package = activation
                .strings()
                .intern_static(ruffle_wstr::WStr::from_units(b"flash.net"));
            let class_name = activation
                .strings()
                .intern_static(ruffle_wstr::WStr::from_units(b"NetStream"));
            let namespace = crate::avm2::Namespace::package(
                package,
                crate::avm2::api_version::ApiVersion::VM_INTERNAL,
                activation.strings(),
            );
            let class = activation
                .context
                .avm2
                .playerglobals_domain()
                .get_defined_value(
                    &mut activation,
                    crate::avm2::QName::new(namespace, class_name),
                )
                .unwrap()
                .as_object()
                .and_then(crate::avm2::Object::as_class_object)
                .expect("playerglobal NetStream class");
            let object =
                crate::avm2::object::NetStreamObject::from_snapshot_shell(activation.gc(), class);
            let net_stream = object.netstream();
            let mut bytes = make_flv();
            net_stream.set_expected_length(bytes.len() + 1);
            net_stream.load_buffer(activation.context, &mut bytes);
            net_stream.resume(activation.context);
            net_stream.tick(activation.context, FloatDuration::from_millis(100.0));
            activation.context.audio.tick();
            net_stream.tick(activation.context, FloatDuration::ZERO);
            assert!(net_stream.cold_archive_state().is_some());

            let root = activation.context.stage.root_clip().expect("root clip");
            let video =
                crate::display_object::Video::new(activation.gc(), root.movie(), 192, 108, None);
            let video_object = crate::avm2::object::StageObject::for_display_object(
                activation.gc(),
                video.into(),
                activation.context.avm2.classes().video,
            );
            video.restore_avm2_stage_object(video_object, activation.gc());
            video.attach_netstream(activation.context, net_stream);
            video.set_depth(1002);
            video.set_name(
                activation.gc(),
                AvmString::new_utf8(activation.gc(), "audioVideo"),
            );
            video.set_parent(activation.context, Some(root.into()));
            root.as_movie_clip()
                .expect("root is a MovieClip")
                .replace_at_depth(activation.context, video.into(), 1002);
        });

        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        assert_eq!(
            archive.version,
            crate::player_state::PLAYER_STATE_ARCHIVE_VERSION
        );
        assert_eq!(archive.active_net_stream_roots.len(), 1);
        let saved_audio_position = archive
            .nodes
            .iter()
            .find(|node| node.payload["kind"] == "net_stream")
            .and_then(|node| {
                node.payload["stream_state"]["audio_stream"]["position_ms_bits"].as_u64()
            })
            .map(f64::from_bits)
            .expect("archive stores the active audio decoder cursor");
        assert!(saved_audio_position > 0.0);
        let mut malformed_audio_cursor = serde_json::to_value(&archive).unwrap();
        let net_stream_node = malformed_audio_cursor["nodes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|node| node["payload"]["kind"] == "net_stream")
            .unwrap();
        net_stream_node["payload"]["stream_state"]["audio_stream"]["chunks"][0][1] =
            serde_json::json!(u64::MAX);
        assert!(
            PlayerStateArchive::from_json(&serde_json::to_vec(&malformed_audio_cursor).unwrap())
                .is_err()
        );
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        drop(source);

        let unsupported_player = PlayerBuilder::new()
            .with_movie(crate::tag_utils::movie_from_path(&movie_path, None).unwrap())
            .with_autoplay(false)
            .build();
        let mut unsupported = unsupported_player.lock().unwrap();
        while !unsupported.preload(&mut ExecutionLimit::none()) {}
        assert!(
            unsupported
                .restore_runtime_archive(&archive, &swf_hash)
                .is_err()
        );
        assert_eq!(unsupported.save_state_block_reason(), None);

        let target_player = make_player();
        let mut target = target_player.lock().unwrap();
        while !target.preload(&mut ExecutionLimit::none()) {}
        target.set_is_playing(true);
        target.run_frame();
        target.set_is_playing(false);
        target.restore_runtime_archive(&archive, &swf_hash).unwrap();
        let restored_audio_position = target.mutate_with_update_context(|context| {
            let Some(root) = context.stage.root_clip() else {
                return Err("root");
            };
            let Some(video) = root.as_movie_clip().and_then(|root| {
                root.iter_render_list()
                    .find_map(|display| display.as_video())
            }) else {
                return Err("video");
            };
            let Some(state) = video.snapshot_archive_state() else {
                return Err("video stream state");
            };
            let crate::display_object::VideoArchiveSource::NetStream(stream) = state.source else {
                return Err("video stream state");
            };
            stream.tick(context, FloatDuration::ZERO);
            let Some(state) = stream.cold_archive_state() else {
                return Err("restored NetStream state");
            };
            let state = state.to_json_value();
            state["audio_stream"]["position_ms_bits"]
                .as_u64()
                .map(f64::from_bits)
                .ok_or("audio cursor")
        });
        let restored_audio_position =
            restored_audio_position.unwrap_or_else(|failure| panic!("restore failed at {failure}"));
        assert!(
            (restored_audio_position - saved_audio_position).abs() < 1.0,
            "saved={saved_audio_position}, restored={restored_audio_position}"
        );
        assert_eq!(target.save_state_block_reason(), None);
    }

    #[test]
    fn full_runtime_archive_keeps_server_net_connections_blocked() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/button_nested/test.swf");
        let player = PlayerBuilder::new()
            .with_movie(crate::tag_utils::movie_from_path(&movie_path, None).unwrap())
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        player.mutate_with_update_context(|context| {
            let root_clip = context.stage.root_clip().expect("root clip");
            let mut activation = crate::avm1::Activation::from_nothing(
                context,
                crate::avm1::ActivationIdentifier::root("blocked server NetConnection"),
                root_clip,
            );
            let object =
                crate::avm1::Object::new(activation.strings(), None::<crate::avm1::Value<'_>>);
            let net_connection =
                crate::avm1::globals::netconnection::NetConnection::new(activation.gc());
            assert!(object.set_native(
                activation.gc(),
                crate::avm1::NativeObject::NetConnection(net_connection),
            ));
            crate::net_connection::NetConnections::connect_to_flash_remoting(
                activation.context,
                object,
                "rtmp://game.example/live".to_owned(),
            );
        });

        assert!(player.save_state_block_reason().is_some());
        assert!(player.snapshot_runtime_archive(&"f".repeat(64)).is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn full_runtime_archive_blocks_requested_stage3d_contexts() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/button_nested/test.swf");
        let player = PlayerBuilder::new()
            .with_movie(crate::tag_utils::movie_from_path(&movie_path, None).unwrap())
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        player.mutate_with_update_context(|context| {
            let stage3d = context.stage.stage3ds()[0];
            stage3d.set_requesting_context3d(
                context.gc_context,
                ruffle_render::backend::Context3DProfile::Baseline,
            );
        });

        assert!(player.save_state_block_reason().is_some());
        assert!(player.snapshot_runtime_archive(&"f".repeat(64)).is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn full_runtime_archive_cold_restores_avm1_local_connection_listener() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/button_nested/test.swf");
        let swf_hash = "f".repeat(64);
        let make_player = || {
            PlayerBuilder::new()
                .with_movie(crate::tag_utils::movie_from_path(&movie_path, None).unwrap())
                .with_autoplay(false)
                .build()
        };
        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        source.mutate_with_update_context(|context| {
            let root_clip = context.stage.root_clip().expect("root clip");
            let mut activation = crate::avm1::Activation::from_nothing(
                context,
                crate::avm1::ActivationIdentifier::root("cold LocalConnection archive test"),
                root_clip,
            );
            let object =
                crate::avm1::Object::new(activation.strings(), None::<crate::avm1::Value<'_>>);
            let local_connection =
                crate::avm1::globals::local_connection::LocalConnection::new(activation.gc());
            assert!(object.set_native(
                activation.gc(),
                crate::avm1::NativeObject::LocalConnection(local_connection),
            ));
            let name = crate::string::AvmString::new_utf8(activation.gc(), "_cold-archive");
            assert!(local_connection.connect(&mut activation, name, object));
            activation.context.local_connections.send(
                "example.com",
                object,
                name,
                crate::string::AvmString::new_utf8(activation.gc(), "queuedMethod"),
                vec![
                    flash_lso::types::Value::String("queued argument".to_owned()),
                    flash_lso::types::Value::Object {
                        id: flash_lso::types::ObjectId::INVALID,
                        data: flash_lso::types::ObjectValue {
                            elements: vec![flash_lso::types::Element::new(
                                "property",
                                flash_lso::types::Value::Number(17.0),
                            )],
                            class_definition: None,
                        },
                    },
                ],
            );
            activation.context.local_connections.send(
                "example.com",
                object,
                crate::string::AvmString::new_utf8(activation.gc(), "_missing-listener"),
                crate::string::AvmString::new_utf8(activation.gc(), "queuedMethod"),
                Vec::new(),
            );
        });

        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        assert_eq!(archive.local_connection_roots.len(), 1);
        assert_eq!(archive.local_connection_messages.len(), 2);
        assert!(matches!(
            &archive.local_connection_messages[1].kind,
            crate::player_state::LocalConnectionMessageArchiveKind::Failure
        ));
        let crate::player_state::LocalConnectionMessageArchiveKind::Message { arguments, .. } =
            &archive.local_connection_messages[0].kind
        else {
            panic!("expected queued LocalConnection message");
        };
        assert_eq!(
            decode_local_connection_arguments(arguments).unwrap(),
            vec![
                flash_lso::types::Value::String("queued argument".to_owned()),
                flash_lso::types::Value::Object {
                    id: flash_lso::types::ObjectId::INVALID,
                    data: flash_lso::types::ObjectValue {
                        elements: vec![flash_lso::types::Element::new(
                            "property",
                            flash_lso::types::Value::Number(17.0),
                        )],
                        class_definition: None,
                    },
                },
            ]
        );
        assert_eq!(source.save_state_block_reason(), None);
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        drop(source);

        let target_player = make_player();
        let mut target = target_player.lock().unwrap();
        while !target.preload(&mut ExecutionLimit::none()) {}
        target.set_is_playing(true);
        target.run_frame();
        target.set_is_playing(false);
        target.restore_runtime_archive(&archive, &swf_hash).unwrap();
        let listener_restored = target.mutate_with_update_context(|context| {
            context
                .local_connections
                .has_listener(ruffle_wstr::WStr::from_units(b"_cold-archive"))
                && context.local_connections.has_queued_messages()
        });
        assert!(listener_restored);
        target.mutate_with_update_context(|context| {
            crate::local_connection::LocalConnections::update_connections(context)
        });
        assert!(!target.mutate_with_update_context(|context| {
            context.local_connections.has_queued_messages()
        }));
        assert_eq!(target.save_state_block_reason(), None);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn full_runtime_archive_cold_restores_avm2_local_connection_listener() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/button_nested/test.swf");
        let swf_hash = "e".repeat(64);
        let make_player = || {
            PlayerBuilder::new()
                .with_movie(crate::tag_utils::movie_from_path(&movie_path, None).unwrap())
                .with_autoplay(false)
                .build()
        };
        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        source.mutate_with_update_context(|context| {
            let domain = context.avm2.playerglobals_domain();
            let class = crate::avm2::player_state::resolve_fte_playerglobal_class(
                context,
                "LocalConnection",
            )
            .expect("LocalConnection class should resolve without initialization");
            let mut activation = crate::avm2::Activation::from_domain(context, domain);
            let local_connection = crate::avm2::object::LocalConnectionObject::from_snapshot_shell(
                activation.gc(),
                class,
            );
            let name = crate::string::AvmString::new_utf8(activation.gc(), "_as3-cold-archive");
            assert!(local_connection.connect(&mut activation, name));
            let domain_name = crate::local_connection::LocalConnections::get_domain(
                activation.context.root_swf.url(),
            );
            activation.context.local_connections.send(
                &domain_name,
                (domain, local_connection),
                name,
                crate::string::AvmString::new_utf8(activation.gc(), "dispatch"),
                vec![flash_lso::types::Value::Number(42.0)],
            );
        });

        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        assert_eq!(archive.avm2_local_connection_roots.len(), 1);
        assert_eq!(archive.local_connection_messages.len(), 1);
        assert!(
            archive.local_connection_messages[0]
                .source_domain_id
                .is_some()
        );
        assert_eq!(
            archive.local_connection_messages[0].source,
            archive.avm2_local_connection_roots[0].node_id
        );
        let mut invalid_archive = archive.clone();
        invalid_archive.local_connection_messages[0].source_domain_id = Some(u32::MAX);
        assert_eq!(
            invalid_archive.validate(),
            Err(crate::player_state::PlayerStateArchiveError::InvalidArchive)
        );
        assert_eq!(source.save_state_block_reason(), None);
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        drop(source);

        let target_player = make_player();
        let mut target = target_player.lock().unwrap();
        while !target.preload(&mut ExecutionLimit::none()) {}
        target.set_is_playing(true);
        target.run_frame();
        target.set_is_playing(false);
        target.restore_runtime_archive(&archive, &swf_hash).unwrap();
        let listener_restored = target.mutate_with_update_context(|context| {
            let listener_restored = context
                .local_connections
                .has_listener(ruffle_wstr::WStr::from_units(b"_as3-cold-archive"))
                && context
                    .local_connections
                    .avm2_registration_states()
                    .is_some_and(|listeners| listeners.len() == 1 && listeners[0].1.is_connected())
                && context.local_connections.has_queued_messages();
            let messages = context.local_connections.queued_message_states();
            let message_restored = matches!(
                messages.as_slice(),
                [crate::local_connection::QueuedMessageArchiveState::Message {
                    source: crate::local_connection::LocalConnectionKind::Avm2(_, source),
                    connection_name,
                    method_name,
                    arguments,
                }] if source.is_connected()
                    && connection_name.as_wstr() == b"_as3-cold-archive"
                    && method_name == b"dispatch"
                    && matches!(arguments.as_slice(), [flash_lso::types::Value::Number(value)] if *value == 42.0)
            );
            listener_restored && message_restored
        });
        assert!(listener_restored);
        assert_eq!(target.save_state_block_reason(), None);
    }

    #[test]
    fn failed_one_off_url_request_does_not_disable_state_saves() {
        let player = PlayerBuilder::new()
            .with_movie(crate::tag_utils::SwfMovieData::empty(10, None))
            .build();
        let mut player = player.lock().unwrap();
        while !player.preload(&mut ExecutionLimit::none()) {}

        let response = futures::executor::block_on(player.fetch(
            Request::get("https://save-state-probe.invalid/highscores".to_owned()),
            FetchReason::Other,
        ));

        assert!(response.is_err());
        assert_eq!(player.save_state_block_reason(), None);
        assert!(player.snapshot_runtime_archive(&"f".repeat(64)).is_ok());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn full_runtime_archive_restores_forced_player_version_with_subversion() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/button_nested/test.swf");
        let swf_hash = "9".repeat(64);
        let forced_version = PlayerVersion::new(10, 5, 0, 0);
        let alternate_version = PlayerVersion::new(9, 0, 0, 0);
        let make_player = |player_version| {
            PlayerBuilder::new()
                .with_movie(crate::tag_utils::movie_from_path(&movie_path, None).unwrap())
                .with_autoplay(false)
                .with_player_version(player_version)
                .build()
        };

        let source_player = make_player(Some(forced_version));
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        assert_eq!(archive.header.player_version, Some(forced_version.into()));
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        drop(source);

        let target_player = make_player(None);
        let mut target = target_player.lock().unwrap();
        while !target.preload(&mut ExecutionLimit::none()) {}
        assert_ne!(target.player_version, forced_version);
        target.restore_runtime_archive(&archive, &swf_hash).unwrap();
        assert_eq!(target.player_version, forced_version);
        let (context_version, avm1_version) = target.mutate_with_update_context(|context| {
            (context.player_version, context.avm1.player_version())
        });
        assert_eq!(context_version, forced_version);
        assert_eq!(avm1_version, forced_version);

        let mut legacy_json = serde_json::to_value(&archive).unwrap();
        legacy_json["version"] = serde_json::json!(64);
        legacy_json["header"]["version"] = serde_json::json!(3);
        legacy_json["header"]
            .as_object_mut()
            .unwrap()
            .remove("player_version");
        let legacy_archive =
            PlayerStateArchive::from_json(&serde_json::to_vec(&legacy_json).unwrap()).unwrap();
        let legacy_target_player = make_player(Some(alternate_version));
        let mut legacy_target = legacy_target_player.lock().unwrap();
        while !legacy_target.preload(&mut ExecutionLimit::none()) {}
        legacy_target
            .restore_runtime_archive(&legacy_archive, &swf_hash)
            .unwrap();
        assert_eq!(legacy_target.player_version, alternate_version);
    }

    #[test]
    fn full_runtime_archive_cold_restores_audio_manager_configuration() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/button_nested/test.swf");
        let swf_hash = "f".repeat(64);
        let make_player = || {
            PlayerBuilder::new()
                .with_movie(crate::tag_utils::movie_from_path(&movie_path, None).unwrap())
                .with_autoplay(false)
                .build()
        };
        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        source.mutate_with_update_context(|context| {
            context.audio_manager.set_global_sound_transform(
                crate::display_object::SoundTransform {
                    volume: 73,
                    left_to_left: 91,
                    left_to_right: -12,
                    right_to_left: 8,
                    right_to_right: 84,
                },
            );
            context.audio_manager.set_stream_buffer_time(23);
        });
        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        assert_eq!(
            archive.version,
            crate::player_state::PLAYER_STATE_ARCHIVE_VERSION
        );
        assert_eq!(
            archive.header.version,
            crate::player_state::PLAYER_STATE_HEADER_VERSION
        );
        assert_eq!(
            archive.format,
            crate::player_state::PLAYER_STATE_ARCHIVE_FORMAT
        );
        assert!(archive.audio_manager.is_some());
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        let mut schema45_without_active_sounds = serde_json::to_value(&archive).unwrap();
        schema45_without_active_sounds["version"] = serde_json::json!(45);
        schema45_without_active_sounds["audio_manager"]
            .as_object_mut()
            .unwrap()
            .remove("active_sounds");
        assert!(
            PlayerStateArchive::from_json(
                &serde_json::to_vec(&schema45_without_active_sounds).unwrap()
            )
            .is_ok()
        );
        drop(source);

        let restored_player = make_player();
        let mut restored = restored_player.lock().unwrap();
        while !restored.preload(&mut ExecutionLimit::none()) {}
        restored.set_is_playing(true);
        restored.run_frame();
        restored.set_is_playing(false);
        restored
            .restore_runtime_archive(&archive, &swf_hash)
            .unwrap();
        let restored_matches = restored.mutate_with_update_context(|context| {
            *context.audio_manager.global_sound_transform()
                == crate::display_object::SoundTransform {
                    volume: 73,
                    left_to_left: 91,
                    left_to_right: -12,
                    right_to_left: 8,
                    right_to_right: 84,
                }
                && context.audio_manager.stream_buffer_time() == 23
        });
        assert!(restored_matches);
    }

    #[test]
    fn full_runtime_archive_cold_restores_scale9_grid_and_script_transform_flag() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/button_nested/test.swf");
        let swf_hash = "e".repeat(64);
        let make_player = || {
            PlayerBuilder::new()
                .with_movie(crate::tag_utils::movie_from_path(&movie_path, None).unwrap())
                .with_autoplay(false)
                .build()
        };
        let grid = swf::Rectangle {
            x_min: swf::Twips::new(-31),
            y_min: swf::Twips::new(47),
            x_max: swf::Twips::new(911),
            y_max: swf::Twips::new(1207),
        };
        let object_sound_transform = crate::display_object::SoundTransform {
            volume: 64,
            left_to_left: 83,
            left_to_right: -6,
            right_to_left: 11,
            right_to_right: 92,
        };
        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        source.mutate_with_update_context(|context| {
            let root = context.stage.root_clip().unwrap();
            root.set_scaling_grid(grid);
            root.set_next_scroll_rect(grid);
            root.set_has_scroll_rect(true);
            root.base().set_sound_transform(object_sound_transform);
            root.set_transformed_by_script(true);
        });
        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        drop(source);

        let restored_player = make_player();
        let mut restored = restored_player.lock().unwrap();
        while !restored.preload(&mut ExecutionLimit::none()) {}
        restored.set_is_playing(true);
        restored.run_frame();
        restored.set_is_playing(false);
        restored
            .restore_runtime_archive(&archive, &swf_hash)
            .unwrap();
        let restored_matches = restored.mutate_with_update_context(|context| {
            let root = context.stage.root_clip().unwrap();
            root.scaling_grid() == grid
                && root.has_scroll_rect()
                && root.next_scroll_rect() == grid
                && root.base().sound_transform() == object_sound_transform
                && root.transformed_by_script()
        });
        assert!(restored_matches);
    }

    #[test]
    fn full_runtime_archive_cold_restores_detached_avm1_button_root() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/button_nested/test.swf");
        let swf_hash = "c".repeat(64);
        let make_player = || {
            let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
            PlayerBuilder::new()
                .with_movie(movie)
                .with_autoplay(false)
                .build()
        };

        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        let source_button_id = source.mutate_with_update_context(|context| {
            fn find_button(
                display: DisplayObject<'_>,
            ) -> Option<crate::display_object::Avm1Button<'_>> {
                if let Some(button) = display.as_avm1_button() {
                    return Some(button);
                }
                let container = display.as_container()?;
                container.iter_render_list().find_map(find_button)
            }

            let root = DisplayObject::Stage(context.stage);
            let button = find_button(root).expect("fixture should contain an AVM1 Button");
            let display_object = DisplayObject::from(button);
            let mut parent = display_object
                .parent()
                .expect("fixture Button should initially be parented")
                .as_container()
                .expect("fixture Button parent should be a container");
            let object = button
                .object1()
                .expect("AVM1 Button should have its wrapper object");
            parent.remove_child(context, display_object);
            button.set_state(context, crate::display_object::ButtonState::Down);
            object.set_snapshot_property(
                context.gc_context,
                AvmString::new_utf8(context.gc_context, "detachedCheckpointMarker"),
                Value::Number(73.5),
                Attribute::empty(),
            );
            context.avm1.push(Value::Object(object));
            button.id()
        });

        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        let button_node = archive
            .nodes
            .iter()
            .find(|node| {
                node.type_tag == "avm1.button.v1"
                    && !node.payload["detached_display_tree"].is_null()
            })
            .expect("archive should retain the detached Button's display tree");
        assert_eq!(button_node.payload["native"], "button");
        assert_eq!(
            button_node.payload["detached_display_tree"][0]["character_id"]
                .as_str()
                .and_then(|id| id.parse::<u16>().ok()),
            Some(source_button_id)
        );
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        drop(source);

        let restored_player = make_player();
        let mut restored = restored_player.lock().unwrap();
        while !restored.preload(&mut ExecutionLimit::none()) {}
        restored.set_is_playing(true);
        restored.run_frame();
        restored.set_is_playing(false);
        let mut invalid_json = serde_json::to_value(&archive).unwrap();
        invalid_json["avm1_runtime"]["detached_display_roots"][0]["display_tree"][0]["character_id"] =
            serde_json::json!(u16::MAX.to_string());
        let invalid_bytes = serde_json::to_vec(&invalid_json).unwrap();
        let invalid_archive = PlayerStateArchive::from_json(&invalid_bytes).unwrap();
        let runtime_before_invalid_restore = restored.mutate_with_update_context(|context| {
            (
                context.avm1.stack_len(),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .map(|clip| clip.current_frame()),
            )
        });
        let invalid_result = restored.restore_runtime_archive(&invalid_archive, &swf_hash);
        assert!(matches!(
            invalid_result,
            Err(crate::player_state::PlayerStateOperationError::Restore(
                PlayerStateRestoreError::UnsupportedRuntimeNode
            ))
        ));
        assert_eq!(
            restored.mutate_with_update_context(|context| {
                (
                    context.avm1.stack_len(),
                    context
                        .stage
                        .root_clip()
                        .and_then(DisplayObject::as_movie_clip)
                        .map(|clip| clip.current_frame()),
                )
            }),
            runtime_before_invalid_restore
        );
        restored
            .restore_runtime_archive(&archive, &swf_hash)
            .unwrap();
        let restored_button_matches = restored.mutate_with_update_context(|context| {
            let Value::Object(object) = context.avm1.pop() else {
                return false;
            };
            let crate::avm1::NativeObject::Button(button) = object.native() else {
                return false;
            };
            button.id() == source_button_id
                && button.state() == Some(crate::display_object::ButtonState::Down)
                && DisplayObject::from(button).parent().is_none()
                && matches!(
                    object.get_snapshot_property(AvmString::new_utf8(
                        context.gc_context,
                        "detachedCheckpointMarker",
                    )),
                    Some(Value::Number(73.5))
                )
        });
        assert!(restored_button_matches);
    }

    #[test]
    fn full_runtime_archive_cold_restores_detached_avm1_edit_text_root() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/textfield_text/test.swf");
        let swf_hash = "d".repeat(64);
        let input_mapping = std::collections::HashMap::from([(
            crate::events::GamepadButton::South,
            crate::events::KeyCode::A,
        )]);
        let make_player = |mapping| {
            let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
            PlayerBuilder::new()
                .with_movie(movie)
                .with_autoplay(false)
                .with_gamepad_button_mapping(mapping)
                .build()
        };

        let source_player = make_player(input_mapping.clone());
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        source
            .input
            .process_event(crate::events::PlayerEvent::KeyDown {
                key: crate::events::KeyDescriptor {
                    physical_key: crate::events::PhysicalKey::KeyA,
                    logical_key: crate::events::LogicalKey::Character('a'),
                    key_location: crate::events::KeyLocation::Standard,
                },
            });
        source
            .input
            .process_event(crate::events::PlayerEvent::MouseDown {
                x: 18.0,
                y: 27.0,
                button: crate::events::MouseButton::Left,
                index: None,
            });
        let source_character_id = source.mutate_with_update_context(|context| {
            fn find_edit_text(
                display: DisplayObject<'_>,
            ) -> Option<crate::display_object::EditText<'_>> {
                if let Some(edit_text) = display.as_edit_text() {
                    return Some(edit_text);
                }
                let container = display.as_container()?;
                container.iter_render_list().find_map(find_edit_text)
            }

            let root = DisplayObject::Stage(context.stage);
            let edit_text = find_edit_text(root).expect("fixture should contain an AVM1 EditText");
            let display_object = DisplayObject::from(edit_text);
            let mut parent = display_object
                .parent()
                .expect("fixture EditText should initially be parented")
                .as_container()
                .expect("fixture EditText parent should be a container");
            let object = edit_text
                .object1()
                .expect("AVM1 EditText should have its wrapper object");
            edit_text.set_new_text_format(crate::html::TextFormat {
                font: Some(crate::string::WString::from_utf8("Checkpoint Sans")),
                size: Some(18.0),
                bold: Some(false),
                ..crate::html::TextFormat::default()
            });
            parent.remove_child(context, display_object);
            let text_units = "detached field state".encode_utf16().collect::<Vec<_>>();
            edit_text.set_text(
                crate::string::WStr::from_units(text_units.as_slice()),
                context,
            );
            edit_text.set_word_wrap(true, context);
            edit_text.set_text_format(
                2,
                8,
                crate::html::TextFormat {
                    bold: Some(true),
                    italic: Some(true),
                    ..crate::html::TextFormat::empty()
                },
                context,
            );
            edit_text.set_selection(Some(crate::display_object::TextSelection::for_range(2, 8)));
            object.set_snapshot_property(
                context.gc_context,
                AvmString::new_utf8(context.gc_context, "detachedCheckpointMarker"),
                Value::Number(84.25),
                Attribute::empty(),
            );
            context.avm1.push(Value::Object(object));
            let root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .expect("fixture should expose a mouse-interactive root");
            let root_interactive: crate::display_object::InteractiveObject = root.into();
            context.mouse_data.hovered = Some(root_interactive);
            context.mouse_data.pressed = Some(root_interactive);
            context
                .mouse_data
                .custom_cursors
                .insert(AvmString::new_utf8(context.gc_context, "crosshair"));
            context.mouse_data.forced_cursor = Some(crate::backend::ui::MouseCursor::IBeam);
            *context.drag_object = Some(crate::player::DragObject {
                display_object: root.into(),
                last_mouse_position: swf::Point::from_pixels(18.0, 27.0),
                lock_center: false,
                constraint: swf::Rectangle {
                    x_min: swf::Twips::from_pixels(0.0),
                    y_min: swf::Twips::from_pixels(0.0),
                    x_max: swf::Twips::from_pixels(30.0),
                    y_max: swf::Twips::from_pixels(40.0),
                },
            });
            edit_text.id()
        });

        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        assert!(archive.input.is_some());
        assert!(archive.mouse_data.is_some());
        assert!(archive.drag_object.is_some());
        let edit_text_node = archive
            .nodes
            .iter()
            .find(|node| {
                node.type_tag == "avm1.edit_text.v1"
                    && !node.payload["detached_display_tree"].is_null()
            })
            .expect("archive should retain the detached EditText display tree");
        assert_eq!(edit_text_node.payload["native"], "edit_text");
        assert_eq!(
            edit_text_node.payload["detached_display_tree"][0]["character_id"]
                .as_str()
                .and_then(|id| id.parse::<u16>().ok()),
            Some(source_character_id)
        );
        let mut malformed_archive = archive.clone();
        let malformed_edit_text = malformed_archive
            .nodes
            .iter_mut()
            .find(|node| {
                node.type_tag == "avm1.edit_text.v1"
                    && !node.payload["detached_display_tree"].is_null()
            })
            .expect("archive should contain the EditText wrapper");
        malformed_edit_text.payload["detached_display_tree"][0]["edit_text"]["text_format_spans"]
            [0]["end"] = serde_json::json!(u64::MAX);
        assert!(malformed_archive.validate().is_err());
        let mut missing_drag_root_json = serde_json::to_value(&archive).unwrap();
        missing_drag_root_json["drag_object"]["target_node_id"] = serde_json::json!(u32::MAX);
        assert!(
            PlayerStateArchive::from_json(&serde_json::to_vec(&missing_drag_root_json).unwrap())
                .is_err()
        );
        let mut malformed_mouse_data = serde_json::to_value(&archive).unwrap();
        malformed_mouse_data["mouse_data"]["hovered"]["anchor"] =
            serde_json::json!("detached_root");
        assert!(
            PlayerStateArchive::from_json(&serde_json::to_vec(&malformed_mouse_data).unwrap())
                .is_err()
        );
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        drop(source);

        let incompatible_player = make_player(std::collections::HashMap::new());
        let mut incompatible = incompatible_player.lock().unwrap();
        assert!(
            incompatible
                .restore_runtime_archive(&archive, &swf_hash)
                .is_err()
        );
        assert!(!incompatible.input.is_key_down(crate::events::KeyCode::A));
        drop(incompatible);

        let restored_player = make_player(input_mapping);
        let mut restored = restored_player.lock().unwrap();
        while !restored.preload(&mut ExecutionLimit::none()) {}
        restored.set_is_playing(true);
        restored.run_frame();
        restored.set_is_playing(false);
        let mut missing_mouse_target_json = serde_json::to_value(&archive).unwrap();
        missing_mouse_target_json["mouse_data"]["hovered"]["segments"][0]["depth"] =
            serde_json::json!(i32::MAX);
        let missing_mouse_target =
            PlayerStateArchive::from_json(&serde_json::to_vec(&missing_mouse_target_json).unwrap())
                .unwrap();
        assert!(
            restored
                .restore_runtime_archive(&missing_mouse_target, &swf_hash)
                .is_err()
        );
        assert!(!restored.input.is_key_down(crate::events::KeyCode::A));
        let mut missing_drag_target_json = serde_json::to_value(&archive).unwrap();
        missing_drag_target_json["drag_object"]["target"]["segments"][0]["depth"] =
            serde_json::json!(i32::MAX);
        let missing_drag_target =
            PlayerStateArchive::from_json(&serde_json::to_vec(&missing_drag_target_json).unwrap())
                .unwrap();
        let invalid_drag_player = make_player(std::collections::HashMap::new());
        let mut invalid_drag = invalid_drag_player.lock().unwrap();
        while !invalid_drag.preload(&mut ExecutionLimit::none()) {}
        invalid_drag.set_is_playing(true);
        invalid_drag.run_frame();
        invalid_drag.set_is_playing(false);
        assert!(
            invalid_drag
                .restore_runtime_archive(&missing_drag_target, &swf_hash)
                .is_err()
        );
        assert!(!invalid_drag.input.is_key_down(crate::events::KeyCode::A));
        drop(invalid_drag);
        restored
            .restore_runtime_archive(&archive, &swf_hash)
            .unwrap();
        assert!(restored.input.is_key_down(crate::events::KeyCode::A));
        assert!(restored.input.is_key_toggled(crate::events::KeyCode::A));
        assert!(
            restored
                .input
                .is_mouse_down(crate::events::MouseButton::Left)
        );
        assert_eq!(restored.input.last_key_char(), Some('a'));
        let restored_mouse_matches = restored.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .expect("restored Player should expose its root MovieClip");
            let root_interactive: crate::display_object::InteractiveObject = root.into();
            crate::display_object::InteractiveObject::option_ptr_eq(
                context.mouse_data.hovered,
                Some(root_interactive),
            ) && crate::display_object::InteractiveObject::option_ptr_eq(
                context.mouse_data.pressed,
                Some(root_interactive),
            ) && context
                .mouse_data
                .custom_cursors
                .iter()
                .any(|cursor| cursor.as_wstr().to_string() == "crosshair")
                && context.mouse_data.forced_cursor == Some(crate::backend::ui::MouseCursor::IBeam)
        });
        assert!(restored_mouse_matches);
        restored.handle_event(crate::events::PlayerEvent::MouseMove { x: 25.0, y: 40.0 });
        let drag_resumed = restored.mutate_with_update_context(|context| {
            let root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .expect("restored Player should expose its root MovieClip");
            context.drag_object.as_ref().is_some_and(|drag| {
                DisplayObject::ptr_eq(drag.display_object, root.into())
                    && root.x().to_pixels() == 7.0
                    && root.y().to_pixels() == 13.0
                    && drag.constraint.x_max.get() == 600
                    && drag.constraint.y_max.get() == 800
            })
        });
        assert!(drag_resumed);
        restored.handle_event(crate::events::PlayerEvent::MouseUp {
            x: 18.0,
            y: 27.0,
            button: crate::events::MouseButton::Left,
        });
        assert!(
            !restored
                .input
                .is_mouse_down(crate::events::MouseButton::Left)
        );
        let restored_edit_text_matches = restored.mutate_with_update_context(|context| {
            let Value::Object(object) = context.avm1.pop() else {
                return false;
            };
            let crate::avm1::NativeObject::EditText(edit_text) = object.native() else {
                return false;
            };
            let default_format = edit_text.new_text_format();
            let first_range = edit_text.text_format(0, 2);
            let formatted_range = edit_text.text_format(2, 8);
            edit_text.id() == source_character_id
                && edit_text.text().to_string() == "detached field state"
                && edit_text.is_word_wrap()
                && default_format.size == Some(18.0)
                && default_format
                    .font
                    .as_ref()
                    .is_some_and(|font| font.as_wstr().to_string() == "Checkpoint Sans")
                && first_range.bold == Some(false)
                && formatted_range.bold == Some(true)
                && formatted_range.italic == Some(true)
                && edit_text
                    .selection()
                    .is_some_and(|selection| selection.from() == 2 && selection.to() == 8)
                && DisplayObject::from(edit_text).parent().is_none()
                && matches!(
                    object.get_snapshot_property(AvmString::new_utf8(
                        context.gc_context,
                        "detachedCheckpointMarker",
                    )),
                    Some(Value::Number(84.25))
                )
        });
        assert!(restored_edit_text_matches);
    }

    #[test]
    fn full_runtime_archive_cold_restores_detached_avm1_drag_target() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/textfield_text/test.swf");
        let swf_hash = "a".repeat(64);
        let make_player = || {
            let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
            PlayerBuilder::new()
                .with_movie(movie)
                .with_autoplay(false)
                .build()
        };

        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        source.mutate_with_update_context(|context| {
            fn find_edit_text(
                display: DisplayObject<'_>,
            ) -> Option<crate::display_object::EditText<'_>> {
                if let Some(edit_text) = display.as_edit_text() {
                    return Some(edit_text);
                }
                display
                    .as_container()?
                    .iter_render_list()
                    .find_map(find_edit_text)
            }

            let display = find_edit_text(DisplayObject::Stage(context.stage))
                .map(DisplayObject::from)
                .expect("fixture should contain an AVM1 EditText");
            let mut parent = display
                .parent()
                .and_then(DisplayObject::as_container)
                .expect("fixture EditText should initially be parented");
            let object = display
                .object1()
                .expect("AVM1 EditText should have its wrapper object");
            parent.remove_child(context, display);
            let interactive = display
                .as_interactive()
                .expect("detached EditText should remain mouse-interactive");
            context.mouse_data.hovered = Some(interactive);
            context.mouse_data.pressed = Some(interactive);
            context.avm1.push(Value::Object(object));
            *context.drag_object = Some(crate::player::DragObject {
                display_object: display,
                last_mouse_position: swf::Point::from_pixels(18.0, 27.0),
                lock_center: false,
                constraint: swf::Rectangle {
                    x_min: swf::Twips::from_pixels(0.0),
                    y_min: swf::Twips::from_pixels(0.0),
                    x_max: swf::Twips::from_pixels(30.0),
                    y_max: swf::Twips::from_pixels(40.0),
                },
            });
        });

        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        let archive_json = serde_json::to_value(&archive).unwrap();
        assert_eq!(
            archive_json["drag_object"]["target"]["anchor"],
            "detached_root"
        );
        assert!(
            archive_json["drag_object"]["target_node_id"]
                .as_u64()
                .is_some()
        );
        let mut missing_drag_root_json = archive_json.clone();
        missing_drag_root_json["drag_object"]["target_node_id"] = serde_json::json!(u32::MAX);
        assert!(
            PlayerStateArchive::from_json(&serde_json::to_vec(&missing_drag_root_json).unwrap())
                .is_err()
        );
        let mut mismatched_drag_path_json = archive_json.clone();
        mismatched_drag_path_json["drag_object"]["target"]["segments"][0]["depth"] =
            serde_json::json!(i32::MAX);
        assert!(
            PlayerStateArchive::from_json(&serde_json::to_vec(&mismatched_drag_path_json).unwrap())
                .is_err()
        );
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        drop(source);

        let restored_player = make_player();
        let mut restored = restored_player.lock().unwrap();
        while !restored.preload(&mut ExecutionLimit::none()) {}
        restored.set_is_playing(true);
        restored.run_frame();
        restored.set_is_playing(false);
        restored
            .restore_runtime_archive(&archive, &swf_hash)
            .unwrap();
        let drag_matches = restored.mutate_with_update_context(|context| {
            context.drag_object.as_ref().is_some_and(|drag| {
                drag.display_object.as_edit_text().is_some()
                    && drag.display_object.parent().is_none()
                    && crate::display_object::InteractiveObject::option_ptr_eq(
                        context.mouse_data.hovered,
                        drag.display_object.as_interactive(),
                    )
                    && crate::display_object::InteractiveObject::option_ptr_eq(
                        context.mouse_data.pressed,
                        drag.display_object.as_interactive(),
                    )
                    && drag.last_mouse_position.x.get() == 360
                    && drag.last_mouse_position.y.get() == 540
                    && drag.constraint.x_max.get() == 600
                    && drag.constraint.y_max.get() == 800
            })
        });
        assert!(drag_matches);
    }

    #[test]
    fn full_runtime_archive_cold_restores_detached_avm2_drag_target() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/statictext_text/test.swf");
        let swf_hash = "b".repeat(64);
        let make_player = || {
            let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
            PlayerBuilder::new()
                .with_movie(movie)
                .with_autoplay(false)
                .build()
        };

        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        source.mutate_with_update_context(|context| {
            let movie = context
                .stage
                .root_clip()
                .expect("AVM2 fixture should have a root MovieClip")
                .movie();
            let target =
                crate::display_object::Video::new(context.gc_context, movie, 192, 108, None);
            let stage_object = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                target.into(),
                context.avm2.classes().video,
            );
            target.restore_avm2_stage_object(stage_object, context.gc_context);
            target.set_name(
                context.gc_context,
                AvmString::new_utf8(context.gc_context, "detachedAvm2DragTarget"),
            );
            target.set_depth(4700);
            target.set_x(swf::Twips::from_pixels(14.0));
            target.set_y(swf::Twips::from_pixels(25.0));
            target.set_visible(context, false);
            *context.drag_object = Some(crate::player::DragObject {
                display_object: target.into(),
                last_mouse_position: swf::Point::from_pixels(12.0, 19.0),
                lock_center: true,
                constraint: swf::Rectangle {
                    x_min: swf::Twips::from_pixels(2.0),
                    y_min: swf::Twips::from_pixels(3.0),
                    x_max: swf::Twips::from_pixels(42.0),
                    y_max: swf::Twips::from_pixels(53.0),
                },
            });
        });

        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        let archive_json = serde_json::to_value(&archive).unwrap();
        assert_eq!(
            archive_json["drag_object"]["target"]["anchor"],
            "detached_root"
        );
        let target_node_id = archive_json["drag_object"]["target_node_id"]
            .as_u64()
            .expect("detached target should have a graph root ID");
        assert!(archive.nodes.iter().any(|node| {
            node.id.get() as u64 == target_node_id
                && node.type_tag == "ruffle.avm2.character_stage_object.v1"
        }));
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        drop(source);

        let restored_player = make_player();
        let mut restored = restored_player.lock().unwrap();
        while !restored.preload(&mut ExecutionLimit::none()) {}
        restored.set_is_playing(true);
        restored.run_frame();
        restored.set_is_playing(false);
        restored
            .restore_runtime_archive(&archive, &swf_hash)
            .unwrap();
        let drag_matches = restored.mutate_with_update_context(|context| {
            context.drag_object.as_ref().is_some_and(|drag| {
                drag.display_object.as_video().is_some()
                    && drag.display_object.parent().is_none()
                    && drag.display_object.x().to_pixels() == 14.0
                    && drag.display_object.y().to_pixels() == 25.0
                    && !drag.display_object.visible()
                    && drag
                        .display_object
                        .name()
                        .is_some_and(|name| name.as_wstr().to_string() == "detachedAvm2DragTarget")
                    && drag.last_mouse_position.x.get() == 240
                    && drag.last_mouse_position.y.get() == 380
                    && drag.lock_center
                    && drag.constraint.x_min.get() == 40
                    && drag.constraint.y_min.get() == 60
                    && drag.constraint.x_max.get() == 840
                    && drag.constraint.y_max.get() == 1060
            })
        });
        assert!(drag_matches);
    }

    #[test]
    fn full_runtime_archive_cold_restores_detached_avm2_mouse_targets() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm2/statictext_text/test.swf");
        let swf_hash = "c".repeat(64);
        let make_player = || {
            let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
            PlayerBuilder::new()
                .with_movie(movie)
                .with_autoplay(false)
                .build()
        };

        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        source.mutate_with_update_context(|context| {
            let movie = context
                .stage
                .root_clip()
                .expect("AVM2 fixture should have a root MovieClip")
                .movie();
            let root = crate::display_object::MovieClip::new(movie, context.gc_context);
            let root_stage_object = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                root.into(),
                context.avm2.classes().movieclip,
            );
            root.set_object2(context, root_stage_object);
            root.set_name(
                context.gc_context,
                AvmString::new_utf8(context.gc_context, "detachedAvm2MouseRoot"),
            );
            root.set_depth(4700);
            let target = crate::display_object::MovieClip::new(movie, context.gc_context);
            let target_stage_object = crate::avm2::object::StageObject::for_display_object(
                context.gc_context,
                target.into(),
                context.avm2.classes().movieclip,
            );
            target.set_object2(context, target_stage_object);
            target.set_name(
                context.gc_context,
                AvmString::new_utf8(context.gc_context, "detachedAvm2MouseTarget"),
            );
            target.set_depth(3);
            target.set_x(swf::Twips::from_pixels(16.0));
            target.set_y(swf::Twips::from_pixels(26.0));
            target.set_visible(context, false);
            target.set_parent(context, Some(root.into()));
            root.replace_at_depth(context, target.into(), 3);
            let interactive = crate::display_object::DisplayObject::from(target)
                .as_interactive()
                .expect("MovieClip should be mouse-interactive");
            context.mouse_data.hovered = Some(interactive);
            context.mouse_data.pressed = Some(interactive);
            context.mouse_data.right_pressed = Some(interactive);
            context.mouse_data.middle_pressed = Some(interactive);
            let mut menu = crate::context_menu::ContextMenuState::new();
            menu.push(
                crate::context_menu::ContextMenuItem {
                    enabled: true,
                    separator_before: false,
                    checked: false,
                    caption: "detached target".to_owned(),
                },
                crate::context_menu::ContextMenuCallback::Avm2 {
                    item: crate::avm2::Object::StageObject(
                        target
                            .object2()
                            .expect("detached MovieClip should have an AVM2 object"),
                    ),
                },
            );
            *context.current_context_menu = Some(menu);
        });

        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        let archive_json = serde_json::to_value(&archive).unwrap();
        let menu_callback = &archive_json["current_context_menu"]["callbacks"][0];
        let menu_item_node = menu_callback["Avm2"]["item_node"]
            .as_u64()
            .expect("custom menu item should be graph-rooted");
        let mut mismatched_menu_callback = archive_json.clone();
        mismatched_menu_callback["current_context_menu"]["callbacks"][0] = serde_json::json!({"Avm1": {
            "item_node": menu_item_node,
            "callback_node": menu_item_node,
        }});
        assert!(
            PlayerStateArchive::from_json(&serde_json::to_vec(&mismatched_menu_callback).unwrap())
                .is_err()
        );
        let malformed_menu_archive: PlayerStateArchive =
            serde_json::from_value(mismatched_menu_callback).unwrap();
        assert_eq!(
            archive_json["mouse_data"]["hovered"]["anchor"],
            "detached_root"
        );
        let target_node_id = archive_json["mouse_data"]["hovered_node_id"]
            .as_u64()
            .expect("detached mouse target should have a graph root ID");
        assert!(archive.nodes.iter().any(|node| {
            node.id.get() as u64 == target_node_id
                && node.type_tag == "ruffle.avm2.movie_clip_stage_object.v1"
        }));
        for button in ["pressed", "right_pressed", "middle_pressed"] {
            assert_eq!(
                archive_json["mouse_data"][format!("{button}_node_id")],
                serde_json::json!(target_node_id)
            );
        }
        let mut missing_mouse_child = archive_json.clone();
        missing_mouse_child["mouse_data"]["hovered"]["segments"][1]["depth"] =
            serde_json::json!(i32::MAX);
        assert!(
            PlayerStateArchive::from_json(&serde_json::to_vec(&missing_mouse_child).unwrap())
                .is_err()
        );
        let mut missing_mouse_root = archive_json.clone();
        missing_mouse_root["mouse_data"]["hovered_node_id"] = serde_json::json!(u32::MAX);
        assert!(
            PlayerStateArchive::from_json(&serde_json::to_vec(&missing_mouse_root).unwrap())
                .is_err()
        );
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        drop(source);

        let malformed_player = make_player();
        let mut malformed_target = malformed_player.lock().unwrap();
        while !malformed_target.preload(&mut ExecutionLimit::none()) {}
        let before_malformed_menu_restore =
            malformed_target.mutate_with_update_context(|context| {
                (
                    context.avm2.snapshot_domain_registry(context.gc_context),
                    context
                        .avm2
                        .snapshot_translation_unit_registry(context.gc_context),
                    context.load_manager.loader_handles(),
                    context.post_frame_callbacks.len(),
                    context.current_context_menu.is_some(),
                    context
                        .stage
                        .root_clip()
                        .and_then(DisplayObject::as_movie_clip)
                        .unwrap()
                        .current_frame(),
                )
            });
        assert!(
            malformed_target
                .restore_runtime_archive(&malformed_menu_archive, &swf_hash)
                .is_err()
        );
        let after_malformed_menu_restore = malformed_target.mutate_with_update_context(|context| {
            (
                context.avm2.snapshot_domain_registry(context.gc_context),
                context
                    .avm2
                    .snapshot_translation_unit_registry(context.gc_context),
                context.load_manager.loader_handles(),
                context.post_frame_callbacks.len(),
                context.current_context_menu.is_some(),
                context
                    .stage
                    .root_clip()
                    .and_then(DisplayObject::as_movie_clip)
                    .unwrap()
                    .current_frame(),
            )
        });
        assert_eq!(after_malformed_menu_restore, before_malformed_menu_restore);
        drop(malformed_target);

        let restored_player = make_player();
        let mut restored = restored_player.lock().unwrap();
        while !restored.preload(&mut ExecutionLimit::none()) {}
        restored.set_is_playing(true);
        restored.run_frame();
        restored.set_is_playing(false);
        restored
            .restore_runtime_archive(&archive, &swf_hash)
            .unwrap();
        let mouse_matches = restored.mutate_with_update_context(|context| {
            let Some(hovered) = context.mouse_data.hovered else {
                return false;
            };
            let display = hovered.as_displayobject();
            display.as_movie_clip().is_some()
                && display.parent().is_some_and(|parent| {
                    parent
                        .name()
                        .is_some_and(|name| name.as_wstr().to_string() == "detachedAvm2MouseRoot")
                })
                && display.x().to_pixels() == 16.0
                && display.y().to_pixels() == 26.0
                && !display.visible()
                && display
                    .name()
                    .is_some_and(|name| name.as_wstr().to_string() == "detachedAvm2MouseTarget")
                && [
                    context.mouse_data.pressed,
                    context.mouse_data.right_pressed,
                    context.mouse_data.middle_pressed,
                ]
                .into_iter()
                .all(|target| {
                    crate::display_object::InteractiveObject::option_ptr_eq(target, Some(hovered))
                })
        });
        assert!(mouse_matches);
    }

    #[test]
    fn full_runtime_archive_cold_restores_detached_runtime_edit_text_root() {
        let movie_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/tests/swfs/avm1/textfield_text/test.swf");
        let swf_hash = "e".repeat(64);
        let make_player = || {
            let movie = crate::tag_utils::movie_from_path(&movie_path, None).unwrap();
            PlayerBuilder::new()
                .with_movie(movie)
                .with_autoplay(false)
                .build()
        };

        let source_player = make_player();
        let mut source = source_player.lock().unwrap();
        while !source.preload(&mut ExecutionLimit::none()) {}
        source.set_is_playing(true);
        source.run_frame();
        source.set_is_playing(false);
        source.mutate_with_update_context(|context| {
            let mut root = context
                .stage
                .root_clip()
                .and_then(DisplayObject::as_movie_clip)
                .expect("fixture should expose a root MovieClip");
            let display_object: DisplayObject<'_> = crate::display_object::EditText::new(
                context,
                root.movie(),
                14.0,
                19.0,
                125.0,
                28.0,
            )
            .into();
            root.replace_at_depth(context, display_object, 4700);
            display_object.post_instantiation(
                context,
                None,
                crate::vminterface::Instantiator::Avm1,
                false,
            );
            let edit_text = display_object.as_edit_text().unwrap();
            let object = display_object
                .object1()
                .expect("created TextField should have an AVM1 wrapper");
            let text_units = "runtime edit state".encode_utf16().collect::<Vec<_>>();
            edit_text.set_text(
                crate::string::WStr::from_units(text_units.as_slice()),
                context,
            );
            edit_text.set_word_wrap(true, context);
            root.remove_child(context, display_object);
            context.avm1.push(Value::Object(object));
        });

        let archive = source.snapshot_runtime_archive(&swf_hash).unwrap();
        assert!(archive.nodes.iter().any(|node| {
            node.type_tag == "avm1.edit_text.v1"
                && node.payload["detached_display_tree"][0]["character_id"] == "0"
        }));
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        drop(source);

        let restored_player = make_player();
        let mut restored = restored_player.lock().unwrap();
        while !restored.preload(&mut ExecutionLimit::none()) {}
        restored.set_is_playing(true);
        restored.run_frame();
        restored.set_is_playing(false);
        restored
            .restore_runtime_archive(&archive, &swf_hash)
            .unwrap();
        let restored_edit_text_matches = restored.mutate_with_update_context(|context| {
            let Value::Object(object) = context.avm1.pop() else {
                return false;
            };
            let crate::avm1::NativeObject::EditText(edit_text) = object.native() else {
                return false;
            };
            let bounds = DisplayObject::from(edit_text)
                .local_bounds(crate::display_object::BoundsMode::Script);
            edit_text.id() == 0
                && edit_text.text().to_string() == "runtime edit state"
                && edit_text.is_word_wrap()
                && bounds.width().to_pixels() == 125.0
                && bounds.height().to_pixels() == 28.0
                && DisplayObject::from(edit_text).parent().is_none()
        });
        assert!(restored_edit_text_matches);
    }

    #[test]
    fn avm1_xml_archive_cold_restores_node_graph_and_wrapper_identity() {
        let player = PlayerBuilder::new().build();
        let mut player = player.lock().unwrap();
        let document = player.enter_arena_mut(|mc, root, _| {
            let strings = crate::string::StringContext::from_parts(mc, &mut root.interner);
            let document = Object::new_without_proto(mc);
            let xml = crate::avm1::globals::xml::Xml::empty_for_restore_test(&strings, document);
            let child = crate::avm1::XmlNode::new(
                mc,
                crate::avm1::TEXT_NODE,
                Some(AvmString::new_utf8(mc, "saved child")),
            );
            let child_object = Object::new_without_proto(mc);
            child.introduce_script_object(mc, child_object);
            child_object.set_native(mc, crate::avm1::NativeObject::XmlNode(child));
            xml.root().append_child(mc, child);
            let next_child = crate::avm1::XmlNode::new(
                mc,
                crate::avm1::TEXT_NODE,
                Some(AvmString::new_utf8(mc, "next child")),
            );
            let next_child_object = Object::new_without_proto(mc);
            next_child.introduce_script_object(mc, next_child_object);
            next_child_object.set_native(mc, crate::avm1::NativeObject::XmlNode(next_child));
            xml.root().append_child(mc, next_child);
            child.attributes().set_snapshot_property(
                mc,
                AvmString::new_utf8(mc, "label"),
                Value::String(AvmString::new_utf8(mc, "shared")),
                Attribute::empty(),
            );
            let cached_child_nodes = Object::new_with_native(
                &strings,
                None::<Value<'_>>,
                crate::avm1::NativeObject::Array(()),
            );
            cached_child_nodes.set_snapshot_property(
                mc,
                AvmString::new_utf8(mc, "0"),
                Value::Object(child_object),
                Attribute::empty(),
            );
            cached_child_nodes.set_snapshot_property(
                mc,
                AvmString::new_utf8(mc, "1"),
                Value::Object(next_child_object),
                Attribute::empty(),
            );
            cached_child_nodes.set_snapshot_property(
                mc,
                AvmString::new_utf8(mc, "length"),
                Value::Number(2.0),
                Attribute::empty(),
            );
            child.set_snapshot_cached_child_nodes(cached_child_nodes, mc);
            ObjectHandle::stash_in_root_set(mc, &root.dynamic_root, document)
        });
        let swf_hash = "b".repeat(64);
        let archive = player
            .snapshot_avm1_object_archive(&document, &swf_hash)
            .expect("XML document graph should be archivable");
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        let restored_player = PlayerBuilder::new().build();
        let mut restored_player = restored_player.lock().unwrap();
        let handles = restored_player
            .restore_avm1_object_archive(&archive, &swf_hash)
            .expect("XML document graph should cold-restore");
        assert_eq!(handles.len(), 1);
        let xml_graph_restored = restored_player.enter_arena(|mc, root, _| {
            let restored = handles[0].fetch_from_root_set(&root.dynamic_root);
            let crate::avm1::NativeObject::Xml(xml) = restored.native() else {
                return false;
            };
            let Some(child) = xml.root().get_child_by_index(0) else {
                return false;
            };
            let Some(next_child) = xml.root().get_child_by_index(1) else {
                return false;
            };
            let Some(cached_child_nodes) = child.snapshot_archive_state().3 else {
                return false;
            };
            xml.root()
                .snapshot_script_object()
                .is_some_and(|object| object.snapshot_identity() == restored.snapshot_identity())
                && child
                    .node_value()
                    .is_some_and(|value| value.to_utf8_lossy() == "saved child")
                && child.parent().is_some_and(|parent| parent.has_child(child))
                && child
                    .next_sibling()
                    .is_some_and(|sibling| sibling.has_same_identity(next_child))
                && next_child
                    .prev_sibling()
                    .is_some_and(|sibling| sibling.has_same_identity(child))
                && next_child
                    .node_value()
                    .is_some_and(|value| value.to_utf8_lossy() == "next child")
                && child.snapshot_script_object().is_some_and(|object| {
                    matches!(object.native(), crate::avm1::NativeObject::XmlNode(node)
                        if node.has_same_identity(child))
                })
                && matches!(
                    child.attributes().get_own_stored_property(AvmString::new_utf8(mc, "label")),
                    Some(Value::String(value)) if value.to_utf8_lossy() == "shared"
                )
                && matches!(
                    cached_child_nodes.get_own_stored_property(AvmString::new_utf8(mc, "0")),
                    Some(Value::Object(object)) if object.snapshot_identity()
                        == child.snapshot_script_object().unwrap().snapshot_identity()
                )
                && matches!(
                    cached_child_nodes.native(),
                    crate::avm1::NativeObject::Array(_)
                )
        });
        assert!(xml_graph_restored);
    }

    #[test]
    fn avm1_xml_node_archive_cold_restores_detached_root_links() {
        let player = PlayerBuilder::new().build();
        let mut player = player.lock().unwrap();
        let detached = player.enter_arena_mut(|mc, root, _| {
            let strings = crate::string::StringContext::from_parts(mc, &mut root.interner);
            let document = Object::new_without_proto(mc);
            let xml = crate::avm1::globals::xml::Xml::empty_for_restore_test(&strings, document);
            let first = crate::avm1::XmlNode::new(
                mc,
                crate::avm1::TEXT_NODE,
                Some(AvmString::new_utf8(mc, "first")),
            );
            let first_object = Object::new_without_proto(mc);
            first.introduce_script_object(mc, first_object);
            first_object.set_native(mc, crate::avm1::NativeObject::XmlNode(first));
            xml.root().append_child(mc, first);
            let second = crate::avm1::XmlNode::new(
                mc,
                crate::avm1::TEXT_NODE,
                Some(AvmString::new_utf8(mc, "second")),
            );
            let second_object = Object::new_without_proto(mc);
            second.introduce_script_object(mc, second_object);
            second_object.set_native(mc, crate::avm1::NativeObject::XmlNode(second));
            xml.root().append_child(mc, second);
            ObjectHandle::stash_in_root_set(mc, &root.dynamic_root, first_object)
        });
        let swf_hash = "c".repeat(64);
        let archive = player
            .snapshot_avm1_object_archive(&detached, &swf_hash)
            .expect("detached XMLNode graph should be archivable");
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        let restored_player = PlayerBuilder::new().build();
        let mut restored_player = restored_player.lock().unwrap();
        let handles = restored_player
            .restore_avm1_object_archive(&archive, &swf_hash)
            .expect("detached XMLNode graph should cold-restore");
        let restored_links = restored_player.enter_arena(|mc, root, _| {
            let object = handles[0].fetch_from_root_set(&root.dynamic_root);
            let crate::avm1::NativeObject::XmlNode(node) = object.native() else {
                return false;
            };
            let Some(parent) = node.parent() else {
                return false;
            };
            let Some(next) = node.next_sibling() else {
                return false;
            };
            node.node_value()
                .is_some_and(|value| value.to_utf8_lossy() == "first")
                && next
                    .node_value()
                    .is_some_and(|value| value.to_utf8_lossy() == "second")
                && parent
                    .get_child_by_index(0)
                    .is_some_and(|child| child.has_same_identity(node))
                && parent
                    .get_child_by_index(1)
                    .is_some_and(|child| child.has_same_identity(next))
                && next
                    .prev_sibling()
                    .is_some_and(|sibling| sibling.has_same_identity(node))
                && parent.snapshot_script_object().is_some_and(|document| {
                    matches!(document.native(), crate::avm1::NativeObject::Xml(xml)
                        if xml.root().has_child(node))
                })
                && object.snapshot_identity()
                    == node.snapshot_script_object().unwrap().snapshot_identity()
                && node
                    .attributes()
                    .get_own_stored_property(AvmString::new_utf8(mc, "absent"))
                    .is_none()
        });
        assert!(restored_links);
    }

    #[test]
    fn avm1_xml_socket_archive_cold_restores_disconnected_transport_state() {
        let player = PlayerBuilder::new().build();
        let mut player = player.lock().unwrap();
        let socket = player.enter_arena_mut(|mc, root, _| {
            let object = Object::new_without_proto(mc);
            let socket = crate::avm1::globals::xml_socket::XmlSocket::new(mc);
            socket.set_timeout(4750);
            socket.read_buffer().extend([b'<', b'x', b'/', b'>']);
            object.set_native(mc, crate::avm1::NativeObject::XmlSocket(socket));
            ObjectHandle::stash_in_root_set(mc, &root.dynamic_root, object)
        });
        let swf_hash = "d".repeat(64);
        let archive = player
            .snapshot_avm1_object_archive(&socket, &swf_hash)
            .expect("disconnected XMLSocket wrapper should be archivable");
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        let restored_player = PlayerBuilder::new().build();
        let mut restored_player = restored_player.lock().unwrap();
        let handles = restored_player
            .restore_avm1_object_archive(&archive, &swf_hash)
            .expect("disconnected XMLSocket wrapper should cold-restore");
        let restored_socket = restored_player.enter_arena(|_, root, _| {
            let object = handles[0].fetch_from_root_set(&root.dynamic_root);
            match object.native() {
                crate::avm1::NativeObject::XmlSocket(socket) => Some((
                    socket.handle(),
                    socket.timeout(),
                    socket.read_buffer().iter().copied().collect::<Vec<_>>(),
                )),
                _ => None,
            }
        });
        assert_eq!(restored_socket, Some((None, 4750, b"<x/>".to_vec())));
    }

    #[test]
    fn avm1_file_reference_archive_cold_restores_metadata_and_file_bytes() {
        let player = PlayerBuilder::new().build();
        let mut player = player.lock().unwrap();
        let file_reference = player.enter_arena_mut(|mc, root, _| {
            let object = Object::new_without_proto(mc);
            let creation_date = Object::new_without_proto(mc);
            creation_date.set_native(
                mc,
                crate::avm1::NativeObject::Date(Gc::new(
                    mc,
                    std::cell::Cell::new(crate::avm1::globals::date::Date::from_raw_time(125.0)),
                )),
            );
            let file_reference = crate::avm1::globals::file_reference::FileReferenceObject::new(mc);
            file_reference.restore_archive_state(
                mc,
                crate::avm1::globals::file_reference::FileReferenceArchiveState {
                    is_initialised: true,
                    creation_date: Some(creation_date),
                    creator: Some(AvmString::new_utf8(mc, "creator")),
                    modification_date: None,
                    name: Some(AvmString::new_utf8(mc, "save.bin")),
                    post_data: Some(AvmString::new_utf8(mc, "post")),
                    size: Some(4),
                    file_type: Some(AvmString::new_utf8(mc, "bin")),
                    data: vec![0, 1, 127, 255],
                },
            );
            object.set_native(mc, crate::avm1::NativeObject::FileReference(file_reference));
            ObjectHandle::stash_in_root_set(mc, &root.dynamic_root, object)
        });
        let swf_hash = "e".repeat(64);
        let archive = player
            .snapshot_avm1_object_archive(&file_reference, &swf_hash)
            .expect("FileReference wrapper state should be archivable");
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        let restored_player = PlayerBuilder::new().build();
        let mut restored_player = restored_player.lock().unwrap();
        let handles = restored_player
            .restore_avm1_object_archive(&archive, &swf_hash)
            .expect("FileReference wrapper state should cold-restore");
        let restored_state = restored_player.enter_arena(|_, root, _| {
            let object = handles[0].fetch_from_root_set(&root.dynamic_root);
            let crate::avm1::NativeObject::FileReference(file_reference) = object.native() else {
                return None;
            };
            let state = file_reference.archive_state();
            let creation_time = state
                .creation_date
                .and_then(|object| match object.native() {
                    crate::avm1::NativeObject::Date(date) => Some(date.get().time()),
                    _ => None,
                });
            Some((
                state.is_initialised,
                creation_time,
                state.creator.map(|value| value.to_utf8_lossy().to_string()),
                state.name.map(|value| value.to_utf8_lossy().to_string()),
                state
                    .post_data
                    .map(|value| value.to_utf8_lossy().to_string()),
                state.size,
                state
                    .file_type
                    .map(|value| value.to_utf8_lossy().to_string()),
                state.data,
            ))
        });
        assert_eq!(
            restored_state,
            Some((
                true,
                Some(125.0),
                Some("creator".to_string()),
                Some("save.bin".to_string()),
                Some("post".to_string()),
                Some(4),
                Some("bin".to_string()),
                vec![0, 1, 127, 255],
            ))
        );
    }

    #[test]
    fn avm1_net_connection_archive_cold_restores_disconnected_wrapper() {
        let player = PlayerBuilder::new().build();
        let mut player = player.lock().unwrap();
        let connection = player.enter_arena_mut(|mc, root, _| {
            let object = Object::new_without_proto(mc);
            object.set_native(
                mc,
                crate::avm1::NativeObject::NetConnection(
                    crate::avm1::globals::netconnection::NetConnection::new(mc),
                ),
            );
            ObjectHandle::stash_in_root_set(mc, &root.dynamic_root, object)
        });
        let swf_hash = "f".repeat(64);
        let archive = player
            .snapshot_avm1_object_archive(&connection, &swf_hash)
            .expect("disconnected NetConnection wrapper should be archivable");
        let archive = PlayerStateArchive::from_json(&archive.to_json().unwrap()).unwrap();
        let restored_player = PlayerBuilder::new().build();
        let mut restored_player = restored_player.lock().unwrap();
        let handles = restored_player
            .restore_avm1_object_archive(&archive, &swf_hash)
            .expect("disconnected NetConnection wrapper should cold-restore");
        let disconnected = restored_player.enter_arena(|_, root, _| {
            let object = handles[0].fetch_from_root_set(&root.dynamic_root);
            matches!(
                object.native(),
                crate::avm1::NativeObject::NetConnection(connection)
                    if connection.handle().is_none()
            )
        });
        assert!(disconnected);
    }

    #[test]
    fn player_round_trips_rooted_avm1_object_subgraph() {
        let player = PlayerBuilder::new().build();
        let mut player = player.lock().unwrap();
        let object = player.enter_arena_mut(|mc, root, _| {
            let object = Object::new_without_proto(mc);
            root.avm1.push(Value::Number(17.25));
            let strings = crate::string::StringContext::from_parts(mc, &mut root.interner);
            let boxed_bool = Object::new_with_native(
                &strings,
                None::<Value<'_>>,
                crate::avm1::NativeObject::Bool(true),
            );
            let boxed_string = Object::new_with_native(
                &strings,
                None::<Value<'_>>,
                crate::avm1::NativeObject::String(AvmString::new_utf8(mc, "boxed")),
            );
            drop(strings);
            root.avm1.push(Value::Object(boxed_bool));
            root.avm1.push(Value::Object(boxed_string));
            *root.avm1.get_register_mut(1).unwrap() = Value::Bool(true);
            *root.avm1.get_register_mut(2).unwrap() = Value::Object(object);
            root.avm1
                .set_constant_pool(Gc::new(mc, vec![Value::Number(99.0)]));
            root.avm1
                .global_scope(8)
                .locals_cell()
                .set_snapshot_property(
                    mc,
                    AvmString::new_utf8(mc, "checkpointValue"),
                    Value::Number(321.0),
                    Attribute::empty(),
                );
            root.avm1
                .global_scope(8)
                .locals_cell()
                .set_snapshot_property(
                    mc,
                    AvmString::new_utf8(mc, "checkpointObject"),
                    Value::Object(object),
                    Attribute::empty(),
                );
            root.avm1
                .global_scope(6)
                .locals_cell()
                .set_snapshot_property(
                    mc,
                    AvmString::new_utf8(mc, "legacyValue"),
                    Value::Number(654.0),
                    Attribute::empty(),
                );
            root.avm1
                .global_scope(8)
                .locals_cell()
                .set_snapshot_property(
                    mc,
                    AvmString::new_utf8(mc, "NaN"),
                    Value::Number(7.0),
                    Attribute::empty(),
                );
            root.avm1
                .global_scope(8)
                .locals_cell()
                .delete_snapshot_property(mc, AvmString::new_utf8(mc, "Infinity"));
            ObjectHandle::stash_in_root_set(mc, &root.dynamic_root, object)
        });
        let swf_hash = "a".repeat(64);
        let saved_stage_matrix = ruffle_render::matrix::Matrix {
            a: 1.25,
            b: 0.25,
            c: -0.5,
            d: 0.75,
            tx: swf::Twips::new(120),
            ty: swf::Twips::new(-80),
        };
        player.enter_arena_mut(|mc, root, _| {
            let stage = DisplayObject::Stage(root.stage);
            stage.base().set_matrix(saved_stage_matrix);
            stage.base().set_visible_state(false);
            DisplayObjectBase::set_name_state(
                &Gc::write(mc, stage.base()),
                Some(AvmString::new_utf8(mc, "savedStage")),
            );
        });

        let archive = player
            .snapshot_avm1_object_archive(&object, &swf_hash)
            .unwrap();
        assert!(archive.root_nodes.len() >= 1);
        assert!(archive.nodes.len() >= 1);

        let encoded = archive.to_json().unwrap();
        let decoded = PlayerStateArchive::from_json(&encoded).unwrap();
        player.enter_arena_mut(|mc, root, _| {
            let stage = DisplayObject::Stage(root.stage);
            stage
                .base()
                .set_matrix(ruffle_render::matrix::Matrix::IDENTITY);
            stage.base().set_visible_state(true);
            DisplayObjectBase::set_name_state(&Gc::write(mc, stage.base()), None);
        });
        let restored_player = PlayerBuilder::new().build();
        let mut restored_player = restored_player.lock().unwrap();
        let restored_handles = restored_player
            .restore_avm1_object_archive(&decoded, &swf_hash)
            .unwrap();
        assert_eq!(restored_handles.len(), 1);
        let restored_archive = restored_player
            .snapshot_avm1_object_archive(&restored_handles[0], &swf_hash)
            .unwrap();
        assert_eq!(archive.nodes, restored_archive.nodes);
        let avm1_state = restored_player.enter_arena(|mc, root, _| {
            let restored_object = restored_handles[0].fetch_from_root_set(&root.dynamic_root);
            let register_keeps_object = matches!(
                root.avm1.get_register(2),
                Some(Value::Object(object)) if Object::ptr_eq(*object, restored_object)
            );
            (
                root.avm1.stack_len(),
                matches!(root.avm1.get_register(1), Some(Value::Bool(true))),
                register_keeps_object,
                root.avm1
                    .constant_pool()
                    .first()
                    .is_some_and(|value| matches!(value, Value::Number(99.0))),
                root.avm1
                    .global_scope(8)
                    .locals_cell()
                    .get_snapshot_property(AvmString::new_utf8(mc, "checkpointValue"))
                    .is_some_and(|value| matches!(value, Value::Number(321.0))),
                matches!(
                    root.avm1
                        .global_scope(8)
                        .locals_cell()
                        .get_snapshot_property(AvmString::new_utf8(mc, "checkpointObject")),
                    Some(Value::Object(object)) if Object::ptr_eq(object, restored_object)
                ),
                root.avm1
                    .global_scope(6)
                    .locals_cell()
                    .get_snapshot_property(AvmString::new_utf8(mc, "legacyValue"))
                    .is_some_and(|value| matches!(value, Value::Number(654.0))),
                root.avm1
                    .global_scope(8)
                    .locals_cell()
                    .get_snapshot_property(AvmString::new_utf8(mc, "NaN"))
                    .is_some_and(|value| matches!(value, Value::Number(7.0))),
                root.avm1
                    .global_scope(8)
                    .locals_cell()
                    .get_snapshot_property(AvmString::new_utf8(mc, "Infinity"))
                    .is_none(),
            )
        });
        assert_eq!(avm1_state.0, 3);
        assert!(avm1_state.1);
        assert!(avm1_state.2);
        assert!(avm1_state.3);
        assert!(avm1_state.4);
        assert!(avm1_state.5);
        assert!(avm1_state.6);
        assert!(avm1_state.7);
        assert!(avm1_state.8);
        let restored_stage_state = restored_player.enter_arena(|_, root, _| {
            let stage = DisplayObject::Stage(root.stage);
            (
                stage.base().matrix(),
                stage.visible(),
                stage
                    .name()
                    .is_some_and(|name| name.to_utf8_lossy() == "savedStage"),
            )
        });
        assert_eq!(restored_stage_state.0, saved_stage_matrix);
        assert!(!restored_stage_state.1);
        assert!(restored_stage_state.2);
    }
}

/// Player factory, which can be used to configure the aspects of a Ruffle player.
pub struct PlayerBuilder {
    movie: Option<SwfMovieData>,

    // Backends
    audio: Option<Box<dyn AudioBackend>>,
    log: Option<Box<dyn LogBackend>>,
    navigator: Option<Box<dyn NavigatorBackend>>,
    renderer: Option<Box<dyn RenderBackend>>,
    storage: Option<Box<dyn StorageBackend>>,
    ui: Option<Box<dyn UiBackend>>,
    video: Option<Box<dyn VideoBackend>>,
    locale: Option<Box<dyn LocaleBackend>>,

    // Notifications
    notification_sender: Option<Sender<PlayerNotification>>,

    // Misc. player configuration
    autoplay: bool,
    align: StageAlign,
    forced_align: bool,
    scale_mode: StageScaleMode,
    forced_scale_mode: bool,
    allow_fullscreen: bool,
    fullscreen: bool,
    letterbox: Letterbox,
    max_execution_duration: Duration,
    viewport_width: u32,
    viewport_height: u32,
    viewport_scale_factor: f64,
    load_behavior: LoadBehavior,
    spoofed_url: Option<String>,
    allow_networking: NetworkingAccessMode,
    compatibility_rules: CompatibilityRules,
    gamepad_button_mapping: HashMap<GamepadButton, KeyCode>,
    player_version: Option<PlayerVersion>,
    player_runtime: PlayerRuntime,
    player_mode: PlayerMode,
    platform: EmulatedPlatform,
    tick_mode: TickMode,
    timer_clock: TimerClock,
    quality: StageQuality,
    page_url: Option<String>,
    frame_rate: Option<f64>,
    external_interface_provider: Option<Box<dyn ExternalInterfaceProvider>>,
    fs_command_provider: Box<dyn FsCommandProvider>,
    #[cfg(feature = "known_stubs")]
    stub_report_output: Option<std::path::PathBuf>,
    avm2_early_binding_enabled: bool,
    avm2_dse_enabled: bool,
    #[cfg(feature = "default_font")]
    default_font: bool,
}

impl PlayerBuilder {
    /// Generates the base configuration for creating a player.
    ///
    /// All settings will be at their defaults, and "null" backends will be used. The settings
    /// can be changed by chaining the configuration methods.
    #[inline]
    pub fn new() -> Self {
        Self {
            movie: None,

            audio: None,
            log: None,
            navigator: None,
            renderer: None,
            storage: None,
            ui: None,
            video: None,
            locale: None,

            notification_sender: None,

            autoplay: false,
            align: StageAlign::default(),
            forced_align: false,
            scale_mode: StageScaleMode::default(),
            forced_scale_mode: false,
            allow_fullscreen: true,
            fullscreen: false,
            // Disable script timeout in debug builds by default.
            letterbox: Letterbox::Fullscreen,
            max_execution_duration: Duration::from_secs(if cfg!(debug_assertions) {
                u64::MAX
            } else {
                15
            }),
            viewport_width: 550,
            viewport_height: 400,
            viewport_scale_factor: 1.0,
            load_behavior: LoadBehavior::Streaming,
            spoofed_url: None,
            allow_networking: NetworkingAccessMode::All,
            compatibility_rules: CompatibilityRules::default(),
            gamepad_button_mapping: HashMap::new(),
            player_version: None,
            player_runtime: PlayerRuntime::default(),
            player_mode: PlayerMode::default(),
            platform: EmulatedPlatform::default(),
            tick_mode: TickMode::Scheduling,
            timer_clock: TimerClock::Real,
            quality: StageQuality::High,
            page_url: None,
            frame_rate: None,
            external_interface_provider: None,
            fs_command_provider: Box::new(NullFsCommandProvider),
            #[cfg(feature = "known_stubs")]
            stub_report_output: None,
            avm2_early_binding_enabled: true,
            avm2_dse_enabled: true,
            #[cfg(feature = "default_font")]
            default_font: true,
        }
    }

    /// Configures the player to play an already-loaded movie.
    #[inline]
    pub fn with_movie(mut self, movie: SwfMovieData) -> Self {
        self.movie = Some(movie);
        self
    }

    /// Sets the audio backend of the player.
    #[inline]
    pub fn with_audio(mut self, audio: impl 'static + AudioBackend) -> Self {
        self.audio = Some(Box::new(audio));
        self
    }

    /// Sets the audio backend of the player.
    #[inline]
    pub fn with_boxed_audio(mut self, audio: Box<dyn AudioBackend>) -> Self {
        self.audio = Some(audio);
        self
    }

    /// Sets the logging backend of the player.
    #[inline]
    pub fn with_log(mut self, log: impl 'static + LogBackend) -> Self {
        self.log = Some(Box::new(log));
        self
    }

    /// Sets the navigator backend of the player.
    #[inline]
    pub fn with_navigator(mut self, navigator: impl 'static + NavigatorBackend) -> Self {
        self.navigator = Some(Box::new(navigator));
        self
    }

    /// Sets the rendering backend of the player.
    #[inline]
    pub fn with_renderer(mut self, renderer: impl 'static + RenderBackend) -> Self {
        self.renderer = Some(Box::new(renderer));
        self
    }

    /// Sets the rendering backend of the player.
    #[inline]
    pub fn with_boxed_renderer(mut self, renderer: Box<dyn RenderBackend>) -> Self {
        self.renderer = Some(renderer);
        self
    }

    /// Sets the storage backend of the player.
    #[inline]
    pub fn with_storage(mut self, storage: Box<dyn StorageBackend>) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Sets the UI backend of the player.
    #[inline]
    pub fn with_ui(mut self, ui: impl 'static + UiBackend) -> Self {
        self.ui = Some(Box::new(ui));
        self
    }

    /// Sets the video backend of the player.
    #[inline]
    pub fn with_video(mut self, video: impl 'static + VideoBackend) -> Self {
        self.video = Some(Box::new(video));
        self
    }

    /// Sets the locale backend of the player.
    #[inline]
    pub fn with_locale(mut self, locale: impl 'static + LocaleBackend) -> Self {
        self.locale = Some(Box::new(locale));
        self
    }

    /// Sets the channel for player notifications.
    #[inline]
    pub fn with_notification_sender(mut self, sender: Sender<PlayerNotification>) -> Self {
        self.notification_sender = Some(sender);
        self
    }

    /// Sets the stage scale mode and optionally prevents movies from changing it.
    #[inline]
    pub fn with_align(mut self, align: StageAlign, force: bool) -> Self {
        self.align = align;
        self.forced_align = force;
        self
    }

    /// Sets whether the movie will start playing immediately upon load.
    #[inline]
    pub fn with_autoplay(mut self, autoplay: bool) -> Self {
        self.autoplay = autoplay;
        self
    }

    /// Sets the letterbox setting for the player.
    #[inline]
    pub fn with_letterbox(mut self, letterbox: Letterbox) -> Self {
        self.letterbox = letterbox;
        self
    }

    /// Sets the maximum execution time of ActionScript code.
    #[inline]
    pub fn with_max_execution_duration(mut self, duration: Duration) -> Self {
        self.max_execution_duration = duration;
        self
    }

    /// Sets the dimensions of the stage.
    #[inline]
    pub fn with_viewport_dimensions(
        mut self,
        width: u32,
        height: u32,
        dpi_scale_factor: f64,
    ) -> Self {
        self.viewport_width = width;
        self.viewport_height = height;
        self.viewport_scale_factor = dpi_scale_factor;
        self
    }

    /// Sets the stage scale mode and optionally prevents movies from changing it.
    #[inline]
    pub fn with_scale_mode(mut self, scale: StageScaleMode, force: bool) -> Self {
        self.scale_mode = scale;
        self.forced_scale_mode = force;
        self
    }

    /// Sets whether the stage is fullscreen.
    pub fn with_fullscreen(mut self, fullscreen: bool) -> Self {
        self.fullscreen = fullscreen;
        self
    }

    /// Sets the default stage quality
    pub fn with_quality(mut self, quality: StageQuality) -> Self {
        self.quality = quality;
        self
    }

    /// Configures how the root movie should be loaded.
    pub fn with_load_behavior(mut self, load_behavior: LoadBehavior) -> Self {
        self.load_behavior = load_behavior;
        self
    }

    /// Sets the root SWF URL provided to ActionScript.
    pub fn with_spoofed_url(mut self, url: Option<String>) -> Self {
        self.spoofed_url = url;
        self
    }

    pub fn with_allow_networking(mut self, allow_networking: NetworkingAccessMode) -> Self {
        self.allow_networking = allow_networking;
        self
    }

    /// Sets the compatibility rules to use with this movie.
    pub fn with_compatibility_rules(mut self, compatibility_rules: CompatibilityRules) -> Self {
        self.compatibility_rules = compatibility_rules;
        self
    }

    /// Configures the target player version.
    pub fn with_player_version(mut self, version: Option<PlayerVersion>) -> Self {
        self.player_version = version;
        self
    }

    /// Configures the player runtime (default is `PlayerRuntime::FlashPlayer`)
    pub fn with_player_runtime(mut self, runtime: PlayerRuntime) -> Self {
        self.player_runtime = runtime;
        self
    }

    /// Configures the player mode (default is `PlayerMode::Release`)
    pub fn with_player_mode(mut self, mode: PlayerMode) -> Self {
        self.player_mode = mode;
        self
    }

    /// Configures the platform of the Flash Player whose behavior to match
    /// where it differs between platforms (default is [`EmulatedPlatform::default`]).
    pub fn with_platform(mut self, platform: EmulatedPlatform) -> Self {
        self.platform = platform;
        self
    }

    /// Configures how the frontend ticks the player (default is `TickMode::Scheduling`)
    pub fn with_tick_mode(mut self, mode: TickMode) -> Self {
        self.tick_mode = mode;
        self
    }

    /// Configures the clock of `getTimer()` (default is `TimerClock::Real`)
    pub fn with_timer_clock(mut self, clock: TimerClock) -> Self {
        self.timer_clock = clock;
        self
    }

    // Configure the embedding page's URL (if applicable)
    pub fn with_page_url(mut self, page_url: Option<String>) -> Self {
        self.page_url = page_url;
        self
    }

    /// Sets and locks the player's frame rate. If None is provided, this has no effect.
    pub fn with_frame_rate(mut self, frame_rate: Option<f64>) -> Self {
        self.frame_rate = frame_rate;
        self
    }

    /// Adds an External Interface provider for movies to communicate with
    pub fn with_external_interface(mut self, provider: Box<dyn ExternalInterfaceProvider>) -> Self {
        self.external_interface_provider = Some(provider);
        self
    }

    /// Adds an FSCommand implementation for movies to communicate with
    pub fn with_fs_commands(mut self, provider: Box<dyn FsCommandProvider>) -> Self {
        self.fs_command_provider = provider;
        self
    }

    pub fn with_gamepad_button_mapping(mut self, mapping: HashMap<GamepadButton, KeyCode>) -> Self {
        self.gamepad_button_mapping = mapping;
        self
    }

    #[cfg(feature = "known_stubs")]
    /// Sets the output path for the stub report. When set, the player
    /// will write the report to this path and exit the process.
    pub fn with_stub_report_output(mut self, output: std::path::PathBuf) -> Self {
        self.stub_report_output = Some(output);
        self
    }

    pub fn with_avm2_early_binding_enabled(mut self, value: bool) -> Self {
        self.avm2_early_binding_enabled = value;
        self
    }

    pub fn with_avm2_dse_enabled(mut self, value: bool) -> Self {
        self.avm2_dse_enabled = value;
        self
    }

    #[cfg(feature = "default_font")]
    pub fn with_default_font(mut self, value: bool) -> Self {
        self.default_font = value;
        self
    }

    fn create_gc_root<'gc>(
        gc_context: &'gc Mutation<'gc>,
        player_version: PlayerVersion,
        player_runtime: PlayerRuntime,
        fullscreen: bool,
        external_interface_provider: Option<Box<dyn ExternalInterfaceProvider>>,
        fs_command_provider: Box<dyn FsCommandProvider>,
        timer_clock: TimerClock,
    ) -> GcRoot<'gc> {
        let mut interner = AvmStringInterner::new(gc_context);
        let (avm1, avm2) = {
            // SAFETY: Extending this borrow to `'gc` is sound, as the result of this
            // block implements `Collect`, preventing any `&'gc _` outliving it.
            let interner: &'gc mut _ = unsafe { &mut *(&mut interner as *mut _) };
            let mut init = StringContext::from_parts(gc_context, interner);
            (
                Avm1::new(&mut init, player_version),
                Avm2::new(&mut init, player_version, player_runtime),
            )
        };

        let fake_movie = SwfMovie::new(gc_context, SwfMovieData::empty(player_version.major, None));

        let data = GcRootData {
            audio_manager: AudioManager::new(),
            action_queue: ActionQueue::new(),
            avm1,
            avm2,
            interner,
            current_context_menu: None,
            drag_object: None,
            external_interface: ExternalInterface::new(
                external_interface_provider,
                fs_command_provider,
            ),
            library: Library::empty(),
            load_manager: LoadManager::new(),
            mouse_data: MouseData {
                custom_cursors: FnvHashSet::default(),
                current_custom_cursor: None,
                hovered: None,
                pressed: None,
                right_pressed: None,
                middle_pressed: None,
                forced_cursor: None,
                updating_drop_target: false,
            },
            avm1_shared_objects: HashMap::new(),
            avm2_shared_objects: HashMap::new(),
            stage: Stage::empty(gc_context, fullscreen, fake_movie),
            root_swf: fake_movie,
            timers: Timers::new(timer_clock),
            restore_timers_backup: None,
            restore_avm2_registry_backup: None,
            restore_display_tree_backup: None,
            restore_runtime_state_backup: None,
            unbound_text_fields: Vec::new(),
            stream_manager: StreamManager::new(),
            sockets: Sockets::empty(),
            net_connections: NetConnections::default(),
            local_connections: LocalConnections::empty(),
            orphan_manager: OrphanManager::default(),
            dynamic_root: DynamicRootSet::new(gc_context),
            restore_shells: Vec::new(),
            post_frame_callbacks: Vec::new(),
        };

        GcRoot {
            avm2_callstack: data.avm2.call_stack(),
            data: GcRefLock::new(gc_context, data.into()),
        }
    }

    /// Builds the player, wiring up the backends and configuring the specified settings.
    pub fn build(self) -> Arc<Mutex<Player>> {
        use crate::backend::*;
        use ruffle_video::null;
        let audio = self
            .audio
            .unwrap_or_else(|| Box::new(audio::NullAudioBackend::new()));
        let log = self
            .log
            .unwrap_or_else(|| Box::new(log::NullLogBackend::new()));
        let navigator = self
            .navigator
            .unwrap_or_else(|| Box::new(navigator::NullNavigatorBackend::new()));
        let renderer = self.renderer.unwrap_or_else(|| {
            Box::new(NullRenderer::new(ViewportDimensions {
                width: self.viewport_width,
                height: self.viewport_height,
                scale_factor: self.viewport_scale_factor,
            }))
        });
        let storage = self
            .storage
            .unwrap_or_else(|| Box::new(storage::MemoryStorageBackend::new()));
        let ui = self
            .ui
            .unwrap_or_else(|| Box::new(ui::NullUiBackend::new()));
        let video = self
            .video
            .unwrap_or_else(|| Box::new(null::NullVideoBackend::new()));
        let locale = self
            .locale
            .unwrap_or_else(|| Box::new(locale::DefaultLocaleBackend::new()));

        let player_version = self.player_version.unwrap_or(DEFAULT_PLAYER_VERSION);
        let language = ui.language();
        let rng = AvmRng::new(locale.as_ref());

        // Instantiate the player.
        let frame_rate = self.frame_rate.unwrap_or(12.0);
        let forced_frame_rate = self.frame_rate.is_some();
        let player = Arc::new_cyclic(|self_ref| {
            Mutex::new(Player {
                // Backends
                audio,
                log,
                navigator,
                renderer,
                storage,
                ui,
                video,
                locale,

                // SWF info
                current_frame: None,

                // Timing
                frame_rate,
                forced_frame_rate,
                frame_phase: Default::default(),
                frame_accumulator: FloatDuration::ZERO,
                recent_run_frame_timings: VecDeque::with_capacity(10),
                frames_advanced_total: 0,
                time_offset: 0,
                time_til_next_timer: None,
                max_execution_duration: self.max_execution_duration,
                actions_since_timeout_check: 0,

                // Input
                input: InputManager::new(self.gamepad_button_mapping),
                mouse_in_stage: true,
                mouse_position: Point::ZERO,
                mouse_cursor: MouseCursor::Arrow,
                mouse_cursor_needs_check: false,

                // Misc. state
                // TODO: AVM1 and AVM2 use separate RNGs (though algorithm is same), so this is technically incorrect.
                // See: https://github.com/ruffle-rs/ruffle/issues/20244
                rng,
                system: SystemProperties::new(language, self.player_runtime),
                page_url: self.page_url.clone(),
                transform_stack: TransformStack::new(),
                instance_counter: 0,
                player_version,
                player_runtime: self.player_runtime,
                player_mode: self.player_mode,
                platform: self.platform,
                tick_mode: self.tick_mode,
                run_state: if self.autoplay {
                    RunState::Playing
                } else {
                    RunState::Suspended
                },
                needs_render: true,
                self_reference: self_ref.clone(),
                load_behavior: self.load_behavior,
                spoofed_url: self.spoofed_url.clone(),
                allow_networking: self.allow_networking,
                compatibility_rules: self.compatibility_rules.clone(),
                stub_tracker: StubCollection::new(),
                notification_sender: self.notification_sender,
                #[cfg(feature = "egui")]
                debug_ui: Default::default(),

                // GC data
                gc_arena: Rc::new(RefCell::new(GcArena::new(|gc_context| {
                    Self::create_gc_root(
                        gc_context,
                        player_version,
                        self.player_runtime,
                        self.fullscreen,
                        self.external_interface_provider,
                        self.fs_command_provider,
                        self.timer_clock,
                    )
                }))),
            })
        });

        // Finalize configuration and load the movie.
        let mut player_lock = player.lock().unwrap();

        #[cfg(feature = "default_font")]
        if self.default_font {
            use crate::font::FontFileData;
            use flate2::read::DeflateDecoder;
            use std::io::Read;

            let mut data = Vec::new();
            let mut decoder = DeflateDecoder::new(FALLBACK_DEVICE_FONT);
            decoder
                .read_to_end(&mut data)
                .expect("default font decompression must succeed");

            player_lock.register_device_font(FontDefinition::FontFile {
                name: "Noto Sans".into(),
                is_bold: false,
                is_italic: false,
                data: FontFileData::new(data),
                index: 0,
            });

            player_lock.set_default_font(DefaultFont::Sans, vec!["Noto Sans".to_string()]);
            player_lock.set_default_font(DefaultFont::Serif, vec!["Noto Sans".to_string()]);
            player_lock.set_default_font(DefaultFont::Typewriter, vec!["Noto Sans".to_string()]);
            player_lock.set_default_font(
                DefaultFont::JapaneseGothicMono,
                vec!["Noto Sans".to_string()],
            );
            player_lock
                .set_default_font(DefaultFont::JapaneseGothic, vec!["Noto Sans".to_string()]);
            player_lock
                .set_default_font(DefaultFont::JapaneseMincho, vec!["Noto Sans".to_string()]);
        }

        player_lock.mutate_with_update_context(|context| {
            if !self.avm2_early_binding_enabled {
                tracing::warn!(
                    "AVM2 early binding optimizations disabled, some bytecode may behave incorrectly"
                );
            }

            context
                .avm2
                .set_optimizer_settings(OptimizerSettings {
                    early_binding_enabled: self.avm2_early_binding_enabled,
                    dse_enabled: self.avm2_dse_enabled,
                });

            Avm1::load_player_globals(context);
            Avm2::load_player_globals(context);

            let stage = context.stage;
            stage.set_align(context, self.align);
            stage.set_forced_align(self.forced_align);
            stage.set_scale_mode(context, self.scale_mode, false);
            stage.set_forced_scale_mode(self.forced_scale_mode);
            stage.set_allow_fullscreen(self.allow_fullscreen);
            stage.post_instantiation(context, None, Instantiator::Movie, false);
            stage.build_matrices(context);
            #[cfg(feature = "known_stubs")]
            if let Some(stub_path) = self.stub_report_output {
                crate::avm2::specification::capture_specification(context, &stub_path);
            }
        });
        player_lock.audio.set_frame_rate(frame_rate);
        player_lock.set_letterbox(self.letterbox);
        player_lock.set_quality(self.quality);
        player_lock.set_viewport_dimensions(ViewportDimensions {
            width: self.viewport_width,
            height: self.viewport_height,
            scale_factor: self.viewport_scale_factor,
        });
        if let Some(mut movie) = self.movie {
            if let Some(url) = self.spoofed_url.clone() {
                movie.set_url(url);
            }
            player_lock.mutate_with_update_context(|context| {
                context.set_root_movie(movie);
            });
        }
        drop(player_lock);
        player
    }
}

impl Default for PlayerBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Collect)]
#[collect(no_drop)]
pub struct DragObject<'gc> {
    /// The display object being dragged.
    pub display_object: DisplayObject<'gc>,

    /// The last seen mouse position.
    #[collect(require_static)]
    pub last_mouse_position: Point<Twips>,

    /// Whether the dragged object is locked to the center of the mouse position, or locked to the
    /// point where the user first clicked it.
    #[collect(require_static)]
    pub lock_center: bool,

    /// The bounding rectangle where the clip will be maintained.
    #[collect(require_static)]
    pub constraint: Rectangle<Twips>,
}

fn run_mouse_pick<'gc>(
    context: &mut UpdateContext<'gc>,
    require_button_mode: bool,
) -> Option<InteractiveObject<'gc>> {
    context.stage.iter_render_list().rev().find_map(|level| {
        level.as_interactive().and_then(|l| {
            if l.as_displayobject().movie().is_action_script_3() {
                let pick = l
                    .mouse_pick_avm2(context, *context.mouse_position, require_button_mode)
                    .combine_with_parent(context.stage.into());

                if let Avm2MousePick::Hit(target) = pick {
                    if target == context.stage.into() {
                        // The caller does not expect the stage to be the target, instead return
                        // None. We can end up here because the root objects of stages and
                        // loaders do not accept hit events. (handled by combine_with_parent)
                        return None;
                    }
                    Some(target)
                } else {
                    None
                }
            } else {
                l.mouse_pick_avm1(context, *context.mouse_position, require_button_mode)
            }
        })
    })
}

#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[derive(Default, Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize))]
pub enum PlayerRuntime {
    #[default]
    FlashPlayer,
    AIR,
}

impl fmt::Display for PlayerRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PlayerRuntime::AIR => "air",
            PlayerRuntime::FlashPlayer => "flash_player",
        })
    }
}

pub struct ParseEnumError;

impl FromStr for PlayerRuntime {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let player_runtime = match s {
            "air" => PlayerRuntime::AIR,
            "flash_player" => PlayerRuntime::FlashPlayer,
            _ => return Err(ParseEnumError),
        };
        Ok(player_runtime)
    }
}

#[derive(Default, Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize))]
pub enum PlayerMode {
    /// Represents the release version of Flash Player, i.e. flashplayer.
    #[default]
    Release,

    /// Represents the debug version of Flash Player, i.e. flashplayerdebugger.
    Debug,
}

/// The platform of the Flash Player whose behavior to match where it
/// differs between platforms.
///
/// It lets Ruffle emulate the Flash Player of other platforms. It's not meant
/// to make Ruffle depend on the platform it runs on, so it should virtually
/// never be set from the host OS or the build target.
#[derive(Default, Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "lowercase"))]
pub enum EmulatedPlatform {
    /// The default, as most content was made for Flash Player for Windows.
    #[default]
    Windows,
    Linux,
    Macos,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TickMode {
    /// The frontend ticks when `Player::time_til_next_frame` says to.
    Scheduling,

    /// The frontend ticks at a constant rate, e.g. on every display refresh.
    ConstantRate,
}

#[cfg(test)]
mod frame_pacing_tests {
    use super::*;

    /// Frames run on each display refresh, with timestamps rounded to 0.1ms as browsers report them.
    fn frames_per_refresh(refresh_hz: f64) -> Vec<usize> {
        let player = PlayerBuilder::new()
            .with_movie(SwfMovieData::empty(10, None))
            .with_frame_rate(Some(60.0))
            .with_tick_mode(TickMode::ConstantRate)
            .with_autoplay(true)
            .build();
        let mut player = player.lock().unwrap();
        let stamp = |k: u32| (f64::from(k) * 10_000.0 / refresh_hz).round() / 10.0;
        (1..=240)
            .map(|k| {
                player.recent_run_frame_timings.clear();
                player.tick(FloatDuration::from_millis(stamp(k) - stamp(k - 1)));
                player.recent_run_frame_timings.len()
            })
            .collect()
    }

    #[test]
    fn jittered_refreshes_run_steady_frames() {
        assert_eq!(frames_per_refresh(60.0), vec![1; 240]);
        assert!(
            frames_per_refresh(120.0)
                .chunks(2)
                .all(|pair| pair == [0, 1])
        );
    }
}
