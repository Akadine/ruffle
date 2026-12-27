//! Building blocks for engine-native player snapshots.
//!
//! Snapshot traversal assigns IDs in deterministic root/field order. The map
//! only interns GC identities; each owning runtime type still needs to encode
//! its semantic fields and reference edges explicitly.

use gc_arena::{Gc, GcWeak};
use std::collections::HashMap;
use std::ptr::NonNull;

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
    /// AVM1/AVM2 random-generator state.
    pub rng: AvmRngState,
}

/// Current version of [`PlayerStateHeader`].
pub const PLAYER_STATE_HEADER_VERSION: u16 = 1;

/// Serializable state of Ruffle's AVM random generator.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AvmRngState {
    /// Internal LFSR value (zero means not initialized yet).
    pub value: u32,
    /// Number of random draws since initialization.
    pub draw_count: u64,
}

impl AvmRngState {
    /// Construct a state from the generator's stable scalar fields.
    pub const fn new(value: u32, draw_count: u64) -> Self {
        Self { value, draw_count }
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
}

/// A snapshot-local identity for one `gc-arena` allocation.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct NodeId(u32);

impl NodeId {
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
    /// SHA-256 of the original SWF bytes.
    pub swf_sha256: String,
    /// Deterministic scalar state captured outside the GC graph.
    pub header: PlayerStateHeader,
    /// Strong roots held by `GcRootData` and `DynamicRootSet`.
    pub root_nodes: Vec<NodeId>,
    /// Typed runtime graph records, emitted in deterministic traversal order.
    pub nodes: Vec<RuntimeNodeRecord>,
}

/// Current version of [`PlayerStateArchive`].
pub const PLAYER_STATE_ARCHIVE_VERSION: u16 = 1;
/// Format identifier used in native Ruffle state files.
pub const PLAYER_STATE_ARCHIVE_FORMAT: &str = "Ruffle.PlayerState";

impl PlayerStateArchive {
    /// Create an empty archive envelope for a specific SWF.
    pub fn new(swf_sha256: impl Into<String>, header: PlayerStateHeader) -> Self {
        Self {
            format: PLAYER_STATE_ARCHIVE_FORMAT.to_owned(),
            version: PLAYER_STATE_ARCHIVE_VERSION,
            engine_version: env!("CARGO_PKG_VERSION").to_owned(),
            swf_sha256: swf_sha256.into(),
            header,
            root_nodes: Vec::new(),
            nodes: Vec::new(),
        }
    }

    /// Validate format metadata and ensure every serialized edge is resolvable.
    pub fn validate(&self) -> Result<(), PlayerStateArchiveError> {
        if self.format != PLAYER_STATE_ARCHIVE_FORMAT
            || self.version != PLAYER_STATE_ARCHIVE_VERSION
            || self.header.version != PLAYER_STATE_HEADER_VERSION
        {
            return Err(PlayerStateArchiveError::UnsupportedFormat);
        }
        if self.swf_sha256.len() != 64
            || !self.swf_sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(PlayerStateArchiveError::InvalidSwfHash);
        }

        let mut node_ids = std::collections::HashSet::with_capacity(self.nodes.len());
        for node in &self.nodes {
            if node.id.get() == 0 || !node_ids.insert(node.id) {
                return Err(PlayerStateArchiveError::DuplicateOrInvalidNodeId);
            }
            if node.type_tag.is_empty() {
                return Err(PlayerStateArchiveError::InvalidNodeTypeTag);
            }
        }
        if self.root_nodes.is_empty() {
            return Err(PlayerStateArchiveError::MissingRoot);
        }
        if self.root_nodes.iter().any(|root| !node_ids.contains(root)) {
            return Err(PlayerStateArchiveError::DanglingReference);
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
}

impl PlayerStateGraphBuilder {
    /// Start a deterministic graph walk for one paused player snapshot.
    pub fn new(swf_sha256: impl Into<String>, header: PlayerStateHeader) -> Self {
        Self {
            archive: PlayerStateArchive::new(swf_sha256, header),
            ids: GcNodeIds::default(),
            node_positions: HashMap::new(),
            pending_nodes: std::collections::HashSet::new(),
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
        self.archive.root_nodes.push(id);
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
        self.archive.validate()?;
        Ok(self.archive)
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

/// Validation failures for a Ruffle-native state archive.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PlayerStateArchiveError {
    /// Format marker or schema version is unsupported.
    #[error("unsupported Ruffle player-state archive format")]
    UnsupportedFormat,
    /// Source hash is not a 64-digit hexadecimal SHA-256.
    #[error("invalid SWF SHA-256 in player-state archive")]
    InvalidSwfHash,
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PlayerBuilder;
    use crate::tag_utils::SwfMovieData;
    use gc_arena::Gc;
    use gc_arena::arena::rootless_mutate;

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
                frames_advanced_total: 17,
                current_frame: Some(4),
                frame_rate: 12.0,
                frame_accumulator_ms: 3.5,
                time_offset: 2,
                wall_clock_elapsed_ms: 1200,
                forced_frame_rate: false,
                time_til_next_timer_ms: Some(8.0),
                actions_since_timeout_check: 9,
                rng: AvmRngState::new(123, 7),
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
            assert_eq!(PlayerStateArchive::from_json(&bytes).unwrap(), archive);
        });
    }

    #[test]
    fn state_archive_rejects_dangling_gc_edges() {
        let header = PlayerStateHeader {
            version: PLAYER_STATE_HEADER_VERSION,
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
}
