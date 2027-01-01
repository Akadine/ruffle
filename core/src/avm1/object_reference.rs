use super::{Activation, Object, object::ObjectWeak};
use crate::{
    display_object::{DisplayObject, TDisplayObject, TDisplayObjectContainer},
    player_state::{
        NodeId, PlayerStateGraphBuilder, PlayerStateGraphError, PlayerStateNodeCodec,
        PlayerStateRestoreError, RestoredPlayerGraph, RuntimeNodeRecord, SnapshotString,
    },
    string::{AvmString, WStr, WString},
};
use gc_arena::lock::Lock;
use gc_arena::{Collect, Gc, Mutation};
use ruffle_macros::istr;
use serde_json::json;

use super::object::{
    BUTTON_SNAPSHOT_TYPE_TAG, DISPLAY_OBJECT_SNAPSHOT_TYPE_TAG, EDIT_TEXT_SNAPSHOT_TYPE_TAG,
    OBJECT_SNAPSHOT_TYPE_TAG,
};

/// Stable archive tag for AVM1 movie-clip path references.
pub(crate) const MOVIE_CLIP_REFERENCE_SNAPSHOT_TYPE_TAG: &str = "avm1.movie_clip_reference.v1";

#[derive(Clone, Debug, Collect)]
#[collect(no_drop)]
pub struct MovieClipPath<'gc> {
    /// The level that this path starts from
    level: i32,

    /// The elements of the path
    path_segments: Box<[AvmString<'gc>]>,

    /// The unparsed, original path
    /// This wastes some memory, but saves having to re-build it when coercing to a string
    full_path: AvmString<'gc>,
}

impl<'gc> MovieClipPath<'gc> {
    /// Convert a path to a clip into a `MovieClipPath`
    fn new_from_path(mc: &Mutation<'gc>, path: WString) -> Self {
        let mut level = 0;

        // Break up the path
        let mut parts = path.as_wstr().split(b'.');

        // Parse out the level id, to support multi-file movies
        if let Some(level_id) = parts
            .next()
            .and_then(|root| root.strip_prefix(WStr::from_units(b"_level")))
            .and_then(|s| s.parse::<i32>().ok())
        {
            level = level_id;
        }

        Self {
            level,
            // Get the rest of the path
            path_segments: parts.map(|s| AvmString::new(mc, s)).collect(),
            full_path: AvmString::new(mc, path),
        }
    }
}

/// Represents a reference to a movie clip in AVM1
/// This consists of a string path which will be resolved to a target value when used
/// This also handles caching to maintain performance
#[derive(Copy, Clone, Debug, Collect)]
#[collect(no_drop)]
pub struct MovieClipReference<'gc>(Gc<'gc, MovieClipReferenceData<'gc>>);

#[derive(Clone, Debug, Collect)]
#[collect(no_drop)]
struct MovieClipReferenceData<'gc> {
    /// The path to the target clip
    path: MovieClipPath<'gc>,

    /// A weak reference to the target stage object that `path` points to
    /// This is used for fast-path resolving when possible, as well as for re-generating `path` (in the case the target object is renamed)
    /// If this is `None` then we have previously missed the cache, due to the target object being removed and re-created, causing us to fall back to the slow path resolution
    cached_object: Lock<Option<ObjectWeak<'gc>>>,
}

impl<'gc> MovieClipReference<'gc> {
    /// Serialize the path and cached weak edge as a typed graph node.
    pub(crate) fn snapshot_node(
        self,
        mc: &Mutation<'gc>,
        graph: &mut PlayerStateGraphBuilder,
    ) -> Result<NodeId, PlayerStateGraphError> {
        let (id, is_new) = graph.begin_node(self.0, MOVIE_CLIP_REFERENCE_SNAPSHOT_TYPE_TAG)?;
        if !is_new {
            return Ok(id);
        }
        let weak_refs = self
            .0
            .cached_object
            .get()
            .map(|object| object.snapshot_node_id(mc, graph))
            .transpose()?
            .flatten()
            .into_iter()
            .collect();
        let path = SnapshotString::from_wstr(self.0.path.full_path.as_wstr());
        graph.complete_node(
            id,
            json!({"path": {"wide": path.wide, "units": path.units}}),
            Vec::new(),
            weak_refs,
        )?;
        Ok(id)
    }

    /// Resolve a restored MovieClipReference shell after checking its type tag.
    pub(crate) fn from_snapshot_node(
        graph: &RestoredPlayerGraph<'gc>,
        id: NodeId,
    ) -> Result<Self, PlayerStateRestoreError> {
        if graph.type_tag(id) != Some(MOVIE_CLIP_REFERENCE_SNAPSHOT_TYPE_TAG) {
            return Err(PlayerStateRestoreError::NodeTypeMismatch);
        }
        let pointer = graph.get_erased(id)?;
        // SAFETY: the checked tag is assigned by MovieClipReferenceSnapshotCodec.
        Ok(Self(unsafe { Gc::cast(pointer) }))
    }

    pub fn try_from_stage_object(
        activation: &mut Activation<'_, 'gc>,
        object: Object<'gc>,
    ) -> Option<Self> {
        // We can't use as_display_object here as we explicitly don't want to convert `SuperObjects`
        let display_object = object.as_display_object_no_super()?;
        let (path, cached) = if let DisplayObject::MovieClip(mc) = display_object {
            (mc.path(), display_object.object1()?)
        } else if activation.swf_version() <= 5 {
            let display_object = Self::process_swf5_references(activation, display_object)?;

            (display_object.path(), display_object.object1()?)
        } else {
            return None;
        };

        let mc_ref = MovieClipReferenceData {
            path: MovieClipPath::new_from_path(activation.gc(), path),
            cached_object: Some(cached.as_weak()).into(),
        };
        Some(Self(Gc::new(activation.gc(), mc_ref)))
    }

    pub fn from_path(gc: &'gc Mutation<'gc>, path: &WStr) -> Self {
        let mc_ref = MovieClipReferenceData {
            path: MovieClipPath::new_from_path(gc, path.to_owned()),
            cached_object: None.into(),
        };
        Self(Gc::new(gc, mc_ref))
    }

    /// Handle the logic of swfv5 DisplayObjects
    fn process_swf5_references(
        activation: &mut Activation<'_, 'gc>,
        mut display_object: DisplayObject<'gc>,
    ) -> Option<DisplayObject<'gc>> {
        // In swfv5 paths resolve to the first MovieClip parent if the target isn't a movieclip
        if activation.swf_version() <= 5 {
            while display_object.as_movie_clip().is_none() {
                #[allow(clippy::question_mark)]
                if let Some(p) = display_object.avm1_parent() {
                    display_object = p;
                } else {
                    // Somehow we have gotten an object that has no MovieClip up the chain
                    return None;
                }
            }
        }

        Some(display_object)
    }

    /// Resolve this reference to an object
    /// First tuple param indicates if this path came from the cache or not
    pub fn resolve_reference(
        self,
        activation: &mut Activation<'_, 'gc>,
    ) -> Option<(bool, Object<'gc>, DisplayObject<'gc>)> {
        // Check if we can re-use the cached `DisplayObject`, if we can then take this fast path
        if let Some(cache) = self
            .0
            .cached_object
            .get()
            .and_then(|c| c.upgrade(activation.gc()))
            && let Some(display_object) = cache.as_display_object_no_super()
        {
            // We have to fallback to manual path-walking if the object is removed
            if !display_object.avm1_removed() {
                let display_object = Self::process_swf5_references(activation, display_object)?;

                // Note that there is a bug here but this *is* how it works in Flash:
                // If we are using the cached DisplayObject, we return it's path, which can be changed by modifying `_name`
                // However, if we remove and re-create the clip, the stored path (the original path) will differ from the path of the cached object (the modified path)
                // Essentially, changes to `_name` are reverted after the clip is re-created

                return Some((true, cache, display_object));
            }
        }

        // We missed the cache, switch to always use the slow-path
        self.0.cached_object.take();

        // Either the GcWeak ref is gone, or the clip can't be used (not on stage etc.)
        // Here we manually parse the path, in order to find the target display object
        // This is different to how paths resolve in activation in two ways:
        // 1: We only handle slash-paths to display objects, other path type and paths to variables are *not* valid here
        // 2: We only interact with the DisplayObject tree, not scopes, if you shadow a display object in a path this needs to still resolve to the correct object, e.g:
        // var _level0 = 123;
        // trace(this.child);
        // Should correctly find the child. As `this` is Value::MovieClip("_level0.child"), we don't want to try and find `123.child`!

        // Get the level
        let mut start = Some(activation.get_or_create_level(self.0.path.level));

        // Keep traversing to find the target DisplayObject
        for part in self.0.path.path_segments.iter() {
            if let Some(s) = start
                && let Some(con) = s.as_container()
            {
                start = con.child_by_name(part, activation.is_case_sensitive());
            }
        }

        if let Some(start) = start {
            let display_object = Self::process_swf5_references(activation, start)?;

            Some((
                false,
                display_object.object1_or_bare(activation.gc()),
                display_object,
            ))
        } else {
            None
        }
    }

    /// Convert this reference to an `Object`
    pub fn coerce_to_object(self, activation: &mut Activation<'_, 'gc>) -> Option<Object<'gc>> {
        let (_, object, _) = self.resolve_reference(activation)?;
        Some(object)
    }

    /// Convert this reference to a `String`
    pub fn coerce_to_string(self, activation: &mut Activation<'_, 'gc>) -> AvmString<'gc> {
        match self.resolve_reference(activation) {
            // Couldn't find the reference
            None => istr!(""),
            // Found the reference, cached, we can't re-use `self.path` sadly, it would be quicker if we could
            // But if the clip has been re-named, since being created then `mc.path() != path`
            Some((true, _, dobj)) => AvmString::new(activation.gc(), dobj.path()),
            // Found the reference, un-cached, so our cached path must be correct
            Some((false, _, _)) => self.0.path.full_path,
        }
    }

    /// Get the path used for this reference
    pub fn path(self) -> AvmString<'gc> {
        self.0.path.full_path
    }
}

/// Codec for the AVM1 movie-clip reference wrapper.
pub(crate) struct MovieClipReferenceSnapshotCodec;

impl<'gc> PlayerStateNodeCodec<'gc> for MovieClipReferenceSnapshotCodec {
    fn type_tag(&self) -> &'static str {
        MOVIE_CLIP_REFERENCE_SNAPSHOT_TYPE_TAG
    }

    fn allocate_shell(
        &self,
        mc: &Mutation<'gc>,
        payload: &serde_json::Value,
    ) -> Result<Gc<'gc, ()>, PlayerStateRestoreError> {
        let encoded_path = &payload["path"];
        let wide = encoded_path["wide"]
            .as_bool()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let units = encoded_path["units"]
            .as_array()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?
            .iter()
            .map(|unit| {
                unit.as_u64()
                    .and_then(|unit| u16::try_from(unit).ok())
                    .ok_or(PlayerStateRestoreError::InvalidNodeData)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let path = SnapshotString { wide, units }
            .to_wstring()
            .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
        let data = MovieClipReferenceData {
            path: MovieClipPath::new_from_path(mc, path),
            cached_object: None.into(),
        };
        Ok(Gc::erase(Gc::new(mc, data)))
    }

    fn restore_edges(
        &self,
        mc: &Mutation<'gc>,
        shell: Gc<'gc, ()>,
        record: &RuntimeNodeRecord,
        graph: &RestoredPlayerGraph<'gc>,
    ) -> Result<(), PlayerStateRestoreError> {
        if !record.strong_refs.is_empty() || record.weak_refs.len() > 1 {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let cached_object = if let Some(id) = record.weak_refs.first().copied() {
            if !matches!(
                graph.type_tag(id),
                Some(OBJECT_SNAPSHOT_TYPE_TAG)
                    | Some(DISPLAY_OBJECT_SNAPSHOT_TYPE_TAG)
                    | Some(BUTTON_SNAPSHOT_TYPE_TAG)
                    | Some(EDIT_TEXT_SNAPSHOT_TYPE_TAG)
            ) {
                return Err(PlayerStateRestoreError::NodeTypeMismatch);
            }
            let object = Object::from_snapshot_node(graph, id)?;
            Some(object.as_weak())
        } else {
            None
        };
        // SAFETY: this codec's allocator creates MovieClipReferenceData shells.
        let reference = unsafe { Gc::cast::<MovieClipReferenceData<'gc>>(shell) };
        let write = Gc::write(mc, reference);
        gc_arena::barrier::field!(write, MovieClipReferenceData<'gc>, cached_object)
            .unlock()
            .set(cached_object);
        Ok(())
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;
    use crate::avm1::{Avm1ValueSnapshot, Value};
    use crate::player_state::{
        AvmRngState, PLAYER_STATE_HEADER_VERSION, PlayerStateGraphBuilder, PlayerStateHeader,
        restore_player_state_graph,
    };
    use gc_arena::{Arena, RefLock, Rootable};
    use ruffle_wstr::Units;

    #[test]
    fn movie_clip_reference_codec_preserves_path_at_utf16_boundary() {
        let arena = Arena::<Rootable![Gc<'_, RefLock<Vec<Gc<'_, ()>>>>]>::new(|mc| {
            Gc::new(mc, RefLock::new(Vec::new()))
        });
        arena.mutate(|mc, shell_roots| {
            let path_units: &[u16] = &[
                b'_' as u16,
                b'l' as u16,
                b'e' as u16,
                b'v' as u16,
                b'e' as u16,
                b'l' as u16,
                b'0' as u16,
                b'.' as u16,
                0xD800,
                b'c' as u16,
            ];
            let path = WStr::from_units(Units::Wide(path_units));
            let reference = MovieClipReference::from_path(mc, path);
            let mut archive_writer = PlayerStateGraphBuilder::new(
                "1".repeat(64),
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
            let value_snapshot =
                Avm1ValueSnapshot::capture(Value::MovieClip(reference), mc, &mut archive_writer)
                    .unwrap();
            let id = match &value_snapshot {
                Avm1ValueSnapshot::MovieClip(id) => *id,
                _ => panic!("MovieClip values must point to a typed reference node"),
            };
            archive_writer.add_root(id);
            let archive = archive_writer.finish().unwrap();

            let mut rooted_shells = shell_roots.borrow_mut(mc);
            let codecs = crate::avm1::player_state_node_codecs();
            let codec_refs = codecs
                .iter()
                .map(|codec| codec.as_ref())
                .collect::<Vec<_>>();
            let restored =
                restore_player_state_graph(&archive, mc, &mut rooted_shells, &codec_refs).unwrap();
            let Value::MovieClip(restored_reference) =
                value_snapshot.restore(mc, &restored).unwrap()
            else {
                panic!("MovieClip snapshot must restore to an AVM1 MovieClip value");
            };
            assert_eq!(restored_reference.path().as_wstr(), path);
        });
    }
}
