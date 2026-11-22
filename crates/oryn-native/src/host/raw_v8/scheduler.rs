//! Agent task draining and checkpoint scheduling for the raw V8 host.

#[cfg(test)]
use super::FAIL_FETCH_DELIVERY_ONCE;
#[cfg(unix)]
use super::publish_local_window_inventory_if_changed;
use super::{
    AgentExecution, AsyncFetches, ExecutionDeadline, FrameLifetimes, HostError,
    NativeRealmIdentities, RawV8Host, RealmEndpointRegistry, RealmId, RuntimeBootstrapPhase,
    RuntimeBootstrapped, Task, TaskSource, TimerRegistry, TimerTaskNesting, deliver_control_event,
    deliver_mutation_observers, deliver_selection_change, fixup_focus_eligibility,
    has_pending_mutation_observer_microtask, nested_timer_delay, queue_mutation_observer_microtask,
    report_timer_exception, reset_mutation_observer_microtask_after_termination,
};
use std::{
    collections::BTreeSet,
    sync::{atomic::Ordering, mpsc},
    time::{Duration, Instant},
};

/// Sum of the mutation cursors of every realm's arena. Cursors only advance,
/// so two equal stamps mean that no arena of the agent journalled anything in
/// between (an arena shared by several realms is counted once per realm).
fn agent_journal_stamp(
    states: &std::collections::BTreeMap<RealmId, std::rc::Rc<oryn_js::v8_bindings::V8BindingState>>,
) -> u64 {
    states.values().fold(0_u64, |stamp, state| {
        stamp.wrapping_add(state.dom().borrow().mutation_cursor().0)
    })
}

/// Whether `fixup_focus_eligibility` for the realm of `document` can do more
/// than return at once. It closes open temporal pickers of the arena
/// (`temporal_picker::fixup` reads exactly these top-layer entries) and it
/// acts on the arena's focused node only when that node belongs to the
/// realm's own document; otherwise it neither computes layout nor dispatches.
fn realm_focus_fixup_may_act(
    dom: &oryn_js::v8_bindings::SharedDom,
    document: oryn_dom::NodeId,
) -> bool {
    let dom = dom.borrow();
    dom.top_layer()
        .any(|entry| entry.kind == oryn_dom::TopLayerKind::TemporalPicker)
        || dom
            .focused()
            .is_some_and(|node| dom.node_document(node).ok().flatten() == Some(document))
}

// A binding instance and every mutable document epoch accompany its DOM cursor.
// A cursor alone cannot distinguish replacement or a child realm created mid-pass.
type BindingCheckpointIdentity = oryn_js::v8_bindings::ExecutableCheckpointIdentity;
pub(crate) type ExecutableCheckpointWitness = Vec<(RealmId, BindingCheckpointIdentity)>;

/// Set when one bounded platform pump left V8 foreground tasks queued.
struct V8PlatformBacklog(bool);

/// Re-poll spacing while V8 owns work that will post a foreground task (for
/// example an asynchronous WebAssembly compile job) or a pump left a backlog.
const V8_PLATFORM_POLL_INTERVAL: Duration = Duration::from_millis(1);

impl RawV8Host {
    /// Observe the selected root's complete live realm membership without
    /// adopting, draining or polling anything. Unsettled ownership is not idle.
    fn checkpoint_realms(&self) -> Option<Vec<RealmId>> {
        let identities = self.isolate.get_slot::<NativeRealmIdentities>()?;
        if !identities.pending_contexts.is_empty() || self.realm_is_parked(self.active_realm) {
            return None;
        }
        let mut realms = self.active_root_realm_ids();
        let frames = self.isolate.get_slot::<FrameLifetimes>();
        if let Some(frames) = frames {
            let root = frames
                .live
                .values()
                .find(|frame| frame.environment.get().realm == self.active_realm)
                .map(|frame| frame.root_realm)
                .unwrap_or(self.active_realm);
            if frames.discarded_realms.iter().any(|realm| {
                frames
                    .discarded_owners
                    .get(realm)
                    .is_none_or(|owner| *owner == root)
            }) {
                return None;
            }
            let endpoints = self.isolate.get_slot::<RealmEndpointRegistry>();
            if frames.creating.iter().any(|(parent, _)| {
                endpoints
                    .and_then(|registry| {
                        registry
                            .0
                            .values()
                            .find(|(environment, _)| environment.id == *parent)
                    })
                    .is_none_or(|(environment, _)| realms.contains(&environment.realm))
            }) {
                return None;
            }
        }
        realms.retain(|realm| !self.realm_is_parked(*realm));
        if realms.is_empty() {
            return None;
        }
        for realm in &realms {
            let state = self.binding_states.get(realm)?;
            if !self.contexts.contains_key(realm)
                || state.realm() != *realm
                || state.execution_retired()
                || state.execution_suspended()
                || state.execution_tasks_stopped()
            {
                return None;
            }
        }
        Some(realms)
    }

    /// A non-consuming before/after witness; None always requires another pass.
    pub(crate) fn executable_checkpoint_witness(&self) -> Option<ExecutableCheckpointWitness> {
        self.checkpoint_realms()?
            .into_iter()
            .map(|realm| {
                let state = self.binding_states.get(&realm)?;
                Some((realm, state.executable_checkpoint_identity()?))
            })
            .collect()
    }

    /// Local queues complement, rather than replace, has_runnable_page_work.
    pub(crate) fn has_pending_executable_checkpoint_work(&self, outer_root: RealmId) -> bool {
        // Root history updates are consumed by the outer page owner after
        // this checkpoint returns. Child updates are drained inside the next
        // pass, so a late child publication must still keep the loop alive.
        // Called only after entered callbacks/scopes have returned. The global
        // observer queue also owns notifications not represented by local queues.
        has_pending_mutation_observer_microtask(&self.isolate)
            || self.checkpoint_realms().is_none_or(|realms| {
                realms.into_iter().any(|realm| {
                    self.binding_states.get(&realm).is_none_or(|state| {
                        state.has_pending_executable_checkpoint_work(realm != outer_root)
                    })
                })
            })
    }

    /// The first queue behind `has_pending_executable_checkpoint_work`, as a
    /// timing counter name. Diagnostic only: it decides nothing.
    pub(crate) fn pending_executable_checkpoint_work_reason(
        &self,
        outer_root: RealmId,
    ) -> &'static str {
        if has_pending_mutation_observer_microtask(&self.isolate) {
            return "executable.checkpoint_pending.mutation_observer_microtask";
        }
        let Some(realms) = self.checkpoint_realms() else {
            return "executable.checkpoint_pending.realms_unavailable";
        };
        realms
            .into_iter()
            .find_map(|realm| match self.binding_states.get(&realm) {
                None => Some("executable.checkpoint_pending.realm_state_missing"),
                Some(state) => state.pending_executable_checkpoint_work(realm != outer_root),
            })
            .unwrap_or("executable.checkpoint_pending.settled")
    }

    /// Run the agent's pending microtasks without executing a synthetic script
    /// or polling platform tasks. The parser calls this at script end tags.
    pub fn run_microtask_checkpoint(&mut self) -> Result<(), HostError> {
        self.publish_native_resource_timings();
        let deadline = ExecutionDeadline::arm(&self.isolate, self.execution_wall_limit);
        v8::scope!(let handle_scope, &mut self.isolate);
        let context = v8::Local::new(
            handle_scope,
            self.contexts
                .get(&self.active_realm)
                .expect("active realm context exists"),
        );
        let scope = &mut v8::ContextScope::new(handle_scope, context);
        v8::tc_scope!(let scope, scope);
        queue_mutation_observer_microtask(scope);
        scope.perform_microtask_checkpoint();
        if deadline.expired() || scope.is_execution_terminating() {
            scope.cancel_terminate_execution();
            reset_mutation_observer_microtask_after_termination(scope);
            return Err(HostError::LimitExceeded {
                resource: "wall time".into(),
            });
        }
        if scope.has_caught() {
            let exception = scope.exception();
            let message = scope.message();
            let detail = message
                .map(|message| message.get(scope).to_rust_string_lossy(scope))
                .unwrap_or_else(|| "microtask checkpoint failed".into());
            scope.reset();
            if let Some(exception) = exception {
                let canceled =
                    oryn_js::v8_bindings::report_script_exception(scope, exception, message, false)
                        .map_err(|error| crate::host::host_execution_error(&error))?;
                if !canceled {
                    return Err(HostError::Execution(detail));
                }
            }
        }
        if deadline.expired() || scope.is_execution_terminating() {
            scope.cancel_terminate_execution();
            reset_mutation_observer_microtask_after_termination(scope);
            return Err(HostError::LimitExceeded {
                resource: "wall time".into(),
            });
        }
        #[cfg(unix)]
        publish_local_window_inventory_if_changed(scope)
            .map_err(|error| crate::host::host_execution_error(&error))?;
        Ok(())
    }

    pub fn run_dom_observer_checkpoint(&mut self) -> Result<usize, HostError> {
        let _stage = crate::native_timing::stage("host.observers");
        self.publish_native_resource_timings();
        #[cfg(unix)]
        self.publish_native_window_inventory()?;
        let Some(dom) = self.active_dom() else {
            return Ok(0);
        };
        let initial_mutations = dom.borrow_mut().drain_mutations();
        // Most rendering checkpoints have no notifications. Do not spawn
        // a deadline thread or enter V8 on that common read-only path.
        if initial_mutations.is_empty()
            && !has_pending_mutation_observer_microtask(&self.isolate)
            && !self
                .binding_states
                .values()
                .any(|state| state.has_pending_selection_change())
        {
            return Ok(0);
        }
        let mut initial_mutations = Some(initial_mutations);
        let _execution_deadline = ExecutionDeadline::arm(&self.isolate, self.execution_wall_limit);
        let mut delivered = 0_usize;
        for _ in 0..1024 {
            let Some(dom) = self.active_dom() else {
                crate::native_timing::count("host.observers.delivered", delivered as u64);
                return Ok(delivered);
            };
            let mutations = initial_mutations
                .take()
                .unwrap_or_else(|| dom.borrow_mut().drain_mutations());
            let cursor = dom.borrow().mutation_cursor();
            let realms = self.binding_states.keys().copied().collect::<Vec<_>>();
            // The observer checkpoint (`queue_mutation_observer_microtask` and
            // the microtask checkpoint after it) is agent-wide: it reads every
            // realm, whichever context is entered. Only three steps of a visit
            // belong to the visited realm: the realm-local lifecycle work
            // inside that checkpoint, the focus fix-up (with the picker
            // fix-up it starts with) and `selectionchange`. Once a complete
            // visit has run and left the agent settled (see where `settled`
            // is assigned), the next realm's two agent checkpoints have
            // nothing to do unless one of its own steps does something. Such
            // a realm runs only those steps; a realm whose focus fix-up could
            // act, or whose lifecycle work or `selectionchange` does act, is
            // visited completely. The first visit of every sweep is complete.
            let mut settled = false;
            for realm in realms {
                let Some(state) = self.binding_states.get(&realm).cloned() else {
                    continue;
                };
                let Some(context) = self.contexts.get(&realm).cloned() else {
                    continue;
                };
                let realm_dom = state.dom();
                let realm_cursor = realm_dom.borrow().mutation_cursor();
                let mut complete =
                    !settled || realm_focus_fixup_may_act(&realm_dom, state.document_root());
                if !complete {
                    // The realm-local part of the lifecycle checkpoint that
                    // the skipped agent checkpoint would have run here. An
                    // error, pending editing recovery or a journal entry is
                    // left to the complete visit, which repeats this work
                    // inside its checkpoint and reports as before.
                    complete = !matches!(
                        oryn_js::v8_bindings::checkpoint_realm_lifecycle(&state),
                        Ok(false)
                    ) || realm_dom.borrow().mutation_cursor() != realm_cursor;
                }
                let journal_before = complete.then(|| agent_journal_stamp(&self.binding_states));
                let delivered_before = delivered;
                v8::scope!(let handle_scope, &mut self.isolate);
                let context = v8::Local::new(handle_scope, &context);
                let scope = &mut v8::ContextScope::new(handle_scope, context);
                if complete {
                    delivered += deliver_mutation_observers(scope, &state, &mutations)
                        .map_err(|error| crate::host::host_execution_error(&error))?;
                    if _execution_deadline.expired() || scope.is_execution_terminating() {
                        scope.cancel_terminate_execution();
                        reset_mutation_observer_microtask_after_termination(scope);
                        return Err(HostError::LimitExceeded {
                            resource: "wall time".into(),
                        });
                    }
                }
                let focus_fixed = fixup_focus_eligibility(scope, &state)
                    .map_err(|error| crate::host::host_execution_error(&error))?;
                delivered += usize::from(focus_fixed);
                let selection_changed = deliver_selection_change(scope, &state)
                    .map_err(|error| crate::host::host_execution_error(&error))?;
                delivered += usize::from(selection_changed);
                if !complete
                    && !focus_fixed
                    && !selection_changed
                    && realm_dom.borrow().mutation_cursor() == realm_cursor
                {
                    continue;
                }
                queue_mutation_observer_microtask(scope);
                scope.perform_microtask_checkpoint();
                if _execution_deadline.expired() || scope.is_execution_terminating() {
                    scope.cancel_terminate_execution();
                    reset_mutation_observer_microtask_after_termination(scope);
                    return Err(HostError::LimitExceeded {
                        resource: "wall time".into(),
                    });
                }
                // Settled only after a complete visit in which nothing was
                // delivered, no journal of the agent moved, and the agent
                // holds no queued observer, slot, reaction or publication
                // work. Anything else keeps the next visit complete.
                settled = !focus_fixed
                    && !selection_changed
                    && delivered == delivered_before
                    && journal_before
                        .is_some_and(|before| before == agent_journal_stamp(&self.binding_states))
                    && oryn_js::v8_bindings::observer_checkpoint_settled(scope);
            }
            dom.borrow_mut()
                .release_mutation_roots(&mutations)
                .map_err(|error| crate::host::host_execution_error(&error))?;
            if crate::native_timing::enabled() {
                // Observe only after exact lease acknowledgement has succeeded.
                let realm = self.active_realm;
                if let Some(state) = self.binding_states.get(&realm)
                    && !self.realm_is_parked(realm)
                    && !state.execution_retired()
                    && !state.execution_suspended()
                    && !state.execution_tasks_stopped()
                    && std::rc::Rc::ptr_eq(&state.dom(), &dom)
                    && let Some(context) = self.contexts.get(&realm)
                {
                    v8::scope!(let handles, &mut self.isolate);
                    let context = v8::Local::new(handles, context);
                    let scope = &mut v8::ContextScope::new(handles, context);
                    oryn_js::v8_bindings::publish_native_binding_memory(scope, "post_removal_release");
                }
            }
            if dom.borrow().mutation_cursor() == cursor {
                crate::native_timing::count("host.observers.delivered", delivered as u64);
                return Ok(delivered);
            }
        }
        Err(HostError::LimitExceeded {
            resource: "mutation observer checkpoint iterations".into(),
        })
    }

    pub(crate) fn next_rendering_delay(&self) -> Option<Duration> {
        self.active_root_realm_ids()
            .into_iter()
            .filter(|realm| !self.realm_is_parked(*realm))
            .filter_map(|realm| {
                self.binding_states
                    .get(&realm)
                    .and_then(|state| state.next_rendering_delay())
            })
            .min()
    }

    pub fn next_timer_delay(&mut self) -> Option<Duration> {
        self.next_non_rendering_delay()
            .into_iter()
            .chain(self.next_rendering_delay())
            .min()
    }

    // Rendering callbacks run in the outer animation phase. A due rendering
    // deadline must wake that phase without keeping executable checkpoints busy.
    fn next_non_rendering_delay(&mut self) -> Option<Duration> {
        if self.has_standalone_script_close() {
            return Some(Duration::ZERO);
        }
        if self
            .active_root_realm_ids()
            .into_iter()
            .filter(|realm| !self.realm_is_parked(*realm))
            .filter_map(|realm| self.binding_states.get(&realm))
            .any(|state| {
                !state.execution_retired()
                    && !state.is_unloading()
                    && state.has_pending_default_actions()
            })
        {
            return Some(Duration::ZERO);
        }
        if self.has_background_script_reports() {
            return Some(Duration::ZERO);
        }
        if self
            .binding_states
            .iter()
            .filter(|(realm, _)| !self.realm_is_parked(**realm))
            .map(|(_, state)| state)
            .filter(|state| !state.is_unloading())
            .any(|state| {
                state.has_history_traversal()
                    || state.has_pending_control_event()
                    || state.has_pending_media_query_change()
                    || state.has_pending_window_message()
                    || state.intersection_observer_ready()
                    || state.performance_observer_ready()
                    || state.stylesheet_event_ready()
                    || state.has_pending_native_csp_event()
                    || state.native_platform_ready()
            })
        {
            return Some(Duration::ZERO);
        }
        let now = Instant::now();
        let native = self
            .binding_states
            .iter()
            .filter(|(realm, _)| !self.realm_is_parked(**realm))
            .map(|(_, state)| state)
            .filter(|state| !state.is_unloading())
            .filter_map(|state| oryn_js::v8_bindings::native_input_delay(state, now))
            .min();
        let unloading = self
            .binding_states
            .iter()
            .filter(|(_, state)| state.is_unloading())
            .map(|(realm, state)| (*realm, state.document_generation()))
            .collect::<BTreeSet<_>>();
        let timers = self
            .isolate
            .get_slot_mut::<TimerRegistry>()
            .and_then(|registry| {
                registry
                    .scheduler
                    .advance_to(registry.started.elapsed().as_millis() as u64);
                registry
                    .scheduler
                    .next_timer_delay_ms_if(|task| {
                        !unloading.contains(&(task.realm, task.document_generation))
                    })
                    .map(Duration::from_millis)
            });
        let shared_waits = self
            .binding_states
            .iter()
            .filter(|(realm, _)| !self.realm_is_parked(**realm))
            .map(|(_, state)| state)
            .filter(|state| !state.is_unloading())
            .filter_map(|state| state.native_shared_wait_delay())
            .min();
        native
            .into_iter()
            .chain(timers)
            .chain(self.module_report_delay())
            .chain(self.css_dependency_delay())
            .chain(self.dynamic_import_completion_delay())
            .chain(self.module_graph_retry_delay())
            .chain(self.module_preload_delay())
            .chain(self.external_template_delay())
            .chain(self.general_preload_delay())
            .chain(self.module_settlement_delay())
            .chain(shared_waits)
            .chain(self.v8_platform_task_delay())
            .chain(
                self.binding_states
                    .iter()
                    .filter(|(realm, _)| !self.realm_is_parked(**realm))
                    .map(|(_, state)| state)
                    .filter(|state| !state.is_unloading())
                    .filter_map(|state| {
                        state
                            .native_platform_delay()
                            .into_iter()
                            .chain(state.stylesheet_event_delay())
                            .chain(state.performance_observer_delay())
                            .chain(state.intersection_observer_delay())
                            .min()
                    }),
            )
            .min()
    }

    /// The default V8 platform only queues foreground tasks; it cannot wake
    /// this agent. Keep the owning loop polling while V8 reports background
    /// work that ends in a foreground task, or while a bounded pump stopped
    /// early. A frozen (exited) or closing isolate is never polled.
    fn v8_platform_task_delay(&self) -> Option<Duration> {
        if !self.isolate_entered || self.worker_tasks_stopped() {
            return None;
        }
        (self
            .isolate
            .get_slot::<V8PlatformBacklog>()
            .is_some_and(|backlog| backlog.0)
            || self.isolate.has_pending_background_tasks())
        .then_some(V8_PLATFORM_POLL_INTERVAL)
    }

    /// Run V8's own queued foreground tasks for this isolate: asynchronous
    /// WebAssembly compilation steps and completions, FinalizationRegistry
    /// cleanup, Atomics.waitAsync notifications and incremental GC steps.
    /// Nothing else in the embedding runs them. Never blocks. Each task is
    /// followed by a microtask checkpoint so its promise reactions run, all
    /// under one armed wall-time deadline. `&mut self` excludes re-entry from
    /// a running task; the count and time bounds keep one actor turn short.
    fn pump_v8_platform_tasks(
        &mut self,
        terminal: Option<&crate::page_terminal_control::PageTerminalControl>,
    ) -> Result<usize, HostError> {
        const MAX_TASKS_PER_TURN: usize = 32;
        const TURN_BUDGET: Duration = Duration::from_millis(4);
        let retired = || terminal.is_some_and(|control| control.retired());
        if !self.isolate_entered || self.worker_tasks_stopped() || retired() {
            return Ok(0);
        }
        let Some(context) = self.contexts.get(&self.active_realm).cloned() else {
            return Ok(0);
        };
        // A pumped task is followed by a microtask checkpoint. While a realm
        // is unloading (including a page transition interrupted by a parked
        // listener), reactions must wait for the native receipt to complete,
        // exactly as source timers do. Unloading is transient and the
        // pending-task wake keeps this pass scheduled, so the tasks run on a
        // later turn. Parked or frozen realms do not block the pump.
        if self.binding_states.values().any(|state| state.is_unloading()) {
            return Ok(0);
        }
        let platform = v8::V8::get_current_platform();
        let started = Instant::now();
        let mut ran = 0usize;
        let mut backlog = false;
        {
            let deadline = ExecutionDeadline::arm(&self.isolate, self.execution_wall_limit);
            v8::scope!(let handles, &mut self.isolate);
            let context = v8::Local::new(handles, &context);
            let scope = &mut v8::ContextScope::new(handles, context);
            while v8::Platform::pump_message_loop(&platform, scope, false) {
                ran += 1;
                queue_mutation_observer_microtask(scope);
                scope.perform_microtask_checkpoint();
                if deadline.expired() || scope.is_execution_terminating() {
                    scope.cancel_terminate_execution();
                    reset_mutation_observer_microtask_after_termination(scope);
                    return Err(HostError::LimitExceeded {
                        resource: "engine task wall time".into(),
                    });
                }
                let closing = scope
                    .get_slot::<AgentExecution>()
                    .is_some_and(|agent| agent.closing.load(Ordering::Acquire));
                if closing {
                    break;
                }
                if ran >= MAX_TASKS_PER_TURN || started.elapsed() >= TURN_BUDGET || retired() {
                    backlog = true;
                    break;
                }
            }
        }
        let recorded = self
            .isolate
            .get_slot::<V8PlatformBacklog>()
            .is_some_and(|backlog| backlog.0);
        if recorded != backlog {
            self.isolate.set_slot(V8PlatformBacklog(backlog));
        }
        Ok(ran)
    }

    pub(super) fn worker_tasks_stopped(&self) -> bool {
        self.isolate
            .get_slot::<AgentExecution>()
            .is_some_and(|agent| agent.closing.load(Ordering::Acquire))
    }
    pub fn drain_scheduled_timers(&mut self, wait: bool) -> Result<usize, HostError> {
        self.drain_scheduled_timers_with_terminal_control(wait, None)
    }

    pub(crate) fn drain_scheduled_timers_with_terminal_control(
        &mut self,
        wait: bool,
        terminal: Option<&crate::page_terminal_control::PageTerminalControl>,
    ) -> Result<usize, HostError> {
        self.drain_native_tasks(wait, terminal, true)
    }

    /// Runs the oldest posted-message task of `realms` that was queued before
    /// `barrier` (a value of `window_messages::next_sequence`), followed by
    /// its microtask checkpoint, as the control loop of `drain_native_tasks`
    /// does. Only realms that loop delivers to are considered. Returns
    /// whether a task was consumed; `false` also when the oldest one cannot
    /// be delivered now (its queue is already delivering, or its delivery was
    /// not completed), so a caller never waits on it.
    pub(crate) fn deliver_window_message_queued_before(
        &mut self,
        barrier: u64,
        realms: &[RealmId],
    ) -> Result<bool, HostError> {
        if self.worker_tasks_stopped() {
            return Ok(false);
        }
        let oldest = self
            .binding_states
            .iter()
            .filter(|(realm, state)| {
                realms.contains(realm)
                    && self.contexts.contains_key(*realm)
                    && !self.realm_is_parked(**realm)
                    && !state.is_unloading()
                    && !state.execution_suspended()
                    && !state.execution_retired()
            })
            .filter_map(|(realm, state)| {
                state
                    .oldest_pending_window_message()
                    .filter(|sequence| *sequence < barrier)
                    .map(|sequence| (sequence, *realm))
            })
            .min();
        let Some((_, realm)) = oldest else {
            return Ok(false);
        };
        let (Some(context), Some(state)) = (
            self.contexts.get(&realm).cloned(),
            self.binding_states.get(&realm).cloned(),
        ) else {
            return Ok(false);
        };
        let deadline = ExecutionDeadline::arm(&self.isolate, self.execution_wall_limit);
        v8::scope!(let handle_scope, &mut self.isolate);
        let context = v8::Local::new(handle_scope, &context);
        let scope = &mut v8::ContextScope::new(handle_scope, context);
        let delivered = oryn_js::v8_bindings::window_messages::deliver(scope, &state)
            .map_err(|error| crate::host::host_execution_error(&error))?;
        queue_mutation_observer_microtask(scope);
        scope.perform_microtask_checkpoint();
        if deadline.expired() || scope.is_execution_terminating() {
            scope.cancel_terminate_execution();
            reset_mutation_observer_microtask_after_termination(scope);
            return Err(HostError::LimitExceeded {
                resource: "control event task wall time".into(),
            });
        }
        Ok(delivered)
    }

    fn drain_native_tasks(
        &mut self,
        wait: bool,
        terminal: Option<&crate::page_terminal_control::PageTerminalControl>,
        admit_timers: bool,
    ) -> Result<usize, HostError> {
        let _stage = crate::native_timing::stage("host.timers");
        let retired = || terminal.is_some_and(|control| control.retired());
        if self.worker_tasks_stopped() || retired() {
            return Ok(0);
        }
        let closed = self.poll_standalone_script_closes()?;
        if closed != 0 {
            return Ok(closed);
        }
        // WebAssembly compilations observed by the code-generation callback
        // owe their CSP report now that V8 has returned to the host.
        self.report_wasm_code_generation();
        self.drain_background_script_reports()?;
        #[cfg(unix)]
        let external_delivered = {
            let _stage = crate::native_timing::stage("host.timers.remote_messages");
            // A page owner polls the parent queues of its own root and child
            // frames, as it pumps only their timers below. Every sibling root
            // of a shared host has its own driver; sweeping all of them here
            // cost each actor turn a parent exchange per realm of the host.
            let own_realms = terminal.map(|_| self.active_root_realm_ids());
            self.poll_remote_message_tasks_for(own_realms.as_deref())?
        };
        #[cfg(not(unix))]
        let external_delivered = 0;
        if admit_timers && wait
            && let Some(delay) = self.next_timer_delay()
            && !delay.is_zero()
            && delay <= self.execution_wall_limit
        {
            std::thread::sleep(delay);
        }
        // V8-owned foreground tasks are peer tasks of this agent's event loop.
        // Completion-only probes (`admit_timers == false`) do not admit them.
        if admit_timers {
            self.pump_v8_platform_tasks(terminal)?;
            if self.worker_tasks_stopped() || retired() {
                return Ok(external_delivered);
            }
        }
        let now_ms = self
            .isolate
            .get_slot::<TimerRegistry>()
            .map(|registry| registry.started.elapsed().as_millis() as u64)
            .unwrap_or(0);
        if let Some(registry) = self.isolate.get_slot_mut::<TimerRegistry>() {
            registry.scheduler.advance_to(now_ms);
        }
        let mut delivered = external_delivered;
        let batch_started = Instant::now();
        let batch_delivered = delivered;
        // Each page owner pumps its own root and live child frames. Shared
        // standalone roots have independent PageState drivers; polling them
        // here repeats their platform sweep in every sibling's actor turn.
        // Direct standalone host drains retain global scheduling.
        let page_realms = terminal.map(|_| self.active_root_realm_ids());
        if admit_timers {
            // Native DOM tasks queued by the preceding script must not become
            // one privileged poll followed by a timer that overtakes the rest.
            // Capture a finite budget before callbacks; a keep-alive chain
            // cannot enlarge this turn. Preserve the existing actor time and
            // task bounds, and checkpoint each individual completion.
            let queued = self.binding_states.iter()
                .filter(|(realm, state)|
                    page_realms.as_ref().is_none_or(|realms| realms.contains(realm))
                    && !self.realm_is_parked(**realm) && !state.execution_tasks_stopped())
                .filter_map(|(realm, state)| self.contexts.get(realm).cloned()
                    .map(|context| (context, state.clone(), state.queued_platform_task_count())))
                .collect::<Vec<_>>();
            for (context, state, budget) in queued {
                for _ in 0..budget {
                    if delivered >= 1024 || self.worker_tasks_stopped() || retired()
                        || state.execution_tasks_stopped()
                        || (terminal.is_some() && batch_started.elapsed() >= Duration::from_millis(8))
                    { break; }
                    let deadline = ExecutionDeadline::arm(&self.isolate, self.execution_wall_limit);
                    v8::scope!(let handles, &mut self.isolate);
                    let context = v8::Local::new(handles, &context);
                    let scope = &mut v8::ContextScope::new(handles, context);
                    let completed = state.drain_platform_completions(scope, 1)
                        .map_err(|error| crate::host::host_execution_error(&error))?;
                    if completed == 0 { break; }
                    delivered += completed;
                    queue_mutation_observer_microtask(scope);
                    scope.perform_microtask_checkpoint();
                    if deadline.expired() || scope.is_execution_terminating() {
                        scope.cancel_terminate_execution();
                        reset_mutation_observer_microtask_after_termination(scope);
                        return Err(HostError::LimitExceeded { resource: "wall time".into() });
                    }
                    state.finish_platform_task_checkpoint()
                        .map_err(|error| crate::host::host_execution_error(&error))?;
                }
            }
        }
        let input_realms = self
            .binding_states
            .iter()
            .filter(|(realm, _)| page_realms.as_ref().is_none_or(|realms| realms.contains(realm)))
            .filter(|(realm, _)| !self.realm_is_parked(**realm))
            .filter(|(_, state)| !state.is_unloading())
            .map(|(realm, state)| (*realm, state.clone()))
            .collect::<Vec<_>>();
        for (realm, state) in input_realms {
            let _phase = crate::ipc_progress::close_admission::phase("timer_input_defaults");
            if retired() {
                return Ok(delivered);
            }
            let context = self
                .contexts
                .get(&realm)
                .cloned()
                .ok_or(HostError::CachedAuthorityExpired)?;
            v8::scope!(let handles, &mut self.isolate);
            let context = v8::Local::new(handles, &context);
            let scope = &mut v8::ContextScope::new(handles, context);
            delivered +=
                oryn_js::v8_bindings::poll_native_input_defaults(scope, &state, Instant::now())
                    .map_err(|error| crate::host::host_execution_error(&error))?;
        }
        let selection_realms = self
            .binding_states
            .iter()
            .filter(|(realm, _)| page_realms.as_ref().is_none_or(|realms| realms.contains(realm)))
            .filter(|(realm, state)| !self.realm_is_parked(**realm) && !state.is_unloading())
            .map(|(realm, state)| (*realm, state.clone()))
            .collect::<Vec<_>>();
        // Unit tests of this crate keep one complete platform pass per drain.
        let idle_platform_interval = if cfg!(test) {
            Duration::ZERO
        } else {
            idle_platform_poll_interval(selection_realms.len())
        };
        for (realm, state) in selection_realms {
            let _phase = crate::ipc_progress::close_admission::phase("timer_platform_defaults");
            if retired() {
                return Ok(delivered);
            }
            let Some(context) = self.contexts.get(&realm).cloned() else {
                continue;
            };
            v8::scope!(let handles,&mut self.isolate);
            let context = v8::Local::new(handles, &context);
            let scope = &mut v8::ContextScope::new(handles, context);
            delivered += {
                let _stage = crate::native_timing::stage("host.timers.selection");
                oryn_js::v8_bindings::poll_native_selection_defaults(scope, &state, Instant::now())
                    .map_err(|error| crate::host::host_execution_error(&error))?
            };
            delivered += {
                let _stage = crate::native_timing::stage("host.timers.media_queries");
                oryn_js::v8_bindings::poll_native_media_queries(scope, &state)
                    .map_err(|error| crate::host::host_execution_error(&error))?
            };
            delivered += oryn_js::v8_bindings::poll_native_visual_viewport(scope, &state)
                .map_err(|error| crate::host::host_execution_error(&error))?;
            delivered += {
                let _stage = crate::native_timing::stage("host.timers.platform");
                oryn_js::v8_bindings::poll_native_platform_paced(
                    scope,
                    &state,
                    idle_platform_interval,
                )
                .map_err(|error| crate::host::host_execution_error(&error))?
            };
        }
        while delivered < 1024 {
            let _phase = crate::ipc_progress::close_admission::phase("timer_task_admission");
            // Yield only between complete tasks/microtask checkpoints. An
            // actor turn must not drain hundreds of callbacks ahead of Close.
            if self.worker_tasks_stopped()
                || retired()
                || (terminal.is_some()
                    && !wait
                    && delivered > batch_delivered
                    && batch_started.elapsed() >= Duration::from_millis(8))
            {
                break;
            }
            let control_state = self
                .binding_states
                .iter()
                .find(|(realm, state)| {
                    if self.realm_is_parked(**realm) || state.is_unloading() {
                        return false;
                    }
                    state.has_pending_control_event()
                        || state.has_pending_window_message()
                        || state.intersection_observer_ready()
                        || state.performance_observer_ready()
                        || state.stylesheet_event_ready()
                        || state.has_pending_native_csp_event()
                })
                .map(|(realm, state)| (*realm, state.clone()));
            if let Some((realm, state)) = control_state {
                let _phase = crate::ipc_progress::close_admission::phase("timer_control_event");
                let Some(context) = self.contexts.get(&realm).cloned() else {
                    break;
                };
                let deadline = ExecutionDeadline::arm(&self.isolate, self.execution_wall_limit);
                v8::scope!(let handle_scope, &mut self.isolate);
                let context = v8::Local::new(handle_scope, &context);
                let scope = &mut v8::ContextScope::new(handle_scope, context);
                if state.has_pending_control_event() {
                    deliver_control_event(scope, &state)
                } else if state.has_pending_window_message() {
                    oryn_js::v8_bindings::window_messages::deliver(scope, &state)
                } else if state.intersection_observer_ready() {
                    oryn_js::v8_bindings::deliver_intersection_observer(scope, &state)
                } else if state.performance_observer_ready() {
                    oryn_js::v8_bindings::deliver_performance_observer(scope, &state)
                } else if state.has_pending_native_csp_event() {
                    oryn_js::v8_bindings::deliver_native_csp_event(scope, &state)
                } else {
                    oryn_js::v8_bindings::deliver_stylesheet_event(scope, &state)
                }
                .map_err(|error| crate::host::host_execution_error(&error))?;
                queue_mutation_observer_microtask(scope);
                scope.perform_microtask_checkpoint();
                if deadline.expired() || scope.is_execution_terminating() {
                    scope.cancel_terminate_execution();
                    reset_mutation_observer_microtask_after_termination(scope);
                    return Err(HostError::LimitExceeded {
                        resource: "control event task wall time".into(),
                    });
                }
                delivered += 1;
                continue;
            }
            // Empty completion probes may publish native document events,
            // but do not authorize a peer timer task. Explicit page/timer
            // turns and real completion fairness boundaries admit timers.
            if !admit_timers {
                break;
            }
            let unloading = self
                .binding_states
                .iter()
                .filter(|(_, state)| state.is_unloading())
                .map(|(realm, state)| (*realm, state.document_generation()))
                .collect::<BTreeSet<_>>();
            let mut timer_id = None;
            if let Some(registry) = self.isolate.get_slot_mut::<TimerRegistry>() {
                registry.scheduler.run_checkpoint_if(
                    |task| !unloading.contains(&(task.realm, task.document_generation)),
                    |task| timer_id = Some(task.payload),
                );
            }
            let Some(timer_id) = timer_id else { break };
            let timer = self
                .isolate
                .get_slot::<TimerRegistry>()
                .and_then(|registry| registry.callbacks.get(&timer_id))
                .map(|timer| {
                    (
                        timer.context.clone(),
                        timer.callback.clone(),
                        timer.arguments.clone(),
                        timer.repeating,
                        timer.nesting_level,
                    )
                });
            let Some((context, callback, arguments, repeating, nesting_level)) = timer else {
                continue;
            };
            if !repeating && let Some(registry) = self.isolate.get_slot_mut::<TimerRegistry>() {
                registry.callbacks.remove(&timer_id);
            }
            {
                let _phase = crate::ipc_progress::close_admission::phase("timer_callback");
                let nesting_state = self
                    .isolate
                    .get_slot::<TimerRegistry>()
                    .expect("timer registry")
                    .task_nesting
                    .clone();
                let nesting = TimerTaskNesting::enter(nesting_state, nesting_level);
                let _deadline = ExecutionDeadline::arm(&self.isolate, self.execution_wall_limit);
                v8::scope!(let handle_scope, &mut self.isolate);
                let context = v8::Local::new(handle_scope, &context);
                let scope = &mut v8::ContextScope::new(handle_scope, context);
                queue_mutation_observer_microtask(scope);
                v8::tc_scope!(let scope, scope);
                let callback = v8::Local::new(scope, &callback);
                let arguments = arguments
                    .iter()
                    .map(|value| v8::Local::new(scope, value))
                    .collect::<Vec<_>>();
                let receiver = context.global(scope).into();
                if callback.call(scope, receiver, &arguments).is_none() {
                    if _deadline.expired() || scope.is_execution_terminating() {
                        scope.cancel_terminate_execution();
                        reset_mutation_observer_microtask_after_termination(scope);
                        if let Some(registry) = scope.get_slot_mut::<TimerRegistry>()
                            && let Some(timer) = registry.callbacks.remove(&timer_id)
                        {
                            registry.scheduler.cancel_timer(timer.scheduled_id);
                        }
                        return Err(HostError::LimitExceeded {
                            resource: "timer callback wall time".into(),
                        });
                    }
                    let exception = scope.exception();
                    let message = scope.message();
                    scope.reset();
                    // The callback's realm, not the timer-owning Window
                    // or the thrown object's realm, receives ErrorEvent.
                    // Ordinary script errors do not terminate the event loop.
                    if let Some(exception) = exception {
                        report_timer_exception(scope, callback, exception, message)?;
                    }
                }
                // Microtasks are not timer tasks and must not inherit the
                // callback's nesting level. RAII also restores it on errors.
                drop(nesting);
                queue_mutation_observer_microtask(scope);
                scope.perform_microtask_checkpoint();
                if _deadline.expired() || scope.is_execution_terminating() {
                    scope.cancel_terminate_execution();
                    reset_mutation_observer_microtask_after_termination(scope);
                    if let Some(registry) = scope.get_slot_mut::<TimerRegistry>()
                        && let Some(timer) = registry.callbacks.remove(&timer_id)
                    {
                        registry.scheduler.cancel_timer(timer.scheduled_id);
                    }
                    return Err(HostError::LimitExceeded {
                        resource: "wall time".into(),
                    });
                }
            }
            if repeating && let Some(registry) = self.isolate.get_slot_mut::<TimerRegistry>() {
                registry
                    .scheduler
                    .advance_to(registry.started.elapsed().as_millis() as u64);
                if let Some(timer) = registry.callbacks.get_mut(&timer_id) {
                    let environment = timer.environment;
                    timer.scheduled_id = registry.scheduler.set_timeout_with(
                        nested_timer_delay(timer.delay_ms, timer.nesting_level),
                        |_| Task {
                            source: TaskSource::Timer,
                            realm: environment.realm,
                            document_generation: environment.document_generation,
                            action_id: None,
                            payload: timer_id,
                        },
                    );
                    timer.nesting_level = timer.nesting_level.saturating_add(1);
                }
            }
            if !repeating && let Some(registry) = self.isolate.get_slot_mut::<TimerRegistry>() {
                registry.callbacks.remove(&timer_id);
            }
            delivered += 1;
        }
        crate::native_timing::count("host.timers.delivered", delivered as u64);
        Ok(delivered)
    }

    /// Deliver parent-broker completions outside the originating V8
    /// callback. Waiting is bounded by the page execution wall limit and
    /// all ready completions run a real V8 microtask checkpoint.
    pub fn drain_async_fetches(&mut self, wait: bool) -> Result<usize, HostError> {
        self.drain_async_fetches_with_terminal_control(wait, None)
    }

    pub(crate) fn drain_async_fetches_with_terminal_control(
        &mut self,
        wait: bool,
        terminal: Option<&crate::page_terminal_control::PageTerminalControl>,
    ) -> Result<usize, HostError> {
        let _stage = crate::native_timing::stage("host.async_fetch");
        if self.worker_tasks_stopped() || terminal.is_some_and(|control| control.retired()) {
            return Ok(0);
        }
        let closed = self.poll_standalone_script_closes()?;
        if closed != 0 {
            return Ok(closed);
        }
        let imports_delivered = self.poll_external_templates()?
            + self.poll_general_preloads()?
            + self.poll_module_preloads()?
            + self.poll_dynamic_imports()?
            + self.poll_module_reports()?
            + self.poll_module_settlements()?;

        let deadline = std::time::Instant::now() + self.execution_wall_limit;
        let mut delivered = imports_delivered;
        loop {
            if self.worker_tasks_stopped() {
                break;
            }
            #[cfg(unix)]
            let parked = self
                .parked_documents
                .values()
                .flat_map(|document| {
                    document
                        .suspended_environments
                        .iter()
                        .map(|environment| environment.realm)
                })
                .collect::<BTreeSet<_>>();
            #[cfg(not(unix))]
            let parked = BTreeSet::<RealmId>::new();
            let completion = {
                let fetches = self
                    .isolate
                    .get_slot_mut::<AsyncFetches>()
                    .expect("asynchronous fetch registry installed");
                let ready = fetches.deferred.keys().copied().find(|id| {
                    fetches
                        .pending
                        .get(id)
                        .is_none_or(|pending| !parked.contains(&pending.environment.realm))
                });
                if let Some(id) = ready {
                    fetches.deferred.remove(&id)
                } else if !fetches
                    .pending
                    .values()
                    .any(|pending| !parked.contains(&pending.environment.realm))
                {
                    fetches.receiver.try_recv().ok()
                } else if wait {
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        return Err(HostError::LimitExceeded {
                            resource: "asynchronous fetch wall time".into(),
                        });
                    }
                    match fetches
                        .receiver
                        .recv_timeout(remaining.min(Duration::from_millis(50)))
                    {
                        Ok(completion) => Some(completion),
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            return Err(HostError::Execution(
                                "asynchronous fetch completion channel closed".into(),
                            ));
                        }
                    }
                } else {
                    match fetches.receiver.try_recv() {
                        Ok(completion) => Some(completion),
                        Err(mpsc::TryRecvError::Empty) => None,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            return Err(HostError::Execution(
                                "asynchronous fetch completion channel closed".into(),
                            ));
                        }
                    }
                }
            };
            let Some(mut completion) = completion else {
                break;
            };
            if self
                .isolate
                .get_slot_mut::<AsyncFetches>()
                .unwrap()
                .retired
                .remove(&completion.operation_id)
            {
                continue;
            }
            {
                let fetches = self.isolate.get_slot_mut::<AsyncFetches>().unwrap();
                if fetches
                    .pending
                    .get(&completion.operation_id)
                    .is_some_and(|pending| parked.contains(&pending.environment.realm))
                {
                    if fetches.deferred.contains_key(&completion.operation_id) {
                        return Err(HostError::Execution(
                            "duplicate suspended fetch completion".into(),
                        ));
                    }
                    fetches.deferred.insert(completion.operation_id, completion);
                    continue;
                }
            }
            let pending = self
                .isolate
                .get_slot_mut::<AsyncFetches>()
                .expect("asynchronous fetch registry installed")
                .pending
                .remove(&completion.operation_id)
                .ok_or_else(|| {
                    HostError::Execution(format!(
                        "unmatched asynchronous fetch completion {}",
                        completion.operation_id
                    ))
                })?;
            #[cfg(unix)]
            if let Some((stream, success)) = completion.stream_terminal {
                let fetches = self
                    .isolate
                    .get_slot_mut::<AsyncFetches>()
                    .expect("native fetch registry");
                fetches.finish_stream(pending.environment, stream, success);
            }
            let _execution_deadline = ExecutionDeadline::arm(
                &self.isolate,
                deadline.saturating_duration_since(Instant::now()),
            );
            v8::scope!(let handle_scope, &mut self.isolate);
            let context = v8::Local::new(handle_scope, &pending.context);
            let scope = &mut v8::ContextScope::new(handle_scope, context);
            queue_mutation_observer_microtask(scope);
            let resolver = v8::Local::new(scope, &pending.resolver);
            let text = match &completion.result {
                Ok(value) | Err(value) => value,
            };
            #[cfg(test)]
            let injected_failure = FAIL_FETCH_DELIVERY_ONCE.with(|fail| fail.replace(false));
            #[cfg(not(test))]
            let injected_failure = false;
            let value = if injected_failure {
                None
            } else {
                v8::String::new(scope, text)
            };
            let Some(value) = value else {
                // No resolver has been entered. Keep both the original
                // promise and its owned response for the next checkpoint.
                let fetches = scope
                    .get_slot_mut::<AsyncFetches>()
                    .expect("native fetch registry");
                fetches.pending.insert(completion.operation_id, pending);
                fetches.deferred.insert(completion.operation_id, completion);
                return Err(HostError::Execution(
                    "fetch delivery argument allocation failed".into(),
                ));
            };
            match &completion.result {
                Ok(_) => {
                    let accepted = resolver.resolve(scope, value.into()) == Some(true);
                    #[cfg(unix)]
                    if accepted && let Some(network) = completion.network.take() {
                        if let Some(stream) = network.stream_id() {
                            let fetches = scope
                                .get_slot_mut::<AsyncFetches>()
                                .expect("native fetch registry");
                            if let Some((_, old)) = fetches
                                .streams
                                .insert(stream, (pending.environment, network))
                            {
                                old.cancel();
                            }
                        } else {
                            network.finish();
                        }
                    }
                    #[cfg(not(unix))]
                    let _ = accepted;
                }
                Err(_) => {
                    let exception = v8::Exception::error(scope, value);
                    resolver.reject(scope, exception);
                }
            }
            queue_mutation_observer_microtask(scope);
            scope.perform_microtask_checkpoint();
            if _execution_deadline.expired() || scope.is_execution_terminating() {
                scope.cancel_terminate_execution();
                reset_mutation_observer_microtask_after_termination(scope);
                return Err(HostError::LimitExceeded {
                    resource: "wall time".into(),
                });
            }
            delivered += 1;
        }
        delivered += self.drain_generated_platform_operations(wait, terminal)?;
        crate::native_timing::count("host.async_fetch.delivered", delivered as u64);
        Ok(delivered)
    }

    fn drain_generated_platform_operations(
        &mut self,
        wait: bool,
        terminal: Option<&crate::page_terminal_control::PageTerminalControl>,
    ) -> Result<usize, HostError> {
        // A transaction keep-alive loop is legitimate browser activity:
        // every success handler may enqueue the next request forever.
        // Bound one scheduler checkpoint so that such a chain yields to
        // other page tasks instead of being misreported as a wall-time
        // violation. Operations that make no progress still wait until
        // the normal execution deadline and fail closed.
        const MAX_COMPLETIONS_PER_CHECKPOINT: usize = 1_024;
        let deadline = Instant::now() + self.execution_wall_limit;
        let mut delivered = 0;
        loop {
            if terminal.is_some_and(|control| control.retired()) {
                break;
            }
            // Independent roots have their own PageState drivers. A page-owned
            // fixed point pumps only its root and live descendants; direct host
            // drains without an owner retain the global standalone semantics.
            let page_realms = terminal.map(|_| self.active_root_realm_ids());
            let mut pass = 0;
            let scheduled = self
                .binding_states
                .iter()
                .filter(|(realm, _)| page_realms.as_ref().is_none_or(|realms| realms.contains(realm)))
                .filter_map(|(realm, state)| {
                    if state.execution_retired() || self.realm_is_parked(*realm) {
                        return None;
                    }
                    #[cfg(test)]
                    let _probe = crate::ipc_progress::close_admission::phase(
                        if *realm == self.active_realm {
                            "generated_platform_selected_probe"
                        } else {
                            "generated_platform_sibling_probe"
                        },
                    );
                    self.contexts
                        .get(realm)
                        .cloned()
                        .map(|context| (context, state.clone()))
                })
                .collect::<Vec<_>>();
            for (context, state) in scheduled {
                if terminal.is_some_and(|control| control.retired()) {
                    return Ok(delivered + pass);
                }
                // Earlier completion callbacks may synchronously retire another
                // scheduled owner. Never resume its discarded execution queues.
                if state.execution_retired() {
                    continue;
                }
                let _execution_deadline = ExecutionDeadline::arm(
                    &self.isolate,
                    deadline.saturating_duration_since(Instant::now()),
                );
                v8::scope!(let handle_scope, &mut self.isolate);
                let context = v8::Local::new(handle_scope, &context);
                let scope = &mut v8::ContextScope::new(handle_scope, context);
                queue_mutation_observer_microtask(scope);
                // Each platform completion is a task; its promise jobs
                // must run before the next completion is delivered.
                let completed = state
                    .drain_platform_completions(scope, 1)
                    .map_err(|error| crate::host::host_execution_error(&error))?;
                pass += completed;
                // A preceding realm's task does not authorize an additional
                // post-task checkpoint for this realm's empty completion probe.
                if completed > 0 {
                    #[cfg(test)]
                    let _phase = crate::ipc_progress::close_admission::phase(
                        "platform_completion_microtask",
                    );
                    queue_mutation_observer_microtask(scope);
                    scope.perform_microtask_checkpoint();
                    if _execution_deadline.expired() || scope.is_execution_terminating() {
                        scope.cancel_terminate_execution();
                        reset_mutation_observer_microtask_after_termination(scope);
                        return Err(HostError::LimitExceeded {
                            resource: "wall time".into(),
                        });
                    }
                    state
                        .finish_platform_task_checkpoint()
                        .map_err(|error| crate::host::host_execution_error(&error))?;
                }
            }
            delivered += pass;
            // Timers are peer page tasks. Run ready timers between
            // platform-completion turns so a self-sustaining request
            // chain cannot starve cancellation, transaction release, or
            // other zero-delay work.
            // An empty nonblocking completion probe is not a platform task
            // turn. Leave peer timers with the page scheduler instead of
            // polling every live binding again at each fetch checkpoint.
            // Waiting probes still service timers, and every real completion
            // retains the fairness boundary above. Direct standalone host
            // checkpoints have no independent PageState task driver: they
            // must also pump control/message/stylesheet/CSP tasks when the
            // platform completion queue is empty.
            if pass != 0 || wait {
                delivered += self.drain_scheduled_timers_with_terminal_control(false, terminal)?;
            } else if terminal.is_none() {
                delivered += self.drain_native_tasks(false, None, false)?;
            }
            if delivered >= MAX_COMPLETIONS_PER_CHECKPOINT {
                break;
            }
            let pending = self
                .binding_states
                .iter()
                .filter(|(realm, _)| page_realms.as_ref().is_none_or(|realms| realms.contains(realm)))
                .filter(|(realm, _)| !self.realm_is_parked(**realm))
                .map(|(_, state)| state)
                .any(|state| state.has_pending_non_image_work());
            if !wait || !pending {
                break;
            }
            if Instant::now() >= deadline {
                return Err(HostError::LimitExceeded {
                    resource: "generated platform operation wall time".into(),
                });
            }
            if pass == 0 {
                // Parent-service database operations are normally tiny.
                // A millisecond polling floor compounds into seconds for
                // large cursor/partition suites, even though the ordered
                // service has already made the next completion runnable.
                // Yield briefly without busy-spinning or delaying network
                // operations by an entire scheduler quantum.
                std::thread::sleep(Duration::from_micros(50));
            }
        }
        Ok(delivered)
    }

    /// Native admission sequence and active fetch custody. The sequence
    /// also detects a request admitted and completed in one checkpoint.
    #[cfg(test)]
    pub(crate) fn async_fetch_activity(&self) -> (u64, bool) {
        (
            self.isolate
                .get_slot::<AsyncFetches>()
                .map_or(0, |fetches| fetches.next_operation_id),
            self.has_pending_async_fetches(),
        )
    }

    pub(crate) fn async_fetch_activity_for_root(&self, realm: RealmId) -> (u64, bool) {
        let Some(root) = self
            .isolate
            .get_slot::<RealmEndpointRegistry>()
            .and_then(|registry| registry.0.get(&realm))
            .map(|(environment, _)| *environment)
        else {
            return (0, false);
        };
        let environments = self
            .document_environments(root)
            .into_iter()
            .filter(|environment| !self.realm_is_parked(environment.realm))
            .map(|environment| environment.id)
            .collect::<BTreeSet<_>>();
        self.isolate
            .get_slot::<AsyncFetches>()
            .map_or((0, false), |fetches| {
                let admitted = environments
                    .iter()
                    .filter_map(|id| fetches.last_admission.get(id))
                    .copied()
                    .max()
                    .unwrap_or(0);
                let pending = fetches
                    .pending
                    .values()
                    .any(|pending| environments.contains(&pending.environment.id));
                (admitted, pending)
            })
    }

    pub fn has_pending_async_fetches(&self) -> bool {
        self.isolate
            .get_slot::<AsyncFetches>()
            .is_some_and(|fetches| {
                fetches
                    .pending
                    .values()
                    .any(|pending| !self.realm_is_parked(pending.environment.realm))
            })
    }

    pub(crate) fn has_pending_root_navigation(&self) -> bool {
        self.active_root_realm_ids().into_iter().any(|realm| {
            !self.realm_is_parked(realm)
                && self.binding_states.get(&realm).is_some_and(|state| {
                    !state.execution_retired()
                        && (state.has_location_navigation() || state.has_history_traversal())
                })
        })
    }

    pub fn has_pending_page_work(&mut self) -> bool {
        if self.has_standalone_script_close() {
            return true;
        }
        if self.has_pending_root_navigation() {
            return true;
        }
        if self.has_pending_dynamic_imports(false) {
            return true;
        }
        #[cfg(unix)]
        if self.has_css_dependencies() {
            return true;
        }
        self.has_pending_async_fetches()
            || self.next_timer_delay().is_some()
            || self
                .binding_states
                .iter()
                .filter(|(realm, _)| !self.realm_is_parked(**realm))
                .map(|(_, state)| state)
                .any(|state| {
                    state.has_pending_platform_work()
                        || state.has_pending_background_clients()
                        || state.has_closed_document_stream()
                })
    }

    pub fn has_runnable_page_work(&mut self) -> bool {
        self.has_runnable_completion_work(false)
            || self
                .next_non_rendering_delay()
                .is_some_and(|delay| delay.is_zero())
            || self
                .next_rendering_delay()
                .is_some_and(|delay| delay.is_zero())
    }

    pub(crate) fn has_runnable_checkpoint_work(&mut self) -> bool {
        self.has_runnable_completion_work(true)
    }

    fn has_runnable_completion_work(&mut self, root_only: bool) -> bool {
        if self.has_pending_root_navigation() {
            return true;
        }
        if self.has_pending_dynamic_imports(true) {
            return true;
        }
        #[cfg(unix)]
        if self.has_css_dependencies() {
            return true;
        }
        // A document fixed point follows its selected root and child frames.
        // The outer page task scheduler still observes all agent completions;
        // sibling work is retained, not mistaken for this document's mutation.
        let roots = root_only.then(|| self.active_root_realm_ids());
        // External completions are collected by the bounded actor poll. Waiting
        // for one must not force zero-delay polling or repeated checkpoints.
        self.isolate
            .get_slot::<AsyncFetches>()
            .is_some_and(|fetches| {
                fetches.deferred.keys().any(|id| {
                    fetches
                        .pending
                        .get(id)
                        .is_none_or(|pending| {
                            !self.realm_is_parked(pending.environment.realm)
                                && roots.as_ref().is_none_or(|realms| {
                                    realms.contains(&pending.environment.realm)
                                })
                        })
                })
            })
            // Due timers are peer page tasks, not a reason to repeat an
            // unchanged document checkpoint. The outer page scheduler still
            // observes them through has_runnable_page_work above.
            || self
                .binding_states
                .iter()
                .filter(|(realm, _)| !self.realm_is_parked(**realm))
                .filter(|(realm, _)| roots.as_ref().is_none_or(|realms| realms.contains(realm)))
                .map(|(_, state)| state)
                .any(|state| state.has_ready_platform_work() || state.has_closed_document_stream())
    }

    /// Initial native Windows need no compatibility bootstrap to receive
    /// native tasks. Only a completed native bootstrap owns a legacy poll.
    pub(crate) fn poll_runtime_context(&mut self) -> Result<(), HostError> {
        let _stage = crate::native_timing::stage("host.runtime_context");
        if !self.realm_execution_live(self.active_realm) {
            return Ok(());
        }
        let context = self
            .contexts
            .get(&self.active_realm)
            .cloned()
            .ok_or_else(|| HostError::Execution("runtime context unavailable".into()))?;
        let bootstrap = {
            v8::scope!(let scope,&mut self.isolate);
            v8::Local::new(scope, &context).get_slot::<RuntimeBootstrapped>()
        };
        let Some(bootstrap) = bootstrap else {
            return Ok(());
        };
        match bootstrap.phase.get() {
            RuntimeBootstrapPhase::Initializing => return Ok(()),
            RuntimeBootstrapPhase::Failed => {
                return Err(HostError::Execution(
                    "runtime bootstrap previously failed".into(),
                ));
            }
            RuntimeBootstrapPhase::Ready => {}
        }
        self.ensure_standalone_author_task()?;
        self.publish_native_resource_timings();
        let deadline = ExecutionDeadline::arm(&self.isolate, self.execution_wall_limit);
        v8::scope!(let handles,&mut self.isolate);
        let context = v8::Local::new(handles, &context);
        let scope = &mut v8::ContextScope::new(handles, context);
        v8::tc_scope!(let scope,scope);
        let poll = {
            let retained = bootstrap.poll.borrow();
            retained
                .as_ref()
                .and_then(|poll| poll.to_local(scope))
                .ok_or_else(|| HostError::Execution("runtime poll custody missing".into()))?
        };
        {
            let _stage = crate::native_timing::stage("host.runtime_context.observers");
            queue_mutation_observer_microtask(scope);
        }
        let receiver = context.global(scope).into();
        let polled = {
            let _stage = crate::native_timing::stage("host.runtime_context.poll");
            poll.call(scope, receiver, &[]).is_some()
        };
        if !polled {
            if deadline.expired() || scope.is_execution_terminating() {
                scope.cancel_terminate_execution();
                reset_mutation_observer_microtask_after_termination(scope);
                return Err(HostError::LimitExceeded {
                    resource: "runtime context poll wall time".into(),
                });
            }
            let detail = scope
                .exception()
                .and_then(|value| value.to_string(scope))
                .map(|value| value.to_rust_string_lossy(scope))
                .unwrap_or_else(|| "runtime context poll failed".into());
            return Err(HostError::Execution(detail));
        }
        {
            let _stage = crate::native_timing::stage("host.runtime_context.observers");
            queue_mutation_observer_microtask(scope);
            scope.perform_microtask_checkpoint();
        }
        if deadline.expired() || scope.is_execution_terminating() {
            scope.cancel_terminate_execution();
            reset_mutation_observer_microtask_after_termination(scope);
            return Err(HostError::LimitExceeded {
                resource: "runtime context poll wall time".into(),
            });
        }
        if scope.has_caught() {
            let detail = scope
                .exception()
                .and_then(|value| value.to_string(scope))
                .map(|value| value.to_rust_string_lossy(scope))
                .unwrap_or_else(|| "runtime context poll microtask failed".into());
            return Err(HostError::Execution(detail));
        }
        Ok(())
    }
}

/// Minimum spacing of one idle realm's parent synchronization in the platform
/// pass (see `oryn_js::v8_bindings::poll_native_platform_paced`). Every polled
/// realm costs a fixed number of blocking round trips, so the spacing grows
/// with the realm count and the idle synchronization rate of a frame-heavy
/// page stays bounded. The bound is also the longest extra delay before a
/// parent-originated CSP, storage, visibility, window-move or permission
/// notification is observed by an otherwise idle realm.
fn idle_platform_poll_interval(realms: usize) -> Duration {
    Duration::from_millis(25)
        .saturating_mul(u32::try_from(realms).unwrap_or(u32::MAX))
        .clamp(Duration::from_millis(50), Duration::from_millis(250))
}

#[cfg(test)]
mod tests {
    use super::super::JavaScriptHost;
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    #[test]
    fn idle_platform_poll_interval_scales_with_realms_within_fixed_bounds() {
        for (realms, millis) in [
            (0, 50),
            (1, 50),
            (2, 50),
            (3, 75),
            (4, 100),
            (10, 250),
            (31, 250),
            (usize::MAX, 250),
        ] {
            assert_eq!(
                idle_platform_poll_interval(realms),
                Duration::from_millis(millis)
            );
        }
    }

    #[test]
    fn async_webassembly_compilation_settles_through_the_platform_pump() {
        let mut host = RawV8Host::new();
        host.execute(
            r#"
            globalThis.wasmCompiled='pending';globalThis.wasmInstantiated='pending';
            (()=>{
                const bytes=()=>new Uint8Array([0,97,115,109,1,0,0,0]);
                WebAssembly.compile(bytes()).then(
                    module=>{wasmCompiled=String(module instanceof WebAssembly.Module)},
                    error=>{wasmCompiled='rejected:'+error});
                WebAssembly.instantiate(bytes()).then(
                    result=>{wasmInstantiated=String(
                        result.module instanceof WebAssembly.Module
                        && result.instance instanceof WebAssembly.Instance)},
                    error=>{wasmInstantiated='rejected:'+error});
            })();
        "#,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            host.drain_scheduled_timers(true).unwrap();
            let state = host
                .evaluate_string("wasmCompiled+','+wasmInstantiated")
                .unwrap();
            if !state.contains("pending") {
                assert_eq!(state, "true,true");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "asynchronous WebAssembly compilation did not settle: {state}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn document_host() -> RawV8Host {
        let mut host = RawV8Host::new();
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body>").into_runtime().unwrap(),
        ));
        host.install_dom(dom, 1).unwrap();
        host
    }

    #[test]
    fn details_roundtrip_notification_precedes_following_zero_delay_timer() {
        let mut host = document_host();
        host.execute(r#"
            document.body.innerHTML='<details id=d></details>';
            globalThis.roundtripOrder=[];
            const details=document.getElementById('d');
            details.open=true;
            details.open=false;
            details.ontoggle=e=>roundtripOrder.push(e.oldState+'|'+e.newState);
            __oryn_timer_schedule(()=>roundtripOrder.push('timer'),0,false,[]);
        "#).unwrap();
        host.drain_scheduled_timers(false).unwrap();
        host.drain_async_fetches(false).unwrap();
        assert_eq!(host.evaluate_string("roundtripOrder.join(',')").unwrap(),
            "closed|closed,timer");
    }

    #[test]
    fn queued_details_notifications_precede_following_zero_delay_timer() {
        let mut host = document_host();
        host.execute(r#"
            globalThis.queuedOrder=[];
            for (const id of ['earlier','roundtrip']) {
                const details=document.createElement('details');
                document.body.append(details);
                details.open=true;
                if(id==='roundtrip')details.open=false;
                details.ontoggle=e=>queuedOrder.push(id+'|'+e.oldState+'|'+e.newState);
            }
            __oryn_timer_schedule(()=>queuedOrder.push('timer'),0,false,[]);
        "#).unwrap();
        host.drain_scheduled_timers(false).unwrap();
        host.drain_async_fetches(false).unwrap();
        assert_eq!(host.evaluate_string("queuedOrder.join(',')").unwrap(),
            "earlier|closed|open,roundtrip|closed|closed,timer");
    }

    #[test]
    fn queued_dom_task_budget_checkpoints_microtasks_and_does_not_chase_new_chain() {
        let mut host = document_host();
        host.execute(r#"
            globalThis.chainOrder=[];globalThis.chainCount=0;globalThis.timerSnapshot=-1;
            function queueLink(id) {
                const details=document.createElement('details');
                document.body.append(details);
                details.ontoggle=()=>{
                    chainCount++;chainOrder.push(id);
                    Promise.resolve().then(()=>chainOrder.push(id+'-micro'));
                    if(chainCount<20)queueLink('new');
                };
                details.open=true;
            }
            queueLink('first');queueLink('second');
            __oryn_timer_schedule(()=>{
                timerSnapshot=chainCount;chainOrder.push('timer');
            },0,false,[]);
        "#).unwrap();
        host.drain_scheduled_timers(false).unwrap();
        assert_eq!(host.evaluate_string("chainOrder.slice(0,4).join(',')").unwrap(),
            "first,first-micro,second,second-micro");
        assert_eq!(host.evaluate_string("timerSnapshot>=2&&timerSnapshot<20").unwrap(), "true");
    }

    #[test]
    fn idle_timer_poll_skips_layout_but_interest_focus_refreshes_it() {
        struct LayoutCalls(std::cell::Cell<usize>);
        impl oryn_js::v8_bindings::BindingLayoutProvider for LayoutCalls {
            fn compute_layout(
                &self,
                _: &std::collections::BTreeMap<oryn_dom::NodeId, BTreeSet<String>>,
            ) -> Result<oryn_js::v8_bindings::BindingLayout, String> {
                self.0.set(self.0.get() + 1);
                Ok(Default::default())
            }
        }
        let mut host = document_host();
        host.execute("document.body.innerHTML='<button id=source interestfor=target>show</button><div id=target>target</div>'").unwrap();
        let provider = Rc::new(LayoutCalls(std::cell::Cell::new(0)));
        host.install_layout_provider(provider.clone()).unwrap();
        provider.0.set(0);
        for _ in 0..3 {
            host.drain_scheduled_timers(false).unwrap();
        }
        assert_eq!(provider.0.get(), 0, "idle polling must not ask for layout");
        let dom = host.binding_states[&host.active_realm].dom();
        let source = dom.borrow().find_by_id("source").unwrap();
        dom.borrow_mut().focus(Some(source)).unwrap();
        host.drain_scheduled_timers(false).unwrap();
        assert!(
            provider.0.get() > 0,
            "interest focus still samples computed delays"
        );
    }

    #[test]
    fn checkpoint_witness_covers_child_mutations_and_refuses_missing_or_borrowed_state() {
        let mut host = document_host();
        host.execute(
            "globalThis.frame=document.createElement('iframe');document.body.append(frame)",
        )
        .unwrap();
        host.adopt_created_realms();
        let before = host.executable_checkpoint_witness().unwrap();
        assert!(before.len() >= 2);
        assert_eq!(host.executable_checkpoint_witness(), Some(before.clone()));
        host.execute("frame.contentDocument.body.textContent='child mutation'")
            .unwrap();
        let after = host.executable_checkpoint_witness().unwrap();
        assert_ne!(before, after);
        let child = after
            .iter()
            .map(|(realm, _)| *realm)
            .find(|realm| *realm != host.active_realm)
            .unwrap();
        let dom = host.binding_states[&child].dom();
        let borrowed = dom.borrow_mut();
        assert!(host.executable_checkpoint_witness().is_none());
        drop(borrowed);
        assert_eq!(host.executable_checkpoint_witness(), Some(after.clone()));
        let context = host.contexts.remove(&child).unwrap();
        assert!(host.executable_checkpoint_witness().is_none());
        assert!(host.has_pending_executable_checkpoint_work(host.active_realm));
        host.contexts.insert(child, context);
        assert_eq!(host.executable_checkpoint_witness(), Some(after));
    }

    #[test]
    fn checkpoint_witness_does_not_consume_pending_realm_admission() {
        let mut host = document_host();
        let context = host.contexts[&host.active_realm].clone();
        let pending = RealmId(u32::MAX);
        host.isolate
            .get_slot_mut::<NativeRealmIdentities>()
            .unwrap()
            .pending_contexts
            .insert(pending, context);
        assert!(host.executable_checkpoint_witness().is_none());
        assert!(host.has_pending_executable_checkpoint_work(host.active_realm));
        assert!(
            host.isolate
                .get_slot::<NativeRealmIdentities>()
                .unwrap()
                .pending_contexts
                .contains_key(&pending)
        );
        host.isolate
            .get_slot_mut::<NativeRealmIdentities>()
            .unwrap()
            .pending_contexts
            .remove(&pending);
        assert!(host.executable_checkpoint_witness().is_some());
    }

    #[test]
    fn checkpoint_witness_refuses_undrained_owned_frame_discard() {
        let mut host = document_host();
        host.execute(
            "globalThis.frame=document.createElement('iframe');document.body.append(frame)",
        )
        .unwrap();
        host.adopt_created_realms();
        let before = host.executable_checkpoint_witness().unwrap();
        assert!(before.len() >= 2);
        host.execute("frame.remove()").unwrap();
        assert!(host.executable_checkpoint_witness().is_none());
        assert!(host.has_pending_executable_checkpoint_work(host.active_realm));
        let frames = host.isolate.get_slot::<FrameLifetimes>().unwrap();
        assert!(!frames.discarded_realms.is_empty());
        assert!(
            frames
                .discarded_owners
                .values()
                .any(|owner| *owner == host.active_realm)
        );
    }

    #[test]
    fn checkpoint_pending_includes_queued_global_observer_without_consuming_it() {
        let mut host = document_host();
        host.execute("globalThis.observed=0;globalThis.observer=new MutationObserver(()=>observed++);observer.observe(document.body,{attributes:true})")
            .unwrap();
        let state = host.binding_states[&host.active_realm].clone();
        let dom = state.dom();
        let body = dom
            .borrow()
            .query_selector(state.document_root(), "body")
            .unwrap()
            .unwrap();
        dom.borrow_mut()
            .set_attribute(body, "data-observer", "pending")
            .unwrap();
        {
            let context = host.contexts[&host.active_realm].clone();
            v8::scope!(let handles, &mut host.isolate);
            let context = v8::Local::new(handles, context);
            let scope = &mut v8::ContextScope::new(handles, context);
            queue_mutation_observer_microtask(scope);
        }
        assert!(has_pending_mutation_observer_microtask(&host.isolate));
        assert!(!state.has_pending_executable_checkpoint_work(true));
        let before = host.executable_checkpoint_witness().unwrap();
        assert!(host.has_pending_executable_checkpoint_work(host.active_realm));
        assert_eq!(host.executable_checkpoint_witness(), Some(before));
        assert!(has_pending_mutation_observer_microtask(&host.isolate));
        host.run_microtask_checkpoint().unwrap();
        assert!(!has_pending_mutation_observer_microtask(&host.isolate));
        assert_eq!(host.evaluate_string("String(observed)").unwrap(), "1");
    }

    #[test]
    fn checkpoint_witness_refuses_stopped_tasks_without_document_mutation() {
        let host = document_host();
        let state = host.binding_states[&host.active_realm].clone();
        let identity = state.executable_checkpoint_identity().unwrap();
        let before = host.executable_checkpoint_witness().unwrap();
        let unloading = state.begin_unload();
        assert_eq!(state.executable_checkpoint_identity(), Some(identity));
        assert!(state.execution_tasks_stopped());
        assert!(host.executable_checkpoint_witness().is_none());
        assert!(host.has_pending_executable_checkpoint_work(host.active_realm));
        drop(unloading);
        assert_eq!(host.executable_checkpoint_witness(), Some(before));
    }

    #[test]
    fn checkpoint_witness_tracks_same_dom_document_stream_replacement() {
        let mut host = document_host();
        let before = host.executable_checkpoint_witness().unwrap();
        let dom = host.binding_states[&host.active_realm].dom();
        host.execute("document.open();document.write('<body>replacement');document.close()")
            .unwrap();
        assert!(Rc::ptr_eq(
            &dom,
            &host.binding_states[&host.active_realm].dom()
        ));
        let after = host.executable_checkpoint_witness().unwrap();
        assert_eq!(before[0].0, after[0].0);
        assert_eq!(before[0].1.instance_id, after[0].1.instance_id);
        assert_ne!(
            before[0].1.document_stream_epoch,
            after[0].1.document_stream_epoch
        );
        assert_ne!(before, after);
    }

    // The three tests below pin the order in which one observer sweep visits
    // the realms of an agent: ascending realm (top document, then the frames
    // in creation order), and within a realm focus fix-up, `selectionchange`,
    // then an observer checkpoint before the next realm is visited.
    fn observer_sweep_page() -> crate::executable::RustExecutableDocument {
        let mut page = crate::executable::RustExecutableDocument::load(
            "<body><iframe id=a></iframe><iframe id=b></iframe><iframe id=c></iframe></body>",
        )
        .unwrap();
        page.execute(
            r#"
            globalThis.log=[];
            for(const name of ['a','b','c']){
                const w=document.getElementById(name).contentWindow;
                w.log=log;w.frameName=name;
                w.eval(`
                    document.addEventListener('selectionchange',()=>{
                        if(!globalThis.logSelection)return;
                        log.push('sel:'+frameName);if(globalThis.onSelect)onSelect()});
                    globalThis.select=()=>getSelection().collapse(document.body,0);
                    globalThis.control=document.body.appendChild(document.createElement('input'));
                    control.addEventListener('blur',()=>{
                        log.push('blur:'+frameName);if(globalThis.onBlur)onBlur()});
                    new MutationObserver(()=>log.push('mo:'+frameName))
                        .observe(document.body,{childList:true});
                `);
            }
            "#,
        )
        .unwrap();
        // Fixture preconditions: the three frame realms ran their setup.
        assert_eq!(
            page.evaluate(
                "['a','b','c'].map(name=>typeof document.getElementById(name).contentWindow.select).join()"
            )
            .unwrap(),
            "function,function,function"
        );
        page
    }

    #[test]
    fn observer_sweep_delivers_selection_changes_in_realm_order_with_observers_between() {
        let mut page = observer_sweep_page();
        // Selection changes are requested in the order c, a; a's listener
        // mutates b's observed body from inside the sweep.
        page.execute(
            r#"(()=>{
                const [a,b,c]=['a','b','c'].map(name=>document.getElementById(name).contentWindow);
                a.logSelection=c.logSelection=true;
                a.onSelect=()=>{b.document.body.appendChild(b.document.createElement('p'))};
                log.length=0;c.select();a.select();
            })()"#,
        )
        .unwrap();
        assert_eq!(page.evaluate("log.join(' ')").unwrap(), "sel:a mo:b sel:c");
    }

    #[test]
    fn observer_sweep_fixes_focus_in_a_later_realm_between_selection_changes() {
        let mut page = observer_sweep_page();
        page.execute(
            "(()=>{const b=document.getElementById('b').contentWindow;b.control.focus();globalThis.armed=b.document.activeElement===b.control})()",
        )
        .unwrap();
        // Fixture precondition: a control in a frame document can hold focus.
        assert_eq!(page.evaluate("String(armed)").unwrap(), "true");
        page.execute(
            r#"(()=>{
                const [a,b,c]=['a','b','c'].map(name=>document.getElementById(name).contentWindow);
                a.logSelection=c.logSelection=true;
                log.length=0;b.control.setAttribute('inert','');c.select();a.select();
            })()"#,
        )
        .unwrap();
        assert_eq!(
            page.evaluate("log.join(' ')").unwrap(),
            "sel:a blur:b sel:c"
        );
    }

    #[test]
    fn observer_sweep_delivers_observers_queued_by_a_focus_fixup_before_the_next_realm() {
        let mut page = observer_sweep_page();
        page.execute(
            "(()=>{const a=document.getElementById('a').contentWindow;a.control.focus();globalThis.armed=a.document.activeElement===a.control})()",
        )
        .unwrap();
        // Fixture precondition: a control in a frame document can hold focus.
        assert_eq!(page.evaluate("String(armed)").unwrap(), "true");
        page.execute(
            r#"(()=>{
                const [a,b,c]=['a','b','c'].map(name=>document.getElementById(name).contentWindow);
                b.logSelection=true;
                a.onBlur=()=>{c.document.body.appendChild(c.document.createElement('p'))};
                log.length=0;b.select();a.control.setAttribute('inert','');
            })()"#,
        )
        .unwrap();
        assert_eq!(page.evaluate("log.join(' ')").unwrap(), "blur:a mo:c sel:b");
    }
}
