//! Bounded diagnostic points for independent agents (dedicated, shared and
//! service workers, worklets) and for the parent's side of their routes.
//!
//! Every record goes through `native_timing::point`, so it is written only
//! when the process holds the inherited diagnostic descriptor. Records carry
//! fixed labels and numbers only: no URL, header, body, message payload,
//! script source or error text. A failure is reduced to a fixed class label
//! and the byte length of its message; the text itself stays in the error
//! value that is returned to the caller.
//!
//! Cost discipline: one process may attempt at most `MAX_POINTS` ordinary and
//! `MAX_FAILURE_POINTS` failure records here, inside the global record cap of
//! `native_timing`. Repetitive kinds are admitted densely at first and then
//! only at power-of-two ordinals, the convention of the context RPC records.
// Several entry points are reached only from unix or V8-host builds.
#![allow(dead_code)]
use oryn_js::platform::{PlatformHostRequest, PlatformHostResult};
use oryn_js::worker_wire::{
    AgentCommand, AgentEvent, AgentKind, AgentServiceRequest, LifecycleEvent, WorkerError,
};
use serde_json::{Value, json};
use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const MAX_POINTS: u64 = 1280;
const MAX_FAILURE_POINTS: u64 = 256;
static POINTS: AtomicU64 = AtomicU64::new(0);
static FAILURE_POINTS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// The agent whose isolate runs on this thread. Diagnostic only.
    static AGENT: Cell<Option<(u64, &'static str)>> = const { Cell::new(None) };
}

pub(crate) fn enabled() -> bool {
    crate::native_timing::enabled()
}

pub(crate) fn kind_label(kind: AgentKind) -> &'static str {
    match kind {
        AgentKind::Dedicated => "dedicated",
        AgentKind::Shared => "shared",
        AgentKind::Service => "service",
        AgentKind::AudioWorklet => "audio_worklet",
    }
}

/// Name the agent that owns the calling thread. Later points written from
/// this thread carry it unless the caller supplied its own `agent` member.
pub(crate) fn bind_thread(agent: u64, kind: AgentKind) {
    if enabled() {
        let _ = AGENT.try_with(|cell| cell.set(Some((agent, kind_label(kind)))));
    }
}

fn stamp(identity: &mut Value) {
    let Some(object) = identity.as_object_mut() else {
        return;
    };
    if object.contains_key("agent") {
        return;
    }
    if let Ok(Some((agent, kind))) = AGENT.try_with(|cell| cell.get()) {
        object.insert("agent".into(), json!(agent));
        object.insert("agent_kind".into(), json!(kind));
    }
}

/// An ordinary agent point, inside this module's per-process budget.
pub(crate) fn point(phase: &'static str, mut identity: Value) {
    if !enabled() || POINTS.fetch_add(1, Ordering::Relaxed) >= MAX_POINTS {
        return;
    }
    stamp(&mut identity);
    crate::native_timing::point(phase, identity);
}

/// Failures have their own reserve so that a busy agent cannot spend it.
pub(crate) fn failure_point(phase: &'static str, mut identity: Value) {
    if !enabled() || FAILURE_POINTS.fetch_add(1, Ordering::Relaxed) >= MAX_FAILURE_POINTS {
        return;
    }
    stamp(&mut identity);
    crate::native_timing::point(phase, identity);
}

/// Dense admission for the first `dense` occurrences, then powers of two.
pub(crate) struct Sampler(AtomicU64);
impl Sampler {
    pub(crate) const fn new() -> Self {
        Self(AtomicU64::new(0))
    }
    /// The 1-based ordinal of this occurrence when it is to be recorded.
    pub(crate) fn admit(&self, dense: u64) -> Option<u64> {
        if !enabled() {
            return None;
        }
        Self::select(
            self.0.fetch_add(1, Ordering::Relaxed).saturating_add(1),
            dense,
        )
    }
    fn select(ordinal: u64, dense: u64) -> Option<u64> {
        (ordinal <= dense || ordinal.is_power_of_two()).then_some(ordinal)
    }
}

/// A fixed label for an error name or for a rendered `Name: text` failure.
/// Only these labels leave the function.
pub(crate) fn error_class(detail: &str) -> &'static str {
    for name in [
        "AbortError",
        "DataCloneError",
        "InvalidStateError",
        "NetworkError",
        "NotFoundError",
        "NotSupportedError",
        "OperationError",
        "QuotaExceededError",
        "RangeError",
        "SecurityError",
        "ServiceAdmissionPending",
        "SyntaxError",
        "TimeoutError",
        "TypeError",
    ] {
        if detail == name
            || detail
                .strip_prefix(name)
                .is_some_and(|rest| rest.starts_with(':'))
        {
            return name;
        }
    }
    "other"
}

fn micros(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX)
}
fn millis(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

// ---------------------------------------------------------------- lifecycle

/// One of the few transitions of an agent: `runtime_created`, `run_start`,
/// `script_started`, `ready`, `run_returned`, `child_spawned`, ...
pub(crate) fn lifecycle(stage: &'static str, mut identity: Value) {
    if !enabled() {
        return;
    }
    if let Some(object) = identity.as_object_mut() {
        object.insert("stage".into(), json!(stage));
    }
    point("agent_lifecycle", identity);
}

/// The agent's `run` returned on its own thread, with or without a failure.
pub(crate) fn run_returned(failure: Option<&WorkerError>, panicked: bool, stopping: bool) {
    if !enabled() {
        return;
    }
    let identity = json!({
        "stage": "run_returned",
        "ok": failure.is_none() && !panicked,
        "panicked": panicked,
        "stop_requested": stopping,
        "outcome_class": failure.map(|error| error_class(&error.name)),
        "error_bytes": failure.map(|error| error.message.len()),
    });
    if failure.is_some() || panicked {
        failure_point("agent_lifecycle", identity);
    } else {
        point("agent_lifecycle", identity);
    }
}

// ----------------------------------------------------- commands and events

static COMMANDS: Sampler = Sampler::new();
static HOT_COMMANDS: Sampler = Sampler::new();
static EVENTS: Sampler = Sampler::new();
static HOT_EVENTS: Sampler = Sampler::new();

fn command_label(command: &AgentCommand) -> (&'static str, Option<u64>, bool) {
    match command {
        AgentCommand::Lifecycle { id, event, .. } => (
            match event {
                LifecycleEvent::Install => "install",
                LifecycleEvent::Activate => "activate",
                LifecycleEvent::Message => "lifecycle_message",
                LifecycleEvent::Push => "push",
                LifecycleEvent::Sync => "sync",
            },
            Some(*id),
            false,
        ),
        AgentCommand::Fetch(request) => ("fetch", Some(request.id), false),
        AgentCommand::ServiceMessage { id, .. } => ("service_message", Some(*id), false),
        AgentCommand::CancelTask { id } => ("cancel_task", Some(*id), false),
        AgentCommand::Connect { .. } => ("connect", None, false),
        AgentCommand::Stop => ("stop", None, false),
        AgentCommand::Message { .. } => ("message", None, true),
        AgentCommand::FetchPull { id } => ("fetch_pull", Some(*id), true),
        AgentCommand::Worklet(_) => ("worklet", None, true),
    }
}

/// An admitted command dispatch. `end` must follow on the same thread.
pub(crate) struct CommandTrace {
    label: &'static str,
    task: Option<u64>,
    ordinal: u64,
    started: Instant,
}

/// The command is about to enter the agent's isolate as one task.
pub(crate) fn command_begin(command: &AgentCommand) -> Option<CommandTrace> {
    if !enabled() {
        return None;
    }
    let (label, task, hot) = command_label(command);
    let ordinal = if hot {
        HOT_COMMANDS.admit(8)
    } else {
        COMMANDS.admit(128)
    }?;
    if !hot {
        point(
            "agent_command",
            json!({"transition":"begin","command":label,"task":task,"ordinal":ordinal}),
        );
    }
    Some(CommandTrace {
        label,
        task,
        ordinal,
        started: Instant::now(),
    })
}

/// The task and its microtask checkpoint returned to the agent loop.
pub(crate) fn command_end(trace: Option<CommandTrace>, failure: Option<&WorkerError>) {
    let Some(trace) = trace else {
        if let Some(error) = failure {
            failure_point(
                "agent_command",
                json!({"transition":"end","ok":false,
                    "outcome_class":error_class(&error.name),"error_bytes":error.message.len()}),
            );
        }
        return;
    };
    let identity = json!({"transition":"end","command":trace.label,"task":trace.task,
        "ordinal":trace.ordinal,"elapsed_us":micros(trace.started.elapsed()),
        "ok":failure.is_none(),
        "outcome_class":failure.map(|error| error_class(&error.name)),
        "error_bytes":failure.map(|error| error.message.len())});
    if failure.is_some() {
        failure_point("agent_command", identity);
    } else {
        point("agent_command", identity);
    }
}

/// The identity of an event the agent is about to queue for its parent, or
/// nothing when this occurrence is not sampled.
pub(crate) fn event_trace(event: &AgentEvent) -> Option<Value> {
    if !enabled() {
        return None;
    }
    fn outcome<T>(result: &Result<T, WorkerError>) -> (bool, Option<&'static str>, Option<usize>) {
        match result {
            Ok(_) => (true, None, None),
            Err(error) => (
                false,
                Some(error_class(&error.name)),
                Some(error.message.len()),
            ),
        }
    }
    let (label, task, hot, ok, class, bytes) = match event {
        AgentEvent::Ready => ("ready", None, false, true, None, None),
        AgentEvent::Closed => ("closed", None, false, true, None, None),
        AgentEvent::Message { .. } => ("message", None, true, true, None, None),
        AgentEvent::Error { message, .. } => {
            ("error", None, false, false, None, Some(message.len()))
        }
        AgentEvent::LifecycleFinished { id, result } => {
            let (ok, class, bytes) = outcome(result);
            ("lifecycle_finished", Some(*id), false, ok, class, bytes)
        }
        AgentEvent::FetchResponse { id, response } => {
            let (ok, class, bytes) = outcome(response);
            ("fetch_response", Some(*id), false, ok, class, bytes)
        }
        AgentEvent::FetchFallback { id } => ("fetch_fallback", Some(*id), false, true, None, None),
        AgentEvent::FetchResponseStart { id, .. } => {
            ("fetch_response_start", Some(*id), false, true, None, None)
        }
        AgentEvent::FetchResponseChunk { id, bytes } => (
            "fetch_response_chunk",
            Some(*id),
            true,
            true,
            None,
            Some(bytes.len()),
        ),
        AgentEvent::FetchResponseEnd { id, result } => {
            let (ok, class, bytes) = outcome(result);
            ("fetch_response_end", Some(*id), false, ok, class, bytes)
        }
        AgentEvent::WorkletFinished { id, result } => {
            let (ok, class, bytes) = outcome(result);
            ("worklet_finished", Some(*id), false, ok, class, bytes)
        }
        AgentEvent::WorkletDefinitions(_) => ("worklet_definitions", None, false, true, None, None),
    };
    let ordinal = if hot {
        HOT_EVENTS.admit(8)
    } else {
        EVENTS.admit(128)
    }?;
    Some(json!({"event":label,"task":task,"ordinal":ordinal,"ok":ok,
        "outcome_class":class,"detail_bytes":bytes}))
}

/// The event was queued (or refused) in the agent's bounded event mailbox.
pub(crate) fn event_emitted(trace: Option<Value>, queued: usize, refusal: Option<&WorkerError>) {
    if !enabled() {
        return;
    }
    match (trace, refusal) {
        (_, Some(error)) => failure_point(
            "agent_event",
            json!({"transition":"refused","mailbox_events":queued,
                "outcome_class":error_class(&error.name),"error_bytes":error.message.len()}),
        ),
        (Some(mut identity), None) => {
            if let Some(object) = identity.as_object_mut() {
                object.insert("transition".into(), json!("queued"));
                object.insert("mailbox_events".into(), json!(queued));
            }
            point("agent_event", identity);
        }
        (None, None) => {}
    }
}

// ------------------------------------------------- agent to parent requests

static CALLS: Sampler = Sampler::new();
static POLLS: Sampler = Sampler::new();
static CALL_FAILURES: Sampler = Sampler::new();
static SLOW_CALLS: Sampler = Sampler::new();
/// The request the agent route is currently waiting on, for the watchdog.
static IN_REQUEST: Mutex<Option<(Instant, &'static str, &'static str)>> = Mutex::new(None);

pub(crate) fn platform_request_label(request: &PlatformHostRequest) -> &'static str {
    match request {
        PlatformHostRequest::HttpStart { .. } => "http_start",
        PlatformHostRequest::HttpRead { .. } => "http_read",
        PlatformHostRequest::HttpAbort { .. } => "http_abort",
        PlatformHostRequest::NavigationPreload { .. } => "navigation_preload",
        PlatformHostRequest::IndexedDb { .. } => "indexed_db",
        PlatformHostRequest::WebSocketOpen { .. } => "websocket_open",
        PlatformHostRequest::WebSocketSend { .. } => "websocket_send",
        PlatformHostRequest::WebSocketPoll { .. } => "websocket_poll",
        PlatformHostRequest::WebSocketClose { .. } => "websocket_close",
        _ => "other",
    }
}

/// `(request, detail, polling)`: fixed labels for one agent service request.
pub(crate) fn service_request_label(
    request: &AgentServiceRequest,
) -> (&'static str, &'static str, bool) {
    use oryn_js::cache_wire::CacheOperation;
    use oryn_js::service_worker_wire::ServiceRequest;
    match request {
        AgentServiceRequest::PlatformSubmit { request, .. } => {
            ("platform_submit", platform_request_label(request), false)
        }
        AgentServiceRequest::PlatformPoll { .. } => ("platform_poll", "", true),
        AgentServiceRequest::PlatformCancel { .. } => ("platform_cancel", "", false),
        AgentServiceRequest::PlatformRetire => ("platform_retire", "", false),
        AgentServiceRequest::PlatformReleaseResult { .. } => ("platform_release", "", false),
        AgentServiceRequest::Message(_) => ("message_wire", "", true),
        AgentServiceRequest::CspEvents { .. } => ("csp_events", "", true),
        AgentServiceRequest::Poll { .. } => ("client_poll", "", true),
        AgentServiceRequest::Post { .. } => ("client_post", "", false),
        AgentServiceRequest::Create(_) => ("create", "", false),
        AgentServiceRequest::Terminate { .. } => ("terminate", "", false),
        AgentServiceRequest::Release { .. } => ("release", "", false),
        AgentServiceRequest::ImportScript { .. } => ("import_script", "", false),
        AgentServiceRequest::ImportModule { .. } => ("import_module", "", false),
        AgentServiceRequest::SharedMemory { .. } => ("shared_memory", "", false),
        AgentServiceRequest::PublishSecureContext { .. } => ("secure_context", "", false),
        AgentServiceRequest::TrustedTypes(_) => ("trusted_types", "", false),
        AgentServiceRequest::Service(service) => match service {
            ServiceRequest::Poll { .. } => ("service", "poll", true),
            ServiceRequest::Acknowledge { .. } => ("service", "acknowledge", true),
            ServiceRequest::Snapshot { .. } => ("service", "snapshot", true),
            ServiceRequest::ClientsGet { .. } => ("service", "clients_get", false),
            ServiceRequest::ClientsMatchAll { .. } => ("service", "clients_match_all", false),
            ServiceRequest::ClientPostMessage { .. } => ("service", "client_post_message", false),
            ServiceRequest::PostMessage { .. } => ("service", "post_message", false),
            ServiceRequest::Claim => ("service", "claim", false),
            ServiceRequest::SkipWaiting => ("service", "skip_waiting", false),
            ServiceRequest::WorkerRegistration => ("service", "worker_registration", false),
            ServiceRequest::Register { .. } => ("service", "register", false),
            ServiceRequest::Update { .. } => ("service", "update", false),
            ServiceRequest::Unregister { .. } => ("service", "unregister", false),
            ServiceRequest::Cache { operation, .. } => (
                "cache",
                match operation {
                    CacheOperation::Open(_) => "open",
                    CacheOperation::Has(_) => "has",
                    CacheOperation::DeleteCache(_) => "delete_cache",
                    CacheOperation::CacheNames => "names",
                    CacheOperation::Match { .. } => "match",
                    CacheOperation::MatchNamed { .. } => "match_named",
                    CacheOperation::MatchAll { .. } => "match_all",
                    CacheOperation::Keys { .. } => "keys",
                    CacheOperation::Delete { .. } => "delete",
                    CacheOperation::PutAll { .. } => "put_all",
                    CacheOperation::ReleaseHandle { .. } => "release_handle",
                },
                false,
            ),
            _ => ("service", "other", false),
        },
        _ => ("other", "", false),
    }
}

/// A request left the agent for its parent. Returns the start instant when
/// diagnostics are on; `request_returned` must follow.
pub(crate) fn request_sent(label: &'static str, detail: &'static str) -> Option<Instant> {
    if !enabled() {
        return None;
    }
    let started = Instant::now();
    if let Ok(mut current) = IN_REQUEST.lock() {
        *current = Some((started, label, detail));
    }
    Some(started)
}

/// The parent answered. Failures and slow answers are recorded outside the
/// sampling of ordinary calls; polling kinds are sampled sparsely.
pub(crate) fn request_returned(
    started: Instant,
    label: &'static str,
    detail: &'static str,
    polling: bool,
    failure: Option<&WorkerError>,
) {
    if let Ok(mut current) = IN_REQUEST.lock() {
        *current = None;
    }
    let elapsed = started.elapsed();
    if let Some(error) = failure {
        if let Some(ordinal) = CALL_FAILURES.admit(64) {
            failure_point(
                "agent_service_request",
                json!({"request":label,"detail":detail,"ok":false,"failure_ordinal":ordinal,
                    "elapsed_us":micros(elapsed),"outcome_class":error_class(&error.name),
                    "error_bytes":error.message.len()}),
            );
        }
        return;
    }
    let slow = elapsed >= Duration::from_millis(100);
    let ordinal = if polling {
        POLLS.admit(4)
    } else {
        CALLS.admit(96)
    };
    if ordinal.is_none() && !(slow && SLOW_CALLS.admit(64).is_some()) {
        return;
    }
    point(
        "agent_service_request",
        json!({"request":label,"detail":detail,"ok":true,"ordinal":ordinal,"slow":slow,
            "polling":polling,"elapsed_us":micros(elapsed)}),
    );
}

// ------------------------------------------------ agent platform operations

static PLATFORM: Sampler = Sampler::new();

/// Agent-side memory of one submitted platform operation (fetch start, body
/// read, abort, IndexedDB, WebSocket ...), kept until its completion arrives.
#[derive(Clone, Copy)]
pub(crate) struct PlatformTrace {
    label: &'static str,
    ordinal: Option<u64>,
    started: Instant,
}

/// The agent admitted an operation and is about to submit it to the parent.
pub(crate) fn platform_submitted(
    operation: u64,
    request: &PlatformHostRequest,
) -> Option<PlatformTrace> {
    if !enabled() {
        return None;
    }
    let label = platform_request_label(request);
    let ordinal = PLATFORM.admit(128);
    if let Some(ordinal) = ordinal {
        point(
            "agent_platform",
            json!({"transition":"submitted","operation":operation,"request":label,
                "ordinal":ordinal}),
        );
    }
    Some(PlatformTrace {
        label,
        ordinal,
        started: Instant::now(),
    })
}

/// The parent refused the submission; the agent's platform endpoint retires.
pub(crate) fn platform_refused(operation: u64, trace: Option<PlatformTrace>, message: &str) {
    if !enabled() {
        return;
    }
    failure_point(
        "agent_platform",
        json!({"transition":"refused","operation":operation,
            "request":trace.map(|trace| trace.label),
            "outcome_class":error_class(message),"error_bytes":message.len()}),
    );
}

/// The parent's terminal completion for one operation reached the agent.
pub(crate) fn platform_completed(
    operation: u64,
    trace: Option<PlatformTrace>,
    result: &Result<PlatformHostResult, String>,
) {
    if !enabled() {
        return;
    }
    let (result_label, status, bytes, done) = match result {
        Ok(PlatformHostResult::HttpStarted { status, .. }) => {
            ("http_started", Some(u64::from(*status)), None, None)
        }
        Ok(PlatformHostResult::HttpChunk { bytes, done, .. }) => {
            ("http_chunk", None, Some(bytes.len()), Some(*done))
        }
        Ok(PlatformHostResult::HttpAborted) => ("http_aborted", None, None, None),
        Ok(_) => ("other", None, None, None),
        Err(_) => ("failed", None, None, None),
    };
    let identity = json!({"transition":"completed","operation":operation,
        "request":trace.map(|trace| trace.label),
        "ordinal":trace.and_then(|trace| trace.ordinal),
        "elapsed_us":trace.map(|trace| micros(trace.started.elapsed())),
        "result":result_label,"status":status,"body_bytes":bytes,"done":done,
        "ok":result.is_ok(),
        "outcome_class":result.as_ref().err().map(|error| error_class(error)),
        "error_bytes":result.as_ref().err().map(|error| error.len())});
    if result.is_err() {
        failure_point("agent_platform", identity);
    } else if trace.is_some_and(|trace| trace.ordinal.is_some()) {
        point("agent_platform", identity);
    }
}

/// The whole agent platform endpoint failed: every pending operation is
/// completed with this failure and later submissions are refused.
pub(crate) fn platform_endpoint_failed(message: &str, pending: usize) {
    failure_point(
        "agent_platform",
        json!({"transition":"endpoint_failed","pending_operations":pending,
            "outcome_class":error_class(message),"error_bytes":message.len()}),
    );
}

static PARENT_OPERATIONS: Sampler = Sampler::new();

/// Parent side: one agent operation finished on its operation thread. Only
/// failed or slow executions are recorded, because the parent process shares
/// its record budget with every page of the browser session.
pub(crate) fn parent_operation_finished(
    agent: Option<u64>,
    operation: u64,
    label: &'static str,
    elapsed: Duration,
    cancelled: bool,
    failure: Option<&str>,
) {
    if !enabled() {
        return;
    }
    let slow = elapsed >= Duration::from_secs(1);
    if (failure.is_none() || cancelled) && !slow {
        return;
    }
    let Some(ordinal) = PARENT_OPERATIONS.admit(48) else {
        return;
    };
    failure_point(
        "agent_parent_operation",
        json!({"agent":agent,"operation":operation,"request":label,"ordinal":ordinal,
            "elapsed_ms":millis(elapsed),"slow":slow,"cancelled":cancelled,
            "ok":failure.is_none(),
            "outcome_class":failure.map(error_class),
            "error_bytes":failure.map(str::len)}),
    );
}

// ----------------------------------------------------- pump and idle state

static PUMP_TRANSITIONS: Sampler = Sampler::new();
static LOOP_BEATS: AtomicU64 = AtomicU64::new(0);

/// Idle and resume transitions of one agent event loop. The loop polls every
/// millisecond, so only an idle period that lasted is worth a record.
pub(crate) struct Pump {
    idle_since: Option<Instant>,
    reported: bool,
    next: Duration,
}
const FIRST_IDLE_REPORT: Duration = Duration::from_millis(250);
impl Pump {
    pub(crate) fn new() -> Self {
        Self {
            idle_since: None,
            reported: false,
            next: FIRST_IDLE_REPORT,
        }
    }
    /// Call once per loop iteration. `progressed` says whether the iteration
    /// ran a command, timer, completion or external task. `inventory` is
    /// evaluated only when a record is written and must return an object of
    /// counters and flags describing what the agent still waits for.
    pub(crate) fn observe(&mut self, progressed: bool, inventory: impl FnOnce() -> Value) {
        LOOP_BEATS.fetch_add(1, Ordering::Relaxed);
        if !enabled() {
            return;
        }
        if progressed {
            if self.reported
                && let Some(since) = self.idle_since
            {
                point(
                    "agent_pump",
                    json!({"transition":"resume","idle_ms":millis(since.elapsed())}),
                );
            }
            self.idle_since = None;
            self.reported = false;
            self.next = FIRST_IDLE_REPORT;
            return;
        }
        let since = *self.idle_since.get_or_insert_with(Instant::now);
        let idle = since.elapsed();
        if idle < self.next {
            return;
        }
        // The first report of an idle period is sampled; a period that keeps
        // growing is the stall this record exists for and is always written.
        let first = !self.reported;
        let threshold = self.next;
        self.next = self.next.saturating_mul(2);
        if first && PUMP_TRANSITIONS.admit(48).is_none() {
            return;
        }
        self.reported = true;
        let mut identity = inventory();
        if !identity.is_object() {
            identity = json!({});
        }
        if let Some(object) = identity.as_object_mut() {
            object.insert(
                "transition".into(),
                json!(if first { "idle" } else { "idle_beat" }),
            );
            object.insert("idle_ms".into(), json!(millis(idle)));
            object.insert("threshold_ms".into(), json!(millis(threshold)));
        }
        if threshold >= Duration::from_secs(1) {
            failure_point("agent_pump", identity);
        } else {
            point("agent_pump", identity);
        }
    }
}

/// Runs on a thread other than the agent's isolate thread (the child's event
/// pump) and reports what the isolate thread cannot report about itself: a
/// parent request that has not returned, or a loop that stopped iterating
/// (one long task, or a block outside a recorded request). Process-wide
/// state: meaningful for the one-agent child process only.
pub(crate) struct Watchdog {
    request: Option<(Instant, Duration)>,
    beats: u64,
    quiet_since: Option<Instant>,
    quiet_next: Duration,
}
const FIRST_BLOCK_REPORT: Duration = Duration::from_millis(500);
impl Watchdog {
    pub(crate) fn new() -> Self {
        Self {
            request: None,
            beats: 0,
            quiet_since: None,
            quiet_next: FIRST_BLOCK_REPORT,
        }
    }
    pub(crate) fn tick(&mut self, suspended: bool) {
        if !enabled() {
            return;
        }
        let current = IN_REQUEST.lock().ok().and_then(|current| *current);
        match current {
            Some((started, label, detail)) => {
                let next = match self.request {
                    Some((known, next)) if known == started => next,
                    _ => FIRST_BLOCK_REPORT,
                };
                let blocked = started.elapsed();
                if blocked >= next {
                    failure_point(
                        "agent_request_blocked",
                        json!({"request":label,"detail":detail,"blocked_ms":millis(blocked)}),
                    );
                    self.request = Some((started, next.saturating_mul(2)));
                } else {
                    self.request = Some((started, next));
                }
            }
            None => self.request = None,
        }
        let beats = LOOP_BEATS.load(Ordering::Relaxed);
        if beats != self.beats || beats == 0 || suspended {
            self.beats = beats;
            self.quiet_since = None;
            self.quiet_next = FIRST_BLOCK_REPORT;
            return;
        }
        let since = *self.quiet_since.get_or_insert_with(Instant::now);
        let quiet = since.elapsed();
        if quiet >= self.quiet_next {
            self.quiet_next = self.quiet_next.saturating_mul(2);
            failure_point(
                "agent_loop_quiet",
                json!({"quiet_ms":millis(quiet),"in_parent_request":current.is_some(),
                    "request":current.map(|(_, label, _)| label),
                    "detail":current.map(|(_, _, detail)| detail)}),
            );
        }
    }
}

// --------------------------------------------------- parent service registry

static SERVICE_EVENTS: Sampler = Sampler::new();
static CLIENT_MESSAGES: Sampler = Sampler::new();
static CLIENT_DELIVERIES: Sampler = Sampler::new();
static SERVICE_JOBS: Sampler = Sampler::new();

pub(crate) fn service_command_label(command: &AgentCommand) -> &'static str {
    command_label(command).0
}

/// Parent side: a functional event for a service worker version ended in the
/// registry (`response`, `finished`, or a failure), `elapsed` after dispatch.
pub(crate) fn service_event_finished(
    agent: u64,
    task: u64,
    label: &'static str,
    elapsed: Duration,
    outcome: Result<&'static str, &WorkerError>,
) {
    if !enabled() {
        return;
    }
    let slow = elapsed >= Duration::from_secs(1);
    let ordinal = SERVICE_EVENTS.admit(64);
    if ordinal.is_none() && outcome.is_ok() && !slow {
        return;
    }
    let identity = json!({"agent":agent,"agent_kind":"service","task":task,"command":label,
        "ordinal":ordinal,"elapsed_ms":millis(elapsed),"slow":slow,
        "ok":outcome.is_ok(),"result":outcome.ok(),
        "outcome_class":outcome.err().map(|error| error_class(&error.name)),
        "error_bytes":outcome.err().map(|error| error.message.len())});
    if outcome.is_err() || slow {
        failure_point("service_event", identity);
    } else {
        point("service_event", identity);
    }
}

/// Parent side: a service worker's `Client.postMessage` was queued for a
/// window or worker client of this context (`page` is absent for a worker).
pub(crate) fn client_message_queued(agent: u64, page: Option<u64>, queued: usize, woke: bool) {
    if let Some(ordinal) = CLIENT_MESSAGES.admit(48) {
        point(
            "service_client_message",
            json!({"transition":"queued","agent":agent,"agent_kind":"service",
                "page_id":page,"queued_messages":queued,"woke_page":woke,"ordinal":ordinal}),
        );
    }
}

/// Parent side: a client's container snapshot took queued client messages.
pub(crate) fn client_messages_taken(page: Option<u64>, agent: Option<u64>, taken: usize) {
    if taken == 0 {
        return;
    }
    if let Some(ordinal) = CLIENT_DELIVERIES.admit(48) {
        point(
            "service_client_message",
            json!({"transition":"taken","page_id":page,"client_agent":agent,
                "taken_messages":taken,"ordinal":ordinal}),
        );
    }
}

/// Parent side: a register, update or unregister job published its result.
pub(crate) fn service_job_published(group: u64, result: Result<(), &WorkerError>) {
    if !enabled() {
        return;
    }
    let identity = json!({"job":group,"ok":result.is_ok(),
        "outcome_class":result.err().map(|error| error_class(&error.name)),
        "error_bytes":result.err().map(|error| error.message.len())});
    if result.is_err() {
        failure_point("service_job", identity);
    } else if SERVICE_JOBS.admit(64).is_some() {
        point("service_job", identity);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampler_is_dense_then_powers_of_two() {
        let admitted = (1..=40u64)
            .filter(|ordinal| Sampler::select(*ordinal, 4).is_some())
            .collect::<Vec<_>>();
        assert_eq!(admitted, [1, 2, 3, 4, 8, 16, 32]);
        assert_eq!(Sampler::select(1 << 20, 0), Some(1 << 20));
        assert_eq!(Sampler::select((1 << 20) + 1, 0), None);
    }

    #[test]
    fn error_class_emits_only_fixed_labels() {
        assert_eq!(error_class("OperationError"), "OperationError");
        assert_eq!(
            error_class("TimeoutError: agent network deadline https://private.invalid/"),
            "TimeoutError"
        );
        for detail in [
            "",
            "private payload",
            "TimeoutErrorprivate",
            "https://private.invalid/TypeError",
            "agent network operation disconnected",
        ] {
            assert_eq!(error_class(detail), "other");
        }
    }

    #[test]
    fn labels_do_not_depend_on_request_payload() {
        let (request, detail, polling) =
            service_request_label(&AgentServiceRequest::PlatformPoll { max: 7 });
        assert_eq!((request, detail, polling), ("platform_poll", "", true));
        let (request, detail, polling) = service_request_label(&AgentServiceRequest::Service(
            oryn_js::service_worker_wire::ServiceRequest::ClientsGet {
                client: "https://private.invalid/".into(),
            },
        ));
        assert_eq!(
            (request, detail, polling),
            ("service", "clients_get", false)
        );
        assert_eq!(
            command_label(&AgentCommand::CancelTask { id: 9 }),
            ("cancel_task", Some(9), false)
        );
        assert_eq!(command_label(&AgentCommand::Stop), ("stop", None, false));
    }

    #[test]
    fn disabled_diagnostics_write_and_count_nothing() {
        // No test in this module installs the diagnostic descriptor.
        if enabled() {
            return;
        }
        assert!(Sampler::new().admit(8).is_none());
        assert!(command_begin(&AgentCommand::Stop).is_none());
        assert!(event_trace(&AgentEvent::Ready).is_none());
        assert!(request_sent("platform_poll", "").is_none());
        let mut pump = Pump::new();
        pump.observe(false, || {
            unreachable!("inventory is read only for a record")
        });
        assert!(pump.idle_since.is_none());
    }
}
