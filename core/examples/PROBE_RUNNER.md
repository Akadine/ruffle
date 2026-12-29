# Shared Duel Probe Runner

`debug-tmp/PythonTools/probe_runner.py` drives the same route against NativeSwfRunner (NSR) and the local headless Ruffle worker. Keep route files and captures in `debug-tmp/`; the game corpus is user-owned.

## Native SWF Runner command-line help

Run `build/native-swf-runner --help` (or `-h`) to print the supported desktop and
diagnostic command forms. Help exits before constructing the Qt GUI or audio mixer,
so it is safe to use from a terminal or headless test. The CLI-help CTest gate checks
both aliases and the documented benchmark/debug-frame forms.

## Running the probe from the host shell

When the agent session's shell is the Fedora/Bazzite host rather than the `strata-box` Ubuntu container, every NSR build, test and probe command must run inside the container, because `build-container/` pins `CMAKE_COMMAND = /usr/bin/cmake` (host cmake is `/home/linuxbrew/.linuxbrew/bin/cmake`) and the runner binary links Ubuntu's glibc and Qt6. The repo is the same directory from both sides (`/var/home/Spidey1980/GithubProjects/NativeSwfRunner` and `/run/media/system/Extra/GithubProjects/NativeSwfRunner` share one inode), so wrap the commands:

```bash
distrobox enter strata-box -- bash -lc 'cd /var/home/Spidey1980/GithubProjects/NativeSwfRunner && \
  make -C build-container native-swf-runner runtime-tests -j6 && \
  QT_QPA_PLATFORM=offscreen ./build-container/runtime-tests tests/fixtures && \
  python3 debug-tmp/PythonTools/probe_runner.py --file debug-tmp/duel-audit/rabbitkiller/rkshotdiag.probe \
    --runner both --keep-going --game "SWF GAMES/RabbitKiller/rabbitkiller.swf" \
    --dir debug-tmp/duel-audit/rabbitkiller --tag <tag>'
```

Verified 2026-12-12: on the host the bare `make -C build-container ...` fails with `make: /usr/bin/cmake: No such file or directory` (exit 127), and the same command inside `strata-box` exits 0 with `2173 assertions passed` (`debug-tmp/build-entrycredit.txt`, `debug-tmp/duel-rk-entryguard.txt`).

## Build the Ruffle worker

The reference worker is `../RuffleTrace/core/examples/avm1_debug_worker.rs`. Build it from the Ruffle checkout when that source changes:

```bash
cd ../RuffleTrace
cargo build --offline -j 10 --package ruffle_core --features default_font --example avm1_debug_worker
```

The binary is `../RuffleTrace/target/debug/examples/avm1_debug_worker`.
The `default_font` feature makes `NullUiBackend` provide Ruffle's bundled fallback font for
headless device-font requests, so EditText and other device-font text are included in captured
frames.

The worker needs both pieces below for local external SWFs:

- `NullNavigatorBackend::with_base_path` rooted at the loaded SWF's parent directory. The default `NullNavigatorBackend::new()` has no base path, so relative URLs such as `level2.swf` cannot be resolved.
- A `NullExecutor` that lives as long as the player. Drop the player lock, call `executor.run()` after each frame or input step, then reacquire the lock. This polls the spawned loader futures; player ticks alone do not drain them.

The Ruffle worker reads its game path from `debug-tmp/json/worker.json`. The shared runner temporarily points that file at `--game` and restores the previous contents when the run ends. Run the driver from the NativeSwfRunner repository root so both workers use the same asset-relative game path.

## Route syntax

The route file has optional `[env]`, `[poll]`, `[points]`, `[keys]`, and `[compare_ignore]` sections plus a required `[steps]` section. Each step is `verb = arguments`; steps execute in file order.

### Environment variables

In `[env]`, use `nsr` or `ruffle` as the key, followed by one or more space-separated `NAME=value` assignments. The parser uses shell-style tokenization, so quote values that contain spaces. Variables are applied only to that engine's worker process.

For matched AVM1 random sequences, set the same unsigned 32-bit seed on both engines:

```ini
[env]
nsr = NSR_AVM1_RNG_SEED=123456
ruffle = RUFFLE_AVM1_RNG_SEED=123456
```

These are separate engine-specific variables; setting only one does not seed the other. Other trace and logging switches can be
added on the same engine line, for example `nsr = NSR_AVM1_RNG_SEED=123456 NSR_LOG_LEVEL=debug`.

A shared seed pins the starting AVM1 generator state; it does not force the same random sequence if the engines execute a
different number of `RandomNumber` actions. Save states store the original seed and draw count (not the engine's current
internal RNG value); restore replays the LFSR cursor so the next draw continues identically. When seeded behavior differs,
compare `avm1.player.rng_seed`, `avm1.player.rng_draw_count`, and the normalized opcode trace before concluding that one worker ignored its seed.
The shared-seed fixture confirms both seed variables produce the same initial draws.

### AVM1 quality comparisons

Both the probe runner and `tests/fixture_tests.py` accept `NSR_BINARY` as an
absolute path to a specific NSR executable. They default to the Debug tree.

NSR's synthetic per-instance bounds and placement child scalars are emitted
only when built with `NSR_ENABLE_DIAGNOSTICS=ON`; Release normally disables
them. Debug-state widths/heights can consequently fall back to static character
bounds or zero, while the separate `__timelineAvm1BoundsWidth/Height` values
remain active because AVM1 `_width` and `_height` use them. Treat missing or
fallback diagnostic values in a Release dump as an observer-surface difference,
not a state mismatch.

Poll `avm1.player.quality_samples` and `avm1.player.quality_linear` to inspect
NSR's requested StageQuality mode. Low returns 1, Medium 2, High and Best 4,
8x8 modes 8, and 16x16 modes 16. The live GUI renders the worker buffer at the
SWF's native stage dimensions; its View menu scales that completed image using
Unscaled, Zoom to Fit, Stretch to Fit, or Crop to Fit with filtered image
sampling. The worker's default 2.25x viewport remains available for headless
probe comparisons; the selected 4/8/16 coverage samples remain active at that
resolution unless the bounded scratch surface would exceed 33,554,432 pixels.

The local `RuffleTrace` `SwBackend` is custom diagnostic code, not a
production Ruffle renderer or a source of pixel-parity truth. Compare NSR's
software output with production Ruffle backends before claiming raster parity.
`NSR_DISABLE_ANTIALIASING=1` forces point coverage in NSR's stage renderer;
it is separate from the filtered display scaling used by the live widget.

`python3 debug-tmp/framecmp.py nsr.frame ruffle.frame diff.png` reports
every unequal RGB pixel. The route's built-in pixel comparison uses a
channel tolerance, so its count can be lower on gradients and bitmaps.

### NSR level credit walk trace

Set `NSR_TRACE_LEVEL_CREDIT=1` on the `nsr` line together with `NSR_LOG_LEVEL=debug` to print one line per loaded level per
host player-frame visit from the credit walk in `AvmSession::advance` (`src/avm_session_playhead.cpp`), in the NSR worker's log (the
runner leaves NSR logs at `debug` for `trace`/`tracecmp` steps):

```ini
[env]
nsr = NSR_AVM1_RNG_SEED=13 NSR_LOG_LEVEL=debug NSR_TRACE_LEVEL_CREDIT=1
```

```text
[DEBUG] [avm1.level] credit visit sim=6 prev=5 executed=1 credit=1 paused=0 navigated=0 tick=2
```

- `sim` is the host's processed player-frame sequence, `prev` the level's `lastHostSequence` before this visit, and `credit`
  the whole host player frames the level is advanced by after the navigation adjustment.
- `executed` is the number of host player frames this `advance()` actually processed, so `executed=0` visits credit nothing;
  `credit=0` combined with `navigated=1` shows the host's `GetURL`/`GotoFrame`/`Play` replacing the level's own advance.
- `paused` is the level session's park state (`pauseReason Game` after an AVM1 `Stop` 0x07) and `tick` is the level session's
  own frame counter, so a level that is crediting entries while `tick` stays put is being driven by nominal elapsed time
  rather than processed host player frames (`avm1.clip._level2.frameEntries` 90 against the reference's 8 in rabbitkiller,
  `debug-tmp/duel-audit/diag2/nsr-rg.worker.log`).

This is debug output only; it changes no engine behavior.

### Sections

- `[points]`: `name = x y` defines a named stage-pixel coordinate for `click` or `hover`.
- `[poll]`: `name = scalar-key` or `name = nsr-key ruffle-key` maps a short name to literal `debug-state` keys. With two keys, the first is used for NSR and the second for Ruffle. `dump` prints the selected values.
- `[keys]`: `TOKEN = code` lists the portable key tokens and expected trapped Flash key code used by `keysweep`.
- `[compare_ignore]`: one key-name substring per line excludes matching scalar differences from the primary mismatch count.
- `[steps]`: ordered probe operations, listed below.

### Supported step verbs

| Verb | Arguments | Behavior |
| --- | --- | --- |
| `frame` | `[count]` | Advance exactly `count` player frames (default 1), independent of wall-clock processing speed. Use for aligned state comparisons. |
| `tick` | `[count] dt=seconds` | Advance each worker by `count` ticks (default 1), each with the specified duration. Example: `tick = 90 dt=0.04`. |
| `click` | `point` or `x y` | Move to the coordinate, press, advance one deterministic frame while held, then release. Example: `click = start`. |
| `mouse` | `x y down|up` | Send one mouse button transition without inserting an enter-frame. Use with `tracecmp` to isolate press and release handlers. |
| `hover` | `point` or `x y` | Move the pointer without pressing. |
| `key` | `TOKEN [release]` | Send key-down. Add `release`, `true`, or `1` to send key-up immediately too. Tokens include `LEFT`, `SPACE`, and single printable characters. |
| `keysweep` | `poll-x poll-y` | Send each token in `[keys]`, then compare the selected x/y scalars with that token's expected code and its one-based list position. |
| `goto` | `label [play]` | Navigate the root timeline to a label; add `play` (or `true`/`1`) to play from there. Otherwise the destination is stopped. |
| `dump` | `label` | Capture both workers' debug scalars, print `[poll]` values, compare shared keys, and save state JSON files. |
| `trace` | `[opcodes|display] [on|off]` | Enable or disable the worker's opcode or display trace gate. Defaults to `opcodes on`. |
| `tracecmp` | `label` | Compare normalized opcode traces collected since the last trace window and save both raw and normalized logs. |
| `soundcmp` | `label` | Compare ordered sound requests since startup or the previous sound checkpoint and write per-engine `.sounds.log` files. Reports the first differing index, including a missing tail. |
| `shot` | `label` | Render both workers, save frame captures, and report a pixel comparison. The label becomes part of the capture filenames. |
| `routeSlot` | `1`…`6` | Select the route-checkpoint slot used by following `saveRoute` steps. |
| `saveRoute` | `[path]` | Save a portable replay checkpoint in the selected slot (or to an explicit path for a single-engine run). |

These are the verbs supported by the current `probe_runner.py`. An unknown verb is reported as `SKIP unsupported step` and does not perform an action. A `click` sends mouse move, press, one deterministic frame of held input, then release. Use `frame` rather than elapsed-time `tick` when comparing the same authored frame on slow or differently paced hosts. `shot` captures the current stage from both engines and reports a pixel comparison. `dump` compares shared debug scalars; keys reported by only one engine are advisory.

Use `soundcmp` after a frame or input step to compare timeline and button cues. The runner enables
`RUFFLE_TRACE_AUDIO` automatically with RuffleTrace `bdbb5882` or later. It reads NSR's worker replies
and the reference's resolved sound tags, comparing start/stop, asset ID and SyncNoMultiple. The
reference trace also gives the owner and local frame in its worker log. Stream blocks, global stops
and transforms are excluded. A cue match alone cannot establish that a decoder or speaker produced audio.

### Probe route checkpoints (replay, not runtime save states)

These checkpoints belong to the probe route/replay workflow. They serialize a
command prefix and reconstruct the route by replaying it; they do not snapshot
the engine's live AVM/display-object state and must not be treated as save
states. True engine state serialization is tracked separately in
`docs/PLAYER_STATE_SERIALIZATION.md`.

Add `routeSlot` and `saveRoute` directly to a route:

```ini
[steps]
frame = 50
routeSlot = 1
saveRoute =
frame = 5
routeSlot = 2
saveRoute =
```

The runner stores slot files as `<movie-file>.<slot>.route.json` in separate
`<dir>/route-checkpoints/nsr/<tag>/` and `<dir>/route-checkpoints/ruffle/<tag>/` folders. It writes one
canonical JSON payload to both workers and reports `[checkpointcmp]
byte-identical=true` when the files match. The file records `frame` and
`simulationFrameSequence` as the monotonic probe frame cursor, `playheadFrame`
per engine, the SWF SHA-256, `wallClockMs` (the duration requested by `frame`
and `tick` steps), and the route's state-changing command prefix.

Resume a side-by-side run using each engine's own file:

```bash
python3 debug-tmp/PythonTools/probe_runner.py \
  --file debug-tmp/my-route.probe --runner both --game path/to/movie.swf \
  --dir debug-tmp/my-route --tag resume \
  --route-file debug-tmp/my-route/route-checkpoints/nsr/original/movie.swf.1.route.json \
  --ruffle-route-file debug-tmp/my-route/route-checkpoints/ruffle/original/movie.swf.1.route.json
```

For a duel, both files are required and must be byte-identical; the runner
checks this before launching the workers. The worker options are `--routeFile`
and `--routeDir`. Ruffle's `Player` is not serializable, so these portable
headless checkpoints reconstruct state by replaying the saved `frame`, `tick`,
and `input` prefix. This makes a route easy to resume and compare but does not
skip the saved prefix's execution, and route `wallClockMs` is not host `GetTimer`
time. Native GUI `save`/`restore` remains NSR's separate runtime-state format.

Example route:

```ini
[points]
start = 610 275

[env]
nsr = NSR_AVM1_RNG_SEED=123456
ruffle = RUFFLE_AVM1_RNG_SEED=123456

[steps]
tick = 90 dt=0.04
click = start
tick = 20 dt=0.8
shot = f1
```

Run it from the repository root:

```bash
python3 debug-tmp/PythonTools/probe_runner.py \
  --file debug-tmp/duel-audit/rabbitkiller/rkshotdiag.probe \
  --runner both \
  --game 'SWF GAMES/RabbitKiller/rabbitkiller.swf' \
  --dir debug-tmp/duel-audit/rabbitkiller \
  --tag doc-proof \
  --keep-going
```

For routes that include `dump`, add `--keep-going` if the expected state difference should not stop the route before the screenshot. Route keys are literal; `[poll]` keys must match the exact worker scalar names. The runner normally stops after the first shared scalar mismatch, or the first trace mismatch, unless `--keep-going` is set.

## `first_div` and the Bugz collision probe

`tracecmp` reports `first_div` as the **zero-based index** of the first differing normalized opcode row. It is meaningful only
when both traces start from the same route phase; starting at worker startup can report an unrelated first-row difference
because Ruffle primes a frame before `ready` while NSR does not. Enable tracing before the input being investigated.

For `SWF GAMES/Old Swf Games/bugz.swf`, use the seed-13 route in
`debug-tmp/duel-audit/bugz/bugz-hit-second.probe` to start with Play Again, move to a red enemy, and poll `lives`/`score`.
The same route can be traced with `debug-tmp/duel-audit/bugz/bugz-first-div-input.probe`. Before the fix, that route's
`first_div=723` followed an `ActionCall` (`0x9e`) on `_root.instance18`: Ruffle ran the frame-2 `check` actions, while NSR
ended the caller script. The SWF puts `check` and `loop` labels on the same frame; NSR's single-value-per-frame label map
overwrote `check` with `loop`, so the collision check became a no-op. `Timeline.labels` now retains every label alias.

After the fix, the seeded trace reports `verdict=MATCH` and `first_div=None`; the red-enemy route reports `lives=3` and
`score=1` on both engines (starting at 4 lives). The `avm1-action-call-demo` runtime fixture now includes two labels on one
frame to prevent this regression.

## `8970onsen.swf` root-entry trace

Use `debug-tmp/duel-audit/onsen/start-entry-order.probe` to click Start and compare the aligned root-frame windows.
The root-22 window now matches after keeping a nested fresh child's first-frame entry in the normal player pass instead
of deferring it behind an older sibling. `avm1-root-fresh-nested-entry-order-demo.swf` pins the ordering with a root
scalar (`order=12`) and runs in the dual-engine fixture suite.

The root-23 difference was downstream of two behaviors: a fresh top-level clip needed to join the regular player
pass after the host root's `DoAction`, and `gotoAndStop(0)` must leave a stopped clip unchanged rather than clamp it to
frame 1. `resolveAvm1SpriteDestination` now rejects numeric frame values <= 0; zero-based `ActionGotoFrame` operands
are converted to one-based before reaching that resolver. `avm1-goto-zero-noop-demo.swf` pins the no-op behavior.
With both changes, `duel-root-entry-final2.probe.txt` reports root 22 and root 23 as `MATCH`, with 1,594 normalized
root-23 rows and `first_div=None`. The state route `duel-goto-zero-state-fixed.probe.txt` confirms root 23 keeps
`a=52` and `b=510` and both engines report `mpoint=510`, `mpointb=52`. The older `duel-root-entry-final.probe.txt`
is the pre-fix trace and should not be used as current evidence.

## Digininja first-lemon route

Use `debug-tmp/duel-audit/digininja/first-up-space.probe` for Play, Up for five frames, Up release, Space, then the
first-hit state and trace. Its `first_div=46` is only a generated instance-name offset: NSR reports `_root.instance208`
where Ruffle reports `_root.instance209`, followed by `instance207` vs `instance208`. Removing the normalized row's
`target=` field leaves all 65,724 opcode/offset/stack rows identical. Do not erase target names from the normalizer;
those names can be used by ActionScript paths.

The longer `up-space-idle-firstdiv.probe` records a `first_div=0` for each
post-Space window. It is still only a generated target-name offset: the
first-space window begins `_root.instance207` vs `_root.instance208`, and the
idle windows begin `_root.instance208` vs `_root.instance209`; these are the
same unnamed placements in each aligned action stream. Before the fix,
removing only the `target=` field exposed an extra collision-score branch in
NSR at row 139349: NSR ran sprite 95's offset-365 `Push` in the `exp += 10`
block while Ruffle moved to the next clip action at offset 0. The check reads
`/map/b`'s `_x` and `_y`; after the game moved that clip offstage to about
`(-1851.95,-1714.5)`,
`syncDisplayMatrixCache` had clamped its cached 16.16-twip translation to
signed 32-bit, making both reads `-1638.4`. That false zero-distance collision
re-awarded points on later frames.

Translation is an integer signed-32-bit SWF twip coordinate, not a signed
32-bit 16.16 value. The matrix cache now stores the 16.16-twip representation
wide enough to preserve that range. The generated SWF 4
`avm1-wide-script-translation-swf4-demo.swf` was Ruffle-green and failed on
NSR before the fix (`-1638.4` instead of `-1852/-1900`); it passes in both
engines now. With the title route, one Space followed by 120 idle frames stays
at `exp=20` in both engines. The explicit second KeyDown route also stays at
`exp=20` in both. Removing only target names leaves all offset/opcode/stack
rows identical in the traced first-space, idle, and repeat windows; the
displayed `first_div` remains name-only, so names are retained in the normal
target-aware comparison. The broad scalar report still shows the separate
root values `frameEntries=4/6` and `clipPlayingAtExecPass=1/0`; those remain a
distinct state-parity question, not the score-loop cause or a targetless
opcode-stream difference.

The user's first Space press changes `exp` 0→20 in both engines. The GUI bug was that a physical Space key supplied a
blank token that the host-key decoder trimmed.
NSR now maps it to `SPACE`, and the Qt surface forwards OS auto-repeat key transitions and their separate printable
text input, matching Ruffle Desktop. A generated SWF 4 Space-keypress fixture exercises that Qt input path in
`runtime-tests`.

The SWF's controller is a `DefineButton2` with `CondKeyPress` actions for Left, Right, Down, Up, and Space (button
codes 1, 2, 15, 14, and 32). The handlers choose the walk/jump labels; there is no `Key.isDown` check or key-up
controller action. Holding behavior therefore comes from repeated key-press events and/or the selected timeline
animation, not from NSR's held-key table. The Qt path now forwards repeat cycles like Ruffle Desktop.

## RabbitKiller external-level probe

RabbitKiller needs its startup timeline to reach the start screen before clicking. Use 90 ticks at `0.04` seconds, then click `(610, 275)`. To keep the comparison frame-aligned, advance the post-click interval with 400 ticks at `0.04` seconds. Ruffle caps catch-up at five frames per `Player::tick`, so 20 ticks at `0.8` seconds advance fewer player frames than NSR's `AvmSession::advance(0.8)`.

The seed-13 route is `debug-tmp/rkshotdiag-place.probe`. In the latest frame-aligned run, both workers reported `_level2.currentFrame=5`, 91 level-2 entries, `_level3.currentFrame=5`, and 92 level-3 entries. Ruffle reported 15 level-2 children and 11 level-3 children; NSR reported no level-2 children and 11 level-3 children. The screenshot difference was 9.1%, so this route remains a diagnostic, not a parity claim.

The headless Ruffle worker uses `NullAudioBackend`; its unavailable audio position must be `None`. Reporting a fixed position of zero makes Ruffle's stream-sync correction pull its frame accumulator negative and stalls the movie independently of the SWF's AVM1 behavior. Its `debug-state` also exposes `avm1.player.frames_advanced_total` (including the startup prime frame), `frame_accumulator_ms`, `time_offset_ms`, and `max_frames_per_tick` for scheduling diagnosis.

## Imported Ruffle AVM1 fixtures

`tests/make_fixtures.py` imports the trace fixtures supported by the local `../RuffleTrace`
adapter into the ignored `tests/fixtures/ruffle-import/` tree and runs the assertion emitter. It
emits each fixture's original Flash expected trace and
source SWF, `test.toml`, and expected-trace hashes as `trace.assertions.json`. The adapter refuses
to run a fixture when that emitted baseline is missing or its source inputs have changed.

Run one imported case against all three engines from the `strata-box` container:

```bash
python3 tests/import_ruffle_fixtures.py --runner triple --fixture avm1/call
```

Instrumentation is opt-in with `--action-trace` because it adds AVM1 work and synchronous logging,
which can affect timing-sensitive SWFs. Without that option all engines run the raw fixture. With
it, Adobe first baselines the instrumented disposable copy; after capture, Ruffle and NSR run those
same bytes. If capture fails, the adapter rebuilds the scratch fixture without markers and uses the
emitted Flash trace baseline. The run report stores marker labels, source-baseline validation, and
each engine's status under `debug-tmp/ruffle-import/`. A Ruffle mismatch remains included and is
marked for later review; it is not silently adopted as expected behavior.

Add `--action-trace` only for a diagnostic run that should compare instrumented copies:

```bash
python3 tests/import_ruffle_fixtures.py --runner triple --fixture avm1/call --action-trace
```

For a game, create a separate instrumented copy and select specific root or sprite frame scripts:

```bash
python3 debug-tmp/PythonTools/instrument_game_swf.py \
  'SWF GAMES/example.swf' --point root:1:1 --output debug-tmp/example-debug.swf
```

See [`../tests/fixtures.md`](../tests/fixtures.md) for fixture generation, assertion provenance,
and `SWFBuilder.addActionTrace()` details.

Clicking at `(610, 275)` after only 30 startup ticks hit the loading state and left the placeholder visible. The worker's relative-file navigator and executor were already configured correctly; waiting for the game to reach its start state, then allowing the load to advance, made the external levels appear.
