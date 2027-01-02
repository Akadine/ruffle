# Full-runtime PlayerStateArchive and checkpoint workflow

The full-runtime `PlayerStateArchive` performs cold restore by bootstrapping
movie/domain/ABC metadata, restoring typed AVM1/AVM2 graph nodes without
advancing a frame, then reconnecting Loader roots, callbacks, and timer state.

## Availability and privacy policy

Runtime save/load is exposed only by the Desktop application and the headless
worker. The Web Player intentionally has no save-state UI or web-facing API;
this keeps archives (which can contain SWF/runtime data) from being exported
implicitly when a remotely hosted movie is loaded. Do not wire the core archive
methods into the Web Player. Any future web-facing support would require a
separate explicit product decision and must remain disabled by default.

Ruffle-only save-state changes are validated in this checkout and do not require
rebuilding NativeSwfRunner. The shared fixture sweep may use its existing NSR
Debug executable for comparison; rebuild NSR's `build/` Release targets only
when NativeSwfRunner source or CMake configuration changes. Release binaries
compile out debug scalars, so do not run fixture tests against that Release build.

## Schema history

Schema 12 archives without `display_kind` remain readable as LoaderDisplay
children. Schema 16 archives retain the earlier single-format EditText payload;
schema 17 adds default and per-range TextFormat state. Schema 18 adds static
character-backed Bitmap state, and schema 19 adds SWF-defined EditText variable
paths. Schema 20 adds AVM2 StyleSheet rules/slots and runtime-reassigned
TextField variable paths. Schema 21 adds detached default-transform FTE TextLine
state with uniform fallback formatting.

Schema 22 adds TextBlock and ContentElement graph nodes. Schema 23 adds
two-phase edges for TextBlock.firstLine and TextLine.textBlock/previousLine/
nextLine. Schema 24 adds typed FontDescription and ElementFormat nodes, linked
ContentElement formatting and TextBlock baseline fonts, and generated TextLine
fallback format spans. Schema 25 adds typed TabStop nodes, supported
TextBlock.tabStops vectors, and built-in SpaceJustifier/EastAsianJustifier state
with TextBlock links. Schema 26 adds GraphicElement width/height and its
optional DisplayObject reference, along with ContentElement AVM2 slot values.
Schema 27 adds AVM2 `flash.media.Video` StageObjects with dimensions,
display-object identity, dynamic properties, and slots. Schema 28 adds built-in
AVM2 `SimpleButton` StageObjects with current state, tracking/enabled/cursor
flags, four state-child identities, and child transforms.

Schema 29 records exact class counts per live TranslationUnit. Schema 30 adds
canonical ABC SHA-256; live units plus class, method, and script-global
references are checked against existing units or predicted root-then-LoadBytes
registration order. Domain/count/hash or table-index mismatches fail before
mutation. Earlier count-only archives retain their prior checks. Schema 31 adds
ContentElement event-mirror edges, EventDispatcher fixed slots, and ordered
DispatchObject listener records with callback graph edges. Schema 32 adds
lossless native payloads for boxed AVM1 Boolean, Number, and String objects.
Schema 33 adds raw AVM1 Date timestamps, including invalid/NaN bit patterns.
Schema 34 adds all eight AVM1 ColorTransform multiplier/offset bit patterns.
Schema 35 records AVM1 Button Up/Over/Down state in display-tree snapshots.
Schema 36 adds identity-preserving detached AVM1 Button/EditText roots,
including descendants and runtime EditText dimensions, text/HTML mode,
selection, scrolling, and supported flags. Schema 37 adds the default TextFormat
and lossless effective per-range TextFormat spans for AVM1 EditText; inline
HTML images remain fail-closed. Schema 38 captures held/toggled physical and
mapped input keys, last key/character, and click history, and preflights target
gamepad mappings before restore. Schema 39 adds mouse hover/press targets,
custom cursor registrations, the active custom/forced cursor, and drop-target
reentrancy state; targets use stage-relative paths resolved before mutation.
Schema 40 adds active AVM1 DragObject target paths, last mouse position,
lock-center mode, and constraints; missing targets are rejected before mutation.
Detached drag targets remain fail-closed. Schema 41 captures the AVM1
SharedObject identity cache as ordered key-to-graph-root records and preserves
the wrapper name and unflushed `data` graph. Schema 42 adds AVM2 SharedObject
cache roots with wrapper name, data object, dynamic properties, prototype, and
slots; cyclic data-to-wrapper identity is cold-tested. Schema 43 records weak
AVM2 OrphanManager roots without promoting them to permanent strong roots;
cold restoration re-registers LoaderDisplay/MovieClip orphan identities.
Schema 44 captures AudioManager global settings and per-DisplayObject sound
transforms, scale9Grid, scrollRect, and script-transformed state. Schema 45 adds
ABC-backed custom subclasses with TranslationUnit/class identity and a strong
class-object graph edge. Unsupported subclasses and state-child node kinds
remain fail-closed; supported state roots retain nested display graphs,
including shape children inside MovieClips.

Schema 46 captures registered event-sound assets, decoder position, SoundInfo
cursor, local transform, and optional stage-relative display identity for
single-pass sounds. Schema 47 adds graph-backed active AVM2 SoundChannel
wrappers, preserving dynamic properties, slots, prototype edges, and identity
while reconnecting them to resumed event sounds. Schema 48 adds loaded AVM2
Sound objects with source assets, ID3 graph identity, properties, slots, and
prototype edges. Active event sounds preserve and reconnect their shared
SoundHandle to the source Sound object, including SoundChannel wrapper
restoration. Schema 49 adds empty AVM1 Sound wrapper target/position/duration
state. Schema 50 reconnects active AVM1 Sound wrappers and restartable
single-pass event instances to one restored source SoundHandle, preserving
`Sound.stop()` behavior across multiple active instances. Schema 51 checkpoints
registered AVM1 Sound source assets even when wrappers are inactive, preserving
shared source identity across wrapper nodes. Schema 52 captures active timeline
streams with their stage-relative MovieClip owner, start frame, original SWF
tag cursor, and decoder position. Restore recreates the decoder from the owner
MovieClip's SWF data and reconnects the saved handle; unsupported audio backends
fail closed. Schema 53 preserves an open context-menu model, owner and EditText
paths, built-in actions, and graph-backed AVM1/AVM2 custom callbacks. Schema 54
adds graph-rooted detached drag targets for supported AVM1 wrappers and AVM2
display objects. Schema 55 preserves detached-root transforms and visibility,
which standalone AVM2 StageObject nodes do not otherwise carry. Schema 56
graph-roots detached mouse hover and button-press targets for AVM1 and AVM2
objects, preserving shared target identity and detached-root state. Archive
validation checks detached MovieClip and AVM1 Button/EditText paths before
bootstrap; stale target paths are rejected before runtime mutation. Context-menu
callback node families are checked before graph reconstruction. The host popup
is recreated by Desktop UI; detached callback targets and unsupported callback
graphs fail closed.

Schema 57 records AVM1 LocalConnection listener roots and connection-name
handles; queued messages and AVM2 registrations remain fail-closed. Schema 58
preserves active AVM1 NetStream source bytes, expected length, bufferTime, and
manager membership before decoder consumption. Schema 59 extends that pre-decode
source-buffer checkpoint to AVM2 NetStream objects, preserving class, script
properties/slots, default client identity, and active manager membership.
Schema 60 adds structural AVM1 display-tree links to graph-backed AVM2 Video
StageObjects, so attached Video instances can be recreated in a cold Player
while preserving the AVM2 wrapper and pre-decode NetStream identity/manager
state. Schema 61 also preserves an already-parsed FLV header and its source
cursor before any media tag is consumed. Schema 62 preserves active FLV audio
substream chunk ranges, format, and decoder position for NetStreams when the
audio backend can replay compressed substreams. Unsupported audio backends,
opaque/asynchronous external video, and other unsupported media remain
fail-closed. Schema
63 preserves embedded SWF Video frame cursors and reconstructs the decoded
frame by seeking in the restored SWF movie. Schema 64 records consumed FLV
NetStream video decoder registration, configuration, and encoded frame history
for replay on backends that explicitly support decoder reconstruction. Its cold
restore test covers an AVM2 Video wrapper reconnecting to the identity-shared
NetStream and receiving the replayed frame. Transaction rollback restores the
prior NetStream cursor and visible bitmap, then reconstructs the prior decoder
history before the next frame is consumed; replaced decoder registrations are
released. `ExternalVideoBackend` opts in for software-proxied codecs and for
H.264 when its synchronous OpenH264 decoder is configured. WebCodecs H.264,
opaque/asynchronous H.264, and H.264 without a loaded OpenH264 decoder remain
fail-closed. H.264 AVC sequence headers initialize a missing FLV NetStream
decoder, and consumed packets that produce no output are included in checkpoint
history so replay preserves decoder state without replacing the visible frame.
Both the Player archive path and a configured OpenH264 FLV replay test cover
this no-output case. A full-runtime late-failure regression starts
with a decoded NetStream attached to an AVM2 Video and verifies the original
display and wrapper identity, manager root, and still-usable backend decoder
handle survive the failed restore without leaked registrations.

Schema 65 adds scalar-header version 4 and records the effective emulated
PlayerVersion (major, minor, build, and internal-build components). Restore
initializes a fresh Desktop Player with that version before preload and applies
it to the Player, AVM1, and AVM2 before rebuilding graph nodes, so a forced
version such as 10.5 survives a cold restore. Legacy headers without a saved
PlayerVersion leave the target Player's configured version unchanged; a failed
late graph restore rolls back the target's prior PlayerVersion.
Schema 66 adds lossless AVM1 Transform wrapper state by graph-linking its
MovieClipReference node, preserving the path and any cached weak target identity.
Schema 67 preserves AVM1 TextSnapshot's captured text chunks and global offsets,
so its supported `getCount`, `getText`, and `findText` behavior survives restore.
Schema 68 preserves AVM1 TextFormat's complete supported formatting payload,
including exact floating-point bit patterns and wide string data.
Schema 69 preserves AVM1 XML document scalars and `idMap` identity, plus
connected XMLNode values, attributes, child ordering, wrapper identity, and
cached `childNodes` array references. XML children whose AVM1 wrapper has not
been instantiated remain fail-closed rather than being silently reconstructed
with a different script-object identity.
Schema 70 preserves parent and sibling links when an XMLNode wrapper is itself
the saved root, including cyclic references back to its owning XML document.
Schema 71 archives disconnected AVM1 XMLSocket wrapper timeouts and pending
read-buffer bytes. XMLSocket objects retaining host transport handles remain
fail-closed because those handles cannot be rebound safely.
Schema 72 archives AVM1 FileReference metadata, Date object edges, post data,
and selected file bytes; restore does not replay host dialogs or transfers.
Schema 73 preserves disconnected AVM1 NetConnection wrapper identity. Active
or server-backed connections and live socket transports are permanent security
exclusions: save files never capture or replay host transport/session state,
which could be edited to bypass server authority. Schema 74 archives queued AVM1 LocalConnection failures and
messages, including their send-time connection key, callback name, and AMF
arguments. Schema 75 archives AVM2 LocalConnection listener objects, callback
clients, and their ApplicationDomain identities. Schema 76 also archives
AVM2-originated queued messages, including source-domain identity and AMF0
arguments.
Schema 77 checkpoints active single-pass event-sound envelopes by saving the
remaining curve rebased to the decoder cursor. Envelope points are validated for
finite gains and strictly increasing sample positions; schema 76 archives remain
readable. Event-sound loops and unsupported decoder/backend state remain
fail-closed.
Schema 78 stores the raw AVM2 Date timestamp bits, preserving fractional,
out-of-chrono-range, and invalid Date values; earlier archives' integer
`timestamp_ms` payloads remain readable.
Schema 79 stores Stage3D visibility and placement, pending Context3D requests,
Stage3D wrapper identity, and untouched Context3D identity/profile. Cold restore
creates an empty Context3D against the target renderer. Context3D instances
touched by renderer commands and their resources remain fail-closed until typed
resource and redraw-state snapshots are implemented.
Schema 80 adds Texture3D wrapper nodes with their typed descriptor and
Context3D edge, plus ordered snapshots of successful pixel uploads. Cold restore
recreates texture resources against the target renderer and replays those
uploads in order. Context3D renderer state outside these texture uploads remains
fail-closed.
Schema 81 preserves completed, non-streaming AVM1 `Sound.loadSound()` wrapper
state and its registered source through the existing sound-source graph. In-flight
and streaming external sounds remain fail-closed.
Schema 82 preserves AVM1 StyleSheet native selector-to-TextFormat rules in
stable selector order. Duplicate selectors and invalid selectors or format
payloads fail validation; unsupported script-property graphs remain subject to
the existing fail-closed rules.
Schema 83 archives AVM1 BlurFilter blur-axis bit patterns and quality, restoring
the native wrapper's state directly. Non-finite axes or quality outside 0..15
fail closed.
Schema 84 archives all 20 AVM1 ColorMatrixFilter float bit patterns, preserving
NaNs, infinities, and signed zero exactly.
Schema 85 archives AVM1 GlowFilter color, alpha, quality, flags, blur axes, and
fixed-point strength, preserving finite blur-axis bit patterns exactly.
Schema 86 archives AVM1 DropShadowFilter distance, angle, and blur-axis bit
patterns alongside color, flags, strength, and hide-object state.
Schema 87 archives AVM1 BevelFilter distance, angle, blur axes, highlight and
shadow colors and alpha, strength, quality, knockout, and bevel type.
Schema 88 archives AVM1 GradientBevelFilter and GradientGlowFilter state,
including exact numeric fields, filter type, and each color/alpha/ratio stop.
Schema 89 archives AVM1 ConvolutionFilter dimensions, exact matrix/divisor/bias
float bits, alpha/clamp flags, and default color.
Schema 90 archives AVM1 DisplacementMapFilter exact scale bits, map point,
components, mode, and color, plus a strong graph reference to its `mapBitmap`.
BitmapData graph nodes preserve dimensions, transparency, disposal, and
renderer-synchronized pixel bytes; AVM1 BitmapData wrappers and mapped filters
share the same restored backing data. Mapped-filter cold restore is covered by
a full-runtime identity and pixel-state regression.
Schema 91 archives AVM1 Video wrapper properties and script-set dimensions,
then rebinds the wrapper to its restored stage Video through the structural
display-tree path. Only empty `VideoCodec::None` SWF streams are supported;
Schema 92 extends this path with the replayable decoded-frame cursor for
embedded SWF Video streams; restore seeks the target movie's stream back to
that frame rather than serializing decoder internals. AVM1 NetStream-attached,
external/host-dependent, and detached Video wrappers remain fail-closed at this
stage. Schema 93 adds a shared graph edge from an AVM1 Video wrapper to an
AVM1-rooted NetStream and restores that source identity with its checkpointed
stream state. AVM2-rooted streams attached to AVM1 Video wrappers and external
or host-dependent sources remain fail-closed. Full-runtime regressions check
cold wrapper restoration, embedded-SWF cursor replay, and AVM1 NetStream source
identity.
Schema 94 archives parsed AVM1 MovieClipLoader entries with their dynamic movie
data, structural target and base-clip paths, and broadcaster graph identity.
Cold restore rebinds the archived movie to the target before restoring its
display tree, then recreates the manager entry so preload can continue. The
regression advances the restored loader through completion and its first-frame
cleanup. At schema 94, pending external requests, failed AVM1 entries, and
non-Stage target/base paths remained fail-closed.
Schema 95 also archives the short AVM1 MovieClipLoader `Succeeded` phase before
its first-frame cleanup. Restore retains the broadcaster and target identity so
the next frame dispatches `onLoadInit` and removes the manager entry; a
cold-restored completion-phase regression covers this transition.
Schema 96 archives pending AVM1 MovieClipLoader requests with the original URL,
method, body/MIME type, ordered headers, and whether `onLoadStart` has already
been delivered. Restore reissues the saved request through the normal
`Player::fetch`/Navigator path, so host compatibility and network policy are
re-evaluated; it does not repeat `onLoadStart` when already delivered. Pending
request archives can contain sensitive URLs, headers, or POST bodies and
should be handled like other save-state data. A cold-restore regression checks
exact request preservation and reissue with a pending fake Navigator (no real
network request).
Schema 100 archives pending AVM2 `Loader.load` requests with the original URL,
method, body/MIME type, ordered headers, default ApplicationDomain identity,
and whether the LoaderInfo `open` event was already delivered. Restore rebuilds
the not-yet-loaded stream and placeholder root, then resumes the fetch through
Player/Navigator without repeating `open`; a cold-Player regression verifies
request reissue with a pending fake Navigator and restoration of the pending
LoaderInfo placeholder. Requests supplied with an explicit LoaderContext remain
fail-closed until that context graph can be preserved.
Pending AVM2 `loadBytes` behavior continues to use its separate completion
callback path.
Schema 101 adds reachable detached AVM1 Video wrappers as standalone display
roots. Their wrapper identity, dimensions, embedded SWF cursor, and locally
replayable NetStream source graph are preserved. AVM1 display references to
AVM2 StageObjects bind by structural path rather than reusable character IDs.
Schema 97 preserves failed AVM1 MovieClipLoader entries and the synthetic error
movie installed on their target. The error movie has no SWF byte stream, so its
snapshot carries an explicit error-movie marker and URL; cold restore rebuilds
the same stub directly without refetching or redispatching `onLoadError`. A
cold-Player regression verifies the failed manager status and restored target
URL.
Schema 98 adds graph-root IDs for detached AVM1 MovieClipLoader target/base
paths. A detached MovieClip retained by a loader is archived as a display-tree
root even after its AVM1 execution-list entry has been cleaned up; detached
character-backed MovieClips, Buttons, and EditTexts are reinstantiated from the
target movie. Unsupported detached root kinds remain fail-closed. Restore
resolves both paths from those restored graph roots after the AVM1 runtime tree
is rebound. A cold-Player regression removes a character-backed target from the
execution list before saving its pending request.
Schema 99 records AVM1's unloaded/removed flag on each display-tree node.
Runtime-created zero-character-ID MovieClip roots and nested empty clips use
empty clip shells and restore their saved tree and wrapper graph. Restored
detached MovieClips stay out of the AVM1 execution list unless the saved runtime
included them. A cold-Player regression checks a runtime-created loader target
after execution-list cleanup; the existing Stage-anchored
pending/parsed/failed tests remain in place.

Media decoder state without a supported replay path, active timeline audio
streams on unsupported backends, active NetConnections, socket wrappers, and host ExternalInterface
callbacks/providers fail closed at capture; these roots are never silently
dropped. AVM1/AVM2 NetStream source buffers can be saved before decoder
consumption, and AVM1/AVM2 LocalConnection listener roots/handles
restore, including AVM1 queued messages. Transaction rollback also checkpoints
NetStream source/manager state and AVM1/AVM2 LocalConnection registrations,
queued messages, and wrapper handles. Desktop disables Save State while unsupported
active runtime roots are present. Completed one-off URL requests, URL buttons, and external
child SWFs do not permanently block saving. Pending Context3D requests and
untouched Context3D wrappers are archived; once a Context3D has issued a
renderer command, saving remains fail-closed because TextureObject uploads
(including `ATFTextureData` uploaded through Flash APIs), GPU buffers/programs,
and renderer-context state are not archived or recreated. With the `jpegxr`
feature enabled, TextureObject retains the latest raw ATF payload per texture
side and clears it when that side is overwritten by a non-ATF upload; this data
is not yet serialized or rehydrated by player archives. AudioManager global
transform/buffer configuration and each DisplayObject's sound transform,
scale9Grid/scrollRect twip bounds, and script-transformed flag are captured.
AVM1 Video wrapper nodes rebind through the saved display-tree path for idle
Video state; detached wrappers and active/decoded source states remain
fail-closed rather than being reconstructed as new Video instances.

If a late restore error occurs after checkpointed event audio or timeline streams
have started, the restore path stops those new instances and restores the target
AudioManager's prior transform and stream-buffer settings. It also clears
LoadManager entries and pending Loader callbacks created by the failed attempt
(the target must be cold, so those are attempt-owned), restores the target's
prior timer scheduler, and reinstates the exact AVM2 domain and TranslationUnit
registry slots present before the attempt. It also restores definition and class
maps for domains that existed at entry. Existing display containers are retained
as GC-rooted child-list snapshots; on failure their children and parent links are
restored, along with MovieClip frame, tag cursor, and play state. A late unresolved
drag-target regression verifies the loaded display tree is removed while keeping
the target root identity. A GC-rooted runtime checkpoint also reinstates the prior
action queue, SharedObject caches, unbound-text-field list, context-menu model,
mouse/drag state, and AVM2 orphan list. The late-failure context-menu regression
checks that state created by the attempted restore does not leak into the target.
Existing AVM2 Script-global initialization flags and global-object properties,
slots, and prototype are checkpointed too; a late-failure regression checks that
an archived Script-global marker does not leak. AVM1 global environment bindings
constructor-registration maps, and recursively reachable AVM1 object base state
(own properties, watchers, and interface links) are checkpointed too; late-failure
regressions cover AVM1 global and nested native-callable markers. AVM1 Date,
ColorTransform, SharedObject, Sound, StyleSheet, XML, XMLNode, and BitmapData
payloads are checkpointed. BitmapData rollback synchronizes GPU writes before
capturing CPU pixels, dimensions, transparency, and disposal state; restored
pixels receive a newly registered GPU resource on demand. XML rollback retains
document declaration, doctype,
parse status and loaded state, the `idMap` graph, and connected node identity,
value, parent/sibling/child links, attributes, and cached `childNodes` arrays.
Nested AVM2 base properties/slots/prototypes are also checkpointed. Rollback
restores AVM1 BevelFilter, BlurFilter, ColorMatrixFilter, ConvolutionFilter,
DropShadowFilter, GlowFilter, GradientBevelFilter/GradientGlowFilter, and
DisplacementMapFilter fields, plus AVM1 XmlSocket timeout/read-buffer,
FileReference payload, NetConnection handle state, LocalConnection wrapper,
registration, and queued-message state, and NetStream source/manager rollback;
AVM2 Array,
Vector, Date,
RegExp, ByteArray, XML, XMLList, TextFormat, Matrix3D, SoundTransform, AVM2
StyleSheet rules, and nested SharedObject `data` reference state. XML rollback
preserves the wrapper's E4X node graph and node metadata; XMLList rollback
preserves child wrappers, assignment target/property,
dirty flag, and referenced node graphs. Other mutable AVM1 native-wrapper
payloads and some AVM2 intrinsic types remain outside these checkpoints and
still need coverage. A late-failure archive regression now
places an AVM1 Sound wrapper in the target global graph, fails after graph
restore using an unresolved drag target, and verifies its original position
and duration are still reachable along with the nested AVM2 ClassObject/Array
state.

Mouse and drag target paths are structurally validated before bootstrap and
resolve only after the saved Stage tree is restored. Stage-attached drag
targets use their structural path; detached targets additionally retain a
graph-root ID for the detached AVM1 wrapper or AVM2 StageObject. Unsupported
detached root kinds fail closed rather than silently losing their target or
pointer offset. Existing-tree target mismatches reject before mutation; a
target that can only be checked against the reconstructed tree is resolved
after graph restore, and late unresolved-target failures remain part of the
documented non-transactional boundary. Regressions cold-restore
hover/press and active drag state plus cursor state, reject structurally
invalid paths before bootstrap and semantically missing targets when an
existing display tree is available, continue the drag with
MouseMove before delivering MouseUp, and cold-restore dirty AVM1/AVM2
SharedObject cache entries without losing their keys, wrappers, or data graphs.
The AVM2 case also preserves a data-to-wrapper cycle and wrapper-owned state.
A full `restore_runtime_archive` regression roots a live button through an application Script global and cold-restores it in a fresh Player.
Restore checks known target-library MovieClip, Graphic, MorphShape, Text, EditText, Bitmap, and SimpleButton character types before domain/bootstrap mutation.
If the referenced movie is archived LoadBytes data, it verifies the character definition in that SWF snapshot first.
Missing or wrong-type characters are rejected with the Player unchanged.
For existing units, class descriptors verify archived domain, count, and canonical hash. For absent units, preflight predicts current-frame root ABCs followed by each LoadBytes movie's frame-zero ABCs in registration order; shifted/unbound IDs fail before mutation. Legacy count-only archives use domain/count checks, while archives without that metadata keep the conservative class-count fallback.
Pre-v29 archives without that metadata retain the conservative domain-wide SWF class-count fallback.
Regressions reject malformed class/method/script references and out-of-range indexes against loaded or predicted bootstrap ABCs while leaving target registries, frame, Loader handles, and callbacks unchanged. Loader default/movie domain IDs must be live, parent-linked, and compatible with the target domain prefix before bootstrap; live Loader ABC bindings are also matched by domain/count/hash. Loader content-root tag-stream cursors are bounded by the archived SWF byte length before bootstrap; the out-of-range regression leaves the target unchanged. Full restore also refuses targets with existing Loader-manager entries or post-frame callbacks, so a duplicate restore rejects before mutation. Timer scheduler scalars and AVM1/AVM2 callback edge types are validated against archived node tags before graph restore. Pending LoadBytes callbacks are restricted to their single detached MovieClip root path, and AVM1 runtime roots must resolve to AVM1 node tags before bootstrap. AVM1 clip-exec and action-queue display paths must resolve within the saved display manifest. The manifest also rejects duplicate/noncontiguous child indices, duplicate sibling depths, invalid depth/name encodings, and paths deeper than 512 before restore. Target preflight checks saved child parents against containers, ID-0 MovieClip materialization against target instances or archived StageObject/Loader child records, and each AVM1 display-tree character against its exact target parent movie or matching archived MovieClip/LoadBytes source. AVM2 StageObject child records also reject duplicate depths and display-kind/node-type mismatches before graph restoration. Before graph/bootstrap, restore also checks the target stage root identity and resolves external callable paths/accessors to target functions; mismatched roots or missing bindings fail without target mutation.
TextBlock scalar state, TextElement text/null state, rotation, ordered GroupElement children, and GraphicElement state restore through allocation-then-link passes, including cycles and shared display-object identity.
These nodes use preloaded FTE playerglobal classes without running their initializers.
Custom TextJustifier subclasses, unsupported EventDispatcher callback/node shapes, unsupported GraphicElement display objects, and dynamic own-property state remain fail-closed; ContentElement event mirrors preserve EventDispatcher slots, dispatch-list listeners, callback identity, priority, and capture flags.
Older archives remain accepted with their saved AVM2 StyleSheet rules/slots, EditText graph edges and formatting, SWF-defined variable paths, and static Bitmap state.

Completed LoadBytes roots support an empty current child tree or direct
graph-backed AVM2 `LoaderDisplay`, character-backed Shape/MorphShape and static
TextField children, guarded editable `EditText` values, unconnected `Video` and supported
`SimpleButton` state children, and nested runtime-created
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
selection, default TextFormat, ordered per-range formatting, SWF-defined and
runtime-reassigned variable paths, and AVM2 StyleSheet rule state with graph identity. Restored
variable-backed fields rebind after archived AVM1 properties are restored.
AVM1 StyleSheet native rules preserve selector-to-TextFormat state; unsupported dynamic StyleSheet property graphs, image spans, and dynamic Shape drawing remain fail-closed. FTE TextLines use a dedicated two-phase node codec; detached lines and connected block/sibling links are supported when the fallback display/text state remains within the supported subset. FontDescription, ElementFormat, TabStop and built-in Justifier identities are preserved through graph links. GraphicElement dimensions and optional DisplayObject links preserve shared StageObject references. ContentElement `eventMirror` links retain listener/callback state. Boxed AVM1 Boolean/Number/String wrappers, Date timestamps, ColorTransform bits, Transform MovieClipReference paths, captured TextSnapshot text, and TextFormat fields are lossless for finite numeric inputs. Custom TextJustifier subclasses, unsupported EventDispatcher callback/node shapes, unsupported GraphicElement targets, dynamic own-property state, and otherwise transformed FTE lines remain fail-closed. ContentElement event mirrors preserve ordered DispatchObject listeners and their callback graph edges.
LoaderDisplay nodes also carry a structural path so stage-anchored Loader
instances can be reattached before AVM1 display-tree
rebinding. The AVM1 pass binds shared AVM2 StageObjects by structural display
path rather than old-process display-object IDs or reusable character IDs, then
matches restored AVM2 children by saved depth/name.
Reachable detached AVM1 Video wrappers are serialized as standalone display
roots, retaining their wrapper identity and the Video source/frame state.

Missing script `ClassObject`s are rebuilt from their ABC definitions with
traits/prototypes but without running class initializers; archived object and
static properties are restored by the graph codec. Unsupported custom/dynamic
AVM1 StyleSheet property graphs, TextBlock-generated FTE TextLines, dynamic Shape drawings, and other unsupported
display classes remain fail-closed. Known target-library display-character mismatches for MovieClip, Graphic, MorphShape, Text,
EditText, Bitmap, and SimpleButton are rejected before domain/bootstrap mutation. When a referenced
SWF definition is only present in the archive's LoadBytes movie table, the same character ID/type
check runs against that archived SWF before bootstrap. Cold-restore regressions verify the target's
Script globals, domains, TranslationUnits, stage frame, and Loader count remain unchanged. Detached AVM1 clip-execution roots preflight against a unique target clip or root-SWF MovieClip template. Function-object, external-callable and native-alias references require exact node tags; queued ClipExecIndex targets are range checked; detached subtree manifests validate path continuity, sibling depths and node scalars before restore. Nested detached nonzero character IDs are checked against their owning target movie. If the detached root is absent from the target but uniquely belongs to a completed LoadBytes movie referenced by a strongly reachable Loader graph node, its entire saved subtree is checked against that exact archived SWF. Nested zero-ID LoaderDisplay nodes switch the subtree owner only when their saved detached-root path matches exactly one strongly reachable LoadBytes Loader. Ambiguous, orphaned, or unmatched Loader paths and ambiguous root owners fail closed; remaining graph/bootstrap failures are still open.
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
separate minimal-SWF test covers an empty completed root. The static TextField
child test also cold-restores an unconnected Video child and checks its dimensions
and AVM2 wrapper identity.
The Bitmap cold test checks SWF-backed pixel data, smoothing, pixel snapping,
visibility/name, and malformed pixel-snapping rejection.
The EditText cold tests round-trip HTML mode, independently formatted ranges,
default format, flags, dimensions, colors, selection, SWF-defined variable paths,
runtime-reassigned variable paths, linked AVM2 StyleSheet rules, detached FTE TextLine fallback state and generated style spans, TextBlock → GroupElement → TextElement content trees, shared ElementFormat/FontDescription identity, and connected two-line TextBlock/TextLine sibling graphs; malformed format/binding/StyleSheet/TextLine/FTE payloads are rejected, and legacy records remain readable.

Saving has a fast two-phase boundary. Capture walks the GC arena and builds
portable typed-node records with stable IDs while the Player is paused at an
idle frame boundary. The worker then restores the prior live run state before
JSON encoding and file I/O, so disk latency does not hold the arena borrow or
extend the pause. Loading validates the envelope and header, bootstraps the
target SWF/domain metadata, allocates all typed graph shells, fills edges in a
second pass, restores scheduler/timer/callback state, and renders without
executing a SWF frame before returning to the saved run state. Probe route
checkpoints are separate input-prefix replay files.

Ruffle Desktop exposes six per-SWF save/load slots under File; the selected
slot is marked in both menus, and Ctrl/Cmd+S and Ctrl/Cmd+L save/load that
selection. Slot archives live under the configured save directory at
`player-states/<canonical-swf-sha256>/slot-N.json`. Capture pauses only while
building the owned archive, then restores playback before JSON encoding and
disk I/O. Loading reads and validates off the UI thread, creates a fresh
paused Player, preloads its root SWF, verifies the canonical content hash, and
restores the graph before the first frame before resuming the prior play state.

The debug scalar API is not part of this archive. `ruffle_core::debug_scalars`
is compiled only with the opt-in `debug_scalars` feature, which is required by
the local probe-worker example; ordinary library and release builds leave it
out.

Focused validation:

```bash
cargo fmt --all -- --check
cargo check --locked --offline -j 10 --package ruffle_desktop
cargo test --locked --offline -j 10 --package ruffle_desktop
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font runtime_archive_cold_restores_mixed_completed_and_pending_load_bytes_tree
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font runtime_archive_cold_restores_avm1_movie_clip_loader
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font movie_clip_stage_object_cold_restores_timeline_character_and_cursor
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font movie_clip_stage_object_cold_restores_custom_symbol_class_without_constructor
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font movie_clip_child_cold_restores_static_text_field_character
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font movie_clip_child_cold_restores_static_bitmap_character
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font movie_clip_child_cold_restores_edit_text_value
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font movie_clip_child_cold_restores_runtime_edit_text_state
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font stylesheet_object_cold_restores_rule_state
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font detached_text_line_stage_object_cold_restores_fte_fallback
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font text_block_content_element_graph_cold_restores_in_two_passes
cargo test --offline -j 10 --package ruffle_core --lib --features serde,default_font runtime_archive_cold_restores_empty_completed_load_bytes_root
```
