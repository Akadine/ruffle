# Local AVM2 trace workflow

This local Ruffle checkout has an opt-in AVM2 interpreter trace for comparing
instruction execution with NativeSwfRunner. It records the ABC method index,
class, original byte offset, raw instruction bytes, decoded operation, resolved
branch target, and a short stack snapshot. Traced methods bypass Ruffle's
optimizer so the instruction indexes continue to map to ABC byte offsets.

From the Fedora Distrobox, run:

```bash
RUFFLE_TRACE_AVM2_METHOD=592 \
RUFFLE_TRACE_AVM2_CLASS=_-eP \
RUST_LOG=avm2_trace=info \
cargo run --package ruffle_core --example avm2_trace_runner -- /path/to/movie.swf 10
```

`RUFFLE_TRACE_AVM2_METHOD` accepts comma-separated method indexes or `all`.
Indexes are local to each ABC block, so use `RUFFLE_TRACE_AVM2_CLASS` to avoid
collisions between DoABC blocks. The headless runner uses null backends and
`NetworkingAccessMode::None`.
