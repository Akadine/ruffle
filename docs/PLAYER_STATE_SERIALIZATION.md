# Player runtime archive: Loader restore scope

The full-runtime `PlayerStateArchive` is schema 20. Cold restore bootstraps
movie/domain/ABC metadata first, restores typed AVM1/AVM2 graph nodes without
advancing a frame, then reconnects Loader roots, callbacks, and timer state.
Schema 13 archives remain accepted; older MovieClip records default missing
character/class/cursor fields, and schema 12 child records without `display_kind`
are still read as LoaderDisplay.
Schema 19 archives remain accepted with SWF-defined EditText variable paths;
schema 18 archives retain static Bitmap state, schema 17 archives retain their
default/per-range EditText format state, and schema 16 archives retain their
earlier single-format EditText payloads.

Completed LoadBytes roots support an empty current child tree or direct
graph-backed AVM2 `LoaderDisplay`, character-backed Shape/MorphShape and static
TextField children, guarded editable `EditText` values, and nested runtime-created
built-in `flash.display.MovieClip` instances. Static character-backed Bitmap children
preserve smoothing and pixel-snapping state when their BitmapData remains SWF-backed.
Disposed or runtime-replaced BitmapData remains fail-closed. Nested graphs can contain LoaderDisplay
and runtime-created or character-backed MovieClip nodes, including ABC-defined
MovieClip subclasses. StageObjects are allocated without constructors or frame
scripts; properties/slots, class identity, playback, character ID, frame cursor,
and child display state are restored. Child records preserve node identity,
depth, name, visibility, matrix, and color transform. Static character nodes
resolve against target movie-library characters. Editable TextFields preserve
plain/simple HTML text, common flags, colors, dimensions, scroll offsets,
selection, default TextFormat, ordered per-range formatting, SWF-defined
variable paths, and AVM2 StyleSheet rule state with graph identity. Restored
variable-backed fields rebind after archived AVM1 properties are restored.
Runtime-reassigned variable paths, AVM1/custom/dynamic StyleSheet objects, FTE,
image spans, and dynamic Shape drawing remain fail-closed.
LoaderDisplay nodes also carry a structural path so stage-anchored Loader
instances can be reattached before AVM1 display-tree
rebinding. The AVM1 pass matches restored AVM2 children by saved depth/name
rather than old-process display-object IDs.

Missing script `ClassObject`s are rebuilt from their ABC definitions with
traits/prototypes but without running class initializers; archived object and
static properties are restored by the graph codec. AVM1/custom/dynamic
StyleSheet objects, FTE TextFields, runtime-reassigned variable paths, dynamic
Shape drawings, other unsupported
display classes, and late
target-dependent failures remain fail-closed. The remaining work is broader display child coverage followed by transactional
rollback for target-dependent graph or bootstrap failures.
Bootstrap must stay free of frame scripts, class
initializers, and Loader callbacks.

`player::player_state_tests::runtime_archive_cold_restores_mixed_completed_and_pending_load_bytes_tree`
uses the live `large_preload_from_bytes/test.swf` archive to cold-restore a
completed parent with a nested pending Loader and a script-created MovieClip
child. It checks both fresh manager entries, the single pending completion
callback, root frame/play/cursor state, child visibility and paused state, the
child's dynamic AVM2 property, and a nested paused MovieClip with its own
dynamic state. Focused graph tests also restore DefineSprite identity/cursor,
nested MovieClip/Bitmap/Shape/TextField children, and an ABC-defined SymbolClass
without its constructor. A
separate minimal-SWF test covers an empty completed root.
The Bitmap cold test checks SWF-backed pixel data, smoothing, pixel snapping,
visibility/name, and malformed pixel-snapping rejection.
The EditText cold tests round-trip HTML mode, independently formatted ranges,
default format, flags, dimensions, colors, selection, SWF-defined variable paths,
and linked AVM2 StyleSheet rules; malformed format/binding/StyleSheet payloads
are rejected, and schema-16, schema-18, and schema-19 records remain readable.

Focused validation:

```bash
cargo fmt --all -- --check
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font runtime_archive_cold_restores_mixed_completed_and_pending_load_bytes_tree
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font movie_clip_stage_object_cold_restores_timeline_character_and_cursor
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font movie_clip_stage_object_cold_restores_custom_symbol_class_without_constructor
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font movie_clip_child_cold_restores_static_text_field_character
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font movie_clip_child_cold_restores_static_bitmap_character
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font movie_clip_child_cold_restores_edit_text_value
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font movie_clip_child_cold_restores_swf_bound_edit_text_variable
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font stylesheet_object_cold_restores_rule_state
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font runtime_archive_cold_restores_empty_completed_load_bytes_root
```
