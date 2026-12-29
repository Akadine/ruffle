# Player runtime archive: Loader restore scope

The full-runtime `PlayerStateArchive` is schema 13. Cold restore bootstraps
movie/domain/ABC metadata first, restores typed AVM1/AVM2 graph nodes without
advancing a frame, then reconnects Loader roots, callbacks, and timer state.
Schema 12 archives remain accepted; a child record with no `display_kind` is
read as a `LoaderDisplay` record.

Completed LoadBytes roots support an empty current child tree or direct
graph-backed AVM2 `LoaderDisplay` children plus empty runtime-created built-in
`flash.display.MovieClip` instances. Nested display graphs are supported when
every node is a LoaderDisplay or another empty runtime-created built-in
MovieClip. MovieClip child StageObjects are allocated without constructors or
frame scripts; their dynamic own properties, slots, and playing/paused state
are restored. Child records preserve node identity, depth, name, visibility,
matrix, and color transform. LoaderDisplay nodes also carry a structural path
so stage-anchored Loader instances can be reattached before AVM1 display-tree
rebinding. The AVM1 pass matches restored AVM2 children by saved depth/name
rather than old-process display-object IDs.

Missing script `ClassObject`s are rebuilt from their ABC definitions with
traits/prototypes but without running class initializers; archived object and
static properties are restored by the graph codec. Character-backed/timeline
MovieClips, custom MovieClip classes, Shapes, TextFields, and late
target-dependent failures remain fail-closed. The remaining work is broader display child
coverage followed by transactional rollback for target-dependent graph or
bootstrap failures. Bootstrap must stay free of frame scripts, class
initializers, and Loader callbacks.

`player::player_state_tests::runtime_archive_cold_restores_mixed_completed_and_pending_load_bytes_tree`
uses the live `large_preload_from_bytes/test.swf` archive to cold-restore a
completed parent with a nested pending Loader and a script-created MovieClip
child. It checks both fresh manager entries, the single pending completion
callback, root frame/play/cursor state, child visibility and paused state, the
child's dynamic AVM2 property, and a nested paused MovieClip with its own
dynamic state. A separate minimal-SWF test covers an empty completed root.

Focused validation:

```bash
cargo fmt --all -- --check
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font runtime_archive_cold_restores_mixed_completed_and_pending_load_bytes_tree
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font runtime_archive_cold_restores_empty_completed_load_bytes_root
```
