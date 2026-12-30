//! Timer handling for `setInterval`/`setTimeout`/`Timer` AVM timers.
//!
//! We tick the timers during our normal frame loop for deterministic operation.
//! Every update runs all timers that are due, each at most once, in the order they
//! were created, like Flash Player does when it checks its timers.

mod timestamp;

use crate::avm1::ExecutionReason;
use crate::avm1::{Activation, ActivationIdentifier, Object as Avm1Object, Value as Avm1Value};
use crate::avm2::error::make_null_or_undefined_error;
use crate::avm2::object::FunctionObject as Avm2FunctionObject;
use crate::avm2::{
    Activation as Avm2Activation, Avm2, Error as Avm2Error, FunctionArgs, Value as Avm2Value,
};
use crate::context::UpdateContext;
use crate::display_object::{DisplayObject, TDisplayObject};
use crate::player_state::{
    NodeId, PlayerStateGraphBuilder, PlayerStateGraphError, PlayerStateRestoreError, SnapshotString,
};
use crate::string::AvmString;
use crate::{avm1::Avm1ValueSnapshot, avm2::Avm2ValueSnapshot};
use gc_arena::{Collect, Gc, Mutation};
use ruffle_common::duration::FloatDuration;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::ops::RangeTo;
use std::time::Duration;
use timestamp::TimerTimestamp;
use web_time::Instant;

/// The key of an active timer, which orders timers by the time when they should
/// fire and their sequence numbers.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Collect)]
#[collect(require_static)]
struct TimerKey {
    tick_time: TimerTimestamp,

    /// Sequence number of the timer.
    ///
    /// Sequence numbers have to be strictly increasing and never reused.
    /// They are used to order timers that should fire at the same time.
    sequence: u64,
}

impl TimerKey {
    /// The range of keys of timers that should have fired before the given
    /// time.
    fn due_before(time: TimerTimestamp) -> RangeTo<Self> {
        ..Self {
            tick_time: time,
            sequence: 0,
        }
    }
}

/// Manages the collection of timers.
#[derive(Collect)]
#[collect(no_drop)]
pub struct Timers<'gc> {
    /// The active timers keyed by the time when they should fire.
    timers: BTreeMap<TimerKey, Timer<'gc>>,

    /// The subset of `timers` that have an ID (those created by
    /// `setInterval`/`setTimeout`), keyed by that ID.
    ids: BTreeMap<i32, Timer<'gc>>,

    /// The last ID assigned to a timer created by `setInterval`/`setTimeout`.
    last_id: i32,

    /// The last sequence number assigned to a timer.
    last_sequence: u64,

    /// The current global time.
    #[collect(require_static)]
    current_time: TimerTimestamp,

    /// The clock of `getTimer()`.
    #[collect(require_static)]
    clock: Clock,
}

/// Portable scheduler and callback state for all Player timers.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TimersSnapshot {
    last_id: i32,
    last_sequence: u64,
    current_time_micros: u64,
    clock: TimerClockSnapshot,
    timers: Vec<TimerSnapshot>,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
enum TimerClockSnapshot {
    Real { elapsed_micros: u64 },
    Ticks { read_time_micros: u64 },
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct TimerSnapshot {
    id: Option<i32>,
    sequence: u64,
    tick_time_micros: u64,
    interval_micros: u64,
    is_timeout: bool,
    callback: TimerCallbackSnapshot,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
enum TimerCallbackSnapshot {
    Avm1Function {
        func: Avm1ValueSnapshot,
        params: Vec<Avm1ValueSnapshot>,
    },
    Avm1Method {
        this: Avm1ValueSnapshot,
        method_name: SnapshotString,
        params: Vec<Avm1ValueSnapshot>,
    },
    Avm2Callback {
        closure: Option<NodeId>,
        params: Vec<Avm2ValueSnapshot>,
    },
}

impl TimersSnapshot {
    /// Compare timer deadlines/callbacks without treating elapsed real time as
    /// frozen across a cold restore.
    #[cfg(test)]
    pub(crate) fn same_scheduler_state(&self, other: &Self) -> bool {
        self.last_id == other.last_id
            && self.last_sequence == other.last_sequence
            && self.current_time_micros == other.current_time_micros
            && matches!(
                (&self.clock, &other.clock),
                (
                    TimerClockSnapshot::Real { .. },
                    TimerClockSnapshot::Real { .. }
                ) | (
                    TimerClockSnapshot::Ticks { .. },
                    TimerClockSnapshot::Ticks { .. }
                )
            )
            && self.timers == other.timers
    }

    /// Strong callback/argument edges that must remain roots in the archive.
    pub fn root_node_ids(&self) -> Vec<NodeId> {
        let mut roots = Vec::new();
        for timer in &self.timers {
            match &timer.callback {
                TimerCallbackSnapshot::Avm1Function { func, params } => {
                    for value in std::iter::once(func).chain(params) {
                        if let Avm1ValueSnapshot::Object(id) | Avm1ValueSnapshot::MovieClip(id) =
                            value
                        {
                            roots.push(*id);
                        }
                    }
                }
                TimerCallbackSnapshot::Avm1Method { this, params, .. } => {
                    for value in std::iter::once(this).chain(params) {
                        if let Avm1ValueSnapshot::Object(id) | Avm1ValueSnapshot::MovieClip(id) =
                            value
                        {
                            roots.push(*id);
                        }
                    }
                }
                TimerCallbackSnapshot::Avm2Callback { closure, params } => {
                    roots.extend(closure.iter().copied());
                    for value in params {
                        if let Avm2ValueSnapshot::Object(id) = value {
                            roots.push(*id);
                        }
                    }
                }
            }
        }
        roots.sort_by_key(|id| id.get());
        roots.dedup();
        roots
    }

    /// Validate callback edge kinds and scheduler scalars against archive node
    /// tags. This is deliberately pure so malformed timer edges fail before a
    /// Player restore bootstraps domains or mutates runtime state.
    pub(crate) fn validate_archive_edges(
        &self,
        node_types: &std::collections::HashMap<NodeId, &str>,
    ) -> bool {
        let mut ids = std::collections::HashSet::with_capacity(self.timers.len());
        let mut sequences = std::collections::HashSet::with_capacity(self.timers.len());
        for record in &self.timers {
            if record.interval_micros == 0
                || record.sequence == 0
                || record.sequence > self.last_sequence
                || !sequences.insert(record.sequence)
                || record.id.is_some_and(|id| !ids.insert(id))
            {
                return false;
            }

            let avm1_value_valid = |value: &Avm1ValueSnapshot| match value {
                Avm1ValueSnapshot::Object(id) => node_types
                    .get(id)
                    .is_none_or(|tag| is_avm1_object_type_tag(tag)),
                Avm1ValueSnapshot::MovieClip(id) => node_types
                    .get(id)
                    .is_none_or(|tag| *tag == "avm1.movie_clip_reference.v1"),
                _ => true,
            };
            let callback_edges_valid = match &record.callback {
                TimerCallbackSnapshot::Avm1Function { func, params } => {
                    matches!(func, Avm1ValueSnapshot::Object(id) if node_types.get(id).is_none_or(|tag| is_avm1_function_type_tag(tag)))
                        && params.iter().all(avm1_value_valid)
                }
                TimerCallbackSnapshot::Avm1Method { this, params, .. } => {
                    matches!(this, Avm1ValueSnapshot::Object(id) if node_types.get(id).is_none_or(|tag| is_avm1_object_type_tag(tag)))
                        && params.iter().all(avm1_value_valid)
                }
                TimerCallbackSnapshot::Avm2Callback { closure, params } => {
                    closure.is_none_or(|id| {
                        node_types
                            .get(&id)
                            .is_none_or(|tag| *tag == "ruffle.avm2.function_object.v1")
                    }) && params.iter().all(|value| match value {
                        Avm2ValueSnapshot::Object(id) => node_types
                            .get(id)
                            .is_none_or(|tag| is_avm2_object_type_tag(tag)),
                        _ => true,
                    })
                }
            };
            if !callback_edges_valid {
                return false;
            }
        }

        match self.clock {
            TimerClockSnapshot::Real { elapsed_micros } => Instant::now()
                .checked_sub(Duration::from_micros(elapsed_micros))
                .is_some(),
            TimerClockSnapshot::Ticks { .. } => true,
        }
    }
}

fn is_avm1_object_type_tag(tag: &str) -> bool {
    matches!(
        tag,
        "avm1.object.v1"
            | "avm1.display_object.v1"
            | "avm1.button.v1"
            | "avm1.edit_text.v1"
            | "avm1.function_object.v1"
            | "avm1.external_function.v1"
            | "avm1.native_function_alias.v1"
    )
}

fn is_avm1_function_type_tag(tag: &str) -> bool {
    matches!(
        tag,
        "avm1.function_object.v1" | "avm1.external_function.v1" | "avm1.native_function_alias.v1"
    )
}

fn is_avm2_object_type_tag(tag: &str) -> bool {
    matches!(
        tag,
        "ruffle.avm2.script_object.v1"
            | "ruffle.avm2.array_object.v1"
            | "ruffle.avm2.event_dispatcher.v1"
            | "ruffle.avm2.uncaught_error_events.v1"
            | "ruffle.avm2.loader_info_object.v1"
            | "ruffle.avm2.loader_stage_object.v1"
            | "ruffle.avm2.movie_clip_stage_object.v1"
            | "ruffle.avm2.character_stage_object.v1"
            | "ruffle.avm2.simple_button_stage_object.v1"
            | "ruffle.avm2.function_object.v1"
            | "ruffle.avm2.custom_script_object.v1"
            | "ruffle.avm2.class_object.v1"
            | "ruffle.avm2.script_global.v1"
            | "ruffle.avm2.date_object.v1"
            | "ruffle.avm2.regexp_object.v1"
            | "ruffle.avm2.dictionary_object.v1"
            | "ruffle.avm2.bytearray_object.v1"
            | "ruffle.avm2.namespace_object.v1"
            | "ruffle.avm2.vector_object.v1"
            | "ruffle.avm2.stylesheet_object.v1"
            | "ruffle.avm2.text_line_stage_object.v1"
            | "ruffle.avm2.text_block_object.v1"
            | "ruffle.avm2.content_element_object.v1"
            | "ruffle.avm2.font_description_object.v1"
            | "ruffle.avm2.element_format_object.v1"
            | "ruffle.avm2.tab_stop_object.v1"
            | "ruffle.avm2.text_justifier_object.v1"
    )
}

/// Capture the Player's timer scheduler, callbacks, and arguments.
pub(crate) fn snapshot_timers<'gc>(
    context: &mut UpdateContext<'gc>,
    graph: &mut PlayerStateGraphBuilder,
) -> Result<TimersSnapshot, PlayerStateGraphError> {
    let timers = context.timers.timers.values().copied().collect::<Vec<_>>();
    let clock = match context.timers.clock {
        Clock::Real { start_time } => TimerClockSnapshot::Real {
            elapsed_micros: u64::try_from(Instant::now().duration_since(start_time).as_micros())
                .unwrap_or(u64::MAX),
        },
        Clock::Ticks { read_time } => TimerClockSnapshot::Ticks {
            read_time_micros: u64::try_from(read_time.as_micros()).unwrap_or(u64::MAX),
        },
    };
    let mut records = Vec::with_capacity(timers.len());
    for timer in timers {
        let key = timer.key();
        let callback = match timer.0.callback.clone() {
            TimerCallback::Avm1Function { func, params } => TimerCallbackSnapshot::Avm1Function {
                func: Avm1ValueSnapshot::capture(
                    Avm1Value::Object(func),
                    context.gc_context,
                    graph,
                )?,
                params: params
                    .into_iter()
                    .map(|value| Avm1ValueSnapshot::capture(value, context.gc_context, graph))
                    .collect::<Result<_, _>>()?,
            },
            TimerCallback::Avm1Method {
                this,
                method_name,
                params,
            } => TimerCallbackSnapshot::Avm1Method {
                this: Avm1ValueSnapshot::capture(
                    Avm1Value::Object(this),
                    context.gc_context,
                    graph,
                )?,
                method_name: SnapshotString::from_wstr(method_name.as_wstr()),
                params: params
                    .into_iter()
                    .map(|value| Avm1ValueSnapshot::capture(value, context.gc_context, graph))
                    .collect::<Result<_, _>>()?,
            },
            TimerCallback::Avm2Callback { closure, params } => {
                let closure = closure
                    .map(|closure| {
                        crate::avm2::player_state::snapshot_object_root(
                            crate::avm2::Object::FunctionObject(closure),
                            context,
                            graph,
                        )
                    })
                    .transpose()?;
                TimerCallbackSnapshot::Avm2Callback {
                    closure,
                    params: params
                        .into_iter()
                        .map(|value| {
                            Avm2ValueSnapshot::capture(value, |object| {
                                crate::avm2::player_state::snapshot_object_root(
                                    object, context, graph,
                                )
                            })
                        })
                        .collect::<Result<_, _>>()?,
                }
            }
        };
        records.push(TimerSnapshot {
            id: timer.id(),
            sequence: key.sequence,
            tick_time_micros: key.tick_time.as_micros(),
            interval_micros: u64::try_from(timer.0.interval.get().as_micros()).unwrap_or(u64::MAX),
            is_timeout: timer.0.is_timeout,
            callback,
        });
    }
    records.sort_by_key(|timer| timer.sequence);
    Ok(TimersSnapshot {
        last_id: context.timers.last_id,
        last_sequence: context.timers.last_sequence,
        current_time_micros: context.timers.current_time.as_micros(),
        clock,
        timers: records,
    })
}

/// Restore timer callbacks after all graph nodes have been allocated and filled.
pub(crate) fn restore_timers<'gc>(
    context: &mut UpdateContext<'gc>,
    snapshot: &TimersSnapshot,
    graph: &crate::player_state::RestoredPlayerGraph<'gc>,
) -> Result<(), PlayerStateRestoreError> {
    let mut ids = std::collections::HashSet::with_capacity(snapshot.timers.len());
    let mut sequences = std::collections::HashSet::with_capacity(snapshot.timers.len());
    let mut timers = BTreeMap::new();
    let mut timer_ids = BTreeMap::new();
    for record in &snapshot.timers {
        if record.interval_micros == 0
            || record.sequence == 0
            || record.sequence > snapshot.last_sequence
            || !sequences.insert(record.sequence)
            || record.id.is_some_and(|id| !ids.insert(id))
        {
            return Err(PlayerStateRestoreError::InvalidNodeData);
        }
        let callback = match &record.callback {
            TimerCallbackSnapshot::Avm1Function { func, params } => {
                let Avm1Value::Object(func) = func.restore(context.gc_context, graph)? else {
                    return Err(PlayerStateRestoreError::InvalidNodeData);
                };
                TimerCallback::Avm1Function {
                    func,
                    params: params
                        .iter()
                        .map(|value| value.restore(context.gc_context, graph))
                        .collect::<Result<_, _>>()?,
                }
            }
            TimerCallbackSnapshot::Avm1Method {
                this,
                method_name,
                params,
            } => {
                let Avm1Value::Object(this) = this.restore(context.gc_context, graph)? else {
                    return Err(PlayerStateRestoreError::InvalidNodeData);
                };
                TimerCallback::Avm1Method {
                    this,
                    method_name: AvmString::new(
                        context.gc_context,
                        method_name
                            .to_wstring()
                            .ok_or(PlayerStateRestoreError::InvalidNodeData)?,
                    ),
                    params: params
                        .iter()
                        .map(|value| value.restore(context.gc_context, graph))
                        .collect::<Result<_, _>>()?,
                }
            }
            TimerCallbackSnapshot::Avm2Callback { closure, params } => {
                let closure = closure
                    .map(
                        |id| match crate::avm2::player_state::restore_object_root(graph, id)? {
                            crate::avm2::Object::FunctionObject(function) => Ok(function),
                            _ => Err(PlayerStateRestoreError::InvalidNodeData),
                        },
                    )
                    .transpose()?;
                TimerCallback::Avm2Callback {
                    closure,
                    params: params
                        .iter()
                        .map(|value| {
                            value.restore(context.gc_context, |id| {
                                crate::avm2::player_state::restore_object_root(graph, id)
                            })
                        })
                        .collect::<Result<_, _>>()?,
                }
            }
        };
        let key = TimerKey {
            tick_time: TimerTimestamp::from_micros(record.tick_time_micros),
            sequence: record.sequence,
        };
        let interval = Duration::from_micros(record.interval_micros);
        let timer = Timer(Gc::new(
            context.gc_context,
            TimerData {
                id: record.id,
                callback,
                key: Cell::new(key),
                interval: Cell::new(interval),
                is_timeout: record.is_timeout,
            },
        ));
        timers.insert(key, timer);
        if let Some(id) = record.id {
            timer_ids.insert(id, timer);
        }
    }
    let clock = match snapshot.clock {
        TimerClockSnapshot::Real { elapsed_micros } => {
            let elapsed = Duration::from_micros(elapsed_micros);
            let now = Instant::now();
            let start_time = now
                .checked_sub(elapsed)
                .ok_or(PlayerStateRestoreError::InvalidNodeData)?;
            Clock::Real { start_time }
        }
        TimerClockSnapshot::Ticks { read_time_micros } => Clock::Ticks {
            read_time: Duration::from_micros(read_time_micros),
        },
    };
    *context.timers = Timers {
        timers,
        ids: timer_ids,
        last_id: snapshot.last_id,
        last_sequence: snapshot.last_sequence,
        current_time: TimerTimestamp::from_micros(snapshot.current_time_micros),
        clock,
    };
    Ok(())
}

impl<'gc> Timers<'gc> {
    /// The elapsed value exposed by `getTimer()`, without advancing tick-mode reads.
    pub(crate) fn elapsed_time(&self) -> Duration {
        match &self.clock {
            Clock::Real { start_time } => Instant::now().duration_since(*start_time),
            Clock::Ticks { read_time } => (self.current_time - TimerTimestamp::ZERO) + *read_time,
        }
    }

    /// Check whether an elapsed `getTimer()` value can be restored without mutating the clock.
    pub(crate) fn can_restore_elapsed_time(&self, elapsed: Duration) -> bool {
        match &self.clock {
            Clock::Real { .. } => Instant::now().checked_sub(elapsed).is_some(),
            Clock::Ticks { .. } => true,
        }
    }

    /// Restore the `getTimer()` clock independently of the timer scheduler.
    pub(crate) fn restore_elapsed_time(&mut self, elapsed: Duration) -> bool {
        match &mut self.clock {
            Clock::Real { start_time } => {
                let Some(restored) = Instant::now().checked_sub(elapsed) else {
                    return false;
                };
                *start_time = restored;
            }
            Clock::Ticks { read_time } => {
                *read_time = elapsed.saturating_sub(self.current_time - TimerTimestamp::ZERO);
            }
        }
        true
    }

    /// Preserve the current clock mode when resetting a legacy archive.
    pub(crate) fn clock_type(&self) -> TimerClock {
        match &self.clock {
            Clock::Real { .. } => TimerClock::Real,
            Clock::Ticks { .. } => TimerClock::Ticks,
        }
    }

    /// The time since the player started, as `getTimer()` sees it.
    pub fn get_timer(&mut self) -> Duration {
        match &mut self.clock {
            Clock::Real { start_time } => Instant::now().duration_since(*start_time),
            Clock::Ticks { read_time } => {
                *read_time += Duration::from_micros(1);

                (self.current_time - TimerTimestamp::ZERO) + *read_time
            }
        }
    }

    /// Ticks all timers and runs necessary callbacks.
    pub fn update_timers(context: &mut UpdateContext<'gc>, dt: FloatDuration) -> Option<f64> {
        context.timers.current_time += dt.to_std();

        if context.timers.is_empty() {
            return None;
        }

        let level0 = context.stage.root_clip();

        // Run every timer that is due once, in creation order, even when an interval
        // missed several ticks. This is what Flash Player does when it checks its timers.
        let current_time = context.timers.current_time;
        let mut due: Vec<TimerKey> = context
            .timers
            .timers
            .range(TimerKey::due_before(current_time))
            .map(|(&key, _)| key)
            .collect();

        // Sequence numbers are unique, so unstable is fine.
        due.sort_unstable_by_key(|key| key.sequence);

        for key in due {
            // We have to be careful because the timer list can be mutated while updating;
            // a timer callback could add more timers, clear timers (including this one),
            // change their delays, etc.
            let Some(&timer) = context.timers.timers.get(&key) else {
                continue;
            };

            // TODO: Can we avoid these clones?
            let callback = timer.0.callback.clone();

            let cancel_timer = match callback {
                TimerCallback::Avm1Function { func, params } => {
                    if let Some(level0) = level0 {
                        let mut avm1_activation = Activation::from_nothing(
                            context,
                            ActivationIdentifier::root("[Timer Callback]"),
                            level0,
                        );
                        let result = func.call(
                            "[Timer Callback]",
                            &mut avm1_activation,
                            Avm1Value::Undefined,
                            &params,
                        );

                        if let Err(e) = result {
                            tracing::error!("Unhandled AVM1 error in timer callback: {}", e);
                        }
                    } else {
                        tracing::warn!("Skipping AVM1 timer as there's no root");
                    }

                    false
                }
                TimerCallback::Avm1Method {
                    this,
                    method_name,
                    params,
                } => {
                    // If you add a timer onto a MovieClip and then remove the clip
                    // The timer should stop firing and be canceled
                    // Because we store an object and not a value, we have to check for a clip like this

                    let mut removed = false;

                    // We can't use as_display_object + as_movie_clip here as we explicitly don't want to convert `super`s
                    if let Some(DisplayObject::MovieClip(mc)) = this.as_display_object_no_super() {
                        // Note that we don't want to fire the timer here
                        if mc.avm1_removed() {
                            removed = true;
                        }
                    }

                    if !removed {
                        if let Some(level0) = level0 {
                            let mut avm1_activation = Activation::from_nothing(
                                context,
                                ActivationIdentifier::root("[Timer Callback]"),
                                level0,
                            );
                            let result = this.call_method(
                                method_name,
                                &params,
                                &mut avm1_activation,
                                ExecutionReason::Special,
                            );

                            if let Err(e) = result {
                                tracing::error!("Unhandled AVM1 error in timer callback: {}", e);
                            }
                        } else {
                            tracing::warn!("Skipping AVM1 timer as there's no root");
                        }

                        false
                    } else {
                        true
                    }
                }
                TimerCallback::Avm2Callback { closure, params } => {
                    let domain = context.avm2.stage_domain();
                    let mut avm2_activation = Avm2Activation::from_domain(context, domain);

                    let mut run_closure = || -> Result<Avm2Value<'gc>, Avm2Error<'gc>> {
                        // Reproduce FP's behavior
                        let Some(closure) = closure else {
                            return Err(make_null_or_undefined_error(
                                &mut avm2_activation,
                                Avm2Value::Null,
                                None,
                            ));
                        };

                        let params = FunctionArgs::from_slice(&params);
                        closure.call(&mut avm2_activation, Avm2Value::Null, params)
                    };

                    match run_closure() {
                        Ok(v) => v.coerce_to_boolean(),
                        Err(err) => {
                            Avm2::uncaught_error(
                                &mut avm2_activation,
                                None, // TODO do we need to set this?
                                err,
                                "Error in AVM2 timer callback",
                            );
                            false
                        }
                    }
                }
            };

            crate::player::Player::run_actions(context);

            // The callback could have removed the timer.
            let timers = &mut context.timers;
            if !timers.contains(timer) {
                continue;
            }

            if timer.0.is_timeout || cancel_timer {
                // Timeouts only fire once, and a false return value from the callback cancels intervals.
                timers.remove_timer(timer);
            } else if timer.key() == key {
                // Reset setInterval timers, unless the callback changed the delay, which
                // already rescheduled it. Missed ticks are skipped, like in Flash Player.
                timers.timers.remove(&key);
                let interval = timer.0.interval.get();
                let next_tick_time = key.tick_time + interval;
                let tick_time = if next_tick_time < current_time {
                    current_time + interval
                } else {
                    next_tick_time
                };
                let key = TimerKey { tick_time, ..key };
                timer.0.key.set(key);
                timers.timers.insert(key, timer);
            }
        }

        // Return estimated time until next timer tick.
        context.timers.timers.first_key_value().map(|(key, _)| {
            FloatDuration::from_std(key.tick_time - context.timers.current_time).as_millis()
        })
    }

    /// The minimum interval we allow for timers.
    const MIN_INTERVAL: i32 = 10;

    /// Creates a new `Timers` collection.
    pub fn new(clock: TimerClock) -> Self {
        Self {
            timers: Default::default(),
            ids: Default::default(),
            last_id: 0,
            last_sequence: 0,
            current_time: TimerTimestamp::ZERO,
            clock: match clock {
                TimerClock::Real => Clock::Real {
                    start_time: Instant::now(),
                },
                TimerClock::Ticks => Clock::Ticks {
                    read_time: Duration::ZERO,
                },
            },
        }
    }

    /// Whether there are no timers active.
    pub fn is_empty(&self) -> bool {
        self.timers.is_empty()
    }

    /// Whether the given timer is active.
    pub fn contains(&self, timer: Timer<'gc>) -> bool {
        self.timers.contains_key(&timer.key())
    }

    /// Registers a new timer for `setInterval`/`setTimeout` and returns the timer ID.
    pub fn add_timer_with_id(
        &mut self,
        mc: &Mutation<'gc>,
        callback: TimerCallback<'gc>,
        interval: i32,
        is_timeout: bool,
    ) -> i32 {
        // The ID has to be incremented first, because Flash Player never assigns timer ID 0,
        // and neither should we, as some content uses it as an initial "not yet set up" value.
        self.last_id = self.last_id.wrapping_add(1);
        let id = self.last_id;
        self.add_timer(mc, Some(id), callback, interval, is_timeout);
        id
    }

    /// Registers a new timer without a ID and returns it.
    ///
    /// Flash Player does not use up IDs for `flash.utils.Timer`.
    pub fn add_timer_without_id(
        &mut self,
        mc: &Mutation<'gc>,
        callback: TimerCallback<'gc>,
        interval: i32,
        is_timeout: bool,
    ) -> Timer<'gc> {
        self.add_timer(mc, None, callback, interval, is_timeout)
    }

    fn add_timer(
        &mut self,
        mc: &Mutation<'gc>,
        id: Option<i32>,
        callback: TimerCallback<'gc>,
        interval: i32,
        is_timeout: bool,
    ) -> Timer<'gc> {
        // SANITY: Set a minimum interval so we don't spam too much.
        let interval = Duration::from_millis(interval.max(Self::MIN_INTERVAL) as u64);

        let timer = Timer(Gc::new(
            mc,
            TimerData {
                id,
                callback,
                key: Cell::new(TimerKey {
                    tick_time: self.current_time + interval,
                    sequence: 0,
                }),
                interval: Cell::new(interval),
                is_timeout,
            },
        ));
        self.insert(timer);
        timer
    }

    /// Makes a timer active, ordering it after all other timers.
    fn insert(&mut self, timer: Timer<'gc>) {
        self.last_sequence += 1;
        let key = TimerKey {
            sequence: self.last_sequence,
            ..timer.key()
        };
        timer.0.key.set(key);
        self.timers.insert(key, timer);
        if let Some(id) = timer.0.id {
            self.ids.insert(id, timer);
        }
    }

    /// Removes a timer.
    pub fn remove_timer(&mut self, timer: Timer<'gc>) -> bool {
        if self.timers.remove(&timer.key()).is_none() {
            return false;
        }
        if let Some(id) = timer.0.id {
            self.ids.remove(&id);
        }
        true
    }

    /// Removes a timer created by `setInterval`/`setTimeout`.
    pub fn remove_timer_by_id(&mut self, id: i32) -> bool {
        match self.ids.get(&id) {
            Some(&timer) => self.remove_timer(timer),
            None => false,
        }
    }

    pub fn remove_all(&mut self) {
        self.timers.clear();
        self.ids.clear();
    }

    /// Changes the delay of a timer.
    pub fn set_delay(&mut self, timer: Timer<'gc>, interval: i32) {
        // SANITY: Set a minimum interval so we don't spam too much.
        let interval = Duration::from_millis(interval.max(Self::MIN_INTERVAL) as u64);

        if !self.remove_timer(timer) {
            panic!("Changing delay of non-existent timer");
        }

        timer.0.interval.set(interval);
        timer.0.key.set(TimerKey {
            tick_time: self.current_time + interval,
            ..timer.key()
        });
        // Flash Player runs a timer with a changed delay after the timers created
        // before the change, so it is ordered as if it was created again.
        self.insert(timer);
    }
}

/// The clock that `getTimer()` measures the time since the player started with.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimerClock {
    /// The real time.
    Real,

    /// The time that the player has been ticked for, plus a microsecond for
    /// each read, so that busy loops waiting for it to change end.
    Ticks,
}

/// The clock of `getTimer()`, with its state.
enum Clock {
    Real {
        /// The instant at which the SWF was launched.
        start_time: Instant,
    },

    Ticks {
        /// The time that reads of `getTimer()` pretend to have taken.
        read_time: Duration,
    },
}

/// A timer created via `setInterval`/`setTimeout`/`Timer`.
/// Runs a callback when it ticks.
#[derive(Clone, Copy, Collect)]
#[collect(no_drop)]
pub struct Timer<'gc>(Gc<'gc, TimerData<'gc>>);

impl Timer<'_> {
    /// The ID of the timer, if it was created by `setInterval`/`setTimeout`.
    pub fn id(self) -> Option<i32> {
        self.0.id
    }

    /// The key of the timer in `Timers`.
    fn key(self) -> TimerKey {
        self.0.key.get()
    }
}

#[derive(Collect)]
#[collect(no_drop)]
struct TimerData<'gc> {
    /// The ID of the timer, if it was created by `setInterval`/`setTimeout`.
    id: Option<i32>,

    /// The callback that this timer runs when it fires.
    ///
    /// A callback is either a function object, or a parent object with a method name.
    callback: TimerCallback<'gc>,

    /// The key of the timer in `Timers`, with the time when this timer should fire.
    ///
    /// Its sequence number is assigned when the timer is created and again when its
    /// delay changes. The key must not change while the timer is active.
    key: Cell<TimerKey>,

    /// The interval between timer ticks.
    interval: Cell<Duration>,

    /// This timer only fires once if `is_timeout` is true.
    is_timeout: bool,
}

/// A callback fired by a `setInterval`/`setTimeout` timer.
#[derive(Clone, Collect)]
#[collect(no_drop)]
pub enum TimerCallback<'gc> {
    Avm1Function {
        func: Avm1Object<'gc>,
        /// The parameters to pass to the callback function.
        params: Vec<Avm1Value<'gc>>,
    },

    Avm1Method {
        this: Avm1Object<'gc>,
        method_name: AvmString<'gc>,
        params: Vec<Avm1Value<'gc>>,
    },

    Avm2Callback {
        closure: Option<Avm2FunctionObject<'gc>>,
        params: Vec<Avm2Value<'gc>>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;

    #[test]
    fn timer_archive_preflight_rejects_non_function_callback_edges() {
        let closure = NodeId::from_u32(1).unwrap();
        let argument = NodeId::from_u32(2).unwrap();
        let snapshot = TimersSnapshot {
            last_id: 1,
            last_sequence: 1,
            current_time_micros: 0,
            clock: TimerClockSnapshot::Ticks {
                read_time_micros: 0,
            },
            timers: vec![TimerSnapshot {
                id: Some(1),
                sequence: 1,
                tick_time_micros: 10,
                interval_micros: 5,
                is_timeout: false,
                callback: TimerCallbackSnapshot::Avm2Callback {
                    closure: Some(closure),
                    params: vec![Avm2ValueSnapshot::Object(argument)],
                },
            }],
        };
        let mut node_types = std::collections::HashMap::from([
            (closure, "ruffle.avm2.date_object.v1"),
            (argument, "ruffle.avm2.date_object.v1"),
        ]);

        assert!(!snapshot.validate_archive_edges(&node_types));
        node_types.insert(closure, "ruffle.avm2.function_object.v1");
        assert!(snapshot.validate_archive_edges(&node_types));
    }

    #[test]
    fn real_clock_measures_real_time() {
        let mut timers = Timers::new(TimerClock::Real);
        let first = timers.get_timer();

        sleep(Duration::from_millis(5));

        assert!(timers.get_timer() - first >= Duration::from_millis(5));
    }

    #[test]
    fn tick_clock_restores_elapsed_get_timer_value() {
        let mut timers = Timers::new(TimerClock::Ticks);
        timers.current_time += Duration::from_millis(200);
        let _ = timers.get_timer();
        let expected = timers.elapsed_time() + Duration::from_millis(500);

        assert!(timers.restore_elapsed_time(expected));
        assert_eq!(timers.elapsed_time(), expected);
    }
}
