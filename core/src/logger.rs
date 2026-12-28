//! First-class scoped trace logger for this instrumented checkout.
//!
//! Trace output is opt-in per *scope*: a named gate that can be turned on either
//! by an environment variable before the process starts (handy for one-off runs)
//! or at runtime by a caller (`logger::avm1_opcodes_enable()`) when a specific
//! moment of a replay needs tracing — for example the headless route runner
//! flipping the AVM1 opcode gate on the mouse-up that completes a puzzle.
//! Line format keeps the legacy `[ruffle.<area>]` prefix so existing greps match.
use std::env;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

static avm1OpcodeGate: AtomicBool = AtomicBool::new(false);
static avm1OpcodeCostGate: AtomicBool = AtomicBool::new(false);
static displayPlaceGate: AtomicBool = AtomicBool::new(false);
static timingGate: AtomicBool = AtomicBool::new(false);
static rabbitGate: AtomicBool = AtomicBool::new(false);
static AVM1_EXEC_LIST_TRACE_FILTER: OnceLock<Option<Vec<String>>> = OnceLock::new();

fn avm1_exec_list_trace_filter() -> &'static Option<Vec<String>> {
    AVM1_EXEC_LIST_TRACE_FILTER.get_or_init(|| {
        env::var_os("RUFFLE_TRACE_AVM1_EXEC_LIST")?;
        let filter = env::var("RUFFLE_TRACE_AVM1_EXEC_LIST_FILTER").unwrap_or_default();
        Some(
            filter
                .split(',')
                .filter(|candidate| !candidate.is_empty())
                .map(str::to_string)
                .collect(),
        )
    })
}

/// Whether AVM1 execution-list diagnostics were enabled when the process started.
pub fn avm1_exec_list_trace_active() -> bool {
    avm1_exec_list_trace_filter().is_some()
}

/// Whether an AVM1 execution-list trace should emit a clip with this name.
pub fn avm1_exec_list_trace_matches(name: &str) -> bool {
    let Some(filter) = avm1_exec_list_trace_filter() else {
        return false;
    };
    filter.is_empty() || filter.iter().any(|candidate| candidate == name)
}

/// Per-opcode interpreter cost, collected only while the cost gate is open.
struct Avm1OpcodeCosts {
    nanoseconds: [u64; 256],
    samples: [u64; 256],
}

impl Avm1OpcodeCosts {
    const fn new() -> Self {
        Self {
            nanoseconds: [0; 256],
            samples: [0; 256],
        }
    }
}

static AVM1_OPCODE_COSTS: Mutex<Avm1OpcodeCosts> = Mutex::new(Avm1OpcodeCosts::new());

/// RAII timer around one AVM1 opcode dispatch, mirroring NSR's opcode-cost probe.
pub struct Avm1OpcodeCostScope {
    opcode: u8,
    start: Option<Instant>,
}

impl Avm1OpcodeCostScope {
    /// Time one action when the gate is open and the activation is not playerglobal boilerplate.
    pub fn new(opcode: u8, countable: bool) -> Self {
        Self {
            opcode,
            start: (countable && avm1_opcode_costs_active()).then(Instant::now),
        }
    }
}

impl Drop for Avm1OpcodeCostScope {
    fn drop(&mut self) {
        let Some(start) = self.start else {
            return;
        };
        let elapsed = start.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        let mut costs = AVM1_OPCODE_COSTS
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        costs.nanoseconds[self.opcode as usize] =
            costs.nanoseconds[self.opcode as usize].saturating_add(elapsed);
        costs.samples[self.opcode as usize] = costs.samples[self.opcode as usize].saturating_add(1);
    }
}

/// True when the AVM1 opcode trace gate is on (runtime enable or env fallback).
pub fn avm1_opcodes_active() -> bool {
    if avm1OpcodeGate.load(Ordering::Relaxed) {
        return true;
    }

    return env::var_os("RUFFLE_TRACE_AVM1").is_some();
}

/// Turn the AVM1 opcode gate on for the rest of the process run.
pub fn avm1_opcodes_enable() {
    avm1OpcodeGate.store(true, Ordering::Relaxed);
}

/// Turn the AVM1 opcode gate off again, keeping a trace window bounded.
pub fn avm1_opcodes_disable() {
    avm1OpcodeGate.store(false, Ordering::Relaxed);
}

/// Emit one AVM1 opcode trace line.
pub fn avm1_opcodes_print(message: String) {
    eprintln!("[ruffle.avm1] {}", message);
}

/// True when per-opcode AVM1 timing is on (runtime enable or env fallback).
pub fn avm1_opcode_costs_active() -> bool {
    if avm1OpcodeCostGate.load(Ordering::Relaxed) {
        return true;
    }

    return env::var_os("RUFFLE_PROFILE_AVM1_OPCODE_COSTS").is_some();
}

/// Turn the AVM1 opcode-cost gate on for the rest of the process run.
pub fn avm1_opcode_costs_enable() {
    avm1OpcodeCostGate.store(true, Ordering::Relaxed);
}

/// Turn the AVM1 opcode-cost gate off again, keeping a profile window bounded.
pub fn avm1_opcode_costs_disable() {
    avm1OpcodeCostGate.store(false, Ordering::Relaxed);
}

/// Clear accumulated opcode timings at the start of a profile window.
pub fn avm1_opcode_costs_reset() {
    let mut costs = AVM1_OPCODE_COSTS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    costs.nanoseconds = [0; 256];
    costs.samples = [0; 256];
}

/// Return the highest-cost opcodes in NSR's `0xnn:us/count` format.
pub fn avm1_opcode_costs_top(limit: usize) -> Vec<String> {
    let costs = AVM1_OPCODE_COSTS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mut ranked: Vec<(u64, u8, u64)> = costs
        .samples
        .iter()
        .enumerate()
        .filter(|(_, samples)| **samples > 0)
        .map(|(opcode, samples)| (costs.nanoseconds[opcode], opcode as u8, *samples))
        .collect();
    ranked.sort_unstable_by(|first, second| second.0.cmp(&first.0).then(first.1.cmp(&second.1)));
    ranked
        .into_iter()
        .take(limit)
        .map(|(nanoseconds, opcode, samples)| {
            format!("0x{:02x}:{}us/{}", opcode, nanoseconds / 1000, samples)
        })
        .collect()
}

/// True when the display place/remove trace gate is on (runtime enable or env).
pub fn display_place_active() -> bool {
    if displayPlaceGate.load(Ordering::Relaxed) {
        return true;
    }

    return env::var_os("RUFFLE_TRACE_DISPLAY").is_some();
}

/// Turn the display place/remove gate on for the rest of the process run.
pub fn display_place_enable() {
    displayPlaceGate.store(true, Ordering::Relaxed);
}

/// Emit one display place/remove trace line.
pub fn display_place_print(message: String) {
    eprintln!("[ruffle.display] {}", message);
}

/// True when the timing trace gate is on (runtime enable or env).
pub fn timing_active() -> bool {
    if timingGate.load(Ordering::Relaxed) {
        return true;
    }

    return env::var_os("RUFFLE_TRACE_TIMING").is_some();
}

/// Turn the timing gate on for the rest of the process run.
pub fn timing_enable() {
    timingGate.store(true, Ordering::Relaxed);
}

/// Emit one timing trace line.
pub fn timing_print(message: String) {
    eprintln!("[ruffle.timing] {}", message);
}

/// True when the RabbitKiller pose trace gate is on (runtime enable or env).
pub fn rabbits_active() -> bool {
    if rabbitGate.load(Ordering::Relaxed) {
        return true;
    }

    return env::var_os("RUFFLE_TRACE_RABBITS").is_some();
}

/// Turn the RabbitKiller gate on for the rest of the process run.
pub fn rabbits_enable() {
    rabbitGate.store(true, Ordering::Relaxed);
}

/// Emit one RabbitKiller pose trace line (its call sites are parked in movie_clip.rs
/// because that title is a SWF v4 game whose hooks regressed; the gate stays live
/// so re-enabling the block is a one-line uncomment when rabbitkiller comes back).
pub fn rabbits_print(message: String) {
    eprintln!("[ruffle.rabbits] {}", message);
}
