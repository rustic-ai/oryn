//! Worker-side FIFO gate for frame document requests.
//!
//! The parent keeps at most 32 open HTTP response streams per page and refuses
//! the next one; it never waits. A page which starts many frame loads in one
//! turn used to have every response beyond that table refused, and those
//! frames committed error documents. This gate does not move the parent's
//! limit: it only delays sending a frame document request while
//! `OPEN_FRAME_DOCUMENTS` earlier ones of the same page are in flight or have
//! a response body which is not released yet. The bound is below the parent's
//! table so that the scripts, fetch() and XMLHttpRequest of the frame
//! documents still find places there; those requests are never queued here.
//!
//! A `Place` is held from the moment a request is handed to the IO lanes until
//! its response stream is released. Dropping it is the only way to give it
//! back, so every path which ends a request or a response frees it exactly
//! once. A waiting request is owned by its `Waiter`: withdrawing or dropping
//! the waiter removes the request from the queue and frees nothing.
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

/// Frame document requests of one page which may be in flight or hold an
/// unreleased response at once. Half of the parent's stream table.
pub(super) const OPEN_FRAME_DOCUMENTS: usize = 16;
/// Longest time a request may wait for a place. The parent's frame body
/// deadline starts when the response headers of a sent request arrive, so
/// this is the only bound on the time before sending.
pub(super) const QUEUE_WAIT: Duration = Duration::from_secs(30);
/// What the frame navigation fails with when the wait expires.
pub(super) const QUEUE_WAIT_EXPIRED: &str =
    "frame document request waited too long for a free response place";

type Job = Box<dyn FnOnce() + Send + 'static>;
type Run = Box<dyn FnOnce(Place) + Send + 'static>;
type Fail = Box<dyn FnOnce(String) + Send + 'static>;
type Spawn = Box<dyn Fn(Job) -> Result<(), String> + Send + Sync + 'static>;

struct Waiting {
    id: u64,
    run: Run,
    fail: Fail,
}
struct State {
    open: usize,
    next: u64,
    waiting: VecDeque<Waiting>,
    // One thread at a time hands requests to the IO lanes, in queue order. A
    // place freed meanwhile is picked up by that thread's next iteration.
    starting: bool,
}
pub(super) struct Gate {
    limit: usize,
    spawn: Spawn,
    state: Mutex<State>,
}
/// One of the page's `OPEN_FRAME_DOCUMENTS` places. Dropping it frees the
/// place and starts the longest waiting request.
pub(super) struct Place {
    gate: Arc<Gate>,
}
impl Drop for Place {
    fn drop(&mut self) {
        {
            let mut state = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
            state.open = state.open.saturating_sub(1);
        }
        self.gate.start_waiting();
    }
}
/// Ownership of a request while it waits. It has no effect once the request
/// was started.
pub(super) struct Waiter {
    gate: Arc<Gate>,
    id: u64,
    deadline: Instant,
}
impl Waiter {
    /// Remove the request from the queue. True when it was still waiting: it
    /// will then never be sent, and no place changes hands.
    pub(super) fn withdraw(&self) -> bool {
        let removed = {
            let mut state = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .waiting
                .iter()
                .position(|waiting| waiting.id == self.id)
                .and_then(|index| state.waiting.remove(index))
        };
        // The request's owners are released outside the gate's lock.
        removed.is_some()
    }
    pub(super) fn deadline(&self) -> Instant {
        self.deadline
    }
}
impl Drop for Waiter {
    fn drop(&mut self) {
        self.withdraw();
    }
}
impl Gate {
    pub(super) fn new(limit: usize, spawn: Spawn) -> Arc<Self> {
        Arc::new(Self {
            limit,
            spawn,
            state: Mutex::new(State {
                open: 0,
                next: 0,
                waiting: VecDeque::new(),
                starting: false,
            }),
        })
    }
    /// Queue a frame document request behind the ones already waiting and
    /// start it as soon as a place is free. `run` receives the place and
    /// keeps it until the request, and the response stream it may open, are
    /// finished. `fail` is called instead when the IO lanes refuse the job.
    pub(super) fn request(self: &Arc<Self>, run: Run, fail: Fail) -> Waiter {
        let id = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let id = state.next;
            state.next = state.next.wrapping_add(1);
            state.waiting.push_back(Waiting { id, run, fail });
            id
        };
        self.start_waiting();
        Waiter {
            gate: self.clone(),
            id,
            deadline: Instant::now() + QUEUE_WAIT,
        }
    }
    fn start_waiting(self: &Arc<Self>) {
        loop {
            let Waiting { run, fail, .. } = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.starting || state.open >= self.limit {
                    return;
                }
                let Some(next) = state.waiting.pop_front() else {
                    return;
                };
                state.open += 1;
                state.starting = true;
                next
            };
            let place = Place { gate: self.clone() };
            // A refused job is dropped by the lanes together with its place;
            // that drop returns early because this thread is still starting.
            let started = (self.spawn)(Box::new(move || run(place)));
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .starting = false;
            if let Err(error) = started {
                fail(error);
            }
        }
    }
    #[cfg(test)]
    fn counts(&self) -> (usize, usize) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (state.open, state.waiting.len())
    }
}

/// The gate of one page. The parent's stream table is per page, so all
/// documents of the page, and successive root documents, share one gate. It
/// lives while a place or a waiter of the page exists.
pub(super) fn for_page(page: oryn_common::v3::PageId) -> Arc<Gate> {
    static GATES: OnceLock<Mutex<BTreeMap<u64, Weak<Gate>>>> = OnceLock::new();
    let mut gates = GATES
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    gates.retain(|_, gate| gate.strong_count() > 0);
    if let Some(gate) = gates.get(&page.0).and_then(Weak::upgrade) {
        return gate;
    }
    let gate = Gate::new(
        OPEN_FRAME_DOCUMENTS,
        Box::new(|job: Job| crate::resource_io_executor::submit(job)),
    );
    gates.insert(page.0, Arc::downgrade(&gate));
    gate
}

#[cfg(test)]
mod tests {
    use super::*;

    type Lanes = Arc<Mutex<VecDeque<Job>>>;
    type Open = Arc<Mutex<Vec<(usize, Place)>>>;

    // IO lanes which run a job only when the test says so.
    fn gate(limit: usize) -> (Arc<Gate>, Lanes) {
        let lanes: Lanes = Arc::new(Mutex::new(VecDeque::new()));
        let queue = lanes.clone();
        let gate = Gate::new(
            limit,
            Box::new(move |job: Job| -> Result<(), String> {
                queue.lock().unwrap().push_back(job);
                Ok(())
            }),
        );
        (gate, lanes)
    }
    fn run_lanes(lanes: &Lanes) -> usize {
        let mut ran = 0;
        loop {
            let Some(job) = lanes.lock().unwrap().pop_front() else {
                return ran;
            };
            job();
            ran += 1;
        }
    }
    // A request which keeps its place in `open` like an unreleased response.
    fn frame(gate: &Arc<Gate>, open: &Open, index: usize) -> Waiter {
        let open = open.clone();
        gate.request(
            Box::new(move |place: Place| open.lock().unwrap().push((index, place))),
            Box::new(|error: String| panic!("unexpected lane refusal: {error}")),
        )
    }

    #[test]
    fn forty_frames_all_load_in_order_with_at_most_the_limit_open() {
        let (gate, lanes) = gate(OPEN_FRAME_DOCUMENTS);
        let open: Open = Arc::new(Mutex::new(Vec::new()));
        let waiters = (0..40)
            .map(|index| frame(&gate, &open, index))
            .collect::<Vec<_>>();
        assert_eq!(
            gate.counts(),
            (OPEN_FRAME_DOCUMENTS, 40 - OPEN_FRAME_DOCUMENTS)
        );
        let mut loaded = Vec::new();
        let mut most = 0;
        loop {
            run_lanes(&lanes);
            let held = open.lock().unwrap().len();
            most = most.max(held);
            assert!(gate.counts().0 <= OPEN_FRAME_DOCUMENTS);
            if held == 0 {
                break;
            }
            // The oldest response reaches its end and is released.
            let (index, place) = open.lock().unwrap().remove(0);
            loaded.push(index);
            drop(place);
        }
        assert_eq!(loaded, (0..40).collect::<Vec<_>>());
        assert_eq!(most, OPEN_FRAME_DOCUMENTS);
        assert_eq!(gate.counts(), (0, 0));
        // Every request was started, so no waiter has anything to withdraw.
        assert!(waiters.iter().all(|waiter| !waiter.withdraw()));
    }

    #[test]
    fn removing_a_waiting_frame_frees_nothing_and_an_open_one_frees_one() {
        let (gate, lanes) = gate(2);
        let open: Open = Arc::new(Mutex::new(Vec::new()));
        let mut waiters = (0..5)
            .map(|index| Some(frame(&gate, &open, index)))
            .collect::<Vec<_>>();
        run_lanes(&lanes);
        assert_eq!(gate.counts(), (2, 3));
        // Frame 3 is removed from the document while it waits.
        drop(waiters[3].take());
        assert_eq!(gate.counts(), (2, 2));
        assert_eq!(run_lanes(&lanes), 0, "no request was started by it");
        // Frame 0 is removed while its response is open.
        let (index, place) = open.lock().unwrap().remove(0);
        assert_eq!(index, 0);
        drop(place);
        drop(waiters[0].take());
        assert_eq!(gate.counts(), (2, 1));
        assert_eq!(run_lanes(&lanes), 1);
        let started = open
            .lock()
            .unwrap()
            .iter()
            .map(|(index, _)| *index)
            .collect::<Vec<_>>();
        assert_eq!(started, [1, 2], "the longest waiting frame got the place");
        open.lock().unwrap().clear();
        run_lanes(&lanes);
        let started = open
            .lock()
            .unwrap()
            .iter()
            .map(|(index, _)| *index)
            .collect::<Vec<_>>();
        assert_eq!(started, [4], "the removed frame is never requested");
        open.lock().unwrap().clear();
        assert_eq!(gate.counts(), (0, 0));
    }

    #[test]
    fn a_superseded_navigation_leaves_the_queue_and_releases_its_request() {
        let (gate, lanes) = gate(1);
        let open: Open = Arc::new(Mutex::new(Vec::new()));
        let _first = frame(&gate, &open, 0);
        let owned = Arc::new(());
        let captured = owned.clone();
        let superseded = gate.request(
            Box::new(move |_place: Place| {
                let _request = captured;
                panic!("a superseded navigation must not be sent");
            }),
            Box::new(|_: String| panic!("a superseded navigation must not fail later")),
        );
        // The same frame navigates again: its new request queues at the end.
        let replacement = frame(&gate, &open, 2);
        let _last = frame(&gate, &open, 3);
        assert_eq!(gate.counts(), (1, 3));
        assert!(superseded.withdraw());
        assert!(!superseded.withdraw());
        assert_eq!(Arc::strong_count(&owned), 1);
        assert_eq!(gate.counts(), (1, 2));
        run_lanes(&lanes);
        open.lock().unwrap().clear();
        run_lanes(&lanes);
        assert_eq!(open.lock().unwrap()[0].0, 2);
        assert!(
            !replacement.withdraw(),
            "a started request is not withdrawn"
        );
        open.lock().unwrap().clear();
        run_lanes(&lanes);
        assert_eq!(open.lock().unwrap()[0].0, 3);
        open.lock().unwrap().clear();
        assert_eq!(gate.counts(), (0, 0));
    }

    #[test]
    fn a_request_without_a_response_stream_frees_its_place_when_it_returns() {
        let (gate, lanes) = gate(1);
        let ran = Arc::new(Mutex::new(Vec::new()));
        let waiters = (0..3)
            .map(|index| {
                let ran = ran.clone();
                gate.request(
                    // Network error, or a response which opens no stream:
                    // the place ends with the job.
                    Box::new(move |_place: Place| ran.lock().unwrap().push(index)),
                    Box::new(|error: String| panic!("unexpected lane refusal: {error}")),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(run_lanes(&lanes), 3);
        assert_eq!(*ran.lock().unwrap(), [0, 1, 2]);
        assert_eq!(gate.counts(), (0, 0));
        drop(waiters);
    }

    #[test]
    fn refused_io_lanes_fail_that_frame_and_keep_the_place_count() {
        let refuse = Arc::new(Mutex::new(true));
        let lanes: Lanes = Arc::new(Mutex::new(VecDeque::new()));
        let (refusing, queue) = (refuse.clone(), lanes.clone());
        let gate = Gate::new(
            1,
            Box::new(move |job: Job| -> Result<(), String> {
                if *refusing.lock().unwrap() {
                    return Err("pending resource IO jobs exceeded".into());
                }
                queue.lock().unwrap().push_back(job);
                Ok(())
            }),
        );
        let failed = Arc::new(Mutex::new(Vec::new()));
        let failures = failed.clone();
        let _refused = gate.request(
            Box::new(|_place: Place| panic!("a refused job must not run")),
            Box::new(move |error: String| failures.lock().unwrap().push(error)),
        );
        assert_eq!(
            *failed.lock().unwrap(),
            ["pending resource IO jobs exceeded"]
        );
        assert_eq!(gate.counts(), (0, 0));
        *refuse.lock().unwrap() = false;
        let open: Open = Arc::new(Mutex::new(Vec::new()));
        let _next = frame(&gate, &open, 1);
        assert_eq!(run_lanes(&lanes), 1);
        assert_eq!(gate.counts(), (1, 0));
        open.lock().unwrap().clear();
        assert_eq!(gate.counts(), (0, 0));
    }

    #[test]
    fn the_wait_is_bounded_and_an_expired_request_is_withdrawn_unsent() {
        let (gate, lanes) = gate(1);
        let open: Open = Arc::new(Mutex::new(Vec::new()));
        let before = Instant::now();
        let first = frame(&gate, &open, 0);
        let waiting = frame(&gate, &open, 1);
        assert!(waiting.deadline() >= before + QUEUE_WAIT);
        assert!(waiting.deadline() <= Instant::now() + QUEUE_WAIT);
        run_lanes(&lanes);
        // What the page task does once the deadline passed.
        assert!(waiting.withdraw());
        assert!(!first.withdraw());
        open.lock().unwrap().clear();
        assert_eq!(run_lanes(&lanes), 0);
        assert_eq!(gate.counts(), (0, 0));
    }

    #[test]
    fn pages_have_separate_gates_which_last_while_in_use() {
        let page = |id| for_page(oryn_common::v3::PageId(id));
        let first = page(u64::MAX - 7);
        assert!(Arc::ptr_eq(&first, &page(u64::MAX - 7)));
        assert!(!Arc::ptr_eq(&first, &page(u64::MAX - 8)));
        assert_eq!(first.limit, OPEN_FRAME_DOCUMENTS);
        assert!(OPEN_FRAME_DOCUMENTS < 32);
    }
}
