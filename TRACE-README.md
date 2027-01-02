# Local AVM2 trace workflow

Read the local CODEX.md and all Ruffle docs before doing any work in RuffleTrace.

This local Ruffle checkout has an opt-in AVM2 interpreter trace for comparing
instruction execution with NativeSwfRunner. It records the ABC method index,
class, original byte offset, raw instruction bytes, decoded operation, resolved
branch target, and a short stack snapshot. Traced methods bypass Ruffle's
optimizer so the instruction indexes continue to map to ABC byte offsets.

From the strata-box Distrobox, run:

```bash
RUFFLE_TRACE_AVM2_METHOD=592 \
RUFFLE_TRACE_AVM2_CLASS=_-eP \
RUFFLE_TRACE_AVM2_ABC=DoABC-name \
RUST_LOG=avm2_trace=info \
cargo run --package ruffle_core --example avm2_trace_runner -- /path/to/movie.swf 10
```

`RUFFLE_TRACE_AVM2_METHOD` accepts comma-separated method indexes or `all`.
Indexes are local to each ABC block, so filter by class and/or the DoABC name
with `RUFFLE_TRACE_AVM2_CLASS` and `RUFFLE_TRACE_AVM2_ABC`. The trace lines
include both values. The headless runner uses null backends and
`NetworkingAccessMode::None`.

## Sound cues

Set `RUFFLE_TRACE_AUDIO=1` to log resolved StartSound and button cues on stderr.
Each `[ruffle.audio]` record gives the action, sound asset ID, owner character ID,
local frame (zero for buttons), and SyncNoMultiple flag. This records requests
before playback policy, including when the headless worker uses null audio.

The same switch records timeline-stream boundaries as `[ruffle.audio.stream]`
lines. `action=start` includes the owner display-object ID and one-based local
frame containing the `SoundStreamBlock`; `action=stop` includes the owner,
current local frame, and `startedAt` frame of the stream being stopped. Root
streams use owner ID zero. These records expose stream restart behavior even
when the headless worker has no audible output.

## Headless probe route checkpoints (not runtime saves)

Before building or comparing this checkout against current upstream Ruffle,
fetch the official `master` tip:

```bash
git fetch upstream master
git log -1 --oneline upstream/master
```

Fetching updates the remote-tracking ref; it does not merge or rebase the
current branch. Rebase only when deliberately preparing the probe checkout
against that newer tip.

Before starting NativeSwfRunner's dual-engine fixture sweep, build the Ruffle
headless worker from this checkout and require that build to succeed:

```bash
distrobox enter strata-box -- bash -lc 'cd /var/home/Spidey1980/GithubProjects/RuffleTrace && cargo build --offline -j 10 --package ruffle_core --example avm1_debug_worker --features serde,default_font,debug_scalars'
```

The binary is `target/debug/examples/avm1_debug_worker`. Run the NSR fixture
command with `--runner both` only after this prerequisite; otherwise the Ruffle
side may be missing or stale.

`core/examples/avm1_debug_worker` implements checkpoint slots for route files;
these save a replay prefix, not the live `Player` runtime. Ruffle Desktop's
File menu now has six per-SWF Save State and Load State slots. It stores native
archive JSON under the configured save directory at
`player-states/<canonical-swf-sha256>/slot-N.json`; loading reopens and
preloads a fresh Player before the two-phase restore. Ctrl/Cmd+S and Ctrl/Cmd+L
quick-save or load the selected slot. The shared
`probe_runner.py` sends one canonical route checkpoint to both workers, which
write `<movie-file>.<slot>.route.json` into separate engine-specific route
directories. These replay files are not runtime save states. Pass Ruffle's file
back as `--ruffle-route-file` and NSR's matching file as `--route-file` to
resume a side-by-side route.

Runtime save/load is intentionally exposed only in the Desktop application and
headless worker. The Web Player has no save-state UI or web-facing API, avoiding
implicit archive export for remotely hosted SWFs. Do not wire the core archive
methods into the Web Player; future web support would require a separate product
decision and must remain disabled by default.

## Pre-existing bugs found (not fixed here)

- [Ruffle #23373](https://github.com/ruffle-rs/ruffle/issues/23373): an AVM2-loaded
  AVM1 root that calls `unloadMovie()` on itself can panic at
  `core/src/display_object/movie_clip.rs:433` (`replace_movie` asserts that
  `LoaderInfo` is absent). This is outside the save-state/version work and is
  intentionally unchanged.
- `core/src/avm2/globals/error.rs:56-60`: `Error.getStackTrace()` checks
  `player_version >= 18`, while the adjacent comment says stack traces are
  always enabled for Flash Player 11.5+ (with SWF version 18+). The PlayerVersion
  refactor only changed the comparison's type; its threshold/behavior is
  intentionally unchanged here.

Core's current full-runtime archive is schema version 97, with scalar-header version 4 (effective
emulated PlayerVersion, frame cursor, scheduler/timer values, AVM1 RNG seed/draw cursor, and
wall-clock elapsed time), a stable GC NodeId interner, and a validated JSON archive envelope with
typed node records and separate strong/weak edges. A generic two-phase restore allocates typed
shells before resolving edges. Production codecs cover AVM1 `MovieClipReference`, values, plain
script objects/Array markers, `SuperObject` (`this` edge and prototype depth), and
MovieClip/Button/EditText wrappers; bytecode-backed functions and captured scopes are serialized.
AVM2 now has lossless value payloads and a cold-tested two-phase codec for plain Object/Array graphs
with dynamic properties, sparse holes, cycles, and target-class shells. The version-6 archive
carries weak domain IDs/liveness/parents and weak TranslationUnit IDs/owning domains; restore
verifies matching registries on the target Player. FunctionObject closures now restore through a
two-phase codec: target method keys are resolved before edge filling, while scope/domain, optional
bound receiver, ABC-backed bound-superclass identity, dynamic properties, overridden base
prototypes, attached prototypes, and constructor/prototype cycles are preserved. Bound superclasses
resolve through target TranslationUnit/class indexes rather than persisted pointers. A cold
cross-Player test covers scope/receiver identity, the playerglobal superclass, and the
function-prototype cycle. ABC-backed custom ScriptObject instances now restore by target
TranslationUnit/class index with inherited vtable slots, dynamic properties, and supported prototype
edges. Loaded application Script globals are additional graph roots keyed by target
TranslationUnit/script index; their slot/property state and initialized guards restore without
running initializers. DateObject and RegExpObject values reachable from those globals preserve
intrinsic state, own properties, slots, and supported prototype edges.
Public/package/internal/protected/explicit/static-protected NamespaceObject values preserve
namespace kind, API version, URI, and prefix; private namespace identities fail closed.
DictionaryObject preserves strong object-key identity and cycles; weak-key mode remains unsupported;
restore rejects `weak_keys:true` because the runtime currently stubs `Dictionary(weakKeys=true)`.
ByteArrayObject preserves bytes, position, endian, object encoding, slots, and supported prototype
edges; unsupported subclasses fail closed. VectorObject preserves wildcard, builtin, nested-vector,
and ABC-backed element types, fixed state, values, slots, prototype edges, and object aliases.
ClassObject references alias target classes and preserve supported static slots/properties. Script
globals with unsupported reachable values are omitted by preflight; playerglobal scripts are rebuilt
from target bootstrap. Classes using non-ScriptObject allocators, mutated ClassObject.prototype
contents, and most other AVM2 Player roots remain unsupported.

The combined `snapshot_runtime_archive`/`restore_runtime_archive` path is wired to debug-worker
startup/save/restore. Unsupported AVM2 Script globals are skipped during preflight, new schema-8
saves store detached AVM1 clip subtrees and wrapper graphs using structural identity; legacy
schema-5 archives retain ordinal reads. A cold no-frame Player test covers the structural schema-8
path and schema-5/schema-6/schema-7 compatibility. Timer heap/deadlines/callback arguments and the
AVM1 action queue are captured. Action queue restoration preserves priority/FIFO ordering, rebinds
on-tree display targets, and maps detached AVM1 clips through the restored clip-execution list;
untracked detached targets fail closed. PlayerEvent input is dispatched synchronously (there is no
Player-owned pending-event queue); frame-script cleanup is UpdateContext-scoped and drained before
`FramePhase::Idle`, so it is not persisted. Post-frame callbacks use serde-stable Loader callback
kinds (including the two-frame image delay). AVM2 LoaderInfo roots, manager records, and callback
paths are captured; parsed and completion-pending AVM1 MovieClipLoader entries preserve target/base
paths and broadcaster identity. Schema 96 archives pending AVM1 MovieClipLoader request URL, method,
body/MIME type, ordered headers, and `onLoadStart` delivery state; restore reissues through the
normal Player/Navigator fetch path without repeating a delivered start callback. Schema 97 preserves
failed AVM1 MovieClipLoader entries and their synthetic error movies using an explicit error-movie
marker and URL, without refetching or redispatching `onLoadError`. Pending AVM2 Loader requests
remain fail-closed until their LoaderInfo event/stream lifecycle can resume equivalently. Non-stage
AVM1 target/base paths and unsupported callback/root shapes remain fail-closed. Schema 9 adds a
deduplicated dynamic-SWF table with stable IDs and cold movie-data reconstruction. Schema 9 connects
dynamic movie IDs to stable MovieLoader records, LoaderInfo intrinsic state, and callback
handle/discriminator metadata. Schema 10 records each parsed loader movie's actual AVM2 domain
separately from its caller/default parent domain. Typed EventDispatcher and LoaderInfo node codecs
preserve shared/uncaught-event edges, LoaderInfo properties/flags, and movie-table IDs. A loaded
`Swf` root binds through its structural path when present; otherwise LoaderInfo keeps the movie in a
`NotYetLoaded` placeholder until root attachment. Full restore now consumes that deferred binding
for an empty-child completed content root. LoaderDisplay child trees are graph-backed and restore
recursively alongside supported display children. Active LoaderInfo records carry stable owner
handles and structural display paths; a depth/name/class resolver works against stage or detached
roots. Helpers rebuild/preload a LoadBytes MovieClip root, register its current-frame ABC in the
archived domain without running eager initializers, and attach the root to a LoaderDisplay; normal
completion shares the attach helper. A two-phase Loader StageObject codec cold-restores its shell
and LoaderInfo/contentLoaderInfo edge. MovieLoader records retain both caller/default and parsed
movie-domain IDs; missing live parent-linked domains can be rebuilt in archive ID order. Full
restore preflights AVM2 `Parsing` loadBytes records with detached-root `MovieComplete` callbacks and
completed `Succeeded` entries with empty roots or supported saved child trees. It bootstraps dynamic
ABC before graph restore, then rebinds fresh manager keys, LoaderInfo streams, and pending callbacks
as appropriate. A helper-built pending-only archive now cold-restores end-to-end without advancing a
frame and can be snapshotted again; SWF-authored pending capture is not yet covered. LoaderInfo
scalar/movie-data fields and LoaderDisplay embedded-edge/movie-data fields are preflighted before
domain or ABC registration; malformed-scalar and mismatched-edge regressions verify those
registries, manager/callback queues, and frame cursor stay unchanged. LoaderStageObject snapshots
carry optional typed MovieClip content-root frame/play-state, timeline tag-stream cursor, and
child-count metadata; present fields are validated while legacy payloads without them remain
readable. For a completed root with an empty current child tree, full restore attaches the
reconstructed root, applies frame/play/cursor state, binds the loaded Swf stream, and recreates a
fresh `Succeeded` manager key without queuing a second completion callback. An end-to-end one-frame
empty-SWF regression pins the empty-root path; unsupported child kinds remain fail-closed.
Target-dependent graph/bootstrap failures after preflight are not yet rolled back.

Schema 12 adds recursive LoaderDisplay child records and stage-anchored Loader reattachment; schema
13 adds runtime-created built-in MovieClip nodes; schema 14 adds character identity/cursors,
ABC-defined classes, and recursive MovieClip children; schema 15 adds static
Shape/MorphShape/TextField nodes; schema 16 adds guarded editable EditText scalar state; schema 17
adds its default TextFormat and ordered per-range formats; schema 18 adds static character-backed
Bitmap nodes with smoothing and pixel-snapping state; schema 19 records SWF-defined EditText
variable paths and rebinds them after AVM1 properties restore; schema 20 adds AVM2 StyleSheet
rules/slots and runtime-reassigned TextField variable paths; schema 21 adds a typed two-phase codec
for unparented, detached default-transform FTE TextLines with uniform fallback formatting; schema 22
adds TextBlock scalar state and ordered, identity-preserving TextElement/GroupElement content
graphs; schema 23 adds two-phase TextBlock/TextLine links; schema 24 adds
FontDescription/ElementFormat identity and formatting links; schema 25 adds typed TabStop vectors
and built-in SpaceJustifier/EastAsianJustifier state; schema 26 adds GraphicElement dimensions and
optional graph-backed DisplayObject references, plus ContentElement slot values; schema 31 adds
graph-backed ContentElement event-mirror references, EventDispatcher fixed slots, and ordered
dispatch-list listener/callback state; schema 32 adds lossless boxed AVM1 Boolean/Number/String
wrappers; schema 33 adds exact AVM1 Date timestamp bits; schema 34 adds exact AVM1 ColorTransform
multiplier/offset bits; schema 35 adds AVM1 Button visual state. Schema 36 adds detached AVM1
Button/EditText display roots, with supported EditText dimensions, text/HTML mode, selection,
scrolling, and flags, including runtime-created ID-0 fields. Schema 37 adds lossless default and
effective per-range TextFormat snapshots; schema 38 adds held/toggled keyboard state, physical-key
release tracking, last key/character, click history, and gamepad-mapping preflight. Schema 39 adds
stage-relative MouseData targets, registered/current/forced cursor state, and drop-target reentrancy
validation; schema 40 adds active AVM1 DragObject target paths, pointer position, lock-center mode,
and constraints. Detached drag targets remain fail-closed. Schema 41 captures AVM1 SharedObject
cache keys and graph-backed wrapper/data state; schema 42 adds AVM2 SharedObject cache roots with
wrapper/data identity, cyclic references, dynamic properties, prototypes, and slots. Custom
TextJustifier subclasses, event mirrors, unsupported GraphicElement targets, dynamic own-property
state, and otherwise unsupported slot values remain fail-closed, along with connected/sibling-linked
or transformed FTE lines, disposed/runtime-replaced BitmapData, AVM1/custom/dynamic StyleSheet
objects, image spans, dynamic Shape drawing, and target-dependent rollback. A live completed parent
with a nested pending LoadBytes child cold-restores end-to-end, including both Loader trees, manager
records, and the pending callback.

Custom prototype overrides on supported plain Object/Array/FunctionObject and custom ScriptObject
nodes are restored as graph edges when the prototype object is supported. Native callables are
rebound through global/prototype data and accessor aliases, and their mutable own properties are
archived. Distinct runtime-created `FunctionObject`s can rebind by a process-local executable
identity to a canonical target-player alias, without persisting code pointers. Native
implementations with no canonical alias, other native wrappers, and most AVM2 runtime roots remain
unsupported.

`Player` exposes scoped AVM1 object-subgraph APIs and partial `snapshot_avm1_runtime_archive`/`restore_avm1_runtime_archive` APIs. Archives carry AVM1 stack/register/constant-pool values, interpreter scalar flags, and added/modified/deleted bindings in both AVM1 global environments. The active clip list is recorded as child-index paths with a manifest of character, depth, name/visibility, matrix, MovieClip playhead, and AVM1 pending-removal state. The new `pending_removal` node field defaults to false when loading older schema-v3 archives. Restore reconstructs missing library-backed display children after SWF preloading, removes live children absent from the saved tree, reapplies name/visibility/matrix, render order and MovieClip timeline cursors, restores pending negative-depth removals, and restores MovieClip, Button, and EditText wrapper own properties (including supported object/array edges). Some occupied-depth and lifecycle mismatches remain unsupported. Bytecode-backed AVM1 functions and captured scopes are archived; built-in callable code is rebound through global/prototype data and accessor aliases while mutable own properties are restored from the archive. Runtime-created function wrappers whose native code is present in the target alias graph are rebound through that canonical node. Other native AVM1 wrappers, unmatched native executables, and AVM2/runtime roots remain unsupported.

The headless worker now supports `stateSlot`, `saveState`, `restore`, and `--stateFile` through the combined runtime archive. Replies remain `partial:true` while unsupported roots remain. Save is two-phase: pause only for graph capture, restore playback state, then encode JSON and write outside the GC snapshot operation. Startup preloads definitions and restores before executing a frame. The archive can allocate missing display objects, restore supported wrappers and loaded application Script globals without rerunning initializers, reapply saved render order and AVM1 pending-removal flags, and restore timer deadlines plus supported callback/argument graph state. Native executables without aliases, unsupported AVM2 globals, detached clip objects, and other Player roots remain unsupported. The worker also exposes debug-only `callFunction`, `cloneNativeCallable`, `removeDisplayChild`, `swapDisplayChildren`, `getDisplayChildren`, `setOwnProperty`, and `getOwnProperty` commands for cold-restore probes. `tests/ruffle_state_subprocess_tests.py` exercises MovieClip, Button, and nested EditText values, a captured root scope, a distinct runtime-created FunctionObject using Math.sin's native executable, child removal and occupied-depth replacement, reordered duplicate-character siblings, a delayed unload that retires at the next frame, and a SWF v5 Object→Array→Object cycle with prototype and definition-scope edges. The v5 probe also pins its non-closure call semantics. This is still a no-frame restore for a supported subset, not a complete full-runtime checkpoint. Combined Player APIs now cold-test AVM1+AVM2 archive restoration and the worker uses them; unsupported globals, non-timer queue/event roots, and portable detached clips remain next. Route files retain the SWF hash, route frame cursor, both playheads, requested route-time cursor, and the state-changing `frame`/`tick`/`input` command prefix. Loading reconstructs the headless player by replaying that prefix; this avoids hand-replaying the route but is not an instant in-memory snapshot. `wallClockMs` is requested route time, not host elapsed time or an exact AVM1 `GetTimer` snapshot.
Schema 27 adds AVM2 `flash.media.Video` StageObjects, preserving dimensions,
identity, dynamic properties, and slots. Schema 60 also preserves stage-attached
AVM2 Video wrappers and their pre-decode AVM2 NetStream identity. Embedded SWF
video streams, parsed FLV and decoder-consumed media state remain fail-closed.
Active timeline audio streams and decoded/attached StreamManager NetStreams,
queued or AVM2 LocalConnections, active NetConnections, sockets, and host
ExternalInterface callbacks/providers fail closed. AVM1/AVM2 NetStream source
buffers can be saved before decoder consumption. AVM1 LocalConnection listener
roots and connection-name handles are cold-restored when no messages are
queued. Desktop disables Save State while unsupported active runtime roots are
present; completed one-off URL requests, URL buttons, and external child SWFs
do not leave a permanent save block. Schema 43 preserves weak AVM2
OrphanManager MovieClip/LoaderDisplay roots. Schema 44 preserves AudioManager
global transform/buffer configuration and DisplayObject sound transforms,
scale9Grid/scrollRect twip bounds, and the script-transformed flag. Schema 28 adds built-in AVM2 `SimpleButton` StageObjects, preserving
current state, tracking/flags, all four state-child references, and child
display transforms. Schema 45 adds ABC-backed custom subclasses with class
identity and a strong class-object graph edge. Schema 46 captures registered non-stream event-sound assets, decoder position,
SoundInfo cursor, local transform, and optional stage-relative display identity
for single-pass sounds. Schema 47 adds graph-backed active AVM2 SoundChannel
wrappers, preserving properties, slots, prototype edges, and identity while
reconnecting the restored channel to its resumed event sound. Schema 48 adds
loaded AVM2 Sound object roots with source-asset bytes, ID3 identity, and script
graph state. Active event sounds preserve their shared source SoundHandle with
the captured Sound object, keeping Sound.stop() identity intact. Schema 49 preserves empty AVM1 Sound wrapper targets and position/duration
state. Schema 50 reconnects active AVM1 Sound wrappers and multiple active
single-pass event instances to a shared restored source handle, preserving
`Sound.stop()` semantics. Schema 51 checkpoints registered AVM1 Sound source
assets even while wrappers are inactive, preserving shared source identity
across wrappers. Schema 52 captures active timeline streams with owner paths,
stream start-frame/tag cursors, and decoder positions, then rebuilds them from
the owner MovieClip's SWF data during cold restore. External `loadSound()`
sources/streaming, timeline substreams, looped or enveloped sounds, and
unsupported backends remain fail-closed. Schema 53 captures open context-menu
items and callback identities, retaining graph-backed AVM1/AVM2 callbacks and
stage-relative owner/text paths. Detached callback targets and unsupported
callback graphs remain fail-closed. Unsupported button subclasses and state-child node kinds also
remain fail-closed; supported state roots retain nested display graphs,
including shape children inside MovieClips. Schema 54 checkpoints supported
detached AVM1/AVM2 drag targets through graph-root IDs, preserving the target
object alongside pointer and constraint state. Schema 55 preserves detached
root transforms and visibility. Schema 56 graph-roots detached MouseData hover
and press targets and rejects inconsistent detached AVM2 MovieClip and AVM1
Button/EditText paths and wrong AVM1/AVM2 context-menu callback node families
during archive validation, before Player mutation. Cold restore structurally
validates mouse/drag paths before bootstrap and resolves them only after
rebuilding the saved display tree. A full-Player cold-restore regression
roots a live button from an application Script global. Schema 57 records AVM1
LocalConnection listener roots and connection-name handles; queued messages and
AVM2 LocalConnection registrations remain fail-closed. Active NetConnections,
including server-backed games, intentionally remain blocked.
Schema 58 preserves active AVM1 NetStream source bytes, expected length,
bufferTime, and manager membership before decoder consumption. Parsed FLV and
video decoder states remain fail-closed at that point.
Schema 59 extends that pre-decode source-buffer checkpoint to AVM2 NetStream
objects, preserving their class, script properties/slots, default client
identity, and active manager membership as well as the shared source bytes.
Schema 60 links stage-attached AVM2 Video objects through the AVM1 display-tree
manifest, preserving the Video wrapper and its identity-shared pre-decode
NetStream on cold restore. Schema 61 preserves an FLV header parse and source
cursor before any media tag is consumed. FLV video-frame parsing and
consumed video decoder state remain fail-closed. Schema 62 snapshots active
FLV audio substream chunks, format, and decoder position, then replays the
substream cursor on cold restore when the audio backend supports it.
Schema 63 preserves an embedded SWF Video's decoded frame cursor and seeks the
recreated decoder to that frame on cold restore. Consumed NetStream video and
external video decoder state remain fail-closed at that point. Schema 64
records FLV NetStream video registration, codec configuration, and successfully
decoded encoded frames, then rebuilds the decoder on cold restore for
checkpoint-capable software codecs. Transaction rollback restores the saved
NetStream cursor and bitmap, then rebuilds the backend decoder from saved
history before consuming another frame; replaced decoder registrations are
released. `ExternalVideoBackend` advertises checkpoints only for its
software-proxied codecs. Opaque or asynchronous H.264 remains fail-closed. A
cold-Player integration test verifies that an attached AVM2
Video reconnects to the identity-shared NetStream and receives its replayed
frame. A full-runtime late-failure regression starts with an already-decoded
NetStream attached to an AVM2 Video, then verifies the original display/wrapper
identity, StreamManager root, and live backend decoder handle survive rollback
and remain usable. Schema 65 stores the effective PlayerVersion in full, including major,
minor, build, and internal-build components. Schema 66 graph-archives AVM1 Transform
wrappers with their MovieClipReference path and cached weak target edge. Schema 67
preserves AVM1 TextSnapshot captured text chunks and offsets. Schema 68 preserves
AVM1 TextFormat's supported formatting payload. Desktop initializes a fresh Player
with that version before preload, and core restore applies it before graph
restore; legacy headers without a saved version preserve the target Player's
configured version. If graph restoration fails late, the target's prior version
is restored along with the other checkpointed runtime state.
Schemas 67-97 extend the archive with AVM1 text/XML, filters and BitmapData,
plus AVM1 Video wrapper identity, embedded-SWF frame cursors, AVM1 NetStream
source edges, and AVM1 MovieClipLoader parse/completion and pending-request state. See
`docs/PLAYER_STATE_SERIALIZATION.md` for the complete schema history and
current fail-closed boundaries.

Late restore errors stop checkpointed event sounds and timeline streams started
during that restore, restore the target AudioManager settings, and clear
LoadManager entries and pending Loader callbacks created by the failed attempt,
and restore the target's previous timer scheduler, AVM2 domain/TranslationUnit
registry slots, and definition/class maps of domains that existed at entry.
GC-rooted display-container checkpoints now restore the original child lists,
parent links, and MovieClip frame/tag/play cursors after a late failure. Script
runtime checkpoints also restore action queues, SharedObject caches, unbound
text-field references, context-menu, mouse/drag and orphan state. AVM1/AVM2
AVM2 transaction checkpoints also restore loaded Script-global initialization
flags and global-object properties/slots/prototypes; AVM1 global bindings and
constructor-registration maps plus recursively reachable AVM1 object properties,
watchers, and interface links are restored too. AVM1 Date, ColorTransform,
FileReference, LocalConnection, NetConnection, NetStream, SharedObject, Sound, StyleSheet, XML, XMLNode, and XmlSocket wrapper payloads are also
checkpointed. XML rollback retains document declaration/doctype/status/loaded
state, the `idMap` graph, and connected node identities, values, parent/sibling/
child links, attributes, and cached `childNodes` arrays. AVM1 BevelFilter,
BlurFilter, ColorMatrixFilter, ConvolutionFilter, DropShadowFilter, GlowFilter,
GradientBevelFilter/GradientGlowFilter,
and DisplacementMapFilter fields plus nested AVM2
base properties/slots/prototypes are also checkpointed. DisplacementMapFilter
preserves its BitmapData reference/payload, point, components, scales, mode, and
color/alpha. AVM1 BitmapData rollback synchronizes GPU writes before
preserving CPU pixels, dimensions, transparency, and disposal state, then
recreates its GPU resource on demand. Rollback restores AVM2 Array, Vector, Date, RegExp,
ByteArray, XML, XMLList, TextFormat, Matrix3D,
SoundTransform, AVM2 StyleSheet rules, and nested SharedObject data-reference
state. XML rollback preserves the wrapper's E4X node graph and node metadata; XMLList rollback
preserves its child wrappers, assignment target/property, dirty flag,
and referenced node graphs. Other mutable AVM1 wrapper payloads and some AVM2
intrinsic types remain to be covered.

## Checkpoint code and debug scalars

`PlayerStateArchive` is independent of the probe/debug scalar surface. Core's
`debug_scalars` module is behind the opt-in `debug_scalars` Cargo feature; the
headless probe example declares that feature as required. Normal library and
desktop/release builds do not compile these helpers. Enabling them is only for
the local dual-engine worker command above, not for capture, restore, or
checkpoint serialization.

No NativeSwfRunner build is needed for Ruffle-only save-state updates. The
dual-engine fixture suite can use the existing NSR Debug executable; rebuild
NSR's `build/` Release targets only after NSR source or build-configuration
changes. Scalars are compiled out there, so it is not a fixture-test binary.

## AVM1 stage quality

The debug worker publishes `avm1.player.quality_samples` from the current stage
quality. Low requests one sample, Medium two, High and Best four, High8x8
requests eight, and High16x16 requests sixteen. The worker's `SwBackend`
uses that count as a supersampling grid. The worker captures at a 2.25x physical
viewport scale by default, preserving one-sample Low edges at the desktop
reference's pixel size; set `RUFFLE_SWBACKEND_SCALE_FACTOR` to match another
display. Captured frame dimensions are physical pixels, while probe input
coordinates remain stage pixels.

## AVM1 timing and opcode costs

`RUFFLE_TRACE_AVM1_EXEC_LIST=1` records AVM1 clip-list visits, frame-action
queueing, and action-queue pops. Set
`RUFFLE_TRACE_AVM1_EXEC_LIST_FILTER=name1,name2` to keep only clips with those
instance names; omit the filter to record every clip. This trace is useful for
separating clip-list order from the later frame-action dispatch order.

`avm1_debug_worker` is built with `--features default_font,debug_scalars`; that makes
`NullUiBackend` provide Ruffle's bundled fallback font for headless device-font
requests, so captured EditText fields include their text. It shares
NativeSwfRunner's opt-in timing surfaces, so a route
can be measured on both engines without changing the probe script:

- `RUFFLE_TRACE_TIMING=1` prints one-second `[ruffle.timing]` windows with
  `ticks`, `tick_avg_ms` and `tick_max_ms` alongside the NSR
  `[worker.timing]` window from `NSR_TRACE_WORKER_TIMING=1`.
- `RUFFLE_PROFILE_AVM1_OPCODE_COSTS=1` reports the highest-cost dispatched
  AVM1 opcodes in NSR's `0xnn:us/count` format beside
  `NSR_PROFILE_AVM1_OPCODE_COSTS=1` plus `NSR_PROFILE_FRAMES=1`.

Run timing and opcode-cost probes as separate runs: both tracing and per-opcode
timing inflate the Ruffle interpreter enough to invalidate a clean tick-time
comparison. The worker's `goto`, `navigated` reply and debug-scalar surface are
also shared with NSR: `frame` is one-based, and `avm1.root.*`/`avm1.global.*`
scalars are emitted alongside clip properties so one poll key works on both.
Placed-instance scalars also expose the node's own color transform as
`colorMul.r/g/b`, `colorAdd.r/g/b`, and signed `alphaAdd`.
