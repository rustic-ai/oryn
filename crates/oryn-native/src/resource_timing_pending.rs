//! Process-wide count of finished resource timing records that wait in a queue
//! for the page host to publish them.
//!
//! Both queue types (`context_service::resource_timing_scope::Queue` and the
//! timing list of `module_graph_load::ScriptCspReports`) add here when a record
//! becomes drainable and subtract when it is drained or dropped with its queue,
//! always under the queue's own lock. The host publishes by walking every realm;
//! while the count is zero no queue holds a record, so that walk publishes
//! nothing and is skipped. The count is shared by every host of the process: a
//! record no host can reach yet (parked realm, retired document) keeps the walk
//! running, which is the previous behaviour. A lost subtraction wraps to a large
//! count and also keeps the walk running.
use std::sync::atomic::{AtomicUsize, Ordering};

static PENDING: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn added(records: usize) {
    PENDING.fetch_add(records, Ordering::SeqCst);
}
pub(crate) fn removed(records: usize) {
    if records != 0 {
        PENDING.fetch_sub(records, Ordering::SeqCst);
    }
}
pub(crate) fn any() -> bool {
    PENDING.load(Ordering::SeqCst) != 0
}
