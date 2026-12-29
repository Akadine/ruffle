#!/usr/bin/env python3
"""Shared NSR/Ruffle worker probe with an optional Adobe32 screenshot side.

This is a focused replacement for the deleted generic driver. It reads the same
[env]/[poll]/[points]/[steps] route files, sends every step to both engines with
identical inputs and tick budgets, and writes one comparison report beside the
per-engine worker logs. It deliberately keeps no game-specific behavior.
"""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import os
import pathlib
import re
import shlex
import subprocess
import sys
from typing import Any

# The reference worker's frames are BMPs with a header PIL refuses, and bmp2png.py already
# knows that layout, so every image read out of Ruffle goes through it.
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1] / "ruffletrace"))
from bmp2png import read_bmp, write_png
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / "tests"))
from sound_cues import SoundCues
from adobe_screenshot import capture_adobe_screenshot, swf_stage_metrics


_TRACE_FIELDS = re.compile(
    r"offset=(\d+) opcode=0x([0-9a-fA-F]+) stack=(\d+)"
    r"(?: functionDepth=(\d+))? target=(\S+)"
)


def first_difference(a: list[str], b: list[str]) -> int | None:
    """Return the first differing entry, including a missing tail on either side."""
    for index, (left, right) in enumerate(zip(a, b)):
        if left != right:
            return index
    return None if len(a) == len(b) else min(len(a), len(b))


def normalize_trace_lines(lines: list[str]) -> list[str]:
    """Reduce both engines' opcode logs to comparable behavioral fields.

    NSR logs `[DEBUG] [avm1.step] ... root=0` with unpadded hex; Ruffle logs
    `[ruffle.avm1] ...` with padded hex and a different function-depth convention.
    Neither prefix nor depth is an opcode-stream difference. `ActionEnd` is an
    instrumentation artifact that NSR does not emit separately.
    """
    normalized: list[str] = []
    for line in lines:
        match = _TRACE_FIELDS.search(line)
        if not match:
            continue
        offset, opcode, stack, _depth, target = match.groups()
        opcode = f"{int(opcode, 16):02x}"
        if opcode == "00":
            continue
        # `_level0` is the main timeline on both engines: Ruffle's parse_level
        # maps a leading `_level0` token to the stage root, and NSR's resolveAvm1TargetObject
        # maps it to the top host root, so both target the SAME object. NSR keeps the
        # pushed `_level0/...` spelling in the step trace while Ruffle re-prints the
        # resolved instance path `_root....`. Fold the spelling so first_div indexes
        # behavior, not naming. Higher `_levelN` prefixes name distinct objects and
        # stay untouched.
        target = re.sub(r"^_level0(?=[/.:]|$)", "_root", target, flags=re.IGNORECASE)
        target = re.sub(r"^_root[/]", "_root.", target)
        normalized.append(f"offset={offset} opcode=0x{opcode} stack={stack} target={target}")
    return normalized


def compare_frames(
    nsr_bytes: bytes,
    ruffle_bytes: bytes,
    home: pathlib.Path,
    tag: str,
    label: str,
    pair: str = "nsr-ruffle",
) -> list[str]:
    """Compare both engines' rendered stage pixels and report where they differ.

    The reference worker answers `render` with a BMP and the native worker with a
    PNG, so the comparison happens after decoding rather than on raw bytes.
    """
    from PIL import Image, ImageChops, ImageOps  # type: ignore
    import struct

    def decode(payload: bytes, name: str) -> Image.Image:
        """Decode either engine's frame payload into an RGBA image.

        The reference worker's virtual surface writes a bottom-up 24-bit BMP whose
        header omits the planes/resolution fields PIL expects, and whose rows are
        padded to a multiple of four bytes. debug-tmp/ruffletrace/bmp2png.py already
        reads that layout (bit count at 30, row pitch rounded to 4, bottom-up rows,
        B,G,R pixel order), so the reference frames are decoded through it.
        """
        if payload[:2] != b"BM":
            return Image.open(io.BytesIO(payload)).convert("RGBA")
        width, height, rows = read_bmp(str(home / f"{name}-{tag}-{label}.frame"))
        image = Image.frombytes("RGB", (width, height), b"".join(rows))
        return image.convert("RGBA")

    lines: list[str] = []
    try:
        first = decode(nsr_bytes, "nsr")
        second = decode(ruffle_bytes, "ruffle")
    except Exception as error:
        return [f"  [framecmp {label}] verdict=ERROR reason={type(error).__name__}: {error}"]
    if first.size != second.size:
        lines.append(f"  [framecmp {label}] verdict=SIZE nsr={first.size} ruffle={second.size}")
        return lines
    delta = ImageChops.difference(first, second)
    red, green, blue, _alpha = delta.split()
    mask = ImageChops.lighter(ImageChops.lighter(red, green), blue)
    mask = mask.point(lambda value: 255 if value > 8 else 0)
    differing = mask.histogram()[255]
    total = first.width * first.height
    heading = f"[framecmp {label}]" if pair == "nsr-ruffle" else f"[framecmp {pair} {label}]"
    lines.append(
        f"  {heading} verdict={'MATCH' if differing == 0 else 'DIFF'} "
        f"size={first.size} pixels={total} changed={differing} "
        f"changed_pct={100. * differing / total:.1f}"
    )
    if differing:
        box = mask.getbbox()
        lines.append(f"    changed box cols={box[0]}..{box[2]} rows={box[1]}..{box[3]}")
        grid = 8
        cells = []
        for gy in range(grid):
            for gx in range(grid):
                block = mask.crop((gx * first.width // grid, gy * first.height // grid,
                                   (gx + 1) * first.width // grid, (gy + 1) * first.height // grid))
                share = 100. * block.histogram()[255] / max(1, block.width * block.height)
                if share > 1.0:
                    cells.append((gx, gy, share))
        for gx, gy, share in sorted(cells, key=lambda item: -item[2])[:12]:
            lines.append(f"    cell {gx},{gy} changed={share:.0f}%")
        suffix = "" if pair == "nsr-ruffle" else f"-{pair}"
        diff_path = home / f"framecmp-{tag}-{label}{suffix}-diff.png"
        ImageOps.invert(delta.convert("RGB").convert("L")).save(diff_path)
        lines.append(f"    diff={diff_path}")
    return lines


class ProbeWorker:
    """One headless worker process with JSON-line commands and optional binary frames."""

    def __init__(
        self,
        name: str,
        command: list[str],
        environment: dict[str, str],
        root: pathlib.Path,
        log_path: pathlib.Path,
        capture_sounds: bool = False,
        frame_rate: float = 0.0,
        checkpoint: dict[str, Any] | None = None,
    ) -> None:
        self.name = name
        self.root = root
        self.log_path = log_path
        self.log = log_path.open("wb")
        env = os.environ.copy()
        env.update(environment)
        self.sound_cues = SoundCues(log_path if name == "ruffle" else None) if capture_sounds else None
        if name == "ruffle" and capture_sounds:
            env["RUFFLE_TRACE_AUDIO"] = "1"
        self.process = subprocess.Popen(
            command,
            cwd=root,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self.log,
        )
        if not self.process.stdin or not self.process.stdout:
            raise RuntimeError(f"{name}: worker pipes unavailable")
        self.stdin = self.process.stdin
        self.stdout = self.process.stdout
        self.trace_offset = 0
        self.negotiated = False
        self.frame_rate = frame_rate
        self.history: list[dict[str, Any]] = list((checkpoint or {}).get("commands", []))
        checkpoint_playhead = (checkpoint or {}).get(
            "playheadFrame", (checkpoint or {}).get("frame", 1 if name == "ruffle" else 0)
        )
        if isinstance(checkpoint_playhead, dict):
            checkpoint_playhead = checkpoint_playhead.get(name, 0)
        self.latest_tick = int(float(
            checkpoint_playhead or 0
        ))
        self.route_elapsed_ms = float((checkpoint or {}).get("wallClockMs", 0) or 0)
        self.route_slot_number = int((checkpoint or {}).get("slot", 1))
        # A worker may print logger or progress lines before its handshake, so
        # scan ahead for the ready reply instead of trusting the first line; a
        # silent worker means the movie never loaded, which is worth naming.
        first = b""
        preamble: list[str] = []
        for _ in range(64):
            first = self.stdout.readline()
            if not first:
                break
            text = first.decode("utf-8", "replace").strip()
            if text:
                try:
                    early_reply = json.loads(text)
                except json.JSONDecodeError:
                    early_reply = None
                if isinstance(early_reply, dict) and early_reply.get("type") == "fullscreen":
                    # RabbitKiller issues FSCommand(fullscreen) during startup,
                    # before the worker's ready reply. It is a status event,
                    # not a failed handshake; this headless driver has no
                    # fullscreen surface to update.
                    preamble.append(text)
                    continue
            if text and not text.startswith(("[", "@FRAME", "dual probe", "step ")):
                break
            preamble.append(text)
        if not first:
            raise RuntimeError(f"{name}: worker produced no ready line (movie never loaded; "
                                f"check the worker log at {self.log_path})")
        if preamble:
            print(f"{name} preamble lines before ready: {len(preamble)}", flush=True)
        if first.strip() == b"READY":
            # The reference worker announces READY as plain text and then waits
            # for commands; it does not emit a second JSON ready line.
            self.ready = {"type": "ready"}
        else:
            self.ready = json.loads(first.decode("utf-8", "replace"))
        if self.ready.get("type") != "ready":
            raise RuntimeError(f"{name}: unexpected ready reply {self.ready!r}")
        self.latest_tick = int(float(
            self.ready.get("tick", checkpoint_playhead) or 0
        ))
        sequence = self.ready.get("simulationFrameSequence")
        if sequence is None:
            sequence = (checkpoint or {}).get("simulationFrameSequence", 0)
            if isinstance(sequence, dict):
                sequence = sequence.get(name, 0)
        self.simulation_frame_sequence = int(float(
            sequence or 0
        ))

    def send(self, command: dict[str, Any]) -> None:
        """Write one JSON command line to the worker."""
        verb = command.get("command")
        if verb in {"frame", "tick", "input", "goto", "pause", "resume", "focus", "quality", "resize"}:
            self.history.append(dict(command))
            if verb == "frame" and self.frame_rate > 0:
                self.route_elapsed_ms += 1000.0 / self.frame_rate
            elif verb == "tick":
                self.route_elapsed_ms += max(0.0, float(command.get("seconds", 0.0)) * 1000.0)
        payload = (json.dumps(command, separators=(",", ":")) + "\n").encode("utf-8")
        self.stdin.write(payload)
        self.stdin.flush()

    def read_json(self, wanted: set[str], timeout_note: str = "") -> dict[str, Any]:
        """Read reply lines until one has a requested type; fail on an error reply."""
        while True:
            line = self.stdout.readline()
            if not line:
                raise RuntimeError(f"{self.name}: worker EOF {timeout_note}")
            text = line.decode("utf-8", "replace").strip()
            if not text or text.startswith("@FRAME"):
                continue
            try:
                reply = json.loads(text)
            except json.JSONDecodeError:
                continue
            if reply.get("type") == "error":
                raise RuntimeError(f"{self.name}: worker error {reply!r}")
            if self.sound_cues is not None:
                self.sound_cues.observe(reply)
            if reply.get("type") in wanted:
                return reply

    def read_frame(self) -> bytes:
        """Read a frame reply plus its @FRAME marker and binary payload."""
        reply = self.read_json({"frame"})
        self.latest_tick = int(float(reply.get("tick", self.latest_tick) or 0))
        sequence = reply.get("simulationFrameSequence")
        if sequence is not None:
            self.simulation_frame_sequence = int(float(sequence or 0))
        marker = self.stdout.readline().split()
        if len(marker) != 2 or marker[0] != b"@FRAME":
            raise RuntimeError(f"{self.name}: malformed frame marker {marker!r}")
        return self.stdout.read(int(marker[1]))

    def negotiate(self) -> None:
        self.send({"command": "negotiate", "frames": "png-binary"})
        reply = self.read_json({"negotiated"})
        if reply.get("frames") != "png-binary":
            raise RuntimeError(f"{self.name}: unexpected frame format {reply!r}")
        self.read_frame()
        self.negotiated = True

    def tick(self, seconds: float) -> dict[str, Any]:
        self.send({"command": "tick", "seconds": seconds})
        reply = self.read_json({"advanced"})
        self.latest_tick = int(float(reply.get("tick", self.latest_tick) or 0))
        sequence = reply.get("simulationFrameSequence")
        if sequence is not None:
            self.simulation_frame_sequence = int(float(sequence or 0))
        return reply

    def frame(self) -> dict[str, Any]:
        """Advance one deterministic player frame, independent of host speed."""
        self.send({"command": "frame"})
        reply = self.read_json({"advanced"})
        self.latest_tick = int(float(reply.get("tick", self.latest_tick) or 0))
        sequence = reply.get("simulationFrameSequence")
        if sequence is not None:
            self.simulation_frame_sequence = int(float(sequence or 0))
        return reply

    def goto(self, label: str, play: bool) -> dict[str, Any]:
        """Jump the root timeline to a label through the shared worker command."""
        self.send({"command": "goto", "label": label, "play": play})
        reply = self.read_json({"navigated"})
        self.latest_tick = int(float(reply.get("tick", self.latest_tick) or 0))
        return reply

    def route_slot(self, slot: int) -> dict[str, Any]:
        """Select one of the worker's six route-checkpoint slots."""
        self.route_slot_number = slot
        self.send({"command": "routeSlot", "slot": slot})
        return self.read_json({"route-slot"})

    def save_route(self, checkpoint_json: str, path: str = "") -> dict[str, Any]:
        """Save a route-replay checkpoint to its selected slot or explicit path."""
        command: dict[str, Any] = {"command": "saveRoute", "checkpointJson": checkpoint_json}
        if path:
            command["path"] = path
        self.send(command)
        return self.read_json({"route-saved"})

    def input(self, event: str, x: float, y: float, pressed: bool = False) -> None:
        self.send(
            {
                "command": "input",
                "event": event,
                "x": x,
                "y": y,
                "pressed": pressed,
                "modifiers": 0,
            }
        )
        if event != "mousemove":
            self.read_json({"input-accepted"})

    def key(self, token: str, pressed: bool = True) -> None:
        """Send one key event as a portable token, not a host key code.

        The token is the key's *identity* -- `LEFT`, `SPACE`, or the single
        character it types -- which is the vocabulary the SWF spec itself uses
        for `CondKeyPress` (docs/swf-spec-19.txt:5501-5522). Each worker then
        translates it through its own input layer, so the probe compares the
        engines' translations instead of pinning one engine's host code space.
        A bare multi-digit decimal is still accepted and means the Qt host code
        the native worker's `keyPressEvent` and a recorded replay emit.
        """
        self.input("key:" + token, 0.0, 0.0, pressed)

    def state(self) -> dict[str, Any]:
        self.send({"command": "debug-state"})
        reply = self.read_json({"debug-state"})
        scalars = reply.get("scalars", {})
        if isinstance(scalars, dict):
            normalized = dict(scalars)
        else:
            normalized = {}
            for item in scalars:
                if isinstance(item, list) and len(item) == 2:
                    normalized[str(item[0])] = item[1]
        return normalized

    def render(self) -> bytes:
        self.send({"command": "render"})
        return self.read_frame()

    def take_sound_cues(self) -> list[str]:
        """Drain cue replies and the reference's stderr through the last input or frame."""
        # NSR writes sound replies after the command acknowledgement. A state
        # query orders both pipes without advancing either player.
        self.state()
        assert self.sound_cues is not None
        return self.sound_cues.take()

    def read_trace_lines(self) -> list[str]:
        self.log.flush()
        try:
            with self.log_path.open("rb") as f:
                f.seek(self.trace_offset)
                data = f.read()
                self.trace_offset = f.tell()
        except Exception:
            return []
        lines = []
        for raw in data.decode("utf-8", "replace").splitlines():
            line = raw.rstrip()
            if ("[avm1.opcode]" in line or "AVM1 Opcode" in line or "[AVM1]" in line
                or "[avm1.step]" in line or "[ruffle.avm1]" in line
                or ("id=" in line and "opcode=0x" in line and "offset=" in line)):
                lines.append(line)
        return lines

    def close(self) -> None:
        try:
            self.send({"command": "quit"})
            self.read_json({"bye"})
        except Exception:
            pass
        try:
            self.process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait(timeout=10)
        self.log.close()


def parse_probe(path: pathlib.Path) -> dict[str, Any]:
    """Parse the small route-file dialect documented in README_FOR_CLAUDE_CODE.md."""
    sections: dict[str, Any] = {"env": {}, "poll": {}, "points": {}, "keys": {}, "steps": [], "compare_ignore": []}
    section = ""
    for raw in path.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if line.startswith("[") and line.endswith("]"):
            section = line[1:-1]
            continue
        if section == "compare_ignore":
            sections["compare_ignore"].append(line)
            continue
        if "=" not in line:
            continue
        key, value = line.split("=", 1)
        key = key.strip()
        value = value.strip()
        if section == "env":
            for token in shlex.split(value):
                if "=" in token:
                    name, contents = token.split("=", 1)
                    sections["env"].setdefault(key, {})[name] = contents
        elif section == "poll":
            sections["poll"][key] = value.split()
        elif section == "points":
            sections["points"][key] = tuple(float(part) for part in value.split())
        elif section == "keys":
            # `token = <trapped Flash keyPress code>`: the token is the key's identity
            # (`LEFT`, `SPACE`, or the single character it types) and the number is the
            # `CondKeyPress` code the fixture authored a button for, so the sweep asserts
            # which handler the press reached.
            sections["keys"][key] = int(value, 0)
        elif section == "steps":
            sections["steps"].append((key, value))
    return sections


def scalar_value(values: dict[str, Any], key: str) -> Any:
    return values.get(key, "<missing>")


def poll_key(route: dict[str, Any], name: str, poll: str) -> str:
    """Pick the engine's own spelling of a poll key (`nsr ruffle` order)."""
    keys = route["poll"][poll]
    return keys[0] if name == "nsr" and len(keys) > 1 else keys[-1]


def compare_states(first: dict[str, Any], second: dict[str, Any], ignore_substrings: list[str] | None = None) -> tuple[list[str], list[str], list[str]]:
    """Return shared-key diff lines, advisory lines, and ignored diff lines."""
    ignore_substrings = ignore_substrings or []
    diffs: list[str] = []
    ignored: list[str] = []
    shared = set(first) & set(second)
    for key in sorted(shared):
        left, right = first[key], second[key]
        if isinstance(left, (int, float)) and isinstance(right, (int, float)):
            same = abs(float(left) - float(right)) <= 1e-5
        else:
            same = left == right
        if same:
            continue
        line = f"{key}: nsr={left} ruffle={right}"
        if any(token.lower() in key.lower() for token in ignore_substrings):
            ignored.append(line)
        else:
            diffs.append(line)
    advisory = sorted(set(first) ^ set(second))
    return diffs, advisory, ignored


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--file", required=True, help="route file")
    parser.add_argument("--runner", choices=("nsr", "ruffle", "both", "triple"), default="both",
                        help="triple adds an Adobe32 startup screenshot at each shot step; Adobe input is not replayed")
    parser.add_argument("--game", required=True, help="movie path relative to the repo root")
    parser.add_argument("--route-file", help="start NSR from a portable probe route checkpoint")
    parser.add_argument("--ruffle-route-file", help="start Ruffle from its matching route checkpoint")
    parser.add_argument("--dir", dest="home", required=True, help="run output directory")
    parser.add_argument("--tag", required=True, help="run tag")
    parser.add_argument("--upto", type=int, help="stop after this many steps")
    parser.add_argument("--keep-going", action="store_true")
    args = parser.parse_args()

    root = pathlib.Path.cwd()
    home = (root / args.home).resolve()
    home.mkdir(parents=True, exist_ok=True)
    route = parse_probe(root / args.file)
    capture_sounds = any(verb == "soundcmp" for verb, _ in route["steps"])
    names = ["nsr", "ruffle"] if args.runner in {"both", "triple"} else [args.runner]
    if args.route_file and "nsr" not in names:
        parser.error("--route-file requires an NSR worker")
    if args.ruffle_route_file and "ruffle" not in names:
        parser.error("--ruffle-route-file requires a Ruffle worker")
    if len(names) == 2 and bool(args.route_file) != bool(args.ruffle_route_file):
        parser.error("side-by-side route loading needs both --route-file and --ruffle-route-file")
    if args.runner == "triple" and not any(verb == "shot" for verb, _ in route["steps"]):
        parser.error("--runner triple requires at least one `shot` step for Adobe32 capture")
    frame_rate = swf_stage_metrics((root / args.game).resolve())[2]
    swf_sha256 = hashlib.sha256((root / args.game).resolve().read_bytes()).hexdigest()

    def load_checkpoint(path: str | None) -> dict[str, Any] | None:
        if not path:
            return None
        value = json.loads(pathlib.Path(path).read_text(encoding="utf-8"))
        if not isinstance(value, dict) or value.get("format") != "NativeSwfRunner.probe-route":
            raise ValueError(f"not a Native SWF Runner probe route: {path}")
        return value

    checkpoints = {
        "nsr": load_checkpoint(args.route_file),
        "ruffle": load_checkpoint(args.ruffle_route_file),
    }
    if len(names) == 2 and args.route_file and args.ruffle_route_file:
        if pathlib.Path(args.route_file).read_bytes() != pathlib.Path(args.ruffle_route_file).read_bytes():
            parser.error("NSR and Ruffle checkpoint files must be byte-identical for a duel")

    # The reference debug worker still resolves its movie through
    # debug-tmp/json/worker.json. Point that file at this route's game and
    # restore the previous contents when the run ends, so --game is honored by
    # both engines instead of only by the native worker's command line.
    workerJson = root / "debug-tmp/json/worker.json"
    previousWorkerJson: bytes | None = None
    if "ruffle" in names:
        workerJson.parent.mkdir(parents=True, exist_ok=True)
        previousWorkerJson = workerJson.read_bytes() if workerJson.exists() else None
        workerJson.write_text(json.dumps({"swf": args.game}) + "\n", encoding="utf-8")

    workers: dict[str, ProbeWorker] = {}
    routeDirectories = {
        name: (home / "route-checkpoints" / name / args.tag).resolve() for name in names
    }
    for name in names:
        env = dict(route["env"].get(name, {}))
        # trace opt-in: if route/env requests opcode trace, ensure gates are set
        if name == "nsr":
            nsr_binary = pathlib.Path(
                os.environ.get("NSR_BINARY", str(root / "build-container/native-swf-runner"))
            )
            command = [str(nsr_binary), "--worker", args.game,
                       "--routeDir", str(routeDirectories[name])]
            if args.route_file:
                command.extend(("--routeFile", args.route_file))
        else:
            command = [str(root / "../RuffleTrace/target/debug/examples/avm1_debug_worker"), str(root), str((root / "debug-tmp/json/worker.json").resolve())]
            command.extend(("--routeDir", str(routeDirectories[name])))
            if args.ruffle_route_file:
                command.extend(("--routeFile", args.ruffle_route_file))
        workers[name] = ProbeWorker(name, command, env, root, home / f"{name}-{args.tag}.worker.log",
                                    capture_sounds=capture_sounds, frame_rate=frame_rate,
                                    checkpoint=checkpoints[name])

    runner_label = {"both": "dual", "triple": "triple"}.get(args.runner, args.runner)
    report: list[str] = [
        f"{runner_label} probe tag={args.tag} game={args.game} runner={args.runner}",
        "steps=" + str(len(route['steps'])),
    ]
    for worker in workers.values():
        ready = worker.ready
        if "simulationFrameSequence" in ready or "avm1ElapsedMs" in ready:
            report.append(
                f"  {worker.name}.ready frame={ready.get('tick')} "
                f"simulationFrameSequence={ready.get('simulationFrameSequence')} "
                f"routeFile={ready.get('routeFile')}"
            )
    if args.runner == "triple":
        report.append(
            "Adobe32 side: xdotool replays the route prefix from startup; frame/tick waits are wall-clock approximations"
        )
    adobe_failed = False
    adobe_actions: list[dict[str, object]] = []
    try:
        # No frame handshake: the probe only needs JSON replies. Negotiating a
        # PNG frame here can deadlock this minimal driver on a large stage.
        print("ready", flush=True)
        for index, (verb, rest) in enumerate(route["steps"], start=1):
            if args.upto and index > args.upto:
                break
            report.append(f"[step {index:03d}] {verb} {rest}".rstrip())
            print(f"step {index:03d} {verb} {rest}", flush=True)
            if verb == "frame":
                tokens = rest.split()
                count = int(tokens[0]) if tokens else 1
                if args.runner == "triple":
                    adobe_actions.append({"type": "frames", "count": count})
                previous_sequences = {
                    worker.name: int(getattr(worker, "simulation_frame_sequence", 0))
                    for worker in workers.values()
                }
                replies: dict[str, dict[str, Any]] = {}
                for _ in range(count):
                    for worker in workers.values():
                        replies[worker.name] = worker.frame()
                for worker in workers.values():
                    reply = replies.get(worker.name, {})
                    sequence_value = reply.get("simulationFrameSequence")
                    if sequence_value is None:
                        sequence_value = worker.state().get(
                            "avm1.player.frames_advanced_total", previous_sequences[worker.name]
                        )
                    sequence = int(float(sequence_value or 0))
                    elapsed_frames = sequence - previous_sequences[worker.name]
                    worker.simulation_frame_sequence = sequence
                    report.append(
                        f"  {worker.name}.advanced frames={elapsed_frames} requested={count} "
                        f"sequence={sequence} tick={reply.get('tick')} paused={reply.get('paused')}"
                    )
            elif verb == "tick":
                tokens = rest.split()
                fields = dict(token.split("=", 1) for token in tokens if "=" in token)
                seconds = float(fields.get("dt", "0.04167"))
                count = 1
                for token in tokens:
                    if "=" not in token:
                        count = int(token)
                        break
                if args.runner == "triple":
                    adobe_actions.append({"type": "wait", "seconds": count * seconds})
                replies: dict[str, dict[str, Any]] = {}
                previous_sequences = {
                    worker.name: int(getattr(worker, "simulation_frame_sequence", 0))
                    for worker in workers.values()
                }
                # Advance both players one input tick at a time. Draining one
                # worker's entire batch before ticking the other gives their
                # wall-clock AVM1 GetTime reads different elapsed intervals.
                for _ in range(count):
                    for worker in workers.values():
                        replies[worker.name] = worker.tick(seconds)
                for worker in workers.values():
                    reply = replies.get(worker.name, {})
                    sequence_value = reply.get("simulationFrameSequence")
                    if sequence_value is None:
                        sequence_value = worker.state().get(
                            "avm1.player.frames_advanced_total", previous_sequences[worker.name]
                        )
                    sequence = int(float(sequence_value or 0))
                    elapsed_frames = sequence - previous_sequences[worker.name]
                    worker.simulation_frame_sequence = sequence
                    report.append(
                        f"  {worker.name}.advanced frames={elapsed_frames} requested={count} "
                        f"sequence={sequence} tick={reply.get('tick')} paused={reply.get('paused')}"
                    )
            elif verb == "click":
                tokens = rest.split()
                if tokens[0] in route["points"]:
                    x, y = route["points"][tokens[0]]
                else:
                    x, y = float(tokens[0]), float(tokens[1])
                if args.runner == "triple":
                    adobe_actions.append({"type": "click", "x": x, "y": y, "frames": 1})
                for worker in workers.values():
                    worker.input("mousemove", x, y)
                    worker.input("mouse", x, y, True)
                    # Desktop delivery: the press must be seen by one enter-frame before
                    # release, or an on(press) handler can be skipped. Deterministic frame
                    # stepping keeps slow hosts from giving one engine fewer frames.
                    worker.frame()
                    worker.input("mouse", x, y, False)
                    report.append(f"  {worker.name}.click x={x} y={y}")
            elif verb == "mouse":
                tokens = rest.split()
                if len(tokens) != 3 or tokens[2].lower() not in {
                    "down", "up", "1", "0", "true", "false"
                }:
                    raise ValueError("mouse expects x y down|up")
                x, y = float(tokens[0]), float(tokens[1])
                pressed = tokens[2].lower() in {"down", "1", "true"}
                if args.runner == "triple":
                    adobe_actions.append({"type": "mouse", "x": x, "y": y, "pressed": pressed})
                for worker in workers.values():
                    worker.input("mouse", x, y, pressed)
                    report.append(
                        f"  {worker.name}.mouse x={x} y={y} state={'down' if pressed else 'up'}"
                    )
            elif verb == "drag":
                tokens = rest.split()
                if len(tokens) == 2 and tokens[0] in route["points"] and tokens[1] in route["points"]:
                    x1, y1 = route["points"][tokens[0]]
                    x2, y2 = route["points"][tokens[1]]
                elif len(tokens) == 4:
                    x1, y1, x2, y2 = map(float, tokens)
                else:
                    raise ValueError("drag expects two named points or x1 y1 x2 y2")
                if args.runner == "triple":
                    adobe_actions.append(
                        {"type": "drag", "x1": x1, "y1": y1, "x2": x2, "y2": y2}
                    )
                for worker in workers.values():
                    worker.input("mousemove", x1, y1)
                    worker.input("mouse", x1, y1, True)
                    worker.frame()
                    worker.input("mousemove", x2, y2)
                    worker.input("mouse", x2, y2, False)
                    report.append(
                        f"  {worker.name}.drag from={x1},{y1} to={x2},{y2}"
                    )
            elif verb == "hover":
                tokens = rest.split()
                # A named point is resolved before the numeric fallback: `dict.get`
                # evaluates its default eagerly, so a named point would otherwise
                # abort the run on `float(tokens[0])`.
                if tokens[0] in route["points"]:
                    x, y = route["points"][tokens[0]]
                else:
                    x, y = float(tokens[0]), float(tokens[1])
                if args.runner == "triple":
                    adobe_actions.append({"type": "move", "x": x, "y": y})
                for worker in workers.values():
                    worker.input("mousemove", x, y)
                    # Both worker protocols intentionally omit an input reply for
                    # mousemove. A state query is a zero-time barrier so a following
                    # tracecmp observes this hover before later inputs are queued.
                    worker.state()
                    report.append(f"  {worker.name}.hover x={x} y={y}")
            elif verb == "key":
                tokens = rest.split()
                token = tokens[0]
                release = len(tokens) > 1 and tokens[1].lower() in {"1", "true", "release"}
                if args.runner == "triple":
                    adobe_actions.append({"type": "key", "token": token, "pressed": True})
                    if release:
                        adobe_actions.append({"type": "key", "token": token, "pressed": False})
                for worker in workers.values():
                    worker.key(token, True)
                    if release:
                        worker.key(token, False)
                    report.append(f"  {worker.name}.key token={token} release={release}")
            elif verb == "keysweep":
                xpoll, ypoll = rest.split()
                for position, (token, trapped) in enumerate(route["keys"].items(), start=1):
                    if args.runner == "triple":
                        adobe_actions.extend((
                            {"type": "key", "token": token, "pressed": True},
                            {"type": "key", "token": token, "pressed": False},
                        ))
                    for worker in workers.values():
                        worker.key(token, True)
                        worker.key(token, False)
                    states = {name: worker.state() for name, worker in workers.items()}
                    cells = []
                    for name in sorted(states):
                        x = scalar_value(states[name], poll_key(route, name, xpoll))
                        y = scalar_value(states[name], poll_key(route, name, ypoll))
                        answered = (isinstance(x, (int, float)) and isinstance(y, (int, float))
                                    and abs(x - trapped) <= 1e-5 and abs(y - position) <= 1e-5)
                        cells.append(f"{name}={x},{y}{'PASS' if answered else 'FAIL'}")
                    report.append(
                        f"  [keysweep {token} trapped={trapped} step={position}] "
                        + " ".join(cells)
                    )
            elif verb == "goto":
                tokens = rest.split()
                label = tokens[0]
                play = len(tokens) > 1 and tokens[1].lower() in {"1", "true", "play"}
                if args.runner == "triple":
                    report.append("  adobe32.goto skipped (direct timeline navigation is not replayed)")
                for worker in workers.values():
                    reply = worker.goto(label, play)
                    report.append(
                        f"  {worker.name}.goto label={label} play={play} "
                        f"frame={reply.get('frame')} paused={reply.get('paused')}"
                    )
            elif verb == "routeSlot":
                slot = int(rest.strip())
                for worker in workers.values():
                    reply = worker.route_slot(slot)
                    report.append(f"  {worker.name}.routeSlot slot={reply.get('slot')}")
            elif verb == "saveRoute":
                path = rest.strip()
                if path and len(workers) > 1:
                    raise ValueError("saveRoute path override is only supported with one worker")
                primary = workers.get("nsr", next(iter(workers.values())))
                if any(worker.history != primary.history for worker in workers.values()):
                    raise RuntimeError("worker command histories differ; refusing a shared checkpoint")
                checkpoint = {
                    "format": "NativeSwfRunner.probe-route",
                    "version": 1,
                    "swf": args.game,
                    "swfSha256": swf_sha256,
                    "slot": primary.route_slot_number,
                    "frame": str(primary.simulation_frame_sequence),
                    "playheadFrame": {
                        name: str(worker.latest_tick) for name, worker in workers.items()
                    },
                    "simulationFrameSequence": {
                        name: str(worker.simulation_frame_sequence)
                        for name, worker in workers.items()
                    },
                    "wallClockMs": round(primary.route_elapsed_ms, 6),
                    "commands": primary.history,
                }
                checkpointJson = json.dumps(checkpoint, sort_keys=True,
                                            separators=(",", ":")) + "\n"
                saved: dict[str, dict[str, Any]] = {}
                for worker in workers.values():
                    saved[worker.name] = worker.save_route(checkpointJson, path)
                    reply = saved[worker.name]
                    report.append(
                        f"  {worker.name}.saveRoute slot={reply.get('slot')} path={reply.get('path')} "
                        f"frame={checkpoint['frame']} playheadFrame={worker.latest_tick} "
                        f"simulationFrameSequence={worker.simulation_frame_sequence} "
                        f"wallClockMs={checkpoint['wallClockMs']}"
                    )
                if len(saved) > 1:
                    contents = [pathlib.Path(saved[name]["path"]).read_bytes() for name in sorted(saved)]
                    identical = all(value == contents[0] for value in contents[1:])
                    digest = hashlib.sha256(contents[0]).hexdigest()
                    report.append(
                        f"  [checkpointcmp] byte-identical={str(identical).lower()} sha256={digest}"
                    )
            elif verb == "dump":
                states = {name: worker.state() for name, worker in workers.items()}
                for name, values in states.items():
                    report.append(f"  [{name} dump {rest}] keys={len(values)}")
                    for poll, keys in route["poll"].items():
                        key = keys[0] if name == "nsr" and len(keys) > 1 else keys[-1]
                        report.append(f"    {name}.{poll}={scalar_value(values, key)} ({key})")
                    dump_filter = os.environ.get("NSR_PROBE_DUMP_FILTER", "").lower()
                    if dump_filter:
                        for key in sorted(values):
                            if dump_filter in key.lower():
                                report.append(f"    {name}.match {key}={values[key]}")
                if len(states) == 2:
                    ignore = route.get("compare_ignore", [])
                    diffs, advisory, ignored = compare_states(states["nsr"], states["ruffle"], ignore)
                    report.append(
                        f"  [compare {rest}] verdict={'MATCH' if not diffs else 'DIFF'} "
                        f"shared-diff={len(diffs)} ignored-diff={len(ignored)} observer-surface={len(advisory)}"
                    )
                    for line in diffs[:64]:
                        report.append("    " + line)
                    for line in ignored[:8]:
                        report.append("    ignored " + line)
                    # Advisory = keys only one engine reports. Show them with the
                    # owning engine's value so a naming gap is visible, not silent.
                    for key in advisory[:40]:
                        owner = states["nsr"] if key in states["nsr"] else states["ruffle"]
                        report.append(f"    advisory {key}={owner[key]}")
                    if diffs and not args.keep_going and args.runner != "triple":
                        report.append("  stopping at first shared scalar difference")
                        break
                # Single-engine runs also dump state, so a one-sided route can still
                # be read key by key beside the duel's.
                for name, values in states.items():
                    (home / f"{name}-{args.tag}-state.{rest}.json").write_text(
                        json.dumps(values, indent=1, sort_keys=True))
            elif verb == "trace":
                # trace = opcodes on|off  (or display). sends to both workers.
                parts = rest.split()
                what = parts[0] if parts else "opcodes"
                on = len(parts) < 2 or parts[1].lower() in {"1","on","true"}
                for worker in workers.values():
                    worker.log.flush()
                    worker.trace_offset = worker.log_path.stat().st_size if worker.log_path.exists() else 0
                    worker.send({"command":"trace","what":what,"on":on})
                    reply = worker.read_json({"traced"})
                    report.append(f"  {worker.name}.trace what={what} on={on} reply={reply.get('type')}")
            elif verb == "soundcmp":
                cues = {name: worker.take_sound_cues() for name, worker in workers.items()}
                for name, lines in cues.items():
                    report.append(f"  [{name} sounds {rest}] cues={len(lines)}")
                    (home / f"{name}-{args.tag}-{rest}.sounds.log").write_text(
                        "".join(line + "\n" for line in lines), encoding="utf-8")
                if len(cues) == 2:
                    a, b = cues["nsr"], cues["ruffle"]
                    div = first_difference(a, b)
                    report.append(
                        f"  [soundcmp {rest}] verdict={'MATCH' if div is None else 'DIFF'} "
                        f"nsr={len(a)} ruffle={len(b)} first_div={div}"
                    )
                    if div is not None:
                        for name, lines in cues.items():
                            report.append(f"    {name}: {lines[div] if div < len(lines) else '<end>'}")
                        if not args.keep_going and args.runner != "triple":
                            break
            elif verb == "tracecmp":
                # tracecmp = after-p1-t1  (compare opcode logs since last trace on/reset)
                states = {name: worker.read_trace_lines() for name, worker in workers.items()}
                for name, lines in states.items():
                    report.append(f"  [{name} trace {rest}] lines={len(lines)}")
                    outp = home / f"{name}-{args.tag}-{rest}.trace.log"
                    outp.write_text("\n".join(lines) + "\n", encoding="utf-8")
                # The normalized form is what first_div indexes, so write it beside the
                # raw log: a later round can read the same lines the comparison used.
                for name, lines in states.items():
                    (home / f"{name}-{args.tag}-{rest}.normalized.log").write_text(
                        "\n".join(normalize_trace_lines(lines)) + "\n", encoding="utf-8")
                if len(states)==2:
                    raw_a, raw_b = states["nsr"], states["ruffle"]
                    a, b = normalize_trace_lines(raw_a), normalize_trace_lines(raw_b)
                    div = first_difference(a, b)
                    report.append(
                        f"  [tracecmp {rest}] verdict={'MATCH' if div is None else 'DIFF'} "
                        f"raw_nsr={len(raw_a)} raw_ruffle={len(raw_b)} "
                        f"norm_nsr={len(a)} norm_ruffle={len(b)} first_div={div}"
                    )
                    if div is not None:
                        for j in range(max(0,div-3),min(max(len(a),len(b)),div+8)):
                            la=a[j] if j<len(a) else "<end>"
                            lb=b[j] if j<len(b) else "<end>"
                            mark='>>' if j==div else '  '
                            report.append(f"    {mark} {j} nsr: {la[:180]}")
                            report.append(f"    {mark} {j} ruf: {lb[:180]}")
                        if not args.keep_going and args.runner != "triple":
                            report.append('  stopping at first trace divergence')
                            break
            elif verb == "shot":
                label = rest.strip()
                payloads = {}
                for name, worker in workers.items():
                    if not worker.negotiated:
                        worker.negotiate()
                    payload = worker.render()
                    frame_path = home / f"{name}-{args.tag}-{label}.frame"
                    frame_path.write_bytes(payload)
                    payloads[name] = payload
                    if payload[:2] == b"BM":
                        # The reference's BMP header has no planes/resolution fields, so
                        # viewers refuse the file; bmp2png.py rewrites it as a real PNG.
                        width, height, rows = read_bmp(str(frame_path))
                        png_path = frame_path.with_suffix(".frame.png")
                        write_png(str(png_path), width, height, rows)
                        report.append(f"  {name}.shot label={label} bytes={len(payload)} "
                                      f"file={frame_path} png={png_path} {width}x{height}")
                    else:
                        report.append(f"  {name}.shot label={label} bytes={len(payload)} file={frame_path}")
                if len(payloads) == 2:
                    report.extend(compare_frames(payloads["nsr"], payloads["ruffle"], home, args.tag, label))
                if args.runner == "triple":
                    adobe_path = home / f"adobe32-{args.tag}-{label}.png"
                    ok, detail = capture_adobe_screenshot(
                        root / args.game, adobe_path, actions=adobe_actions
                    )
                    if ok:
                        report.append(f"  adobe32.shot label={label} file={detail} mode=replayed-prefix")
                        report.extend(
                            compare_frames(
                                payloads["nsr"], adobe_path.read_bytes(), home, args.tag, label,
                                pair="nsr-adobe32",
                            )
                        )
                    else:
                        adobe_failed = True
                        report.append(f"  adobe32.shot label={label} ERROR {detail}")
            else:
                report.append(f"  SKIP unsupported step {verb}")
        for worker in workers.values():
            worker.close()
    except Exception as error:
        report.append(f"ERROR {type(error).__name__}: {error}")
        for worker in workers.values():
            worker.close()
        if previousWorkerJson is None:
            workerJson.unlink(missing_ok=True)
        else:
            workerJson.write_bytes(previousWorkerJson)
        (home / f"duel-{args.tag}.probe.txt").write_text("\n".join(report) + "\n", encoding="utf-8")
        print("\n".join(report[-20:]))
        return 1

    if previousWorkerJson is None:
        workerJson.unlink(missing_ok=True)
    else:
        workerJson.write_bytes(previousWorkerJson)
    destination = home / f"duel-{args.tag}.probe.txt"
    destination.write_text("\n".join(report) + "\n", encoding="utf-8")
    print("\n".join(report))
    print(f"report={destination}")
    return 1 if adobe_failed else 0


if __name__ == "__main__":
    sys.exit(main())
