//! Building blocks for engine-native player snapshots.
//!
//! Snapshot traversal assigns IDs in deterministic root/field order. The map
//! only interns GC identities; each owning runtime type still needs to encode
//! its semantic fields and reference edges explicitly.

use crate::avm1::Avm1RuntimeSnapshot;
use crate::backend::ui::MouseCursor;
use crate::context::UpdateContext;
use crate::display_object::{DisplayObject, InteractiveObject, TDisplayObject, TInteractiveObject};
use crate::input::InputManagerSnapshot;
use crate::player::DragObject;
use crate::string::AvmString;
use crate::tag_utils::{SwfMovieData, SwfMovieDataSnapshot};
use gc_arena::{Gc, GcWeak, Mutation};
use ruffle_common::player_version::PlayerVersion;
use ruffle_wstr::{Units, WStr, WString};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ptr::NonNull;
use swf::{Point, Rectangle, Twips};

/// Lossless player-version value stored in the scalar header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PlayerVersionSnapshot {
    /// Flash Player major version.
    pub major: u8,
    /// Flash Player minor version.
    pub minor: u8,
    /// Flash Player build number.
    pub build: u16,
    /// Flash Player internal build number.
    pub internal_build: u16,
}

impl From<PlayerVersion> for PlayerVersionSnapshot {
    fn from(version: PlayerVersion) -> Self {
        Self {
            major: version.major,
            minor: version.minor,
            build: version.build,
            internal_build: version.internal_build,
        }
    }
}

impl From<PlayerVersionSnapshot> for PlayerVersion {
    fn from(version: PlayerVersionSnapshot) -> Self {
        Self::new(
            version.major,
            version.minor,
            version.build,
            version.internal_build,
        )
    }
}

/// Versioned deterministic scalar state captured around the GC graph payload.
///
/// This header is not a complete `Player` save: the AVM/display-object graph
/// and runtime queues must be serialized separately before a file can be
/// considered restorable.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PlayerStateHeader {
    /// Version of this header's serialized representation.
    pub version: u16,
    /// Effective emulated Player version. `None` is used only by older headers
    /// that predate player-version persistence.
    #[cfg_attr(feature = "serde", serde(default))]
    pub player_version: Option<PlayerVersionSnapshot>,
    /// Number of completed simulation frames; the next frame starts at this cursor.
    pub frames_advanced_total: u64,
    /// Current root timeline frame, if one is available.
    pub current_frame: Option<u16>,
    /// Effective SWF frame rate.
    pub frame_rate: f64,
    /// Fractional scheduler credit, in milliseconds.
    pub frame_accumulator_ms: f64,
    /// Busy-loop time offset used by AVM1 `getTimer`.
    pub time_offset: u32,
    /// Wall-clock milliseconds elapsed since the movie's start, rebased on restore.
    pub wall_clock_elapsed_ms: u64,
    /// Whether the frame rate was forced by the host.
    pub forced_frame_rate: bool,
    /// Time until the next timer, if one is scheduled.
    pub time_til_next_timer_ms: Option<f64>,
    /// Timeout-check work counter.
    pub actions_since_timeout_check: u32,
    /// AVM1 generator seed and number of draws from that seed.
    pub rng: AvmRngState,
}

/// Current version of [`PlayerStateHeader`].
pub const PLAYER_STATE_HEADER_VERSION: u16 = 4;

/// Lossless representation of a Flash string for snapshot payloads.
///
/// The code-unit vector preserves unpaired UTF-16 surrogates; `wide` preserves
/// the narrow/wide storage distinction used by `WStr`.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SnapshotString {
    /// Whether the source `WStr` used 16-bit code units.
    pub wide: bool,
    /// Exact source code units, widened to `u16` for a single archive shape.
    pub units: Vec<u16>,
}

impl SnapshotString {
    /// Copy a `WStr` without lossy UTF-8 conversion.
    pub fn from_wstr(value: &WStr) -> Self {
        match value.units() {
            Units::Bytes(bytes) => Self {
                wide: false,
                units: bytes.iter().map(|byte| u16::from(*byte)).collect(),
            },
            Units::Wide(units) => Self {
                wide: true,
                units: units.to_vec(),
            },
        }
    }

    /// Rebuild the exact narrow/wide code-unit buffer, rejecting invalid widths.
    pub fn to_wstring(&self) -> Option<WString> {
        if self.units.len() > WStr::MAX_LEN {
            return None;
        }
        if self.wide {
            Some(WString::from_buf(Units::Wide(self.units.clone())))
        } else {
            let bytes = self
                .units
                .iter()
                .map(|unit| u8::try_from(*unit).ok())
                .collect::<Option<Vec<_>>>()?;
            Some(WString::from_buf(Units::Bytes(bytes)))
        }
    }

    /// Convert to the archive's lossless JSON representation without relying
    /// on the optional serde derives.
    pub fn to_json_value(&self) -> serde_json::Value {
        serde_json::json!({"wide":self.wide,"units":self.units})
    }

    /// Decode the archive's lossless JSON representation without serde.
    pub fn from_json_value(value: &serde_json::Value) -> Option<Self> {
        let wide = value["wide"].as_bool()?;
        let units = value["units"]
            .as_array()?
            .iter()
            .map(|unit| unit.as_u64().and_then(|unit| u16::try_from(unit).ok()))
            .collect::<Option<Vec<_>>>()?;
        Some(Self { wide, units })
    }
}

/// Portable checkpoint cursor for Ruffle's AVM1 random generator.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AvmRngState {
    /// Original generator seed, or `None` if no random draw has occurred.
    pub seed: Option<u32>,
    /// Number of random draws since initialization.
    pub draw_count: u64,
}

impl AvmRngState {
    /// Construct a state from a portable seed and draw cursor.
    pub const fn new(seed: Option<u32>, draw_count: u64) -> Self {
        Self { seed, draw_count }
    }
}

/// Why the deterministic state header could not be captured or restored.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PlayerStateHeaderError {
    /// The operation was requested while the AVM was inside a frame phase.
    #[error("player state must be captured or restored at an idle frame boundary")]
    NotAtFrameBoundary,
    /// A state save was requested before playback was paused.
    #[error("player must be paused before its state can be captured")]
    NotPaused,
    /// The file contains a header version this engine does not support.
    #[error("unsupported player-state header version")]
    UnsupportedVersion,
    /// A scheduler value is non-finite or outside its valid range.
    #[error("invalid frame scheduler state in player-state header")]
    InvalidSchedulerState,
    /// The timer value is non-finite or outside its valid range.
    #[error("invalid timer state in player-state header")]
    InvalidTimerState,
    /// The RNG seed/draw cursor pair is inconsistent.
    #[error("invalid AVM1 RNG seed and draw-count state in player-state header")]
    InvalidRngState,
}

/// Failure while capturing/restoring a Player-rooted AVM1 object subgraph.
#[derive(Debug, thiserror::Error)]
pub enum PlayerStateOperationError {
    /// Scalar scheduler header is invalid or the Player is not at a safe boundary.
    #[error(transparent)]
    Header(#[from] PlayerStateHeaderError),
    /// Graph traversal encountered an unsupported runtime value.
    #[error(transparent)]
    Graph(#[from] PlayerStateGraphError),
    /// Archive metadata or source SWF identity is invalid.
    #[error(transparent)]
    Archive(#[from] PlayerStateArchiveError),
    /// Typed graph restore failed.
    #[error(transparent)]
    Restore(#[from] PlayerStateRestoreError),
}

/// A snapshot-local identity for one `gc-arena` allocation.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct NodeId(u32);

impl NodeId {
    /// Construct an ID from an archive integer, rejecting the reserved zero ID.
    pub const fn from_u32(value: u32) -> Option<Self> {
        if value == 0 { None } else { Some(Self(value)) }
    }

    /// Return the positive, snapshot-local integer representation.
    pub const fn get(self) -> u32 {
        self.0
    }
}

/// Failure to allocate another identity in a GC snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("GC snapshot node-ID space exhausted")]
pub struct NodeIdExhausted;

/// Interns strong and weak GC pointers to stable IDs during one snapshot walk.
///
/// IDs are assigned on first encounter, so deterministic snapshots require
/// callers to walk roots and fields in a deterministic order. Dead weak
/// references are represented as `None`; live weak references share the same
/// ID as a strong reference to the same allocation.
#[derive(Debug, Default)]
pub struct GcNodeIds {
    ids: HashMap<NonNull<()>, NodeId>,
}

impl GcNodeIds {
    /// Look up a pointer that was already interned without assigning a new ID.
    pub fn lookup<'gc, T: ?Sized + 'gc>(&self, pointer: Gc<'gc, T>) -> Option<NodeId> {
        let address = NonNull::new(Gc::as_ptr(pointer) as *mut ())?;
        self.ids.get(&address).copied()
    }

    /// Intern a strong GC pointer and return its snapshot-local ID.
    pub fn intern<'gc, T: ?Sized + 'gc>(
        &mut self,
        pointer: Gc<'gc, T>,
    ) -> Result<NodeId, NodeIdExhausted> {
        self.intern_with_status(pointer).map(|(id, _)| id)
    }

    /// Intern a strong pointer and report whether it was first seen here.
    pub fn intern_with_status<'gc, T: ?Sized + 'gc>(
        &mut self,
        pointer: Gc<'gc, T>,
    ) -> Result<(NodeId, bool), NodeIdExhausted> {
        let address = NonNull::new(Gc::as_ptr(pointer) as *mut ())
            .expect("a live Gc pointer cannot have a null address");
        self.intern_address(address)
    }

    /// Intern a live weak pointer, returning `None` if its target was collected.
    pub fn intern_weak<'gc, T: ?Sized + 'gc>(
        &mut self,
        pointer: GcWeak<'gc, T>,
    ) -> Result<Option<NodeId>, NodeIdExhausted> {
        self.intern_weak_with_status(pointer)
            .map(|result| result.map(|(id, _)| id))
    }

    /// Intern a live weak pointer and report whether it was first seen here.
    pub fn intern_weak_with_status<'gc, T: ?Sized + 'gc>(
        &mut self,
        pointer: GcWeak<'gc, T>,
    ) -> Result<Option<(NodeId, bool)>, NodeIdExhausted> {
        if pointer.is_dropped() {
            return Ok(None);
        }
        let address = NonNull::new(pointer.as_ptr() as *mut ())
            .expect("a live GcWeak pointer cannot have a null address");
        self.intern_address(address).map(Some)
    }

    /// Number of distinct GC allocations encountered by this traversal.
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// Whether this traversal has encountered any GC allocations.
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    fn intern_address(&mut self, address: NonNull<()>) -> Result<(NodeId, bool), NodeIdExhausted> {
        if let Some(id) = self.ids.get(&address) {
            return Ok((*id, false));
        }
        let next = u32::try_from(self.ids.len() + 1).map_err(|_| NodeIdExhausted)?;
        let id = NodeId(next);
        self.ids.insert(address, id);
        Ok((id, true))
    }
}

/// A serialized, typed node in the runtime graph. `payload` contains the
/// type-specific scalar data; references are kept separate for two-pass load.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RuntimeNodeRecord {
    /// Stable identity within this archive.
    pub id: NodeId,
    /// Versioned serializer tag, not a Rust `type_name()` string.
    pub type_tag: String,
    /// Type-specific non-reference state.
    pub payload: serde_json::Value,
    /// Strong GC edges; every ID must have a corresponding node record.
    pub strong_refs: Vec<NodeId>,
    /// Live weak GC edges; every ID must have a corresponding node record.
    pub weak_refs: Vec<NodeId>,
}

/// Stable ID and parent relation for one AVM2 ApplicationDomain registry slot.
/// Dead weak-registry entries remain as tombstones so later IDs are not reused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Avm2DomainRecord {
    /// Stable registry index within this Player.
    pub id: u32,
    /// Parent domain ID, when the domain is live and has a parent.
    pub parent_id: Option<u32>,
    /// Whether this registry slot still resolves to a live domain.
    pub live: bool,
}

/// Stable per-Player identity for a loaded AVM2 TranslationUnit.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Avm2TranslationUnitRecord {
    /// Stable registry index within this Player.
    pub id: u32,
    /// Domain that owns the ABC unit, or `None` for a dead weak-registry slot.
    pub domain_id: Option<u32>,
    /// Whether this registry slot still resolves to a live TranslationUnit.
    pub live: bool,
    /// Exact number of class entries in this ABC file, when available.
    #[cfg_attr(feature = "serde", serde(default))]
    pub class_count: Option<u32>,
    /// SHA-256 of the canonical ABC encoding, used to bind IDs across bootstrap.
    #[cfg_attr(feature = "serde", serde(default))]
    pub abc_sha256: Option<String>,
}

/// Encode an ABC in its canonical SWF representation and return its stable digest.
pub(crate) fn abc_file_sha256(abc: &swf::avm2::types::AbcFile) -> Option<String> {
    let mut bytes = Vec::new();
    swf::avm2::write::Writer::new(&mut bytes)
        .write(abc.clone())
        .ok()?;
    let digest = Sha256::digest(&bytes);
    Some(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// State for one of the Stage's stable Stage3D instances.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Stage3DObjectArchiveRecord {
    /// Index in the Stage's stable four-element `stage3Ds` list.
    pub stage3d_index: u8,
    /// Whether the Stage3D is visible.
    pub visible: bool,
    /// Exact x-coordinate bits.
    pub x_bits: u64,
    /// Exact y-coordinate bits.
    pub y_bits: u64,
    /// Pending Context3D profile: 0 baseline, 1 baseline-constrained,
    /// 2 baseline-extended, 3 standard, 4 standard-constrained, 5 standard-extended.
    pub requested_profile: Option<u8>,
    /// Profile for an allocated but untouched Context3D.
    #[cfg_attr(feature = "serde", serde(default))]
    pub ready_profile: Option<u8>,
    /// Graph node preserving the Context3D wrapper identity.
    #[cfg_attr(feature = "serde", serde(default))]
    pub context3d_node: Option<u32>,
}

/// Versioned engine-native snapshot envelope. A complete archive contains all
/// strongly reachable runtime nodes and their type-specific state.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PlayerStateArchive {
    /// Stable file-format marker.
    pub format: String,
    /// Archive schema version.
    pub version: u16,
    /// Ruffle core version that wrote the archive.
    pub engine_version: String,
    /// SHA-256 identifying the source SWF. Callers normally use the original
    /// bytes, or canonical uncompressed FWS bytes from an already parsed movie.
    pub swf_sha256: String,
    /// Deterministic scalar state captured outside the GC graph.
    pub header: PlayerStateHeader,
    /// AVM1 interpreter-owned values and scalar flags, when captured.
    #[cfg_attr(feature = "serde", serde(default))]
    pub avm1_runtime: Option<Avm1RuntimeSnapshot>,
    /// AVM2 ApplicationDomain registry identities for scoped runtime nodes.
    #[cfg_attr(feature = "serde", serde(default))]
    pub avm2_domains: Vec<Avm2DomainRecord>,
    /// AVM2 TranslationUnit identities used by method/function snapshots.
    #[cfg_attr(feature = "serde", serde(default))]
    pub avm2_translation_units: Vec<Avm2TranslationUnitRecord>,
    /// Player timer heap, deadlines, callback values, and callback arguments.
    #[cfg_attr(feature = "serde", serde(default))]
    pub timers: Option<crate::timer::TimersSnapshot>,
    /// Stateful keyboard/mouse bookkeeping that affects future input events.
    #[cfg_attr(feature = "serde", serde(default))]
    pub input: Option<InputManagerSnapshot>,
    /// Stage-relative hover/press targets and Flash mouse cursor selection.
    #[cfg_attr(feature = "serde", serde(default))]
    pub mouse_data: Option<MouseDataSnapshot>,
    /// Active drag target and pointer/constraint state.
    #[cfg_attr(feature = "serde", serde(default))]
    pub drag_object: Option<DragObjectSnapshot>,
    /// AVM1 SharedObject cache entries and their graph roots.
    #[cfg_attr(feature = "serde", serde(default))]
    pub avm1_shared_objects: Vec<Avm1SharedObjectArchiveRecord>,
    /// AVM2 SharedObject cache entries and their graph roots.
    #[cfg_attr(feature = "serde", serde(default))]
    pub avm2_shared_objects: Vec<Avm2SharedObjectArchiveRecord>,
    /// Weak AVM2 orphan display-object roots retained by OrphanManager.
    #[cfg_attr(feature = "serde", serde(default))]
    pub avm2_orphan_roots: Vec<NodeId>,
    /// AudioManager transform and buffering configuration.
    #[cfg_attr(feature = "serde", serde(default))]
    pub audio_manager: Option<AudioManagerSnapshot>,
    /// Context menu items/callback roots held by the host while a menu is open.
    #[cfg_attr(feature = "serde", serde(default))]
    pub current_context_menu: Option<crate::context_menu::ContextMenuStateSnapshot>,
    /// Parsed dynamic SWFs referenced by runtime roots such as Loader state.
    /// Entries are indexed by [`SwfMovieDataId`] and deduplicated by value.
    #[cfg_attr(feature = "serde", serde(default))]
    pub swf_movies: Vec<SwfMovieDataSnapshot>,
    /// Stable Loader handles and the movie-data records they currently own.
    #[cfg_attr(feature = "serde", serde(default))]
    pub movie_loaders: Vec<MovieLoaderArchiveRecord>,
    /// AVM1 LocalConnection listener roots retained by the local runtime manager.
    #[cfg_attr(feature = "serde", serde(default))]
    pub local_connection_roots: Vec<NodeId>,
    /// AVM2 LocalConnection listener roots retained by the local runtime manager.
    #[cfg_attr(feature = "serde", serde(default))]
    pub avm2_local_connection_roots: Vec<Avm2LocalConnectionArchiveRecord>,
    /// AVM1 LocalConnection messages waiting for the next connection update.
    #[cfg_attr(feature = "serde", serde(default))]
    pub local_connection_messages: Vec<LocalConnectionMessageArchiveRecord>,
    /// Active AVM1 NetStreams with source buffers not yet consumed by a decoder.
    #[cfg_attr(feature = "serde", serde(default))]
    pub active_net_stream_roots: Vec<NodeId>,
    /// Captured LoaderInfo intrinsic state, keyed by the owning Loader handle.
    #[cfg_attr(feature = "serde", serde(default))]
    pub loader_infos: Vec<LoaderInfoArchiveRecord>,
    /// Pending Stage3D Context3D requests and Stage3D placement state.
    #[cfg_attr(feature = "serde", serde(default))]
    pub stage3d_objects: Vec<Stage3DObjectArchiveRecord>,
    /// Stable post-frame Loader callback metadata; display roots are graph IDs.
    #[cfg_attr(feature = "serde", serde(default))]
    pub loader_callbacks: Vec<LoaderCallbackArchiveRecord>,
    /// Strong roots held by `GcRootData` and `DynamicRootSet`.
    pub root_nodes: Vec<NodeId>,
    /// Typed runtime graph records, emitted in deterministic traversal order.
    pub nodes: Vec<RuntimeNodeRecord>,
}

/// Current version of [`PlayerStateArchive`].
pub const PLAYER_STATE_ARCHIVE_VERSION: u16 = 101;
/// Format identifier used in native Ruffle state files.
pub const PLAYER_STATE_ARCHIVE_FORMAT: &str = "Ruffle.PlayerState";

/// Stable index into [`PlayerStateArchive::swf_movies`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct SwfMovieDataId(u32);

impl SwfMovieDataId {
    /// Return the table index encoded by this ID.
    pub const fn get(self) -> u32 {
        self.0
    }
}

/// AVM family associated with a serialized MovieLoader record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum MovieLoaderVmKind {
    /// Legacy AVM1 MovieClipLoader/loadMovie path.
    Avm1,
    /// AVM2 Loader/LoaderInfo path.
    Avm2,
}

/// Request details needed to resume a pending movie-loader fetch.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MovieLoaderRequestSnapshot {
    /// Original request URL before host compatibility rewriting.
    pub url: String,
    /// HTTP method used by the request.
    pub method: MovieLoaderRequestMethod,
    /// Optional request body and MIME type.
    pub body: Option<(Vec<u8>, String)>,
    /// Ordered request headers.
    pub headers: Vec<(String, String)>,
}

/// HTTP method stored with a pending MovieLoader request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum MovieLoaderRequestMethod {
    Get,
    Post,
}

/// Portable subset of a LoadManager entry. Runtime object roots are connected
/// separately through graph IDs before this record can be cold-restored.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MovieLoaderArchiveRecord {
    /// SlotMap identity used by callbacks to find this loader.
    pub handle: crate::loader::LoaderHandle,
    /// Parsed movie payload currently held by the loader, if available.
    pub movie_data: Option<SwfMovieDataId>,
    /// Loader completion phase.
    pub status: MovieLoaderArchiveStatus,
    /// Exact request needed to restart a pending movie fetch.
    #[cfg_attr(feature = "serde", serde(default))]
    pub request: Option<MovieLoaderRequestSnapshot>,
    /// Whether the loader's start notification has already been delivered.
    #[cfg_attr(feature = "serde", serde(default))]
    pub started: bool,
    /// AVM1 or AVM2 event/LoaderInfo behavior.
    pub vm_kind: MovieLoaderVmKind,
    /// AVM1 loaded-clip target used to resume its parsed MovieClipLoader entry.
    #[cfg_attr(feature = "serde", serde(default))]
    pub target_display_path: Option<DisplayObjectPathSnapshot>,
    /// AVM1 caller clip used when broadcasting MovieClipLoader events.
    #[cfg_attr(feature = "serde", serde(default))]
    pub base_clip_path: Option<DisplayObjectPathSnapshot>,
    /// Graph roots used when either AVM1 path starts at a detached display root.
    #[cfg_attr(feature = "serde", serde(default))]
    pub target_detached_root_node: Option<NodeId>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub base_detached_root_node: Option<NodeId>,
    /// Optional AVM1 MovieClipLoader broadcaster graph root.
    #[cfg_attr(feature = "serde", serde(default))]
    pub broadcaster_node: Option<NodeId>,
    /// AVM2 parent domain used to compile/preload a loaded SWF.
    #[cfg_attr(feature = "serde", serde(default))]
    pub default_domain_id: Option<u32>,
    /// AVM2 domain actually assigned to the loaded movie, when it is a SWF.
    #[cfg_attr(feature = "serde", serde(default))]
    pub movie_domain_id: Option<u32>,
}

/// Stable archive representation of a Loader completion phase.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum MovieLoaderArchiveStatus {
    /// No response or bytes have been loaded yet.
    Pending,
    /// Parsed content is being initialized/preloaded.
    Parsing,
    /// Completion succeeded; removal is still pending.
    Succeeded,
    /// Loading failed; cleanup/removal is still pending.
    Failed,
}

/// LoaderInfo stream variant needed to reconstruct completion behavior.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum LoaderInfoStreamKind {
    /// A load has not yet installed its final SWF/display root.
    NotYetLoaded,
    /// LoaderInfo currently references a loaded SWF root.
    Swf,
}

/// Stable LoaderInfo content-type representation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum LoaderInfoContentType {
    Swf,
    Jpeg,
    JpegXr,
    Png,
    Gif,
    Unknown,
}

/// Intrinsic LoaderInfo state, not including its AVM object or display roots.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LoaderInfoArchiveRecord {
    /// Owning LoadManager entry.
    pub handle: crate::loader::LoaderHandle,
    /// Parsed movie table entry held by this stream, if any.
    pub movie_data: Option<SwfMovieDataId>,
    /// Current loaded-stream state.
    pub stream_kind: LoaderInfoStreamKind,
    /// Whether the stream represents Stage.loaderInfo.
    pub is_stage: bool,
    /// Whether a root display object is currently associated.
    pub has_display_root: bool,
    /// Stable structural identity for an associated display root, if present.
    #[cfg_attr(feature = "serde", serde(default))]
    pub target_display_path: Option<DisplayObjectPathSnapshot>,
    /// Whether LoaderInfo is attached to a Loader object.
    pub has_loader: bool,
    /// Whether the init event was fired.
    pub init_event_fired: bool,
    /// Whether the complete event was fired.
    pub complete_event_fired: bool,
    /// Raw content type, including values not yet exposed to ActionScript.
    pub content_type: LoaderInfoContentType,
    /// Whether content has been exposed before init (Stage/root behavior).
    pub expose_content: bool,
    /// Whether loading has failed.
    pub errored: bool,
}

/// Stable discriminator for deferred Loader completion work.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum LoaderCallbackArchiveKind {
    /// Complete a loaded SWF after preload.
    MovieComplete,
    /// First phase of the two-frame image completion delay.
    ImageCompletionDelay,
    /// Complete an image after its second-frame delay.
    ImageComplete,
}

/// Serializable post-frame callback metadata. A missing display root means the
/// callback can be inspected but is not yet safe to cold-restore.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LoaderCallbackArchiveRecord {
    /// Callback action to resume.
    pub kind: LoaderCallbackArchiveKind,
    /// Loader slot that owns completion state.
    pub handle: crate::loader::LoaderHandle,
    /// HTTP status forwarded to LoaderInfo.
    pub status: u16,
    /// Whether the HTTP request was redirected.
    pub redirected: bool,
    /// Restored AVM2 display-object node for callback data, when available.
    pub display_root: Option<NodeId>,
    /// Stable structural identity for callback data until display nodes have IDs.
    #[cfg_attr(feature = "serde", serde(default))]
    pub display_path: Option<DisplayObjectPathSnapshot>,
}

/// One AVM1 `SharedObject` retained in the Player's getLocal identity cache.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Avm1SharedObjectArchiveRecord {
    /// Storage key used by `SharedObject.getLocal`.
    pub key: String,
    /// Graph node for the AVM1 SharedObject wrapper and its `data` object.
    pub node_id: NodeId,
}

/// One AVM2 `SharedObject` retained in the Player's getLocal identity cache.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Avm2SharedObjectArchiveRecord {
    /// Storage key used by `SharedObject.getLocal`.
    pub key: String,
    /// Graph node for the SharedObject wrapper and its data object.
    pub node_id: NodeId,
}

/// One queued AVM1 LocalConnection delivery, preserving send-time resolution.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LocalConnectionMessageArchiveRecord {
    /// LocalConnection object that sent the message or receives its status.
    pub source: NodeId,
    /// Source ApplicationDomain ID when the source is an AVM2 LocalConnection.
    #[cfg_attr(feature = "serde", serde(default))]
    pub source_domain_id: Option<u32>,
    /// Failure is fixed at send time; messages retain their target and AMF arguments.
    pub kind: LocalConnectionMessageArchiveKind,
}

/// One AVM2 LocalConnection listener registered in an ApplicationDomain.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Avm2LocalConnectionArchiveRecord {
    /// Graph node for the LocalConnection object.
    pub node_id: NodeId,
    /// ApplicationDomain used for callback lookup.
    pub domain_id: u32,
    /// Canonical listener key retained by the LocalConnection manager.
    pub name: SnapshotString,
}

/// Delivery payload for a queued AVM1 LocalConnection message.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum LocalConnectionMessageArchiveKind {
    /// The requested connection was not registered when send() ran.
    Failure,
    /// A connection existed when send() ran; delivery resolves this name again.
    Message {
        /// Canonical LocalConnection listener key.
        connection_name: SnapshotString,
        /// AVM1 callback method name.
        method_name: SnapshotString,
        /// AMF0 argument values encoded together in send-time reference-table order.
        arguments: Vec<u8>,
    },
}

/// AudioManager settings that affect future sound mixing and timeline streams.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AudioManagerSnapshot {
    /// Global AVM1/AVM2 channel transform.
    pub global_transform: SoundTransformSnapshot,
    /// Flash `SoundMixer.bufferTime` / `_soundbuftime` setting.
    pub stream_buffer_time: i32,
    /// Restartable, non-stream event sounds active at the checkpoint.
    #[cfg_attr(feature = "serde", serde(default))]
    pub active_sounds: Vec<ActiveSoundSnapshot>,
    /// Registered sources held by reachable AVM1 Sound wrappers, including
    /// wrappers that have not started an active instance yet.
    #[cfg_attr(feature = "serde", serde(default))]
    pub avm1_sound_sources: Vec<Avm1SoundSourceSnapshot>,
    /// Active timeline sound streams, resumed from their saved SWF tag cursor.
    #[cfg_attr(feature = "serde", serde(default))]
    pub timeline_streams: Vec<TimelineSoundStreamSnapshot>,
}

/// One portable AVM1 Sound source and the wrappers that share its handle.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Avm1SoundSourceSnapshot {
    /// Stable archive-local identity shared by wrappers attached to one source.
    pub source_id: u32,
    /// Registered non-stream source bytes and decoder format.
    pub asset: SoundAssetSnapshot,
    /// AVM1 Sound graph nodes that reference this source.
    pub wrapper_nodes: Vec<NodeId>,
}

/// One active SWF timeline sound stream and its decoder cursor.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TimelineSoundStreamSnapshot {
    /// Stage-relative MovieClip that owns the stream.
    pub display_path: DisplayObjectPathSnapshot,
    /// MovieClip frame where this stream began, used for timeline sync.
    pub start_frame: u16,
    /// Tag cursor in the owning MovieClip where the stream began.
    pub start_tag_position: u64,
    /// Current decoder position in milliseconds.
    pub position_ms: f64,
}

impl TimelineSoundStreamSnapshot {
    pub(crate) fn is_valid(&self) -> bool {
        self.display_path.anchor == DisplayObjectPathAnchor::Stage
            && self.display_path.segments.iter().all(|segment| {
                segment.kind != DisplayObjectPathKind::Other
                    && segment
                        .name
                        .as_ref()
                        .is_none_or(|name| name.to_wstring().is_some())
            })
            && self.start_frame > 0
            && self.position_ms.is_finite()
            && self.position_ms >= 0.0
            && self.position_ms * 48.0 <= f64::from(u32::MAX)
    }
}

/// Portable registered sound data needed to recreate an event-sound decoder.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SoundAssetSnapshot {
    /// SWF `AudioCompression` numeric tag.
    pub compression: u8,
    /// Source sample rate in Hz.
    pub sample_rate: u16,
    pub is_stereo: bool,
    pub is_16_bit: bool,
    /// Compressed or PCM source bytes, without the SWF MP3 latency prefix.
    pub data: Vec<u8>,
    pub num_sample_frames: u32,
    pub skip_sample_frames: u16,
}

impl SoundAssetSnapshot {
    pub fn is_valid(&self) -> bool {
        swf::AudioCompression::from_u8(self.compression).is_some()
            && self.sample_rate > 0
            && !self.data.is_empty()
    }

    pub fn from_json_value(value: &serde_json::Value) -> Option<Self> {
        Some(Self {
            compression: u8::try_from(value["compression"].as_u64()?).ok()?,
            sample_rate: u16::try_from(value["sample_rate"].as_u64()?).ok()?,
            is_stereo: value["is_stereo"].as_bool()?,
            is_16_bit: value["is_16_bit"].as_bool()?,
            data: value["data"]
                .as_array()?
                .iter()
                .map(|byte| u8::try_from(byte.as_u64()?).ok())
                .collect::<Option<Vec<_>>>()?,
            num_sample_frames: u32::try_from(value["num_sample_frames"].as_u64()?).ok()?,
            skip_sample_frames: u16::try_from(value["skip_sample_frames"].as_u64()?).ok()?,
        })
    }

    pub fn to_json_value(&self) -> serde_json::Value {
        serde_json::json!({
            "compression":self.compression,
            "sample_rate":self.sample_rate,
            "is_stereo":self.is_stereo,
            "is_16_bit":self.is_16_bit,
            "data":self.data,
            "num_sample_frames":self.num_sample_frames,
            "skip_sample_frames":self.skip_sample_frames,
        })
    }
}

/// SoundInfo fields that affect restartable event-sound playback.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SoundInfoSnapshot {
    pub event: u8,
    pub in_sample: Option<u32>,
    pub out_sample: Option<u32>,
    pub num_loops: u16,
    /// Remaining envelope curve, rebased to the archived playback cursor.
    #[cfg_attr(feature = "serde", serde(default))]
    pub envelope: Option<Vec<SoundEnvelopePointSnapshot>>,
}

/// One sound-envelope point, in the SWF's 44.1 kHz sample domain.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SoundEnvelopePointSnapshot {
    pub sample: u32,
    pub left_volume: f32,
    pub right_volume: f32,
}

/// One active event sound whose source and playback cursor can be rebuilt.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ActiveSoundSnapshot {
    pub asset: SoundAssetSnapshot,
    pub settings: SoundInfoSnapshot,
    pub position_ms: f64,
    pub local_transform: SoundTransformSnapshot,
    pub display_path: Option<DisplayObjectPathSnapshot>,
    /// Graph identity for an active AVM2 SoundChannel wrapper, when present.
    #[cfg_attr(feature = "serde", serde(default))]
    pub sound_channel_node: Option<NodeId>,
    /// Graph identity for the loaded AVM2 Sound source wrapper, when present.
    #[cfg_attr(feature = "serde", serde(default))]
    pub sound_object_node: Option<NodeId>,
    /// Graph identity for the AVM1 Sound wrapper associated with this instance.
    #[cfg_attr(feature = "serde", serde(default))]
    pub avm1_sound_node: Option<NodeId>,
}

impl ActiveSoundSnapshot {
    fn is_valid(&self) -> bool {
        let Some(compression) = swf::AudioCompression::from_u8(self.asset.compression) else {
            return false;
        };
        swf::SoundEvent::from_u8(self.settings.event).is_some()
            && self.asset.sample_rate > 0
            && !self.asset.data.is_empty()
            && (compression != swf::AudioCompression::Mp3 || self.asset.data.len() >= 2)
            && self.settings.num_loops == 1
            && self.settings.envelope.as_ref().is_none_or(|envelope| {
                envelope
                    .iter()
                    .all(|point| point.left_volume.is_finite() && point.right_volume.is_finite())
                    && envelope
                        .windows(2)
                        .all(|points| points[0].sample < points[1].sample)
            })
            && self
                .settings
                .in_sample
                .zip(self.settings.out_sample)
                .is_none_or(|(start, end)| start <= end)
            && self.position_ms.is_finite()
            && self.position_ms >= 0.0
            && self.position_ms * 44.1 <= u32::MAX as f64
            && self
                .settings
                .out_sample
                .is_none_or(|out_sample| self.position_ms * 44.1 <= f64::from(out_sample))
            && self.display_path.as_ref().is_none_or(|path| {
                path.anchor == DisplayObjectPathAnchor::Stage
                    && path.segments.iter().all(|segment| {
                        segment.kind != DisplayObjectPathKind::Other
                            && segment
                                .name
                                .as_ref()
                                .is_none_or(|name| name.to_wstring().is_some())
                    })
            })
    }

    pub(crate) fn can_restore_in<'gc>(&self, context: &UpdateContext<'gc>) -> bool {
        self.is_valid()
            && self.display_path.as_ref().is_none_or(|path| {
                crate::loader::resolve_display_object_path(
                    path,
                    DisplayObject::Stage(context.stage),
                    None,
                )
                .is_some()
            })
    }
}

/// Lossless integer representation of a display-object SoundTransform.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SoundTransformSnapshot {
    pub volume: i32,
    pub left_to_left: i32,
    pub left_to_right: i32,
    pub right_to_left: i32,
    pub right_to_right: i32,
}

/// Anchor used by a structural display-object path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum DisplayObjectPathAnchor {
    /// Resolve segments from the Player's Stage display root.
    Stage,
    /// Path starts at the highest detached ancestor in the serialized subtree.
    DetachedRoot,
}

/// Display-object class discriminator used to validate path traversal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum DisplayObjectPathKind {
    MovieClip,
    LoaderDisplay,
    Bitmap,
    Button,
    Text,
    TextLine,
    Graphic,
    MorphShape,
    Video,
    Other,
}

/// One depth/name component in a stable display-tree path.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DisplayObjectPathSegment {
    /// Placement depth within the containing display object.
    pub depth: i32,
    /// Optional instance name, preserving exact Flash string code units.
    pub name: Option<SnapshotString>,
    /// Kind discriminator used to reject an incorrectly rebound path.
    pub kind: DisplayObjectPathKind,
}

/// Structural display identity for a pending Loader target/callback root.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DisplayObjectPathSnapshot {
    /// Root from which child depth traversal begins.
    pub anchor: DisplayObjectPathAnchor,
    /// Ordered from the anchor's immediate child to the target object.
    pub segments: Vec<DisplayObjectPathSegment>,
}

/// Display-object scalar state omitted by standalone AVM2 StageObject nodes.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct DetachedDisplayRootSnapshot {
    matrix_bits: [u32; 4],
    translation_twips: [i32; 2],
    visible: bool,
}

fn capture_detached_display_root<'gc>(
    root: DisplayObject<'gc>,
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<(NodeId, DetachedDisplayRootSnapshot), PlayerStateGraphError> {
    let matrix = root.base().matrix();
    let state = DetachedDisplayRootSnapshot {
        matrix_bits: [
            matrix.a.to_bits(),
            matrix.b.to_bits(),
            matrix.c.to_bits(),
            matrix.d.to_bits(),
        ],
        translation_twips: [matrix.tx.get(), matrix.ty.get()],
        visible: root.visible(),
    };
    let node_id = if let Some(object) = root.object1() {
        object.snapshot_node(context.gc_context, graph)?
    } else if let Some(stage_object) = root.object2() {
        crate::avm2::player_state::snapshot_object_root(
            crate::avm2::Object::StageObject(stage_object),
            context,
            graph,
        )?
    } else {
        return Err(PlayerStateGraphError::UnsupportedRuntimeNode);
    };
    graph.add_root(node_id);
    Ok((node_id, state))
}

fn restore_detached_display_root<'gc>(
    path: &DisplayObjectPathSnapshot,
    node_id: NodeId,
    state: Option<&DetachedDisplayRootSnapshot>,
    context: &mut UpdateContext<'gc>,
    graph: &RestoredPlayerGraph<'gc>,
) -> Option<DisplayObject<'gc>> {
    let root = if matches!(
        graph.type_tag(node_id),
        Some("avm1.display_object.v1") | Some("avm1.button.v1") | Some("avm1.edit_text.v1")
    ) {
        crate::avm1::Object::from_snapshot_node(graph, node_id)
            .ok()?
            .as_display_object()?
    } else {
        crate::avm2::player_state::restored_stage_object_display(graph, node_id).ok()??
    };
    let root_segment = path.segments.first()?;
    root.set_depth(root_segment.depth);
    if let Some(name) = root_segment
        .name
        .as_ref()
        .and_then(|name| name.to_wstring())
    {
        root.set_name(context.gc_context, AvmString::new(context.gc_context, name));
    }
    if let Some(state) = state {
        root.set_matrix(ruffle_render::matrix::Matrix {
            a: f32::from_bits(state.matrix_bits[0]),
            b: f32::from_bits(state.matrix_bits[1]),
            c: f32::from_bits(state.matrix_bits[2]),
            d: f32::from_bits(state.matrix_bits[3]),
            tx: Twips::new(state.translation_twips[0]),
            ty: Twips::new(state.translation_twips[1]),
        });
        root.set_visible(context, state.visible);
    }
    Some(root)
}

/// Stable stage-relative or detached mouse interaction and cursor state.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MouseDataSnapshot {
    custom_cursors: Vec<SnapshotString>,
    current_custom_cursor: Option<SnapshotString>,
    hovered: Option<DisplayObjectPathSnapshot>,
    #[cfg_attr(feature = "serde", serde(default))]
    hovered_node_id: Option<NodeId>,
    #[cfg_attr(feature = "serde", serde(default))]
    hovered_root_state: Option<DetachedDisplayRootSnapshot>,
    pressed: Option<DisplayObjectPathSnapshot>,
    #[cfg_attr(feature = "serde", serde(default))]
    pressed_node_id: Option<NodeId>,
    #[cfg_attr(feature = "serde", serde(default))]
    pressed_root_state: Option<DetachedDisplayRootSnapshot>,
    right_pressed: Option<DisplayObjectPathSnapshot>,
    #[cfg_attr(feature = "serde", serde(default))]
    right_pressed_node_id: Option<NodeId>,
    #[cfg_attr(feature = "serde", serde(default))]
    right_pressed_root_state: Option<DetachedDisplayRootSnapshot>,
    middle_pressed: Option<DisplayObjectPathSnapshot>,
    #[cfg_attr(feature = "serde", serde(default))]
    middle_pressed_node_id: Option<NodeId>,
    #[cfg_attr(feature = "serde", serde(default))]
    middle_pressed_root_state: Option<DetachedDisplayRootSnapshot>,
    forced_cursor: Option<u8>,
    updating_drop_target: bool,
}

impl MouseDataSnapshot {
    pub(crate) fn capture<'gc>(
        mut custom_cursors: Vec<SnapshotString>,
        current_custom_cursor: Option<SnapshotString>,
        hovered: Option<InteractiveObject<'gc>>,
        pressed: Option<InteractiveObject<'gc>>,
        right_pressed: Option<InteractiveObject<'gc>>,
        middle_pressed: Option<InteractiveObject<'gc>>,
        forced_cursor: Option<MouseCursor>,
        updating_drop_target: bool,
        context: &mut UpdateContext<'gc>,
        graph: &mut PlayerStateGraphBuilder,
    ) -> Result<Self, PlayerStateGraphError> {
        custom_cursors.sort_by(|left, right| {
            left.wide
                .cmp(&right.wide)
                .then_with(|| left.units.cmp(&right.units))
        });
        let mut display_target = |object: Option<InteractiveObject<'gc>>| -> Result<
            (
                Option<DisplayObjectPathSnapshot>,
                Option<NodeId>,
                Option<DetachedDisplayRootSnapshot>,
            ),
            PlayerStateGraphError,
        > {
            let Some(object) = object else {
                return Ok((None, None, None));
            };
            let (path, detached_root) =
                crate::loader::snapshot_display_object_path_with_detached_root(
                    object.as_displayobject(),
                );
            let (node_id, state) = if let Some(root) = detached_root {
                let (node_id, state) = capture_detached_display_root(root, context, graph)?;
                (Some(node_id), Some(state))
            } else {
                (None, None)
            };
            Ok((Some(path), node_id, state))
        };
        let (hovered, hovered_node_id, hovered_root_state) = display_target(hovered)?;
        let (pressed, pressed_node_id, pressed_root_state) = display_target(pressed)?;
        let (right_pressed, right_pressed_node_id, right_pressed_root_state) =
            display_target(right_pressed)?;
        let (middle_pressed, middle_pressed_node_id, middle_pressed_root_state) =
            display_target(middle_pressed)?;
        Ok(Self {
            custom_cursors,
            current_custom_cursor,
            hovered,
            hovered_node_id,
            hovered_root_state,
            pressed,
            pressed_node_id,
            pressed_root_state,
            right_pressed,
            right_pressed_node_id,
            right_pressed_root_state,
            middle_pressed,
            middle_pressed_node_id,
            middle_pressed_root_state,
            forced_cursor: forced_cursor.map(|cursor| match cursor {
                MouseCursor::Arrow => 0,
                MouseCursor::Hand => 1,
                MouseCursor::IBeam => 2,
                MouseCursor::Grab => 3,
            }),
            updating_drop_target,
        })
    }

    pub(crate) fn is_valid(&self) -> bool {
        let valid_path = |path: &DisplayObjectPathSnapshot| {
            path.segments.len() <= 512
                && path.segments.iter().all(|segment| {
                    segment
                        .name
                        .as_ref()
                        .is_none_or(|name| name.to_wstring().is_some())
                })
        };
        let valid_target =
            |path: Option<&DisplayObjectPathSnapshot>,
             node_id: Option<NodeId>,
             state: Option<&DetachedDisplayRootSnapshot>| match path {
                None => node_id.is_none() && state.is_none(),
                Some(path) if path.anchor == DisplayObjectPathAnchor::Stage => {
                    node_id.is_none() && state.is_none() && valid_path(path)
                }
                Some(path) => {
                    node_id.is_some()
                        && state.is_some_and(|state| {
                            state
                                .matrix_bits
                                .iter()
                                .all(|bits| f32::from_bits(*bits).is_finite())
                        })
                        && valid_path(path)
                }
            };
        let custom_cursors = self
            .custom_cursors
            .iter()
            .collect::<std::collections::HashSet<_>>();
        custom_cursors.len() == self.custom_cursors.len()
            && self
                .custom_cursors
                .iter()
                .all(|name| name.to_wstring().is_some())
            && self
                .current_custom_cursor
                .as_ref()
                .is_none_or(|cursor| custom_cursors.contains(cursor))
            && self.forced_cursor.is_none_or(|cursor| cursor <= 3)
            && !(self.current_custom_cursor.is_some() && self.forced_cursor.is_some())
            && !self.updating_drop_target
            && valid_target(
                self.hovered.as_ref(),
                self.hovered_node_id,
                self.hovered_root_state.as_ref(),
            )
            && valid_target(
                self.pressed.as_ref(),
                self.pressed_node_id,
                self.pressed_root_state.as_ref(),
            )
            && valid_target(
                self.right_pressed.as_ref(),
                self.right_pressed_node_id,
                self.right_pressed_root_state.as_ref(),
            )
            && valid_target(
                self.middle_pressed.as_ref(),
                self.middle_pressed_node_id,
                self.middle_pressed_root_state.as_ref(),
            )
    }

    fn detached_root_node_ids(&self) -> impl Iterator<Item = NodeId> {
        [
            self.hovered_node_id,
            self.pressed_node_id,
            self.right_pressed_node_id,
            self.middle_pressed_node_id,
        ]
        .into_iter()
        .flatten()
    }

    fn detached_path_targets(&self) -> Vec<(&DisplayObjectPathSnapshot, NodeId)> {
        [
            (self.hovered.as_ref(), self.hovered_node_id),
            (self.pressed.as_ref(), self.pressed_node_id),
            (self.right_pressed.as_ref(), self.right_pressed_node_id),
            (self.middle_pressed.as_ref(), self.middle_pressed_node_id),
        ]
        .into_iter()
        .filter_map(|(path, node_id)| Some((path?, node_id?)))
        .collect()
    }

    fn resolve_target<'gc>(
        path: &DisplayObjectPathSnapshot,
        node_id: Option<NodeId>,
        state: Option<&DetachedDisplayRootSnapshot>,
        context: &mut UpdateContext<'gc>,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Option<InteractiveObject<'gc>> {
        let detached_root = match path.anchor {
            DisplayObjectPathAnchor::Stage => None,
            DisplayObjectPathAnchor::DetachedRoot => Some(restore_detached_display_root(
                path, node_id?, state, context, graph,
            )?),
        };
        crate::loader::resolve_display_object_path(
            path,
            DisplayObject::Stage(context.stage),
            detached_root,
        )?
        .as_interactive()
    }

    fn can_restore_optional_target<'gc>(
        path: Option<&DisplayObjectPathSnapshot>,
        node_id: Option<NodeId>,
        context: &UpdateContext<'gc>,
    ) -> bool {
        match path {
            Some(path) if path.anchor == DisplayObjectPathAnchor::Stage => {
                node_id.is_none()
                    && crate::loader::resolve_display_object_path(
                        path,
                        DisplayObject::Stage(context.stage),
                        None,
                    )
                    .and_then(DisplayObject::as_interactive)
                    .is_some()
            }
            Some(path) => path.anchor == DisplayObjectPathAnchor::DetachedRoot && node_id.is_some(),
            None => node_id.is_none(),
        }
    }

    pub(crate) fn can_restore_in<'gc>(&self, context: &UpdateContext<'gc>) -> bool {
        self.is_valid()
            && Self::can_restore_optional_target(
                self.hovered.as_ref(),
                self.hovered_node_id,
                context,
            )
            && Self::can_restore_optional_target(
                self.pressed.as_ref(),
                self.pressed_node_id,
                context,
            )
            && Self::can_restore_optional_target(
                self.right_pressed.as_ref(),
                self.right_pressed_node_id,
                context,
            )
            && Self::can_restore_optional_target(
                self.middle_pressed.as_ref(),
                self.middle_pressed_node_id,
                context,
            )
    }

    fn resolve_optional_target<'gc>(
        path: Option<&DisplayObjectPathSnapshot>,
        node_id: Option<NodeId>,
        state: Option<&DetachedDisplayRootSnapshot>,
        context: &mut UpdateContext<'gc>,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Option<Option<InteractiveObject<'gc>>> {
        match path {
            Some(path) => Self::resolve_target(path, node_id, state, context, graph).map(Some),
            None => Some(None),
        }
    }

    pub(crate) fn restore_into<'gc>(
        &self,
        context: &mut UpdateContext<'gc>,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> bool {
        if !self.can_restore_in(context) {
            return false;
        }
        let Some(hovered) = Self::resolve_optional_target(
            self.hovered.as_ref(),
            self.hovered_node_id,
            self.hovered_root_state.as_ref(),
            context,
            graph,
        ) else {
            return false;
        };
        let Some(pressed) = Self::resolve_optional_target(
            self.pressed.as_ref(),
            self.pressed_node_id,
            self.pressed_root_state.as_ref(),
            context,
            graph,
        ) else {
            return false;
        };
        let Some(right_pressed) = Self::resolve_optional_target(
            self.right_pressed.as_ref(),
            self.right_pressed_node_id,
            self.right_pressed_root_state.as_ref(),
            context,
            graph,
        ) else {
            return false;
        };
        let Some(middle_pressed) = Self::resolve_optional_target(
            self.middle_pressed.as_ref(),
            self.middle_pressed_node_id,
            self.middle_pressed_root_state.as_ref(),
            context,
            graph,
        ) else {
            return false;
        };
        self.restore_remaining_into(context, hovered, pressed, right_pressed, middle_pressed)
    }

    fn restore_remaining_into<'gc>(
        &self,
        context: &mut UpdateContext<'gc>,
        hovered: Option<InteractiveObject<'gc>>,
        pressed: Option<InteractiveObject<'gc>>,
        right_pressed: Option<InteractiveObject<'gc>>,
        middle_pressed: Option<InteractiveObject<'gc>>,
    ) -> bool {
        let Some(custom_cursors) = self
            .custom_cursors
            .iter()
            .map(|cursor| {
                cursor
                    .to_wstring()
                    .map(|value| AvmString::new(context.gc_context, value))
            })
            .collect::<Option<fnv::FnvHashSet<_>>>()
        else {
            return false;
        };
        let current_custom_cursor = match &self.current_custom_cursor {
            Some(cursor) => match cursor.to_wstring() {
                Some(value) => Some(AvmString::new(context.gc_context, value)),
                None => return false,
            },
            None => None,
        };
        context.mouse_data.custom_cursors = custom_cursors;
        context.mouse_data.current_custom_cursor = current_custom_cursor;
        context.mouse_data.hovered = hovered;
        context.mouse_data.pressed = pressed;
        context.mouse_data.right_pressed = right_pressed;
        context.mouse_data.middle_pressed = middle_pressed;
        context.mouse_data.forced_cursor = self.forced_cursor.map(|cursor| match cursor {
            0 => MouseCursor::Arrow,
            1 => MouseCursor::Hand,
            2 => MouseCursor::IBeam,
            _ => MouseCursor::Grab,
        });
        context.mouse_data.updating_drop_target = self.updating_drop_target;
        true
    }
}

/// Active drag state bound to a stage-relative or detached display target.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DragObjectSnapshot {
    target: DisplayObjectPathSnapshot,
    /// Graph root used when the target path is anchored at a detached root.
    #[cfg_attr(feature = "serde", serde(default))]
    target_node_id: Option<NodeId>,
    /// Root transform/visibility omitted by the standalone AVM2 object codecs.
    #[cfg_attr(feature = "serde", serde(default))]
    detached_root_state: Option<DetachedDisplayRootSnapshot>,
    last_mouse_position_twips: [i32; 2],
    lock_center: bool,
    constraint_twips: [i32; 4],
}

impl DragObjectSnapshot {
    pub(crate) fn capture<'gc>(
        display_object: DisplayObject<'gc>,
        last_mouse_position: Point<Twips>,
        lock_center: bool,
        constraint: Rectangle<Twips>,
        context: &mut UpdateContext<'gc>,
        graph: &mut PlayerStateGraphBuilder,
    ) -> Result<Self, PlayerStateGraphError> {
        let (target, detached_root) =
            crate::loader::snapshot_display_object_path_with_detached_root(display_object);
        let (target_node_id, detached_root_state) = if let Some(detached_root) = detached_root {
            let (node_id, state) = capture_detached_display_root(detached_root, context, graph)?;
            (Some(node_id), Some(state))
        } else {
            (None, None)
        };
        Ok(Self {
            target,
            target_node_id,
            detached_root_state,
            last_mouse_position_twips: [last_mouse_position.x.get(), last_mouse_position.y.get()],
            lock_center,
            constraint_twips: [
                constraint.x_min.get(),
                constraint.y_min.get(),
                constraint.x_max.get(),
                constraint.y_max.get(),
            ],
        })
    }

    pub(crate) fn is_valid(&self) -> bool {
        self.target.segments.len() <= 512
            && match self.target.anchor {
                DisplayObjectPathAnchor::Stage => {
                    self.target_node_id.is_none() && self.detached_root_state.is_none()
                }
                DisplayObjectPathAnchor::DetachedRoot => {
                    !self.target.segments.is_empty()
                        && self.target_node_id.is_some()
                        && self.detached_root_state.as_ref().is_none_or(|state| {
                            state
                                .matrix_bits
                                .iter()
                                .all(|bits| f32::from_bits(*bits).is_finite())
                        })
                }
            }
            && self.target.segments.iter().all(|segment| {
                segment
                    .name
                    .as_ref()
                    .is_none_or(|name| name.to_wstring().is_some())
            })
            && self.constraint_twips[0] <= self.constraint_twips[2]
            && self.constraint_twips[1] <= self.constraint_twips[3]
    }

    fn resolve_target<'gc>(
        &self,
        context: &mut UpdateContext<'gc>,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Option<DisplayObject<'gc>> {
        let detached_root = match self.target.anchor {
            DisplayObjectPathAnchor::Stage => None,
            DisplayObjectPathAnchor::DetachedRoot => Some(restore_detached_display_root(
                &self.target,
                self.target_node_id?,
                self.detached_root_state.as_ref(),
                context,
                graph,
            )?),
        };
        crate::loader::resolve_display_object_path(
            &self.target,
            DisplayObject::Stage(context.stage),
            detached_root,
        )
    }

    pub(crate) fn can_restore_in<'gc>(&self, context: &UpdateContext<'gc>) -> bool {
        self.is_valid()
            && match self.target.anchor {
                DisplayObjectPathAnchor::Stage => crate::loader::resolve_display_object_path(
                    &self.target,
                    DisplayObject::Stage(context.stage),
                    None,
                )
                .is_some(),
                DisplayObjectPathAnchor::DetachedRoot => true,
            }
    }

    pub(crate) fn restore_into<'gc>(
        &self,
        context: &mut UpdateContext<'gc>,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> bool {
        let Some(display_object) = self.resolve_target(context, graph) else {
            return false;
        };
        if !self.is_valid() {
            return false;
        }
        *context.drag_object = Some(DragObject {
            display_object,
            last_mouse_position: Point::new(
                Twips::new(self.last_mouse_position_twips[0]),
                Twips::new(self.last_mouse_position_twips[1]),
            ),
            lock_center: self.lock_center,
            constraint: Rectangle {
                x_min: Twips::new(self.constraint_twips[0]),
                y_min: Twips::new(self.constraint_twips[1]),
                x_max: Twips::new(self.constraint_twips[2]),
                y_max: Twips::new(self.constraint_twips[3]),
            },
        });
        true
    }
}

impl DisplayObjectPathSnapshot {
    /// Convert a structural path to JSON without relying on optional serde.
    pub fn to_json_value(&self) -> serde_json::Value {
        serde_json::json!({
            "anchor": match self.anchor {
                DisplayObjectPathAnchor::Stage => "stage",
                DisplayObjectPathAnchor::DetachedRoot => "detached_root",
            },
            "segments": self.segments.iter().map(|segment| serde_json::json!({
                "depth": segment.depth,
                "name": segment.name.as_ref().map(SnapshotString::to_json_value),
                "kind": match segment.kind {
                    DisplayObjectPathKind::MovieClip => "movie_clip",
                    DisplayObjectPathKind::LoaderDisplay => "loader_display",
                    DisplayObjectPathKind::Bitmap => "bitmap",
                    DisplayObjectPathKind::Button => "button",
                    DisplayObjectPathKind::Text => "text",
                    DisplayObjectPathKind::TextLine => "text_line",
                    DisplayObjectPathKind::Graphic => "graphic",
                    DisplayObjectPathKind::MorphShape => "morph_shape",
                    DisplayObjectPathKind::Video => "video",
                    DisplayObjectPathKind::Other => "other",
                },
            })).collect::<Vec<_>>(),
        })
    }

    /// Decode a structural path from JSON without relying on optional serde.
    pub fn from_json_value(value: &serde_json::Value) -> Option<Self> {
        let anchor = match value["anchor"].as_str()? {
            "stage" => DisplayObjectPathAnchor::Stage,
            "detached_root" => DisplayObjectPathAnchor::DetachedRoot,
            _ => return None,
        };
        let segments = value["segments"]
            .as_array()?
            .iter()
            .map(|segment| {
                let depth = segment["depth"]
                    .as_i64()
                    .and_then(|depth| i32::try_from(depth).ok())?;
                let name = if segment["name"].is_null() {
                    None
                } else {
                    Some(SnapshotString::from_json_value(&segment["name"])?)
                };
                let kind = match segment["kind"].as_str()? {
                    "movie_clip" => DisplayObjectPathKind::MovieClip,
                    "loader_display" => DisplayObjectPathKind::LoaderDisplay,
                    "bitmap" => DisplayObjectPathKind::Bitmap,
                    "button" => DisplayObjectPathKind::Button,
                    "text" => DisplayObjectPathKind::Text,
                    "text_line" => DisplayObjectPathKind::TextLine,
                    "graphic" => DisplayObjectPathKind::Graphic,
                    "morph_shape" => DisplayObjectPathKind::MorphShape,
                    "video" => DisplayObjectPathKind::Video,
                    "other" => DisplayObjectPathKind::Other,
                    _ => return None,
                };
                Some(DisplayObjectPathSegment { depth, name, kind })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self { anchor, segments })
    }
}

fn display_kind_matches_archive_name(kind: DisplayObjectPathKind, archive_name: &str) -> bool {
    match kind {
        DisplayObjectPathKind::MovieClip => archive_name == "movie_clip",
        DisplayObjectPathKind::LoaderDisplay => archive_name == "loader_display",
        DisplayObjectPathKind::Bitmap => archive_name == "bitmap",
        DisplayObjectPathKind::Button => archive_name == "simple_button",
        DisplayObjectPathKind::Text => matches!(archive_name, "text" | "edit_text"),
        DisplayObjectPathKind::TextLine => archive_name == "text_line",
        DisplayObjectPathKind::Graphic => archive_name == "graphic",
        DisplayObjectPathKind::MorphShape => archive_name == "morph_shape",
        DisplayObjectPathKind::Video => archive_name == "video",
        DisplayObjectPathKind::Other => false,
    }
}

fn avm1_detached_path_is_consistent(
    path: &DisplayObjectPathSnapshot,
    root: &RuntimeNodeRecord,
) -> bool {
    let expected_root_kind = match root.type_tag.as_str() {
        "avm1.button.v1" => DisplayObjectPathKind::Button,
        "avm1.edit_text.v1" => DisplayObjectPathKind::Text,
        _ => return true,
    };
    if path.segments[0].kind != expected_root_kind {
        return false;
    }
    let Some(tree) = root.payload["detached_display_tree"].as_array() else {
        return false;
    };
    let mut parent_path = Vec::<u32>::new();
    for (segment_index, segment) in path.segments.iter().enumerate() {
        let saved = tree.iter().find(|saved| {
            let Some(saved_path) = saved["path"].as_array() else {
                return false;
            };
            let parsed_path = saved_path
                .iter()
                .map(|index| index.as_u64().and_then(|index| u32::try_from(index).ok()))
                .collect::<Option<Vec<_>>>();
            let path_matches_parent = parsed_path.as_ref().is_some_and(|saved_path| {
                if segment_index == 0 {
                    saved_path.is_empty()
                } else {
                    saved_path.len() == parent_path.len() + 1
                        && saved_path.starts_with(&parent_path)
                }
            });
            if !path_matches_parent {
                return false;
            }
            let depth = saved["depth"]
                .as_str()
                .and_then(|depth| depth.parse::<i32>().ok());
            if depth != Some(segment.depth) {
                return false;
            }
            let name = if saved["name"].is_null() {
                None
            } else {
                SnapshotString::from_json_value(&saved["name"])
            };
            if name.as_ref() != segment.name.as_ref() {
                return false;
            }
            match segment.kind {
                DisplayObjectPathKind::MovieClip => !saved["movie_clip"].is_null(),
                DisplayObjectPathKind::Button => !saved["button_state"].is_null(),
                DisplayObjectPathKind::Text => !saved["edit_text"].is_null(),
                _ => false,
            }
        });
        let Some(saved) = saved else {
            return false;
        };
        parent_path = saved["path"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|index| index.as_u64().and_then(|index| u32::try_from(index).ok()))
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default();
        if segment_index == 0 && !parent_path.is_empty() {
            return false;
        }
    }
    true
}

/// Check AVM2 MovieClip descendants against serialized child records before
/// restore mutates the Player's domain or display state.
fn detached_archive_path_is_consistent(
    path: &DisplayObjectPathSnapshot,
    root_id: NodeId,
    nodes: &[RuntimeNodeRecord],
) -> bool {
    if path.anchor != DisplayObjectPathAnchor::DetachedRoot || path.segments.is_empty() {
        return false;
    }
    let Some(root) = nodes.iter().find(|node| node.id == root_id) else {
        return false;
    };
    let root_kind = match root.type_tag.as_str() {
        "ruffle.avm2.movie_clip_stage_object.v1" => Some("movie_clip"),
        "ruffle.avm2.simple_button_stage_object.v1" => Some("simple_button"),
        "ruffle.avm2.text_line_stage_object.v1" => Some("text_line"),
        "ruffle.avm2.loader_stage_object.v1" => Some("loader_display"),
        "ruffle.avm2.character_stage_object.v1" => root.payload["display_kind"].as_str(),
        "avm1.button.v1" | "avm1.edit_text.v1" => {
            return avm1_detached_path_is_consistent(path, root);
        }
        _ => return true,
    };
    if !root_kind.is_some_and(|kind| display_kind_matches_archive_name(path.segments[0].kind, kind))
    {
        return false;
    }
    if root.type_tag != "ruffle.avm2.movie_clip_stage_object.v1" {
        return true;
    }

    let mut parent_id = root_id;
    for segment in path.segments.iter().skip(1) {
        let Some(parent) = nodes.iter().find(|node| node.id == parent_id) else {
            return false;
        };
        if parent.type_tag != "ruffle.avm2.movie_clip_stage_object.v1" {
            return true;
        }
        let Some(children) = parent.payload["children"].as_array() else {
            return true;
        };
        let child_node_id = children.iter().find_map(|child| {
            let depth = child["depth"].as_i64()?;
            if depth != i64::from(segment.depth)
                || !child["display_kind"]
                    .as_str()
                    .is_some_and(|kind| display_kind_matches_archive_name(segment.kind, kind))
            {
                return None;
            }
            let child_name = if child["name"].is_null() {
                None
            } else {
                Some(SnapshotString::from_json_value(&child["name"])?)
            };
            if child_name.as_ref() != segment.name.as_ref() {
                return None;
            }
            child["node_id"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .and_then(NodeId::from_u32)
        });
        let Some(child_node_id) = child_node_id else {
            return false;
        };
        parent_id = child_node_id;
    }
    true
}

impl PlayerStateArchive {
    /// Create an empty archive envelope for a specific SWF.
    pub fn new(swf_sha256: impl Into<String>, header: PlayerStateHeader) -> Self {
        Self {
            format: PLAYER_STATE_ARCHIVE_FORMAT.to_owned(),
            version: PLAYER_STATE_ARCHIVE_VERSION,
            engine_version: env!("CARGO_PKG_VERSION").to_owned(),
            swf_sha256: swf_sha256.into(),
            header,
            avm1_runtime: None,
            avm2_domains: Vec::new(),
            avm2_translation_units: Vec::new(),
            timers: None,
            input: None,
            mouse_data: None,
            drag_object: None,
            avm1_shared_objects: Vec::new(),
            avm2_shared_objects: Vec::new(),
            avm2_orphan_roots: Vec::new(),
            audio_manager: None,
            current_context_menu: None,
            swf_movies: Vec::new(),
            movie_loaders: Vec::new(),
            local_connection_roots: Vec::new(),
            avm2_local_connection_roots: Vec::new(),
            local_connection_messages: Vec::new(),
            active_net_stream_roots: Vec::new(),
            loader_infos: Vec::new(),
            stage3d_objects: (0_u8..4)
                .map(|stage3d_index| Stage3DObjectArchiveRecord {
                    stage3d_index,
                    visible: true,
                    x_bits: 0.0_f64.to_bits(),
                    y_bits: 0.0_f64.to_bits(),
                    requested_profile: None,
                    ready_profile: None,
                    context3d_node: None,
                })
                .collect(),
            loader_callbacks: Vec::new(),
            root_nodes: Vec::new(),
            nodes: Vec::new(),
        }
    }

    /// Validate format metadata and ensure every serialized edge is resolvable.
    pub fn validate(&self) -> Result<(), PlayerStateArchiveError> {
        if self.format != PLAYER_STATE_ARCHIVE_FORMAT
            || !matches!(self.version, 5..=PLAYER_STATE_ARCHIVE_VERSION)
            || !match self.header.version {
                3 => self.header.player_version.is_none(),
                4 => self.header.player_version.is_some(),
                _ => false,
            }
        {
            return Err(PlayerStateArchiveError::UnsupportedFormat);
        }
        let stage3d_state_is_valid = if self.version >= 79 {
            self.stage3d_objects.len() == 4
                && self
                    .nodes
                    .iter()
                    .filter(|node| node.type_tag == "ruffle.avm2.context3d_object.v1")
                    .count()
                    == self
                        .stage3d_objects
                        .iter()
                        .filter(|stage3d| stage3d.context3d_node.is_some())
                        .count()
                && self
                    .stage3d_objects
                    .iter()
                    .enumerate()
                    .all(|(index, stage3d)| {
                        stage3d.stage3d_index == index as u8
                            && match (
                                stage3d.requested_profile,
                                stage3d.ready_profile,
                                stage3d.context3d_node,
                            ) {
                                (Some(profile), None, None) => profile <= 5,
                                (None, None, None) => true,
                                (None, Some(profile), Some(node_id)) if profile <= 5 => {
                                    self.nodes.iter().any(|node| {
                                        node.id.get() == node_id
                                            && node.type_tag == "ruffle.avm2.context3d_object.v1"
                                            && node.payload["stage3d_index"].as_u64()
                                                == Some(index as u64)
                                            && node.payload["profile"].as_u64()
                                                == Some(u64::from(profile))
                                    })
                                }
                                _ => false,
                            }
                    })
        } else {
            true
        };
        if !stage3d_state_is_valid {
            return Err(PlayerStateArchiveError::InvalidArchive);
        }
        let texture_state_is_valid = if self.version >= 80 {
            self.nodes
                .iter()
                .filter(|node| node.type_tag == "ruffle.avm2.texture3d_object.v1")
                .all(|node| {
                    let descriptor = &node.payload["descriptor"];
                    let width = descriptor["width"].as_u64();
                    let height = descriptor["height"].as_u64();
                    let format = descriptor["format"].as_u64();
                    let is_cube = descriptor["is_cube"].as_bool();
                    let kind = node.payload["texture_kind"].as_str();
                    let context3d_node = node.payload["context3d_node"]
                        .as_u64()
                        .and_then(|id| u32::try_from(id).ok())
                        .and_then(NodeId::from_u32);
                    node.payload["kind"] == "texture3d"
                        && width.is_some_and(|width| width > 0 && width <= u32::MAX as u64)
                        && height.is_some_and(|height| height > 0 && height <= u32::MAX as u64)
                        && format.is_some_and(|format| format <= 5)
                        && is_cube.is_some_and(|is_cube| {
                            is_cube == (kind == Some("cube")) && (!is_cube || width == height)
                        })
                        && descriptor["optimize_for_render_to_texture"].is_boolean()
                        && descriptor["streaming_levels"]
                            .as_u64()
                            .is_some_and(|levels| levels <= u32::MAX as u64)
                        && matches!(kind, Some("texture" | "rectangle" | "cube"))
                        && context3d_node.is_some_and(|context3d_node| {
                            node.strong_refs.first() == Some(&context3d_node)
                                && node.weak_refs.is_empty()
                                && node.payload["slots"].as_array().is_some_and(|slots| {
                                    slots.iter().enumerate().all(|(index, slot)| {
                                        slot["index"].as_u64() == Some(index as u64)
                                            && slot.get("value").is_some()
                                    })
                                })
                                && (node.payload["uploads"].is_null()
                                    || node.payload["uploads"].as_array().is_some_and(|uploads| {
                                        uploads.iter().all(|upload| {
                                            let upload_width = upload["width"].as_u64();
                                            let upload_height = upload["height"].as_u64();
                                            let upload_side = upload["side"].as_u64();
                                            let upload_data = upload["data"].as_array();
                                            upload_width.is_some_and(|upload_width| {
                                                upload_width > 0
                                                    && upload_width <= width.unwrap_or(0)
                                            }) && upload_height.is_some_and(|upload_height| {
                                                upload_height > 0
                                                    && upload_height <= height.unwrap_or(0)
                                            }) && upload_side.is_some_and(|upload_side| {
                                                if is_cube == Some(true) {
                                                    upload_side < 6
                                                } else {
                                                    upload_side == 0
                                                }
                                            }) && upload_data.is_some_and(|data| {
                                                let maximum = upload_width.and_then(|width| {
                                                    upload_height.and_then(|height| {
                                                        let pixels = width
                                                            .checked_mul(height)?
                                                            .checked_mul(4)?;
                                                        let blocks = width
                                                            .div_ceil(4)
                                                            .checked_mul(height.div_ceil(4))?
                                                            .checked_mul(16)?;
                                                        Some(pixels.max(blocks))
                                                    })
                                                });
                                                maximum.is_some_and(|maximum| {
                                                    !data.is_empty()
                                                        && data.len() as u64 <= maximum
                                                        && data.iter().all(|byte| {
                                                            byte.as_u64()
                                                                .is_some_and(|byte| byte <= 255)
                                                        })
                                                })
                                            })
                                        })
                                    }))
                                && self.nodes.iter().any(|context3d| {
                                    context3d.id == context3d_node
                                        && context3d.type_tag == "ruffle.avm2.context3d_object.v1"
                                        && self.stage3d_objects.iter().any(|stage3d| {
                                            stage3d.context3d_node == Some(context3d_node.get())
                                                && context3d.payload["stage3d_index"].as_u64()
                                                    == Some(u64::from(stage3d.stage3d_index))
                                        })
                                })
                        })
                })
        } else {
            true
        };
        if !texture_state_is_valid {
            return Err(PlayerStateArchiveError::InvalidArchive);
        }
        if self.swf_sha256.len() != 64
            || !self.swf_sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(PlayerStateArchiveError::InvalidSwfHash);
        }
        if self.header.rng.seed == Some(0)
            || (self.header.rng.seed.is_none() && self.header.rng.draw_count != 0)
        {
            return Err(PlayerStateArchiveError::InvalidRngState);
        }
        if self.input.as_ref().is_some_and(|input| !input.is_valid()) {
            return Err(PlayerStateArchiveError::InvalidArchive);
        }
        if self
            .mouse_data
            .as_ref()
            .is_some_and(|mouse_data| !mouse_data.is_valid())
        {
            return Err(PlayerStateArchiveError::InvalidArchive);
        }
        if self.mouse_data.as_ref().is_some_and(|mouse_data| {
            mouse_data.detached_root_node_ids().any(|node_id| {
                !self.root_nodes.contains(&node_id)
                    || !self.nodes.iter().any(|node| {
                        node.id == node_id
                            && (matches!(
                                node.type_tag.as_str(),
                                "avm1.display_object.v1" | "avm1.button.v1" | "avm1.edit_text.v1"
                            ) || (node.type_tag.starts_with("ruffle.avm2.")
                                && node.type_tag.ends_with("stage_object.v1")))
                    })
            }) || mouse_data
                .detached_path_targets()
                .iter()
                .any(|(path, node_id)| {
                    !detached_archive_path_is_consistent(path, *node_id, &self.nodes)
                })
        }) {
            return Err(PlayerStateArchiveError::InvalidArchive);
        }
        if self
            .drag_object
            .as_ref()
            .is_some_and(|drag_object| !drag_object.is_valid())
        {
            return Err(PlayerStateArchiveError::InvalidArchive);
        }
        if self.drag_object.as_ref().is_some_and(|drag_object| {
            drag_object.target_node_id.is_some_and(|node_id| {
                !self.root_nodes.contains(&node_id)
                    || !self.nodes.iter().any(|node| {
                        node.id == node_id
                            && (matches!(
                                node.type_tag.as_str(),
                                "avm1.display_object.v1" | "avm1.button.v1" | "avm1.edit_text.v1"
                            ) || (node.type_tag.starts_with("ruffle.avm2.")
                                && node.type_tag.ends_with("stage_object.v1")))
                    })
                    || !detached_archive_path_is_consistent(
                        &drag_object.target,
                        node_id,
                        &self.nodes,
                    )
            })
        }) {
            return Err(PlayerStateArchiveError::InvalidArchive);
        }
        if self.audio_manager.as_ref().is_some_and(|audio| {
            audio.active_sounds.iter().any(|sound| {
                !sound.is_valid()
                    || sound.sound_channel_node.is_some_and(|node_id| {
                        !self.root_nodes.contains(&node_id)
                            || !self.nodes.iter().any(|node| {
                                node.id == node_id
                                    && node.type_tag == "ruffle.avm2.sound_channel_object.v1"
                            })
                    })
                    || sound.sound_object_node.is_some_and(|node_id| {
                        !self.root_nodes.contains(&node_id)
                            || self
                                .nodes
                                .iter()
                                .find(|node| {
                                    node.id == node_id
                                        && node.type_tag == "ruffle.avm2.sound_object.v1"
                                })
                                .and_then(|node| {
                                    SoundAssetSnapshot::from_json_value(&node.payload["asset"])
                                })
                                .is_none_or(|asset| {
                                    asset.compression != sound.asset.compression
                                        || asset.sample_rate != sound.asset.sample_rate
                                        || asset.is_stereo != sound.asset.is_stereo
                                        || asset.is_16_bit != sound.asset.is_16_bit
                                        || asset.data != sound.asset.data
                                        || asset.num_sample_frames != sound.asset.num_sample_frames
                                        || asset.skip_sample_frames
                                            != sound.asset.skip_sample_frames
                                })
                    })
                    || sound.avm1_sound_node.is_some_and(|node_id| {
                        !self.root_nodes.contains(&node_id)
                            || !self.nodes.iter().any(|node| {
                                node.id == node_id
                                    && node.type_tag == "avm1.object.v1"
                                    && node.payload["native"] == "sound"
                                    && node.payload["native_value"]["has_source"]
                                        .as_bool()
                                        .unwrap_or(false)
                                    && node.payload["native_value"]["has_instance"]
                                        .as_bool()
                                        .unwrap_or(false)
                            })
                            || (self.version >= 51
                                && !audio.avm1_sound_sources.iter().any(|source| {
                                    source.asset == sound.asset
                                        && source.wrapper_nodes.contains(&node_id)
                                }))
                    })
            })
        }) {
            return Err(PlayerStateArchiveError::InvalidArchive);
        }
        if self.current_context_menu.as_ref().is_some_and(|menu| {
            !menu.is_valid()
                || !menu.has_valid_node_types(&self.nodes)
                || menu.root_node_ids().iter().any(|node_id| {
                    !self.nodes.iter().any(|node| node.id == *node_id)
                        || !self.root_nodes.contains(node_id)
                })
        }) {
            return Err(PlayerStateArchiveError::InvalidArchive);
        }
        if self.audio_manager.as_ref().is_some_and(|audio| {
            audio.active_sounds.len() + audio.timeline_streams.len()
                > crate::backend::audio::AudioManager::MAX_SOUNDS
                || audio
                    .timeline_streams
                    .iter()
                    .enumerate()
                    .any(|(index, stream)| {
                        !stream.is_valid()
                            || audio.timeline_streams[..index]
                                .iter()
                                .any(|previous| previous.display_path == stream.display_path)
                    })
        }) {
            return Err(PlayerStateArchiveError::InvalidArchive);
        }
        if self.audio_manager.as_ref().is_some_and(|audio| {
            let mut source_ids = std::collections::HashSet::new();
            let mut source_nodes = std::collections::HashSet::new();
            audio.avm1_sound_sources.iter().any(|source| {
                source.source_id == 0
                    || !source_ids.insert(source.source_id)
                    || !source.asset.is_valid()
                    || source.wrapper_nodes.is_empty()
                    || source.wrapper_nodes.iter().any(|node_id| {
                        !source_nodes.insert(*node_id)
                            || !self.nodes.iter().any(|node| {
                                node.id == *node_id
                                    && node.type_tag == "avm1.object.v1"
                                    && node.payload["native"] == "sound"
                                    && node.payload["native_value"]["has_source"]
                                        .as_bool()
                                        .unwrap_or(false)
                            })
                    })
            }) || (self.version >= 51
                && self.nodes.iter().any(|node| {
                    node.type_tag == "avm1.object.v1"
                        && node.payload["native"] == "sound"
                        && node.payload["native_value"]["has_source"]
                            .as_bool()
                            .unwrap_or(false)
                        && !source_nodes.contains(&node.id)
                }))
        }) {
            return Err(PlayerStateArchiveError::InvalidArchive);
        }
        for node in self
            .nodes
            .iter()
            .filter(|node| node.type_tag == "avm1.object.v1" && node.payload["native"] == "sound")
        {
            if self.version >= 81 && !node.payload["native_value"]["external"].is_null() {
                let external = &node.payload["native_value"]["external"];
                let transform = &external["transform"];
                let valid_transform = [
                    "volume",
                    "left_to_left",
                    "left_to_right",
                    "right_to_left",
                    "right_to_right",
                ]
                .into_iter()
                .all(|key| {
                    transform[key]
                        .as_i64()
                        .is_some_and(|value| i32::try_from(value).is_ok())
                });
                if external["will_autoplay"].as_bool().is_none()
                    || external["load_id"]
                        .as_u64()
                        .is_none_or(|value| u32::try_from(value).is_err())
                    || !valid_transform
                {
                    return Err(PlayerStateArchiveError::InvalidArchive);
                }
            }
            let has_source = node.payload["native_value"]["has_source"]
                .as_bool()
                .unwrap_or(false);
            let has_instance = node.payload["native_value"]["has_instance"]
                .as_bool()
                .unwrap_or(false);
            if has_source || has_instance {
                let Some(audio) = &self.audio_manager else {
                    return Err(PlayerStateArchiveError::InvalidArchive);
                };
                let linked_sounds = audio
                    .active_sounds
                    .iter()
                    .filter(|sound| sound.avm1_sound_node == Some(node.id))
                    .collect::<Vec<_>>();
                if (self.version < 51 && linked_sounds.is_empty())
                    || linked_sounds
                        .iter()
                        .any(|sound| sound.asset != linked_sounds[0].asset)
                {
                    return Err(PlayerStateArchiveError::InvalidArchive);
                }
            }
        }
        let mut shared_object_keys = std::collections::HashSet::new();
        if self.avm1_shared_objects.iter().any(|shared_object| {
            shared_object.key.is_empty()
                || !shared_object_keys.insert(shared_object.key.as_str())
                || !self.root_nodes.contains(&shared_object.node_id)
                || !self.nodes.iter().any(|node| {
                    node.id == shared_object.node_id
                        && node.type_tag == crate::avm1::OBJECT_SNAPSHOT_TYPE_TAG
                        && node.payload["native"] == "shared_object"
                        && node.payload["native_value"]["name"].as_str()
                            == Some(shared_object.key.as_str())
                })
        }) {
            return Err(PlayerStateArchiveError::InvalidArchive);
        }
        let mut shared_object_keys = std::collections::HashSet::new();
        if self.avm2_shared_objects.iter().any(|shared_object| {
            shared_object.key.is_empty()
                || !shared_object_keys.insert(shared_object.key.as_str())
                || !self.root_nodes.contains(&shared_object.node_id)
                || !self.nodes.iter().any(|node| {
                    node.id == shared_object.node_id
                        && node.type_tag == crate::avm2::player_state::SHARED_OBJECT_OBJECT_TYPE_TAG
                        && node.payload["kind"] == "shared_object"
                        && node.payload["name"].as_str() == Some(shared_object.key.as_str())
                })
        }) {
            return Err(PlayerStateArchiveError::InvalidArchive);
        }
        let mut orphan_roots = std::collections::HashSet::new();
        if self.avm2_orphan_roots.iter().any(|root| {
            !orphan_roots.insert(*root)
                || !self.nodes.iter().any(|node| {
                    node.id == *root
                        && matches!(
                            node.type_tag.as_str(),
                            "ruffle.avm2.movie_clip_stage_object.v1"
                                | "ruffle.avm2.loader_stage_object.v1"
                        )
                })
        }) {
            return Err(PlayerStateArchiveError::InvalidArchive);
        }

        if !self.avm2_domains.is_empty() {
            if self.avm2_domains.len() < 2
                || self.avm2_domains.iter().enumerate().any(|(index, domain)| {
                    domain.id != index as u32
                        || (!domain.live && domain.parent_id.is_some())
                        || (domain.live
                            && if index == 0 {
                                domain.parent_id.is_some()
                            } else {
                                !domain.parent_id.is_some_and(|parent| {
                                    parent < domain.id
                                        && self
                                            .avm2_domains
                                            .get(parent as usize)
                                            .is_some_and(|parent| parent.live)
                                })
                            })
                })
                || !self.avm2_domains[0].live
                || !self.avm2_domains[1].live
                || self.avm2_domains[1].parent_id != Some(0)
            {
                return Err(PlayerStateArchiveError::InvalidDomainRegistry);
            }
        }

        if !self.avm2_translation_units.is_empty()
            && (self.avm2_domains.is_empty()
                || self
                    .avm2_translation_units
                    .iter()
                    .enumerate()
                    .any(|(index, unit)| {
                        unit.id != index as u32
                            || (self.version >= 29 && unit.live && unit.class_count.is_none())
                            || (self.version >= 30 && unit.live && unit.abc_sha256.is_none())
                            || unit.abc_sha256.as_ref().is_some_and(|hash| {
                                hash.len() != 64
                                    || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                            })
                            || (unit.live
                                && !unit.domain_id.is_some_and(|domain_id| {
                                    self.avm2_domains
                                        .get(domain_id as usize)
                                        .is_some_and(|domain| domain.live)
                                }))
                            || (!unit.live
                                && (unit.domain_id.is_some()
                                    || unit.class_count.is_some()
                                    || unit.abc_sha256.is_some()))
                    }))
        {
            return Err(PlayerStateArchiveError::InvalidTranslationUnitRegistry);
        }

        let mut node_ids = std::collections::HashSet::with_capacity(self.nodes.len());
        for node in &self.nodes {
            if node.id.get() == 0 || !node_ids.insert(node.id) {
                return Err(PlayerStateArchiveError::DuplicateOrInvalidNodeId);
            }
            if node.type_tag.is_empty() {
                return Err(PlayerStateArchiveError::InvalidNodeTypeTag);
            }
            #[cfg(feature = "serde")]
            if node.type_tag == "ruffle.avm2.sound_object.v1"
                && SoundAssetSnapshot::from_json_value(&node.payload["asset"])
                    .is_none_or(|asset| !asset.is_valid())
            {
                return Err(PlayerStateArchiveError::InvalidArchive);
            }
        }
        let node_types = self
            .nodes
            .iter()
            .map(|node| (node.id, node.type_tag.as_str()))
            .collect::<HashMap<_, _>>();
        #[cfg(feature = "serde")]
        if self.nodes.iter().any(|node| {
            !node.payload["detached_display_tree"].is_null()
                && crate::avm1::display_tree_snapshot_object_ids(
                    &node.payload["detached_display_tree"],
                )
                .is_err()
        }) {
            return Err(PlayerStateArchiveError::InvalidArchive);
        }
        if self.avm1_runtime.as_ref().is_some_and(|runtime| {
            !runtime.validate_root_node_types(&node_types, &self.root_nodes)
                || !runtime.validate_display_path_dependencies()
        }) {
            return Err(PlayerStateArchiveError::InvalidSwfMovieData);
        }
        if self.root_nodes.is_empty() && !(self.avm1_runtime.is_some() && self.nodes.is_empty()) {
            return Err(PlayerStateArchiveError::MissingRoot);
        }
        if self.root_nodes.iter().any(|root| !node_ids.contains(root)) {
            return Err(PlayerStateArchiveError::DanglingReference);
        }
        let mut local_connection_roots = std::collections::HashSet::new();
        if self.local_connection_roots.iter().any(|root| {
            !local_connection_roots.insert(*root)
                || !self.root_nodes.contains(root)
                || self
                    .nodes
                    .iter()
                    .find(|node| node.id == *root)
                    .is_none_or(|node| {
                        node.payload["native"].as_str() != Some("local_connection")
                            || SnapshotString::from_json_value(&node.payload["native_value"])
                                .and_then(|name| name.to_wstring())
                                .is_none()
                    })
        }) {
            return Err(PlayerStateArchiveError::InvalidArchive);
        }
        if self.local_connection_messages.iter().any(|message| {
            !self.root_nodes.contains(&message.source)
                || self
                    .nodes
                    .iter()
                    .find(|node| node.id == message.source)
                    .is_none_or(|node| {
                        if message.source_domain_id.is_some() {
                            node.type_tag
                                != crate::avm2::player_state::LOCAL_CONNECTION_OBJECT_TYPE_TAG
                        } else {
                            node.payload["native"].as_str() != Some("local_connection")
                        }
                    })
                || message.source_domain_id.is_some_and(|domain_id| {
                    !self
                        .avm2_domains
                        .get(domain_id as usize)
                        .is_some_and(|domain| domain.id == domain_id && domain.live)
                })
                || match &message.kind {
                    LocalConnectionMessageArchiveKind::Failure => false,
                    LocalConnectionMessageArchiveKind::Message {
                        connection_name,
                        method_name,
                        arguments,
                    } => {
                        connection_name.to_wstring().is_none()
                            || method_name.to_wstring().is_none()
                            || !is_valid_local_connection_arguments(arguments)
                    }
                }
        }) {
            return Err(PlayerStateArchiveError::InvalidArchive);
        }
        let mut avm2_local_connection_roots = std::collections::HashSet::new();
        if self.avm2_local_connection_roots.iter().any(|listener| {
            !avm2_local_connection_roots.insert(listener.node_id)
                || !self.root_nodes.contains(&listener.node_id)
                || !self
                    .avm2_domains
                    .get(listener.domain_id as usize)
                    .is_some_and(|domain| domain.id == listener.domain_id && domain.live)
                || listener.name.to_wstring().is_none()
                || self
                    .nodes
                    .iter()
                    .find(|node| node.id == listener.node_id)
                    .is_none_or(|node| {
                        node.type_tag != crate::avm2::player_state::LOCAL_CONNECTION_OBJECT_TYPE_TAG
                    })
        }) {
            return Err(PlayerStateArchiveError::InvalidArchive);
        }
        let mut active_net_stream_roots = std::collections::HashSet::new();
        if self.active_net_stream_roots.iter().any(|root| {
            !active_net_stream_roots.insert(*root)
                || !self.root_nodes.contains(root)
                || self
                    .nodes
                    .iter()
                    .find(|node| node.id == *root)
                    .is_none_or(|node| {
                        let state = if node.payload["native"].as_str() == Some("net_stream") {
                            &node.payload["native_value"]
                        } else if node.type_tag
                            == crate::avm2::player_state::NET_STREAM_OBJECT_TYPE_TAG
                            && node.payload["kind"] == "net_stream"
                        {
                            &node.payload["stream_state"]
                        } else {
                            return true;
                        };
                        crate::streams::NetStreamArchiveState::from_json_value(state).is_none()
                    })
        }) {
            return Err(PlayerStateArchiveError::InvalidArchive);
        }
        let mut loader_handles = std::collections::HashSet::new();
        if self.movie_loaders.iter().any(|loader| {
            !loader_handles.insert(loader.handle)
                || loader
                    .movie_data
                    .is_some_and(|id| id.0 as usize >= self.swf_movies.len())
                || loader.default_domain_id.is_some_and(|domain_id| {
                    !self
                        .avm2_domains
                        .get(domain_id as usize)
                        .is_some_and(|domain| domain.live)
                })
                || loader.movie_domain_id.is_some_and(|domain_id| {
                    !self
                        .avm2_domains
                        .get(domain_id as usize)
                        .is_some_and(|domain| domain.live)
                })
                || match loader.vm_kind {
                    MovieLoaderVmKind::Avm1 => {
                        loader.default_domain_id.is_some()
                            || loader.movie_domain_id.is_some()
                            || match loader.status {
                                MovieLoaderArchiveStatus::Pending => {
                                    self.version < 96
                                        || loader.movie_data.is_some() != loader.started
                                        || loader.request.is_none()
                                }
                                MovieLoaderArchiveStatus::Parsing
                                | MovieLoaderArchiveStatus::Succeeded => {
                                    loader.movie_data.is_none()
                                        || loader.request.is_some()
                                        || loader.started
                                }
                                MovieLoaderArchiveStatus::Failed => {
                                    loader.request.is_some() || loader.started
                                }
                            }
                            || loader.target_display_path.as_ref().is_none_or(|path| {
                                path.segments.is_empty()
                                    || match path.anchor {
                                        DisplayObjectPathAnchor::Stage => {
                                            loader.target_detached_root_node.is_some()
                                        }
                                        DisplayObjectPathAnchor::DetachedRoot => {
                                            loader.target_detached_root_node.is_none()
                                        }
                                    }
                            })
                            || loader.base_clip_path.as_ref().is_none_or(|path| {
                                path.segments.is_empty()
                                    || match path.anchor {
                                        DisplayObjectPathAnchor::Stage => {
                                            loader.base_detached_root_node.is_some()
                                        }
                                        DisplayObjectPathAnchor::DetachedRoot => {
                                            loader.base_detached_root_node.is_none()
                                        }
                                    }
                            })
                            || [
                                loader.target_detached_root_node,
                                loader.base_detached_root_node,
                            ]
                            .into_iter()
                            .flatten()
                            .any(|node_id| {
                                !self.root_nodes.contains(&node_id)
                                    || !node_types.get(&node_id).is_some_and(|type_tag| {
                                        matches!(
                                            *type_tag,
                                            "avm1.display_object.v1"
                                                | "avm1.button.v1"
                                                | "avm1.edit_text.v1"
                                        )
                                    })
                            })
                            || loader.broadcaster_node.is_some_and(|node_id| {
                                !self.root_nodes.contains(&node_id)
                                    || node_types.get(&node_id) != Some(&"avm1.object.v1")
                            })
                    }
                    MovieLoaderVmKind::Avm2 => {
                        loader.default_domain_id.is_none()
                            || !(if loader.status == MovieLoaderArchiveStatus::Pending {
                                loader.request.is_some() && loader.movie_domain_id.is_none()
                            } else {
                                matches!(
                                    loader.status,
                                    MovieLoaderArchiveStatus::Parsing
                                        | MovieLoaderArchiveStatus::Succeeded
                                ) && loader.request.is_none()
                            })
                            || loader.target_display_path.is_some()
                            || loader.base_clip_path.is_some()
                            || loader.target_detached_root_node.is_some()
                            || loader.base_detached_root_node.is_some()
                            || loader.broadcaster_node.is_some()
                            || (loader.status != MovieLoaderArchiveStatus::Pending
                                && self.version >= 10
                                && loader.movie_data.is_some() != loader.movie_domain_id.is_some())
                            || (loader.status != MovieLoaderArchiveStatus::Pending
                                && self.version >= 10
                                && loader.movie_domain_id.is_some_and(|movie_domain_id| {
                                    loader.default_domain_id.is_some_and(|default_domain_id| {
                                        movie_domain_id != default_domain_id
                                            && self
                                                .avm2_domains
                                                .get(movie_domain_id as usize)
                                                .is_none_or(|movie_domain| {
                                                    movie_domain.parent_id
                                                        != Some(default_domain_id)
                                                })
                                    })
                                }))
                    }
                }
        }) {
            return Err(PlayerStateArchiveError::InvalidSwfMovieData);
        }
        let mut loader_info_handles = std::collections::HashSet::new();
        if self.loader_infos.iter().any(|info| {
            !loader_handles.contains(&info.handle)
                || !loader_info_handles.insert(info.handle)
                || info.has_display_root != info.target_display_path.is_some()
                || info
                    .movie_data
                    .is_some_and(|id| id.0 as usize >= self.swf_movies.len())
        }) {
            return Err(PlayerStateArchiveError::InvalidSwfMovieData);
        }
        if self.loader_callbacks.iter().any(|callback| {
            !loader_handles.contains(&callback.handle)
                || callback.display_root.is_some_and(|root| {
                    !node_ids.contains(&root) || !self.root_nodes.contains(&root)
                })
        }) {
            return Err(PlayerStateArchiveError::InvalidSwfMovieData);
        }
        if let Some(timers) = &self.timers {
            if !timers.validate_archive_edges(&node_types) {
                return Err(PlayerStateArchiveError::InvalidSwfMovieData);
            }
            if timers
                .root_node_ids()
                .iter()
                .any(|root| !node_ids.contains(root) || !self.root_nodes.contains(root))
            {
                return Err(PlayerStateArchiveError::DanglingReference);
            }
        }
        if self.nodes.iter().any(|node| {
            node.strong_refs
                .iter()
                .chain(node.weak_refs.iter())
                .any(|reference| !node_ids.contains(reference))
        }) {
            return Err(PlayerStateArchiveError::DanglingReference);
        }
        Ok(())
    }

    /// Add a dynamic parsed movie to the archive and return its stable table ID.
    /// Repeated references to equal movie data share one table entry.
    pub fn add_swf_movie_data(
        &mut self,
        snapshot: SwfMovieDataSnapshot,
    ) -> Result<SwfMovieDataId, PlayerStateArchiveError> {
        if let Some(index) = self
            .swf_movies
            .iter()
            .position(|existing| *existing == snapshot)
        {
            return Ok(SwfMovieDataId(index as u32));
        }
        let id = u32::try_from(self.swf_movies.len())
            .map_err(|_| PlayerStateArchiveError::InvalidSwfMovieData)?;
        self.swf_movies.push(snapshot);
        Ok(SwfMovieDataId(id))
    }

    /// Add a Loader record; duplicate SlotMap handles are rejected.
    pub fn add_movie_loader(
        &mut self,
        record: MovieLoaderArchiveRecord,
    ) -> Result<(), PlayerStateArchiveError> {
        if self
            .movie_loaders
            .iter()
            .any(|existing| existing.handle == record.handle)
        {
            return Err(PlayerStateArchiveError::InvalidSwfMovieData);
        }
        if record
            .movie_data
            .is_some_and(|id| id.0 as usize >= self.swf_movies.len())
        {
            return Err(PlayerStateArchiveError::InvalidSwfMovieData);
        }
        self.movie_loaders.push(record);
        Ok(())
    }

    /// Add intrinsic LoaderInfo state; duplicate owning handles are rejected.
    pub fn add_loader_info(
        &mut self,
        record: LoaderInfoArchiveRecord,
    ) -> Result<(), PlayerStateArchiveError> {
        if !self
            .movie_loaders
            .iter()
            .any(|loader| loader.handle == record.handle)
            || self
                .loader_infos
                .iter()
                .any(|info| info.handle == record.handle)
            || record
                .movie_data
                .is_some_and(|id| id.0 as usize >= self.swf_movies.len())
        {
            return Err(PlayerStateArchiveError::InvalidSwfMovieData);
        }
        self.loader_infos.push(record);
        Ok(())
    }

    /// Add a deferred callback record, requiring its owning loader handle.
    pub fn add_loader_callback(
        &mut self,
        record: LoaderCallbackArchiveRecord,
    ) -> Result<(), PlayerStateArchiveError> {
        if !self
            .movie_loaders
            .iter()
            .any(|loader| loader.handle == record.handle)
        {
            return Err(PlayerStateArchiveError::InvalidSwfMovieData);
        }
        if record
            .display_root
            .is_some_and(|root| !self.root_nodes.contains(&root))
        {
            return Err(PlayerStateArchiveError::DanglingReference);
        }
        self.loader_callbacks.push(record);
        Ok(())
    }

    /// Cold-reconstruct a movie table entry before rebinding runtime roots.
    pub fn restore_swf_movie_data(
        &self,
        id: SwfMovieDataId,
    ) -> Result<SwfMovieData, PlayerStateArchiveError> {
        let snapshot = self
            .swf_movies
            .get(id.0 as usize)
            .cloned()
            .ok_or(PlayerStateArchiveError::InvalidSwfMovieData)?;
        SwfMovieData::from_snapshot(snapshot)
            .map_err(|_| PlayerStateArchiveError::InvalidSwfMovieData)
    }

    /// Reject a snapshot that belongs to a different source SWF.
    pub fn validate_swf(&self, swf_sha256: &str) -> Result<(), PlayerStateArchiveError> {
        self.validate()?;
        if self.swf_sha256.eq_ignore_ascii_case(swf_sha256) {
            Ok(())
        } else {
            Err(PlayerStateArchiveError::SwfMismatch)
        }
    }

    /// Serialize the validated archive to JSON bytes.
    #[cfg(feature = "serde")]
    pub fn to_json(&self) -> Result<Vec<u8>, PlayerStateArchiveError> {
        self.validate()?;
        serde_json::to_vec(self).map_err(|_| PlayerStateArchiveError::InvalidArchive)
    }

    /// Parse and validate JSON bytes from an engine-native state file.
    #[cfg(feature = "serde")]
    pub fn from_json(bytes: &[u8]) -> Result<Self, PlayerStateArchiveError> {
        if bytes.len() > 512 * 1024 * 1024 {
            return Err(PlayerStateArchiveError::ArchiveTooLarge);
        }
        let archive: Self =
            serde_json::from_slice(bytes).map_err(|_| PlayerStateArchiveError::InvalidArchive)?;
        archive.validate()?;
        Ok(archive)
    }
}

fn is_valid_local_connection_arguments(bytes: &[u8]) -> bool {
    flash_lso::read::Reader::default()
        .parse(bytes)
        .is_ok_and(|lso| lso.header.format_version == flash_lso::types::AMFVersion::AMF0)
}

/// Cycle-safe writer for typed runtime graph records.
///
/// `begin_node` writes a placeholder before the caller visits child fields.
/// A recursive back-edge therefore receives the existing ID rather than
/// recursing forever. Callers fill the type payload and edge lists afterward.
#[derive(Debug)]
pub struct PlayerStateGraphBuilder {
    archive: PlayerStateArchive,
    ids: GcNodeIds,
    node_positions: HashMap<NodeId, usize>,
    pending_nodes: std::collections::HashSet<NodeId>,
    native_callable_nodes: HashMap<Vec<usize>, NodeId>,
    bitmap_data_snapshots: HashMap<usize, serde_json::Value>,
    avm1_sound_sources: Vec<(NodeId, crate::backend::audio::SoundHandle)>,
    stage3d_objects: Option<Vec<Stage3DObjectArchiveRecord>>,
}

impl PlayerStateGraphBuilder {
    /// Start a deterministic graph walk for one paused player snapshot.
    pub fn new(swf_sha256: impl Into<String>, header: PlayerStateHeader) -> Self {
        Self {
            archive: PlayerStateArchive::new(swf_sha256, header),
            ids: GcNodeIds::default(),
            node_positions: HashMap::new(),
            pending_nodes: std::collections::HashSet::new(),
            native_callable_nodes: HashMap::new(),
            bitmap_data_snapshots: HashMap::new(),
            avm1_sound_sources: Vec::new(),
            stage3d_objects: None,
        }
    }

    /// Intern a pointer, creating a placeholder record on first graph visit.
    pub fn begin_node<'gc, T: ?Sized + 'gc>(
        &mut self,
        pointer: Gc<'gc, T>,
        type_tag: impl Into<String>,
    ) -> Result<(NodeId, bool), PlayerStateGraphError> {
        let id = self.ids.intern(pointer)?;
        let type_tag = type_tag.into();
        if let Some(position) = self.node_positions.get(&id).copied() {
            if self.archive.nodes[position].type_tag != type_tag {
                return Err(PlayerStateGraphError::TypeTagMismatch);
            }
            return Ok((id, false));
        }

        let position = self.archive.nodes.len();
        self.archive.nodes.push(RuntimeNodeRecord {
            id,
            type_tag,
            payload: serde_json::Value::Null,
            strong_refs: Vec::new(),
            weak_refs: Vec::new(),
        });
        self.node_positions.insert(id, position);
        self.pending_nodes.insert(id);
        Ok((id, true))
    }

    /// Intern a strong reference without beginning its payload traversal.
    pub fn strong_ref<'gc, T: ?Sized + 'gc>(
        &mut self,
        pointer: Gc<'gc, T>,
    ) -> Result<NodeId, PlayerStateGraphError> {
        Ok(self.ids.intern(pointer)?)
    }

    /// Intern a weak edge, omitting it if its target has already been collected.
    pub fn weak_ref<'gc, T: ?Sized + 'gc>(
        &mut self,
        pointer: GcWeak<'gc, T>,
    ) -> Result<Option<NodeId>, PlayerStateGraphError> {
        Ok(self.ids.intern_weak(pointer)?)
    }

    /// Register a strong root held directly by the player/arena root.
    pub fn add_root(&mut self, id: NodeId) {
        if !self.archive.root_nodes.contains(&id) {
            self.archive.root_nodes.push(id);
        }
    }

    /// Attach AVM1 interpreter state captured during this same graph traversal.
    pub fn set_avm1_runtime(&mut self, snapshot: Avm1RuntimeSnapshot) {
        self.archive.avm1_runtime = Some(snapshot);
    }

    /// Attach audio manager state before final graph validation.
    pub fn set_audio_manager(&mut self, snapshot: AudioManagerSnapshot) {
        self.archive.audio_manager = Some(snapshot);
    }

    /// Attach Stage3D and Context3D state before final graph validation.
    pub fn set_stage3d_objects(&mut self, stage3d_objects: Vec<Stage3DObjectArchiveRecord>) {
        self.stage3d_objects = Some(stage3d_objects);
    }

    /// Associate one AVM1 Sound graph node with its live registered source.
    pub fn register_avm1_sound_source(
        &mut self,
        node_id: NodeId,
        sound: crate::backend::audio::SoundHandle,
    ) -> Result<(), PlayerStateGraphError> {
        if let Some((_, existing)) = self
            .avm1_sound_sources
            .iter()
            .find(|(existing_node, _)| *existing_node == node_id)
        {
            return if *existing == sound {
                Ok(())
            } else {
                Err(PlayerStateGraphError::UnsupportedRuntimeNode)
            };
        }
        self.avm1_sound_sources.push((node_id, sound));
        Ok(())
    }

    /// Return AVM1 Sound sources discovered while walking the object graph.
    pub fn avm1_sound_sources(&self) -> &[(NodeId, crate::backend::audio::SoundHandle)] {
        &self.avm1_sound_sources
    }

    /// Add parsed dynamic SWF data to this archive and return its stable ID.
    pub fn add_swf_movie_data(
        &mut self,
        snapshot: SwfMovieDataSnapshot,
    ) -> Result<SwfMovieDataId, PlayerStateArchiveError> {
        self.archive.add_swf_movie_data(snapshot)
    }

    /// List node IDs emitted so far with a stable type tag.
    pub fn node_ids_with_type_tag(&self, type_tag: &'static str) -> Vec<NodeId> {
        self.archive
            .nodes
            .iter()
            .filter(|record| record.type_tag == type_tag)
            .map(|record| record.id)
            .collect()
    }

    /// Return a completed or in-progress node payload by stable ID.
    #[cfg(feature = "serde")]
    pub(crate) fn node_payload(&self, id: NodeId) -> Option<&serde_json::Value> {
        self.node_positions
            .get(&id)
            .and_then(|position| self.archive.nodes.get(*position))
            .map(|record| &record.payload)
    }

    /// Return the type tag already assigned to a pointer, if it is in this graph.
    pub fn existing_type_tag<'gc, T: ?Sized + 'gc>(&self, pointer: Gc<'gc, T>) -> Option<&str> {
        let id = self.ids.lookup(pointer)?;
        let position = self.node_positions.get(&id)?;
        Some(self.archive.nodes[*position].type_tag.as_str())
    }

    /// Resolve the already-interned ID for a pointer.
    pub fn existing_node_id<'gc, T: ?Sized + 'gc>(&self, pointer: Gc<'gc, T>) -> Option<NodeId> {
        self.ids.lookup(pointer)
    }

    /// Register a canonical target-player alias for a native AVM1 executable.
    /// The identity is process-local and never enters the serialized archive.
    pub fn register_native_callable(&mut self, identity: Vec<usize>, node_id: NodeId) {
        self.native_callable_nodes
            .entry(identity)
            .or_insert(node_id);
    }

    /// Find the canonical archived callable node for a source-player executable.
    pub fn native_callable_node(&self, identity: &[usize]) -> Option<NodeId> {
        self.native_callable_nodes.get(identity).copied()
    }

    /// Cache renderer-synchronized BitmapData pixels for this graph walk.
    pub(crate) fn register_bitmap_data_snapshot<'gc>(
        &mut self,
        pointer: Gc<'gc, ()>,
        payload: serde_json::Value,
    ) {
        self.bitmap_data_snapshots
            .insert(Gc::as_ptr(pointer) as usize, payload);
    }

    /// Get the renderer-synchronized BitmapData payload captured before graph traversal.
    pub(crate) fn bitmap_data_snapshot<'gc>(
        &self,
        pointer: Gc<'gc, ()>,
    ) -> Option<&serde_json::Value> {
        self.bitmap_data_snapshots
            .get(&(Gc::as_ptr(pointer) as usize))
    }

    /// Return a completed node's strong edges in serialized order.
    pub fn strong_refs_for_node(&self, id: NodeId) -> Option<&[NodeId]> {
        let position = self.node_positions.get(&id)?;
        Some(&self.archive.nodes[*position].strong_refs)
    }

    /// Add a pre-resolvable runtime object as an external alias node.
    pub fn register_external_node<'gc, T: ?Sized + 'gc>(
        &mut self,
        pointer: Gc<'gc, T>,
        type_tag: &'static str,
        payload: serde_json::Value,
    ) -> Result<NodeId, PlayerStateGraphError> {
        let (id, is_new) = self.begin_node(pointer, type_tag)?;
        if is_new {
            self.complete_node(id, payload, Vec::new(), Vec::new())?;
        }
        Ok(id)
    }

    /// Complete one placeholder after recursively visiting its fields.
    pub fn complete_node(
        &mut self,
        id: NodeId,
        payload: serde_json::Value,
        strong_refs: Vec<NodeId>,
        weak_refs: Vec<NodeId>,
    ) -> Result<(), PlayerStateGraphError> {
        let Some(position) = self.node_positions.get(&id).copied() else {
            return Err(PlayerStateGraphError::UnknownNode);
        };
        if !self.pending_nodes.remove(&id) {
            return Err(PlayerStateGraphError::NodeAlreadyCompleted);
        }
        let node = &mut self.archive.nodes[position];
        node.payload = payload;
        node.strong_refs = strong_refs;
        node.weak_refs = weak_refs;
        Ok(())
    }

    /// Validate the graph and return the completed archive.
    pub fn finish(self) -> Result<PlayerStateArchive, PlayerStateGraphError> {
        if !self.pending_nodes.is_empty() {
            return Err(PlayerStateGraphError::IncompleteNodes);
        }
        let mut archive = self.archive;
        if let Some(stage3d_objects) = self.stage3d_objects {
            archive.stage3d_objects = stage3d_objects;
        }
        archive.validate()?;
        Ok(archive)
    }
}

/// Failure while constructing a cycle-safe player-state graph.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PlayerStateGraphError {
    /// GC allocation identity space was exhausted.
    #[error(transparent)]
    NodeIdExhausted(#[from] NodeIdExhausted),
    /// The same GC allocation was visited through incompatible typed wrappers.
    #[error("one GC allocation was assigned conflicting snapshot type tags")]
    TypeTagMismatch,
    /// This runtime-node kind does not have a complete serializer yet.
    #[error("runtime node kind is not yet supported by the player-state serializer")]
    UnsupportedRuntimeNode,
    /// A Ruffle-native or table-native AVM1 callable cannot be recreated from SWF bytecode.
    #[error("native AVM1 callable is not yet supported by the player-state serializer")]
    UnsupportedNativeCallable,
    /// A node was completed without a matching placeholder.
    #[error("runtime-node completion referenced an unknown node")]
    UnknownNode,
    /// The same node payload was completed more than once.
    #[error("runtime node was completed more than once")]
    NodeAlreadyCompleted,
    /// One or more node placeholders were not populated.
    #[error("runtime graph contains incomplete node placeholders")]
    IncompleteNodes,
    /// Final archive validation failed.
    #[error(transparent)]
    InvalidArchive(#[from] PlayerStateArchiveError),
}

/// Type-specific hooks used by the two-pass graph restorer.
///
/// `allocate_shell` must create a valid instance with all graph edges empty.
/// `restore_edges` runs only after every shell has been allocated and may then
/// resolve cyclic references through `RestoredPlayerGraph`. The arena lifetime
/// lets Player-local codecs retain preloaded class handles for typed shells.
pub trait PlayerStateNodeCodec<'gc> {
    /// Stable archive tag for the runtime node kind.
    fn type_tag(&self) -> &'static str;

    /// Allocate one valid, edge-empty GC shell from its scalar payload.
    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError>;

    /// Populate references after all node shells exist.
    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError>;
}

/// Typed shell table returned by the two-pass restorer.
pub struct RestoredPlayerGraph<'gc> {
    nodes: HashMap<NodeId, Gc<'gc, ()>>,
    type_tags: HashMap<NodeId, &'static str>,
    roots: Vec<NodeId>,
}

impl<'gc> RestoredPlayerGraph<'gc> {
    /// Return the strong root IDs in archive order.
    pub fn roots(&self) -> &[NodeId] {
        &self.roots
    }

    /// Return an erased shell by snapshot ID.
    pub fn get_erased(&self, id: NodeId) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        self.nodes
            .get(&id)
            .copied()
            .ok_or(PlayerStateRestoreError::MissingNode)
    }

    /// Return the stable codec tag attached to a restored node.
    pub fn type_tag(&self, id: NodeId) -> Option<&'static str> {
        self.type_tags.get(&id).copied()
    }

    /// Cast a shell to the type registered by its codec.
    ///
    /// # Safety
    ///
    /// `T` must be the exact allocation type used by the codec whose tag is
    /// `expected_tag`. The tag check prevents accidental mismatches between
    /// archive records and registered codecs, but cannot prove a caller chose
    /// the correct Rust `T` for that tag.
    pub unsafe fn resolve_typed<T: 'gc>(
        &self,
        id: NodeId,
        expected_tag: &'static str,
    ) -> Result<Gc<'gc, T>, PlayerStateRestoreError> {
        if self.type_tags.get(&id).copied() != Some(expected_tag) {
            return Err(PlayerStateRestoreError::NodeTypeMismatch);
        }
        let erased = self.get_erased(id)?;
        // SAFETY: the caller guarantees `T` is the allocation type associated
        // with `expected_tag`; the per-node tag was validated above.
        Ok(unsafe { Gc::cast(erased) })
    }
}

/// Allocate all shells, then resolve every strong and weak edge in a second pass.
///
/// `rooted_shells` must be a vector stored in a live GC root (normally a
/// temporary field on `GcRootData`) for the duration of this call. Keeping the
/// shells there prevents collection while the first pass allocates later nodes.
pub fn restore_player_state_graph<'gc>(
    archive: &PlayerStateArchive,
    mc: &Mutation<'gc>,
    rooted_shells: &mut Vec<Gc<'gc, ()>>,
    codecs: &[&dyn PlayerStateNodeCodec<'gc>],
) -> Result<RestoredPlayerGraph<'gc>, PlayerStateRestoreError> {
    archive.validate()?;
    let mut codec_by_tag = HashMap::with_capacity(codecs.len());
    for codec in codecs {
        if codec_by_tag.insert(codec.type_tag(), *codec).is_some() {
            return Err(PlayerStateRestoreError::DuplicateCodecTag);
        }
    }

    let mut nodes = HashMap::with_capacity(archive.nodes.len());
    let mut type_tags = HashMap::with_capacity(archive.nodes.len());
    for record in &archive.nodes {
        let codec = codec_by_tag
            .get(record.type_tag.as_str())
            .ok_or(PlayerStateRestoreError::UnknownNodeType)?;
        let shell = codec.allocate_shell(mc, &record.payload)?;
        rooted_shells.push(shell);
        nodes.insert(record.id, shell);
        type_tags.insert(record.id, codec.type_tag());
    }

    let graph = RestoredPlayerGraph {
        nodes,
        type_tags,
        roots: archive.root_nodes.clone(),
    };
    for record in &archive.nodes {
        let codec = codec_by_tag
            .get(record.type_tag.as_str())
            .ok_or(PlayerStateRestoreError::UnknownNodeType)?;
        codec
            .restore_edges(mc, graph.get_erased(record.id)?, record, &graph)
            .map_err(|error| {
                eprintln!("restore edges failed for {}: {error:?}", record.type_tag);
                error
            })?;
    }
    Ok(graph)
}

/// Failure while restoring a typed runtime graph.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PlayerStateRestoreError {
    /// Archive validation failed.
    #[error(transparent)]
    InvalidArchive(#[from] PlayerStateArchiveError),
    /// No codec was registered for a node's type tag.
    #[error("unknown runtime-node codec tag")]
    UnknownNodeType,
    /// Multiple codecs registered the same tag.
    #[error("duplicate runtime-node codec tag")]
    DuplicateCodecTag,
    /// Codec asked for a node ID absent from the validated archive.
    #[error("runtime graph is missing a referenced node")]
    MissingNode,
    /// A typed cast was requested with a tag different from the node's codec tag.
    #[error("runtime-node type tag does not match requested restore type")]
    NodeTypeMismatch,
    /// A codec rejected a payload or edge layout.
    #[error("runtime-node payload or references are invalid")]
    InvalidNodeData,
    /// Restore would overwrite or lose unsupported baseline runtime state.
    #[error("restore target has unsupported runtime state changes")]
    UnsupportedRuntimeNode,
}

/// Validation failures for a Ruffle-native state archive.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PlayerStateArchiveError {
    /// Format marker or schema version is unsupported.
    #[error("unsupported Ruffle player-state archive format")]
    UnsupportedFormat,
    /// Source hash is not a 64-digit hexadecimal SHA-256.
    #[error("invalid SWF SHA-256 in player-state archive")]
    InvalidSwfHash,
    /// The RNG seed and draw count do not describe a valid checkpoint cursor.
    #[error("state archive contains an invalid AVM1 RNG cursor")]
    InvalidRngState,
    /// AVM2 domain IDs, liveness, or parent links are inconsistent.
    #[error("invalid AVM2 ApplicationDomain registry in player-state archive")]
    InvalidDomainRegistry,
    /// AVM2 TranslationUnit IDs or owning domains are inconsistent.
    #[error("invalid AVM2 TranslationUnit registry in player-state archive")]
    InvalidTranslationUnitRegistry,
    /// Node IDs are zero or repeated.
    #[error("duplicate or invalid node ID in player-state archive")]
    DuplicateOrInvalidNodeId,
    /// A node record has no type tag.
    #[error("runtime node is missing its serializer type tag")]
    InvalidNodeTypeTag,
    /// A strong or weak edge points to a missing node record.
    #[error("dangling runtime-node reference in player-state archive")]
    DanglingReference,
    /// Archive has no strong root from which to reconstruct the runtime.
    #[error("player-state archive has no runtime roots")]
    MissingRoot,
    /// The archive source SWF hash does not match the requested movie.
    #[error("player-state archive belongs to a different SWF")]
    SwfMismatch,
    /// Serialized input is larger than the bounded native state-file size.
    #[error("player-state archive exceeds the 512 MiB size limit")]
    ArchiveTooLarge,
    /// JSON is malformed or cannot be encoded.
    #[error("invalid player-state archive JSON")]
    InvalidArchive,
    /// Dynamic SWF movie table ID or reconstructed movie payload is invalid.
    #[error("invalid dynamic SWF movie data in player-state archive")]
    InvalidSwfMovieData,
    /// Runtime roots contain host context that cannot yet be recreated safely.
    #[error("runtime state cannot be archived safely")]
    UnsupportedRuntimeNode,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PlayerBuilder;
    use crate::tag_utils::SwfMovieData;
    use gc_arena::arena::rootless_mutate;
    use gc_arena::{Arena, Collect, Gc, RefLock, Rootable};

    #[cfg(feature = "serde")]
    #[test]
    fn archive_round_trips_and_cold_reconstructs_dynamic_swf_table() {
        let input = [
            b'F', b'W', b'S', 10, 16, 0, 0, 0, 0x08, 0x00, 0x00, 0x18, 0x01, 0x00, 0x00, 0x00,
        ];
        let movie = SwfMovieData::from_data(
            &input,
            "https://example.invalid/dynamic.swf".to_owned(),
            Some("https://example.invalid/loader.swf".to_owned()),
            Some(ruffle_common::tag_utils::LoadBytesInfo {
                loader_sandbox_type: ruffle_common::sandbox::SandboxType::Remote,
            }),
        )
        .unwrap();
        let snapshot = movie.snapshot().unwrap();
        let player = PlayerBuilder::new()
            .with_movie(SwfMovieData::empty(10, None))
            .with_autoplay(false)
            .build();
        let header = player.lock().unwrap().snapshot_state_header().unwrap();
        let mut archive = PlayerStateArchive::new("a".repeat(64), header);
        let root = NodeId::from_u32(1).unwrap();
        archive.nodes.push(RuntimeNodeRecord {
            id: root,
            type_tag: "test_root".to_owned(),
            payload: serde_json::Value::Null,
            strong_refs: Vec::new(),
            weak_refs: Vec::new(),
        });
        archive.root_nodes.push(root);

        let movie_id = archive.add_swf_movie_data(snapshot.clone()).unwrap();
        assert_eq!(movie_id.get(), 0);
        assert_eq!(archive.add_swf_movie_data(snapshot).unwrap(), movie_id);
        let bytes = archive.to_json().unwrap();
        let cold_archive = PlayerStateArchive::from_json(&bytes).unwrap();
        let restored = cold_archive.restore_swf_movie_data(movie_id).unwrap();

        assert_eq!(restored.data(), movie.data());
        assert_eq!(restored.url(), movie.url());
        assert_eq!(restored.loader_url(), movie.loader_url());
        assert_eq!(restored.is_from_bytes(), movie.is_from_bytes());
        assert_eq!(restored.sandbox_type(), movie.sandbox_type());

        let mut schema_10_json = serde_json::to_value(&cold_archive).unwrap();
        schema_10_json["version"] = serde_json::json!(10);
        let schema_10 =
            PlayerStateArchive::from_json(&serde_json::to_vec(&schema_10_json).unwrap()).unwrap();
        assert_eq!(schema_10.swf_movies.len(), cold_archive.swf_movies.len());

        let mut legacy_json = serde_json::to_value(&cold_archive).unwrap();
        let legacy_object = legacy_json.as_object_mut().unwrap();
        legacy_object.insert("version".to_owned(), serde_json::json!(8));
        legacy_object.remove("swf_movies");
        let legacy =
            PlayerStateArchive::from_json(&serde_json::to_vec(&legacy_json).unwrap()).unwrap();
        assert!(legacy.swf_movies.is_empty());
    }

    #[test]
    fn strong_and_weak_references_share_snapshot_identity() {
        rootless_mutate(|mc| {
            let first = Gc::new(mc, 10_u32);
            let second = Gc::new(mc, 20_u32);
            let weak_first = Gc::downgrade(first);
            let mut ids = GcNodeIds::default();

            let first_id = ids.intern(first).unwrap();
            assert_eq!(ids.intern(first).unwrap(), first_id);
            assert_eq!(ids.intern_weak(weak_first).unwrap(), Some(first_id));
            assert_ne!(ids.intern(second).unwrap(), first_id);
            assert_eq!(ids.len(), 2);
        });
    }

    #[test]
    fn player_state_header_restores_deterministic_scheduler_fields_paused() {
        let player = PlayerBuilder::new()
            .with_movie(SwfMovieData::empty(10, None))
            .with_autoplay(false)
            .build();
        let mut player = player.lock().unwrap();
        let header = player.snapshot_state_header().unwrap();
        player.set_is_playing(true);
        player.restore_state_header(&header).unwrap();

        assert!(!player.is_playing());
        let restored = player.snapshot_state_header().unwrap();
        assert_eq!(restored.frames_advanced_total, header.frames_advanced_total);
        assert_eq!(restored.current_frame, header.current_frame);
        assert_eq!(restored.frame_rate, header.frame_rate);
        assert_eq!(restored.frame_accumulator_ms, header.frame_accumulator_ms);
        assert_eq!(restored.time_offset, header.time_offset);
        assert_eq!(restored.forced_frame_rate, header.forced_frame_rate);
        assert_eq!(
            restored.time_til_next_timer_ms,
            header.time_til_next_timer_ms
        );
        assert_eq!(
            restored.actions_since_timeout_check,
            header.actions_since_timeout_check
        );
        assert_eq!(restored.rng, header.rng);
        assert_eq!(restored.player_version, header.player_version);
        assert!(restored.wall_clock_elapsed_ms >= header.wall_clock_elapsed_ms);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn state_archive_round_trips_typed_nodes_and_references() {
        rootless_mutate(|mc| {
            let node = Gc::new(mc, 1_u8);
            let id = GcNodeIds::default().intern(node).unwrap();
            let header = PlayerStateHeader {
                version: PLAYER_STATE_HEADER_VERSION,
                player_version: Some(crate::DEFAULT_PLAYER_VERSION.into()),
                frames_advanced_total: 17,
                current_frame: Some(4),
                frame_rate: 12.0,
                frame_accumulator_ms: 3.5,
                time_offset: 2,
                wall_clock_elapsed_ms: 1200,
                forced_frame_rate: false,
                time_til_next_timer_ms: Some(8.0),
                actions_since_timeout_check: 9,
                rng: AvmRngState::new(Some(123), 7),
            };
            let mut archive = PlayerStateArchive::new("a".repeat(64), header);
            archive.root_nodes.push(id);
            archive.nodes.push(RuntimeNodeRecord {
                id,
                type_tag: "test.u8.v1".to_owned(),
                payload: serde_json::json!({"value": 1}),
                strong_refs: Vec::new(),
                weak_refs: Vec::new(),
            });

            let bytes = archive.to_json().unwrap();
            assert_eq!(archive.version, PLAYER_STATE_ARCHIVE_VERSION);
            assert_eq!(PlayerStateArchive::from_json(&bytes).unwrap(), archive);
            let mut schema6 = archive.clone();
            schema6.version = 6;
            assert!(schema6.validate().is_ok());
            let mut schema7 = archive.clone();
            schema7.version = 7;
            assert!(schema7.validate().is_ok());
            let mut schema11 = archive.clone();
            schema11.version = 11;
            assert!(schema11.validate().is_ok());
            let mut schema12 = archive.clone();
            schema12.version = 12;
            assert!(schema12.validate().is_ok());
            let mut schema16 = archive.clone();
            schema16.version = 16;
            assert!(schema16.validate().is_ok());
            let mut schema17 = archive.clone();
            schema17.version = 17;
            assert!(schema17.validate().is_ok());
            let mut schema18 = archive.clone();
            schema18.version = 18;
            assert!(schema18.validate().is_ok());
            let mut schema19 = archive.clone();
            schema19.version = 19;
            assert!(schema19.validate().is_ok());
            let mut schema20 = archive.clone();
            schema20.version = 20;
            assert!(schema20.validate().is_ok());
            let mut schema21 = archive.clone();
            schema21.version = 21;
            assert!(schema21.validate().is_ok());
            let mut schema22 = archive.clone();
            schema22.version = 22;
            assert!(schema22.validate().is_ok());
            let mut schema23 = archive.clone();
            schema23.version = 23;
            assert!(schema23.validate().is_ok());
            let mut schema24 = archive.clone();
            schema24.version = 24;
            assert!(schema24.validate().is_ok());
            let mut schema25 = archive.clone();
            schema25.version = 25;
            assert!(schema25.validate().is_ok());
            let mut schema26 = archive.clone();
            schema26.version = 26;
            assert!(schema26.validate().is_ok());
            let mut schema27 = archive.clone();
            schema27.version = 27;
            assert!(schema27.validate().is_ok());
            let mut schema44 = archive.clone();
            schema44.version = 44;
            assert!(schema44.validate().is_ok());
            let mut schema45 = archive.clone();
            schema45.version = 45;
            assert!(schema45.validate().is_ok());
            let mut schema46 = archive.clone();
            schema46.version = 46;
            assert!(schema46.validate().is_ok());
            let mut schema47 = archive.clone();
            schema47.version = 47;
            assert!(schema47.validate().is_ok());
            let mut schema59 = archive.clone();
            schema59.version = 59;
            assert!(schema59.validate().is_ok());
            let mut schema60 = archive.clone();
            schema60.version = 60;
            assert!(schema60.validate().is_ok());
            let mut schema61 = archive.clone();
            schema61.version = 61;
            assert!(schema61.validate().is_ok());
            let mut schema62 = archive.clone();
            schema62.version = 62;
            assert!(schema62.validate().is_ok());
            let mut schema63 = archive.clone();
            schema63.version = 63;
            assert!(schema63.validate().is_ok());
        });
    }

    #[test]
    fn state_archive_rejects_dangling_gc_edges() {
        let header = PlayerStateHeader {
            version: PLAYER_STATE_HEADER_VERSION,
            player_version: Some(crate::DEFAULT_PLAYER_VERSION.into()),
            frames_advanced_total: 0,
            current_frame: None,
            frame_rate: 12.0,
            frame_accumulator_ms: 0.0,
            time_offset: 0,
            wall_clock_elapsed_ms: 0,
            forced_frame_rate: false,
            time_til_next_timer_ms: None,
            actions_since_timeout_check: 0,
            rng: AvmRngState::default(),
        };
        let mut archive = PlayerStateArchive::new("b".repeat(64), header);
        archive.root_nodes.push(NodeId(1));
        archive.nodes.push(RuntimeNodeRecord {
            id: NodeId(1),
            type_tag: "test.node.v1".to_owned(),
            payload: serde_json::Value::Null,
            strong_refs: vec![NodeId(2)],
            weak_refs: Vec::new(),
        });

        assert_eq!(
            archive.validate(),
            Err(PlayerStateArchiveError::DanglingReference)
        );
    }

    #[test]
    fn state_archive_rejects_header_only_payloads() {
        let header = PlayerStateHeader {
            version: PLAYER_STATE_HEADER_VERSION,
            player_version: Some(crate::DEFAULT_PLAYER_VERSION.into()),
            frames_advanced_total: 0,
            current_frame: None,
            frame_rate: 12.0,
            frame_accumulator_ms: 0.0,
            time_offset: 0,
            wall_clock_elapsed_ms: 0,
            forced_frame_rate: false,
            time_til_next_timer_ms: None,
            actions_since_timeout_check: 0,
            rng: AvmRngState::default(),
        };

        assert_eq!(
            PlayerStateArchive::new("c".repeat(64), header).validate(),
            Err(PlayerStateArchiveError::MissingRoot)
        );
    }

    #[test]
    fn graph_builder_emits_cycle_placeholders_before_edges() {
        rootless_mutate(|mc| {
            let first = Gc::new(mc, 1_u8);
            let second = Gc::new(mc, 2_u8);
            let mut graph = PlayerStateGraphBuilder::new(
                "d".repeat(64),
                PlayerStateHeader {
                    version: PLAYER_STATE_HEADER_VERSION,
                    player_version: Some(crate::DEFAULT_PLAYER_VERSION.into()),
                    frames_advanced_total: 3,
                    current_frame: Some(2),
                    frame_rate: 12.0,
                    frame_accumulator_ms: 0.0,
                    time_offset: 0,
                    wall_clock_elapsed_ms: 0,
                    forced_frame_rate: false,
                    time_til_next_timer_ms: None,
                    actions_since_timeout_check: 0,
                    rng: AvmRngState::default(),
                },
            );
            let (first_id, first_is_new) = graph.begin_node(first, "test.u8.v1").unwrap();
            let (second_id, second_is_new) = graph.begin_node(second, "test.u8.v1").unwrap();
            let (same_first_id, first_is_new_again) =
                graph.begin_node(first, "test.u8.v1").unwrap();
            assert!(first_is_new && second_is_new);
            assert!(!first_is_new_again);
            assert_eq!(same_first_id, first_id);

            graph
                .complete_node(first_id, serde_json::json!(1), vec![second_id], vec![])
                .unwrap();
            graph
                .complete_node(second_id, serde_json::json!(2), vec![first_id], vec![])
                .unwrap();
            graph.add_root(first_id);
            let archive = graph.finish().unwrap();
            assert_eq!(archive.nodes.len(), 2);
            assert_eq!(archive.root_nodes, vec![first_id]);
        });
    }

    #[test]
    fn graph_builder_rejects_uncompleted_placeholders() {
        rootless_mutate(|mc| {
            let node = Gc::new(mc, 1_u8);
            let mut graph = PlayerStateGraphBuilder::new(
                "e".repeat(64),
                PlayerStateHeader {
                    version: PLAYER_STATE_HEADER_VERSION,
                    player_version: Some(crate::DEFAULT_PLAYER_VERSION.into()),
                    frames_advanced_total: 0,
                    current_frame: None,
                    frame_rate: 12.0,
                    frame_accumulator_ms: 0.0,
                    time_offset: 0,
                    wall_clock_elapsed_ms: 0,
                    forced_frame_rate: false,
                    time_til_next_timer_ms: None,
                    actions_since_timeout_check: 0,
                    rng: AvmRngState::default(),
                },
            );
            let (id, _) = graph.begin_node(node, "test.u8.v1").unwrap();
            graph.add_root(id);
            assert_eq!(graph.finish(), Err(PlayerStateGraphError::IncompleteNodes));
        });
    }

    #[derive(Collect)]
    #[collect(no_drop)]
    struct RestoreTestRoot<'gc> {
        shell_roots: Gc<'gc, RefLock<Vec<Gc<'gc, ()>>>>,
    }

    #[derive(Collect)]
    #[collect(no_drop)]
    struct RestoreTestNode<'gc> {
        value: u32,
        next: Option<Gc<'gc, RefLock<RestoreTestNode<'gc>>>>,
    }

    struct RestoreTestCodec;

    impl<'gc> PlayerStateNodeCodec<'gc> for RestoreTestCodec {
        fn type_tag(&self) -> &'static str {
            "test.restore-node.v1"
        }

        fn allocate_shell(
            &self,
            mc: &Mutation<'gc>,
            payload: &serde_json::Value,
        ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
            let value = payload["value"]
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            Ok(Gc::erase(Gc::new(
                mc,
                RefLock::new(RestoreTestNode { value, next: None }),
            )))
        }

        fn restore_edges(
            &self,
            mc: &Mutation<'gc>,
            shell: Gc<'gc, ()>,
            record: &RuntimeNodeRecord,
            graph: &RestoredPlayerGraph<'gc>,
        ) -> Result<(), PlayerStateRestoreError> {
            if record.strong_refs.len() != 1 || !record.weak_refs.is_empty() {
                return Err(PlayerStateRestoreError::InvalidNodeData);
            }
            // SAFETY: this codec allocated the shell as RefLock<RestoreTestNode>.
            let node = unsafe { Gc::cast::<RefLock<RestoreTestNode<'gc>>>(shell) };
            // SAFETY: every strong edge in these test records uses this codec's tag.
            let next = unsafe {
                graph.resolve_typed::<RefLock<RestoreTestNode<'gc>>>(
                    record.strong_refs[0],
                    self.type_tag(),
                )?
            };
            node.borrow_mut(mc).next = Some(next);
            Ok(())
        }
    }

    #[test]
    fn two_pass_restorer_rebuilds_cyclic_typed_nodes() {
        let header = PlayerStateHeader {
            version: PLAYER_STATE_HEADER_VERSION,
            player_version: Some(crate::DEFAULT_PLAYER_VERSION.into()),
            frames_advanced_total: 9,
            current_frame: Some(4),
            frame_rate: 12.0,
            frame_accumulator_ms: 0.0,
            time_offset: 0,
            wall_clock_elapsed_ms: 500,
            forced_frame_rate: false,
            time_til_next_timer_ms: None,
            actions_since_timeout_check: 0,
            rng: AvmRngState::default(),
        };
        let first_id = NodeId(1);
        let second_id = NodeId(2);
        let mut archive = PlayerStateArchive::new("f".repeat(64), header);
        archive.root_nodes.push(first_id);
        archive.nodes = vec![
            RuntimeNodeRecord {
                id: first_id,
                type_tag: RestoreTestCodec.type_tag().to_owned(),
                payload: serde_json::json!({"value": 11}),
                strong_refs: vec![second_id],
                weak_refs: Vec::new(),
            },
            RuntimeNodeRecord {
                id: second_id,
                type_tag: RestoreTestCodec.type_tag().to_owned(),
                payload: serde_json::json!({"value": 22}),
                strong_refs: vec![first_id],
                weak_refs: Vec::new(),
            },
        ];

        let arena = Arena::<Rootable![RestoreTestRoot<'_>]>::new(|mc| RestoreTestRoot {
            shell_roots: Gc::new(mc, RefLock::new(Vec::new())),
        });
        arena.mutate(|mc, root| {
            let mut shell_roots = root.shell_roots.borrow_mut(mc);
            let graph =
                restore_player_state_graph(&archive, mc, &mut shell_roots, &[&RestoreTestCodec])
                    .unwrap();
            assert_eq!(graph.roots(), &[first_id]);
            // SAFETY: both archive records were produced with RestoreTestCodec.
            let first = unsafe {
                graph.resolve_typed::<RefLock<RestoreTestNode<'_>>>(
                    first_id,
                    RestoreTestCodec.type_tag(),
                )
            }
            .unwrap();
            // SAFETY: both archive records were produced with RestoreTestCodec.
            let second = unsafe {
                graph.resolve_typed::<RefLock<RestoreTestNode<'_>>>(
                    second_id,
                    RestoreTestCodec.type_tag(),
                )
            }
            .unwrap();
            assert_eq!(first.borrow().value, 11);
            assert_eq!(second.borrow().value, 22);
            assert!(Gc::ptr_eq(first.borrow().next.unwrap(), second));
            assert!(Gc::ptr_eq(second.borrow().next.unwrap(), first));
            assert_eq!(shell_roots.len(), 2);
        });
    }
}
