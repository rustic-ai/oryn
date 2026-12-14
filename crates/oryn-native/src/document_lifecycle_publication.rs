//! Native lifecycle receipts retain callback progress across actor retries.
use super::*;
use std::time::Instant;

pub(super) struct PendingDocumentPublication {
    generation: u64,
    stream: u64,
    stage: Cell<u8>,
    receipt: Cell<Option<u64>>,
    retry: Cell<Option<Instant>>,
    active: Cell<bool>,
    parent: Cell<Option<RealmId>>,
    // Parent load-cancellation and stream epochs captured before the frame
    // load receipt was issued. Window.stop and document.open advance them and
    // retire every parser receipt of that parent, including this one.
    parent_epochs: Cell<(Option<u64>, Option<u64>)>,
    // Posted-message sequence sampled when nothing delayed the window load
    // any more, which is when HTML queues the load task. Message tasks with a
    // smaller sequence were queued before it.
    message_barrier: Cell<Option<u64>>,
}
impl PendingDocumentPublication {
    fn new(generation: u64, stream: u64, stage: u8) -> Self {
        Self {
            generation,
            stream,
            stage: Cell::new(stage),
            receipt: Cell::new(None),
            retry: Cell::new(None),
            active: Cell::new(false),
            parent: Cell::new(None),
            parent_epochs: Cell::new((None, None)),
            message_barrier: Cell::new(None),
        }
    }
}
/// Stage of a live load publication (see `resume_document_publication`):
/// 0-1 DOMContentLoaded, 2 waiting for the load barrier, 3-4 window load
/// admitted and dispatching, 5-6 container load, 7 delivered.
fn load_still_delayed(stage: Option<u8>, barrier: impl FnOnce() -> bool) -> bool {
    match stage {
        None | Some(0 | 1) => true,
        Some(2) => barrier(),
        Some(_) => false,
    }
}
impl RustExecutableDocument {
    pub(super) fn settle_frame_navigation_executions(&mut self) {
        let settled = self
            .frame_realms
            .iter()
            .filter_map(|(&realm, owner)| {
                let (_, identity) = owner.execution.as_ref()?;
                let live = self.agent.host.automation_realm_identity(realm) == Some(*identity)
                    && self.agent.host.automation_frame_child_live(
                        owner.parent_realm,
                        owner.frame,
                        realm,
                    )
                    && !self.agent.host.realm_document_load_stopped(realm);
                let outcome = if !live {
                    oryn_js::navigation::NavigationExecutionOutcome::Canceled
                } else if self
                    .document_publications
                    .get(&realm)
                    .is_some_and(|pending| {
                        pending.stage.get() == 7
                            && pending.generation == identity.1
                            && pending.stream == identity.2
                    })
                {
                    oryn_js::navigation::NavigationExecutionOutcome::Committed {
                        document_generation: identity.1,
                    }
                } else {
                    return None;
                };
                Some((realm, outcome))
            })
            .collect::<Vec<_>>();
        for (realm, outcome) in settled {
            if let Some((observer, _)) = self
                .frame_realms
                .get_mut(&realm)
                .and_then(|owner| owner.execution.take())
            {
                if matches!(
                    outcome,
                    oryn_js::navigation::NavigationExecutionOutcome::Committed { .. }
                ) && let Some(capture) = &self.action_frame_navigation
                    && let Some(destination) = self
                        .automation_realms()
                        .into_iter()
                        .find(|entry| entry.realm == realm && entry.live)
                {
                    capture.record_selected_commit(&observer, destination);
                }
                observer.complete(outcome);
            }
        }
    }
    fn document_publication_live(
        &self,
        realm: RealmId,
        pending: &PendingDocumentPublication,
    ) -> bool {
        self.agent.host.realm_execution_live(realm)
            && !self.agent.host.realm_document_load_stopped(realm)
            && self.agent.host.document_stream_epoch(realm) == Some(pending.stream)
            && self
                .agent
                .host
                .realm_descriptor(realm)
                .is_some_and(|current| current.document_generation == pending.generation)
    }
    pub(super) fn document_publications_runnable(&self) -> bool {
        self.document_publications.iter().any(|(&realm, pending)| {
            !pending.active.get()
                && (!self.document_publication_live(realm, pending)
                    || pending.stage.get() != 7
                        && (pending.stage.get() != 2 || !self.document_load_barrier(realm))
                        && (pending.stage.get() != 5 || !self.frame_load_navigation_pending(realm))
                        && pending
                            .retry
                            .get()
                            .is_none_or(|retry| retry <= Instant::now()))
        })
    }
    fn frame_load_navigation_pending(&self, realm: RealmId) -> bool {
        self.frame_realms.get(&realm).is_some_and(|owner| {
            self.pending_frame_navigations
                .contains_key(&(owner.parent_realm, owner.frame))
                || self.frame_resource_pending(owner.parent_realm, owner.frame)
        })
    }
    pub(super) fn document_publication_delay(&self) -> Option<Duration> {
        self.document_publications
            .values()
            .filter(|pending| !pending.active.get() && pending.stage.get() != 7)
            .filter_map(|pending| {
                pending
                    .retry
                    .get()
                    .map(|retry| retry.saturating_duration_since(Instant::now()))
            })
            .min()
    }
    /// HTML "process the iframe attributes" / "navigate an iframe or frame":
    /// a navigation started by the container's attributes replaces the entry
    /// while the content document is not completely loaded. The answer is
    /// sampled when the frame job is first taken, which is before this
    /// checkpoint flushes document loads, and a document's load is dispatched
    /// one or more page tasks after nothing delays it any more. A task that
    /// was queued behind that load (a message relayed from a descendant's
    /// load handler) therefore ran first here and saw an unloaded document.
    /// The document counts as loaded for this rule once its load event is
    /// admitted or nothing delays it; `None` and the DOMContentLoaded stages
    /// are a document that is still being parsed.
    pub(super) fn frame_attribute_navigation_load_stage(&self, realm: RealmId) -> Option<u8> {
        self.document_publications
            .get(&realm)
            .filter(|pending| self.document_publication_live(realm, pending))
            .map(|pending| pending.stage.get())
    }
    pub(super) fn frame_document_load_still_delayed(&self, realm: RealmId) -> bool {
        !self.agent.host.realm_document_completely_loaded(realm)
            && load_still_delayed(self.frame_attribute_navigation_load_stage(realm), || {
                self.document_load_barrier(realm)
            })
    }
    /// Whether the realm's document is still being parsed: its readiness is
    /// "loading" until the parser reaches the end of its input.
    fn document_parser_active(&self, realm: RealmId) -> bool {
        let Some((document, _, _, true)) = self.agent.host.automation_realm_identity(realm) else {
            return false;
        };
        self.agent.host.automation_dom(realm).is_some_and(|dom| {
            let dom = dom.borrow();
            dom.arena()
                .get(document)
                .ok()
                .and_then(|node| node.document_metadata.as_ref())
                .is_some_and(|metadata| {
                    metadata.ready_state == oryn_dom::DocumentReadyState::Loading
                })
        })
    }
    pub(super) fn queue_document_load(&mut self, realm: RealmId) -> Result<(), HostError> {
        if self.agent.host.realm_document_load_stopped(realm) {
            return Ok(());
        }
        self.agent.host.activate_realm(realm)?;
        let generation = self
            .agent
            .host
            .realm_descriptor(realm)
            .ok_or_else(|| HostError::Execution("load document is unavailable".into()))?
            .document_generation;
        let stream = self
            .agent
            .host
            .document_stream_epoch(realm)
            .ok_or_else(|| HostError::Execution("load stream is unavailable".into()))?;
        let retired = self
            .document_publications
            .iter()
            .filter_map(|(&owner, pending)| {
                (pending.stage.get() == 7 && !self.document_publication_live(owner, pending))
                    .then_some(owner)
            })
            .collect::<Vec<_>>();
        for owner in retired {
            self.document_publications.remove(&owner);
        }
        if !self
            .document_publications
            .get(&realm)
            .is_some_and(|pending| pending.generation == generation && pending.stream == stream)
        {
            if !self.document_publications.contains_key(&realm)
                && self.document_publications.len() >= 1024
            {
                return Err(HostError::LimitExceeded {
                    resource: "document lifecycle publications".into(),
                });
            }
            if let Some(previous) = self.document_publications.get(&realm).cloned() {
                self.remove_document_publication(realm, &previous);
            }
            self.document_publications.insert(
                realm,
                Rc::new(PendingDocumentPublication::new(generation, stream, 0)),
            );
        }
        if self
            .document_publications
            .get(&realm)
            .is_some_and(|pending| pending.stage.get() == 7)
        {
            if realm != self.top_realm {
                crate::native_timing::count("frame.load.queue_already_delivered", 1);
            }
            return Ok(());
        }
        // Native ownership precedes DOMContentLoaded and all author checkpoints.
        self.pending_document_loads
            .insert(realm, (generation, stream));
        if realm == self.top_realm {
            self.document_load_stopped = false;
        }
        self.agent.host.acknowledge_closed_document_stream(realm);
        self.flush_document_loads()
    }
    fn document_load_barrier(&self, realm: RealmId) -> bool {
        self.document_load_barrier_with_author_input(realm, true)
    }
    // Construction may return an incomplete document whose only remaining
    // dependency is authored document.write/close. Publication never uses this
    // exemption: its strict load barrier remains active until close/stop/remove.
    fn document_waits_only_for_author_input(&self, realm: RealmId) -> bool {
        if self
            .document_publications
            .get(&realm)
            .is_some_and(|pending| {
                self.document_publication_live(realm, pending)
                    && (pending.active.get()
                        || pending.receipt.get().is_some()
                        || !matches!(pending.stage.get(), 2 | 7))
            })
        {
            return false;
        }
        self.document_load_barrier_with_author_input(realm, true)
            && !self.document_load_barrier_with_author_input(realm, false)
    }
    pub(super) fn construction_document_publication_pending(&self, realm: RealmId) -> bool {
        let Some(pending) = self.document_publications.get(&realm) else {
            return self.pending_document_loads.contains_key(&realm);
        };
        if pending.stage.get() == 7 || !self.document_publication_live(realm, pending) {
            return false;
        }
        pending.stage.get() != 2 || !self.document_waits_only_for_author_input(realm)
    }
    fn document_load_barrier_with_author_input(
        &self,
        realm: RealmId,
        include_author_input: bool,
    ) -> bool {
        if self.frame_resources_pending(Some(realm)) {
            return true;
        }
        // A replacement child stream can still be loading before
        // document.close queues its lifecycle task. Include native
        // readiness, not just entries already in the completion map.
        let pending_child = self.frame_realms.keys().any(|child| {
            if self.agent.host.realm_document_load_stopped(*child) {
                return false;
            }
            let Some((document, _, _, true)) = self.agent.host.automation_realm_identity(*child)
            else {
                return false;
            };
            let loading = self.pending_document_loads.contains_key(child)
                || self.agent.host.automation_dom(*child).is_some_and(|dom| {
                    let dom = dom.borrow();
                    dom.arena()
                        .get(document)
                        .ok()
                        .and_then(|node| node.document_metadata.as_ref())
                        .is_some_and(|metadata| {
                            metadata.ready_state != oryn_dom::DocumentReadyState::Complete
                        })
                });
            if !loading {
                return false;
            }
            // HTML: an iframe delays its node document's load only until the
            // content document is ready for post-load tasks. document.open()
            // does not reset that. A child that released its own load barrier
            // once and now only has an unclosed author stream (no queued load
            // task) no longer holds its ancestors; a closed replacement stream
            // with a queued load keeps the barrier as before.
            //
            // HTML also delays the container's load while anything delays the
            // load of the content document. A replacement stream that is
            // closed, or still has input, events or scripts to run (a
            // parser-blocking external script written before close()), has no
            // queued load task yet but is not waiting for the author: it keeps
            // the barrier until its own load is queued.
            if !self.pending_document_loads.contains_key(child)
                && self
                    .frame_realms
                    .get(child)
                    .is_some_and(|owner| owner.post_load_ready)
                && !self.frame_script_preparations.iter().any(|owner| {
                    owner.load.realm == *child && owner.construction_pending(&self.agent.host)
                })
            {
                return false;
            }
            let mut ancestor = *child;
            let mut visited = std::collections::BTreeSet::new();
            while visited.insert(ancestor) {
                let Some(owner) = self.frame_realms.get(&ancestor) else {
                    return false;
                };
                if !self
                    .agent
                    .host
                    .automation_frame_live(owner.parent_realm, owner.frame)
                {
                    return false;
                }
                if owner.parent_realm == realm {
                    return include_author_input
                        || !self.document_waits_only_for_author_input(*child);
                }
                ancestor = owner.parent_realm;
            }
            false
        });
        if pending_child
            || self.dynamic_stylesheets_pending(Some(realm))
            || (if include_author_input {
                self.frame_scripts_pending(Some(realm))
            } else {
                self.ready_frame_jobs
                    .iter()
                    .any(|(parent, _, _)| *parent == realm)
                    || self
                        .frame_departures
                        .keys()
                        .any(|(parent, _)| *parent == realm)
                    || self.frame_script_preparations.iter().any(|owner| {
                        owner.load.realm == realm && owner.construction_pending(&self.agent.host)
                    })
            })
            || self.has_parser_async_modules(Some(realm))
            || self
                .dynamic_scripts
                .pending
                .values()
                .any(|(owner, prepared)| {
                    *owner == realm && self.agent.host.dynamic_script_is_current(*owner, prepared)
                })
            || self.agent.host.realm_has_pending_dynamic_scripts(realm)
            || self.agent.host.realm_has_pending_images(realm)
            || self.agent.host.realm_has_pending_frame_navigation(realm)
            || self.agent.host.realm_has_pending_stylesheet_events(realm)
            // An initial frame document opened before its src/srcdoc load
            // committed (that open stopped the load) waits only for author
            // input, like a registered child with an unclosed stream.
            || (include_author_input && self.agent.host.initial_frame_document_stream_open(realm))
        {
            return true;
        }
        false
    }
    /// Diagnostic only: which input of `document_load_barrier` holds a frame
    /// document's load. The checks are the barrier's own, in its order,
    /// except that a pending child document is reported last.
    fn frame_load_barrier_reason(&self, realm: RealmId) -> &'static str {
        if self.frame_resources_pending(Some(realm)) {
            "frame.load_barrier.frame_resources"
        } else if self.dynamic_stylesheets_pending(Some(realm)) {
            "frame.load_barrier.dynamic_stylesheets"
        } else if self.frame_scripts_pending(Some(realm)) {
            "frame.load_barrier.frame_scripts"
        } else if self.has_parser_async_modules(Some(realm)) {
            "frame.load_barrier.parser_async_modules"
        } else if self
            .dynamic_scripts
            .pending
            .values()
            .any(|(owner, prepared)| {
                *owner == realm && self.agent.host.dynamic_script_is_current(*owner, prepared)
            })
        {
            "frame.load_barrier.prepared_dynamic_scripts"
        } else if self.agent.host.realm_has_pending_dynamic_scripts(realm) {
            "frame.load_barrier.pending_dynamic_scripts"
        } else if self.agent.host.realm_has_pending_images(realm) {
            "frame.load_barrier.images"
        } else if self.agent.host.realm_has_pending_frame_navigation(realm) {
            "frame.load_barrier.frame_navigation"
        } else if self.agent.host.realm_has_pending_stylesheet_events(realm) {
            "frame.load_barrier.stylesheet_events"
        } else {
            "frame.load_barrier.child_document"
        }
    }
    pub(super) fn flush_document_loads(&mut self) -> Result<(), HostError> {
        self.poll_dynamic_stylesheets()?;
        // Preserve callers which already own a post-DOMContentLoaded barrier.
        for (&realm, &(generation, stream)) in &self.pending_document_loads {
            if !self
                .document_publications
                .get(&realm)
                .is_some_and(|pending| {
                    pending.generation == generation
                        && pending.stream == stream
                        && pending.stage.get() != 7
                })
            {
                self.document_publications.insert(
                    realm,
                    Rc::new(PendingDocumentPublication::new(generation, stream, 2)),
                );
            }
        }
        let previous = self.agent.host.active_realm();
        let result = (|| {
            loop {
                let snapshot = self
                    .document_publications
                    .iter()
                    .map(|(&realm, pending)| (realm, pending.clone()))
                    .collect::<Vec<_>>();
                let mut progressed = false;
                for (realm, pending) in snapshot {
                    if pending.active.get() {
                        continue;
                    }
                    if !self.document_publication_live(realm, &pending) {
                        if realm != self.top_realm && pending.stage.get() < 4 {
                            crate::native_timing::count("frame.load.dropped_before_window_load", 1);
                        }
                        self.note_frame_load_stream_replacement(realm, &pending);
                        self.remove_document_publication(realm, &pending);
                        progressed = true;
                        continue;
                    }
                    if pending.stage.get() == 7 {
                        continue;
                    }
                    if pending
                        .retry
                        .get()
                        .is_some_and(|retry| retry > Instant::now())
                    {
                        continue;
                    }
                    if pending.stage.get() == 2 && self.document_load_barrier(realm) {
                        if realm != self.top_realm && crate::native_timing::enabled() {
                            crate::native_timing::count(self.frame_load_barrier_reason(realm), 1);
                        }
                        continue;
                    }
                    pending.active.set(true);
                    let delivered = self.resume_document_publication(realm, &pending);
                    pending.active.set(false);
                    match delivered {
                        Ok(true) => {
                            self.remove_document_publication(realm, &pending);
                            progressed = true;
                        }
                        Ok(false) => {}
                        Err(error) => {
                            pending
                                .retry
                                .set(Some(Instant::now() + Duration::from_millis(25)));
                            return Err(error);
                        }
                    }
                }
                if !progressed {
                    break;
                }
            }
            Ok(())
        })();
        let restored = self.agent.host.activate_realm(previous);
        result.and(restored)
    }
    fn remove_document_publication(
        &mut self,
        realm: RealmId,
        pending: &Rc<PendingDocumentPublication>,
    ) {
        if let Some(receipt) = pending.receipt.take() {
            if let Some(parent) = pending.parent.get() {
                self.agent.host.retire_native_event_receipt(parent, receipt);
            } else {
                self.agent
                    .host
                    .cancel_native_history_receipt(realm, receipt);
            }
        }
        if self
            .document_publications
            .get(&realm)
            .is_some_and(|current| Rc::ptr_eq(current, pending))
        {
            if self.document_publication_live(realm, pending) {
                pending.stage.set(7);
                pending.retry.set(None);
            } else {
                self.document_publications.remove(&realm);
            }
            if self.pending_document_loads.get(&realm)
                == Some(&(pending.generation, pending.stream))
            {
                self.pending_document_loads.remove(&realm);
            }
        }
    }
    /// HTML document.open(): "if document's iframe load in progress flag is
    /// set, set document's mute iframe load flag". Stage 6 is the dispatch of
    /// the container element's load event for this document. When the same
    /// document's stream was replaced while that dispatch was in progress, the
    /// container gets no load event for the replacement stream; otherwise a
    /// container load listener that rewrites the frame with
    /// document.write()/close() is called again for every rewrite.
    fn note_frame_load_stream_replacement(
        &mut self,
        realm: RealmId,
        pending: &PendingDocumentPublication,
    ) {
        if pending.stage.get() != 6
            || !self.agent.host.realm_execution_live(realm)
            || self
                .agent
                .host
                .realm_descriptor(realm)
                .is_none_or(|current| current.document_generation != pending.generation)
            || self
                .agent
                .host
                .document_stream_epoch(realm)
                .is_none_or(|stream| stream == pending.stream)
        {
            return;
        }
        if let Some(owner) = self.frame_realms.get_mut(&realm) {
            owner.load_muted = true;
        }
    }
    fn resume_document_publication(
        &mut self,
        realm: RealmId,
        pending: &PendingDocumentPublication,
    ) -> Result<bool, HostError> {
        loop {
            if !self.document_publication_live(realm, pending) {
                self.note_frame_load_stream_replacement(realm, pending);
                return Ok(true);
            }
            self.agent.host.activate_realm(realm)?;
            match pending.stage.get() {
                0 | 3 => {
                    let content_loaded = pending.stage.get() == 0;
                    let receipt = self
                        .agent
                        .host
                        .start_native_document_lifecycle_publication(content_loaded)?;
                    pending.receipt.set(Some(receipt));
                    pending.stage.set(if content_loaded { 1 } else { 4 });
                    #[cfg(test)]
                    lifecycle_failure(if content_loaded {
                        LifecycleFailure::Dom
                    } else {
                        LifecycleFailure::Load
                    })?;
                }
                1 | 4 => {
                    if !self
                        .agent
                        .host
                        .resume_native_history_publication(pending.receipt.get().unwrap())?
                    {
                        pending
                            .retry
                            .set(Some(Instant::now() + Duration::from_millis(25)));
                        return Ok(false);
                    }
                    pending.receipt.set(None);
                    pending.retry.set(None);
                    pending
                        .stage
                        .set(if pending.stage.get() == 1 { 2 } else { 5 });
                }
                2 => {
                    if self.document_load_barrier(realm) {
                        return Ok(false);
                    }
                    // HTML queues the load event as a task once nothing
                    // delays it, behind the posted-message tasks that are
                    // already queued. The load is dispatched from this
                    // publication and messages from the page's task turn, so
                    // a message posted by the document's last script reached
                    // its target after the load event whenever both became
                    // ready in one checkpoint. Run the messages of this page
                    // that were queued before the load, oldest first. One
                    // queued from here on (a reply) stays behind the load.
                    // Each handler can retire this document or delay its
                    // load again: the loop rechecks both.
                    //
                    // A target whose parser has not reached the end is left
                    // out. Its parser hands over one script per page task, so
                    // a script that follows this frame's element in input
                    // that was already available has not run yet, although
                    // HTML runs it in the parser task that precedes every
                    // task this document queues. A message run here would
                    // reach the target before the handler such a script
                    // installs and be lost. It stays queued for the page's
                    // task turn, as every message did before this step.
                    let barrier = pending.message_barrier.get().unwrap_or_else(|| {
                        let barrier = oryn_js::v8_bindings::window_messages::next_sequence();
                        pending.message_barrier.set(Some(barrier));
                        barrier
                    });
                    let mut page_realms = self.agent.host.active_root_realm_ids();
                    page_realms.retain(|target| !self.document_parser_active(*target));
                    if self
                        .agent
                        .host
                        .deliver_window_message_queued_before(barrier, &page_realms)?
                    {
                        continue;
                    }
                    // Nothing delays this document's load any more: it is
                    // "ready for post-load tasks" from here on, also across
                    // later document.open() streams of the same document.
                    if let Some(owner) = self.frame_realms.get_mut(&realm) {
                        owner.post_load_ready = true;
                    }
                    if realm != self.top_realm {
                        crate::native_timing::count("frame.load.window_load_admitted", 1);
                    }
                    pending.stage.set(3);
                }
                5 => {
                    let Some(owner) = self.frame_realms.get(&realm).cloned() else {
                        return Ok(true);
                    };
                    // HTML iframe load event steps: a document whose mute
                    // iframe load flag is set fires no load at its container.
                    if owner.load_muted {
                        return Ok(true);
                    }
                    // A parent load callback can submit into a newly created
                    // frame while this publication is being drained. Let the
                    // accepted navigation reach the frame owner and settle its
                    // resource before the old document can fire the element's
                    // load listener. Keep the receipt pending: a same-document
                    // or rejected navigation
                    // must not permanently discard the original load event.
                    if self.agent.host.has_location_navigation()
                        || self.frame_load_navigation_pending(realm)
                    {
                        return Ok(false);
                    }
                    self.agent.host.activate_realm(owner.parent_realm)?;
                    // Capture before admission: starting the publication can
                    // already run the frame's load listener.
                    pending.parent_epochs.set((
                        self.agent
                            .host
                            .document_load_cancellation_epoch(owner.parent_realm),
                        self.agent.host.document_stream_epoch(owner.parent_realm),
                    ));
                    let Some(receipt) = self.agent.host.start_native_frame_load_publication(
                        owner.frame,
                        realm,
                        pending.generation,
                    )?
                    else {
                        return Ok(true);
                    };
                    pending.parent.set(Some(owner.parent_realm));
                    pending.receipt.set(Some(receipt));
                    pending.stage.set(6);
                    #[cfg(test)]
                    lifecycle_failure(LifecycleFailure::Frame)?;
                }
                6 => {
                    let parent = pending.parent.get().unwrap();
                    if !self.agent.host.realm_execution_live(parent) {
                        return Ok(true);
                    }
                    // The parent retired its parser receipts (Window.stop or
                    // document.open, possibly from this frame's own load
                    // listener). The receipt no longer exists there; resuming
                    // it would report InvalidStateError as a realm failure.
                    if pending.parent_epochs.get()
                        != (
                            self.agent.host.document_load_cancellation_epoch(parent),
                            self.agent.host.document_stream_epoch(parent),
                        )
                    {
                        return Ok(true);
                    }
                    self.agent.host.activate_realm(parent)?;
                    if !self
                        .agent
                        .host
                        .resume_native_history_publication(pending.receipt.get().unwrap())?
                    {
                        pending
                            .retry
                            .set(Some(Instant::now() + Duration::from_millis(25)));
                        return Ok(false);
                    }
                    pending.receipt.set(None);
                    // The container's load listeners have all run. One of
                    // them may have replaced this document's stream.
                    self.note_frame_load_stream_replacement(realm, pending);
                    return Ok(true);
                }
                _ => unreachable!(),
            }
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq)]
enum LifecycleFailure {
    Dom,
    Load,
    Frame,
}
#[cfg(test)]
thread_local! {static LIFECYCLE_FAILURE:Cell<Option<LifecycleFailure>>=const{Cell::new(None)};}
#[cfg(test)]
fn lifecycle_failure(point: LifecycleFailure) -> Result<(), HostError> {
    if LIFECYCLE_FAILURE.with(|failure| {
        if failure.get() == Some(point) {
            failure.set(None);
            true
        } else {
            false
        }
    }) {
        Err(HostError::Execution(
            "injected lifecycle receipt failure".into(),
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn attribute_navigation_replaces_only_while_the_load_is_delayed() {
        // No load publication yet, or DOMContentLoaded still being delivered.
        for stage in [None, Some(0), Some(1)] {
            assert!(load_still_delayed(stage, || false), "{stage:?}");
        }
        // Waiting at the load barrier: delayed exactly while it holds.
        assert!(load_still_delayed(Some(2), || true));
        assert!(!load_still_delayed(Some(2), || false));
        // Load admitted, dispatching, container load, delivered: the barrier
        // is not consulted again.
        for stage in 3..=7 {
            assert!(
                !load_still_delayed(Some(stage), || panic!("barrier consulted")),
                "{stage}"
            );
        }
    }
    fn reset(page: &mut RustExecutableDocument, realm: RealmId) {
        page.pending_document_loads.remove(&realm);
        page.document_publications.remove(&realm);
        page.agent.host.activate_realm(realm).unwrap();
        page.agent
            .host
            .set_document_readiness(oryn_dom::DocumentReadyState::Loading)
            .unwrap();
    }
    fn prepare_images(page: &mut RustExecutableDocument, realm: RealmId) {
        let previous = page.agent.host.active_realm();
        page.agent.host.activate_realm(realm).unwrap();
        page.agent.host.prepare_document_images().unwrap();
        page.agent.host.activate_realm(previous).unwrap();
    }
    fn resume(page: &mut RustExecutableDocument) {
        for pending in page.document_publications.values() {
            pending.retry.set(None);
        }
        page.flush_document_loads().unwrap();
    }
    fn publication_state(page: &RustExecutableDocument, realm: RealmId) -> String {
        page.document_publications
            .get(&realm)
            .map(|pending| {
                format!(
                    "stage={}, receipt={:?}, retry={:?}, live={}, load_barrier={}",
                    pending.stage.get(),
                    pending.receipt.get(),
                    pending.retry.get(),
                    page.document_publication_live(realm, pending),
                    page.document_load_barrier(realm)
                )
            })
            .unwrap_or_else(|| "no retained publication".into())
    }
    #[test]
    fn native_dom_receipt_retry_preserves_order_and_does_not_duplicate() {
        let mut page = RustExecutableDocument::load("<body></body>").unwrap();
        let realm = page.top_realm;
        reset(&mut page, realm);
        page.agent.host.execute("globalThis.calls=[];document.addEventListener('DOMContentLoaded',()=>calls.push('dom'));addEventListener('load',e=>calls.push(e.target===document&&e.currentTarget===window?'load':'bad-target'))").unwrap();
        LIFECYCLE_FAILURE.with(|failure| failure.set(Some(LifecycleFailure::Dom)));
        assert!(page.queue_document_load(realm).is_err());
        assert_eq!(
            page.agent.host.evaluate_string("calls.join(',')").unwrap(),
            "dom"
        );
        assert!(page.pending_document_loads.contains_key(&realm));
        assert!(!page.document_publications_runnable());
        assert!(page.document_publication_delay().is_some());
        // Raw host execution does not run the image-selection phase after the
        // DOM listener registration mutation, unlike the parser/actor driver.
        assert!(page.agent.host.realm_has_pending_images(realm));
        prepare_images(&mut page, realm);
        assert!(!page.agent.host.realm_has_pending_images(realm));
        resume(&mut page);
        assert_eq!(
            page.agent.host.evaluate_string("calls.join(',')").unwrap(),
            "dom,load",
            "{}",
            publication_state(&page, realm)
        );
        assert!(!page.pending_document_loads.contains_key(&realm));
        page.queue_document_load(realm).unwrap();
        assert_eq!(
            page.agent.host.evaluate_string("calls.join(',')").unwrap(),
            "dom,load"
        );
    }
    #[test]
    fn native_load_receipt_retry_does_not_repeat_load() {
        let mut page = RustExecutableDocument::load("<body></body>").unwrap();
        let realm = page.top_realm;
        reset(&mut page, realm);
        page.agent
            .host
            .execute("globalThis.loads=0;addEventListener('load',()=>loads++)")
            .unwrap();
        LIFECYCLE_FAILURE.with(|failure| failure.set(Some(LifecycleFailure::Load)));
        assert!(page.queue_document_load(realm).is_err());
        assert_eq!(
            page.agent.host.evaluate_string("String(loads)").unwrap(),
            "1"
        );
        resume(&mut page);
        assert_eq!(
            page.agent.host.evaluate_string("String(loads)").unwrap(),
            "1"
        );
        assert!(page.pending_document_loads.is_empty());
    }
    #[test]
    fn parent_frame_receipt_retry_preserves_single_callback() {
        let mut page =
            RustExecutableDocument::load("<iframe id=f srcdoc='<p>child</p>'></iframe>").unwrap();
        let realm = *page.frame_realms.keys().next().unwrap();
        reset(&mut page, realm);
        page.agent.host.activate_realm(page.top_realm).unwrap();
        page.agent.host.execute("globalThis.frameLoads=0;document.getElementById('f').addEventListener('load',()=>frameLoads++)").unwrap();
        // The parent iframe listener mutates the arena shared with this child.
        assert!(page.agent.host.realm_has_pending_images(realm));
        prepare_images(&mut page, realm);
        assert!(!page.agent.host.realm_has_pending_images(realm));
        LIFECYCLE_FAILURE.with(|failure| failure.set(Some(LifecycleFailure::Frame)));
        assert!(
            page.queue_document_load(realm).is_err(),
            "{}",
            publication_state(&page, realm)
        );
        page.agent.host.activate_realm(page.top_realm).unwrap();
        assert_eq!(
            page.agent
                .host
                .evaluate_string("String(frameLoads)")
                .unwrap(),
            "1"
        );
        resume(&mut page);
        page.agent.host.activate_realm(page.top_realm).unwrap();
        assert_eq!(
            page.agent
                .host
                .evaluate_string("String(frameLoads)")
                .unwrap(),
            "1"
        );
        assert!(!page.pending_document_loads.contains_key(&realm));
    }
    #[test]
    fn queued_frame_navigation_defers_load_without_losing_the_receipt() {
        let mut page = RustExecutableDocument::load_with_environment(
            "<iframe id=f srcdoc='<p>child</p>'></iframe>",
            &BTreeMap::new(),
            None,
            Some(Url::parse("https://frame.test/start").unwrap()),
        )
        .unwrap();
        let realm = *page.frame_realms.keys().next().unwrap();
        reset(&mut page, realm);
        page.agent.host.activate_realm(page.top_realm).unwrap();
        page.agent
            .host
            .execute("globalThis.frameLoads=0;f.onload=()=>frameLoads++")
            .unwrap();
        prepare_images(&mut page, realm);
        page.agent.host.activate_realm(realm).unwrap();
        page.agent
            .host
            .execute("location.href='https://frame.test/next'")
            .unwrap();
        assert!(page.agent.host.has_location_navigation());
        page.queue_document_load(realm).unwrap();
        assert_eq!(page.document_publications[&realm].stage.get(), 5);
        page.agent.host.activate_realm(page.top_realm).unwrap();
        assert_eq!(
            page.agent
                .host
                .evaluate_string("String(frameLoads)")
                .unwrap(),
            "0"
        );
        // Simulate the owner consuming a navigation without replacing this
        // document. The deferred original load must still be delivered once.
        page.agent.host.activate_realm(realm).unwrap();
        assert!(page.agent.host.take_location_navigation().is_some());
        resume(&mut page);
        resume(&mut page);
        page.agent.host.activate_realm(page.top_realm).unwrap();
        assert_eq!(
            page.agent
                .host
                .evaluate_string("String(frameLoads)")
                .unwrap(),
            "1"
        );
        assert!(!page.pending_document_loads.contains_key(&realm));
    }

    #[test]
    fn dom_navigation_finish_does_not_block_native_load_receipt() {
        let mut page = RustExecutableDocument::load_with_environment(
            "<body></body>",
            &BTreeMap::new(),
            None,
            Some(Url::parse("https://history.test/start").unwrap()),
        )
        .unwrap();
        let realm = page.top_realm;
        reset(&mut page, realm);
        page.agent.host.execute("globalThis.calls=[];document.addEventListener('DOMContentLoaded',()=>{calls.push('dom');navigation.navigate('#during-dom').finished.catch(()=>{})},{once:true});addEventListener('load',()=>calls.push('load'),{once:true})").unwrap();
        page.queue_document_load(realm).unwrap();
        assert_eq!(
            page.agent.host.evaluate_string("calls.join(',')").unwrap(),
            "dom"
        );
        assert_eq!(page.document_publications[&realm].stage.get(), 2);
        assert!(page.agent.host.realm_has_pending_images(realm));
        // The once DOM listener removes itself during publication. Settle that
        // mutation's image selection without waiting on navigation.finished.
        prepare_images(&mut page, realm);
        assert!(!page.agent.host.realm_has_pending_images(realm));
        resume(&mut page);
        assert_eq!(
            page.agent.host.evaluate_string("calls.join(',')").unwrap(),
            "dom,load",
            "{}",
            publication_state(&page, realm)
        );
        assert!(!page.pending_document_loads.contains_key(&realm));
        page.checkpoint().unwrap();
        page.queue_document_load(realm).unwrap();
        assert_eq!(
            page.agent.host.evaluate_string("calls.join(',')").unwrap(),
            "dom,load"
        );
    }
    #[test]
    fn window_load_follows_posted_messages_queued_before_it() {
        let mut page =
            RustExecutableDocument::load("<iframe srcdoc='<p>child</p>'></iframe>").unwrap();
        let parent = page.top_realm;
        let child = *page.frame_realms.keys().next().unwrap();
        page.agent.host.activate_realm(parent).unwrap();
        page.agent
            .host
            .execute(
                "globalThis.order=[];addEventListener('message',event=>{order.push('message:'+event.data);if(event.data==='first')frames[0].postMessage('reply','*')})",
            )
            .unwrap();
        reset(&mut page, child);
        // The message is posted while the document is still loading (from a
        // DOMContentLoaded listener, as a last parser script would post it).
        page.agent
            .host
            .execute(
                "addEventListener('DOMContentLoaded',()=>parent.postMessage('first','*'));addEventListener('load',()=>parent.order.push('load'));addEventListener('message',event=>parent.order.push('child:'+event.data))",
            )
            .unwrap();
        page.queue_document_load(child).unwrap();
        // Raw host execution leaves the image-selection phase to the driver.
        prepare_images(&mut page, child);
        resume(&mut page);
        page.agent.host.activate_realm(parent).unwrap();
        // The parent hears the message before the frame's load event. Its
        // reply was queued after the load and is not delivered ahead of it.
        assert_eq!(
            page.agent.host.evaluate_string("order.join(',')").unwrap(),
            "message:first,load",
            "{}",
            publication_state(&page, child)
        );
    }
    #[test]
    fn window_load_leaves_posted_messages_queued_for_a_parsing_target() {
        let mut page =
            RustExecutableDocument::load("<iframe srcdoc='<p>child</p>'></iframe>").unwrap();
        let parent = page.top_realm;
        let child = *page.frame_realms.keys().next().unwrap();
        // The parent is still being parsed: the script that installs its
        // message handler follows the frame element and has not run yet.
        page.agent.host.activate_realm(parent).unwrap();
        page.agent
            .host
            .set_document_readiness(oryn_dom::DocumentReadyState::Loading)
            .unwrap();
        page.agent.host.execute("globalThis.order=[]").unwrap();
        reset(&mut page, child);
        page.agent
            .host
            .execute(
                "addEventListener('DOMContentLoaded',()=>parent.postMessage('loaded','*'));addEventListener('load',()=>parent.order.push('load'));addEventListener('message',event=>parent.postMessage('reply:'+event.data,'*'))",
            )
            .unwrap();
        page.queue_document_load(child).unwrap();
        prepare_images(&mut page, child);
        resume(&mut page);
        page.agent.host.activate_realm(parent).unwrap();
        // The frame's load is not held, and its message was not run in a
        // document that could not have installed a handler yet.
        assert_eq!(
            page.agent.host.evaluate_string("order.join(',')").unwrap(),
            "load",
            "{}",
            publication_state(&page, child)
        );
        assert_eq!(
            page.agent
                .host
                .oldest_deliverable_window_message()
                .map(|(_, realm)| realm),
            Some(parent)
        );
        // The parser reaches the later script; the page's task turn then
        // runs the message, the parent's answer and the frame's reply.
        page.agent
            .host
            .execute(
                "addEventListener('message',event=>{order.push('message:'+event.data);if(event.data==='loaded')frames[0].postMessage('ping','*')})",
            )
            .unwrap();
        page.agent
            .host
            .set_document_readiness(oryn_dom::DocumentReadyState::Interactive)
            .unwrap();
        for _ in 0..4 {
            page.agent.host.drain_scheduled_timers(false).unwrap();
        }
        page.agent.host.activate_realm(parent).unwrap();
        assert_eq!(
            page.agent.host.evaluate_string("order.join(',')").unwrap(),
            "load,message:loaded,message:reply:ping"
        );
    }
    #[test]
    fn construction_retains_child_load_receipt_when_handler_opens_descendant() {
        let mut page =
            RustExecutableDocument::load("<iframe id=f srcdoc='<iframe id=g></iframe>'></iframe>")
                .unwrap();
        let frame = page.agent.dom.borrow().find_by_id("f").unwrap();
        let child = *page
            .frame_realms
            .iter()
            .find(|(_, owner)| owner.frame == frame)
            .unwrap()
            .0;
        page.agent.host.activate_realm(child).unwrap();
        reset(&mut page, child);
        page.agent.host.execute("addEventListener('load',()=>{const document=globalThis.document.getElementById('g').contentDocument;document.open();document.write('<body>waiting')},{once:true})").unwrap();
        LIFECYCLE_FAILURE.with(|failure| failure.set(Some(LifecycleFailure::Load)));
        assert!(page.queue_document_load(child).is_err());
        let pending = page.document_publications[&child].clone();
        assert_eq!(pending.stage.get(), 4);
        assert!(pending.receipt.get().is_some());
        assert!(!page.document_waits_only_for_author_input(child));
        assert!(
            page.construction_document_publication_pending(child),
            "load callback custody is not an author-input-only wait"
        );
        assert!(pending.retry.get().is_some());
    }

    #[test]
    fn document_open_retires_old_native_lifecycle_receipt() {
        let mut page = RustExecutableDocument::load("<body></body>").unwrap();
        let realm = page.top_realm;
        reset(&mut page, realm);
        page.agent
            .host
            .execute("globalThis.loads=0;addEventListener('load',()=>loads++)")
            .unwrap();
        LIFECYCLE_FAILURE.with(|failure| failure.set(Some(LifecycleFailure::Dom)));
        assert!(page.queue_document_load(realm).is_err());
        page.agent.host.execute("document.open()").unwrap();
        resume(&mut page);
        assert_eq!(
            page.agent.host.evaluate_string("String(loads)").unwrap(),
            "0"
        );
        assert!(!page.pending_document_loads.contains_key(&realm));
    }
    #[test]
    fn frame_execution_receipt_waits_for_parent_load_publication_retry() {
        let mut page =
            RustExecutableDocument::load("<iframe srcdoc='<p>child</p>'></iframe>").unwrap();
        let realm = *page.frame_realms.keys().next().unwrap();
        reset(&mut page, realm);
        let results = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = results.clone();
        let observer = oryn_js::navigation::NavigationExecutionObserver::new(move |value| {
            sink.lock().unwrap().push(value)
        });
        observer.loader_owned();
        let identity = page.agent.host.automation_realm_identity(realm).unwrap();
        page.frame_realms.get_mut(&realm).unwrap().execution = Some((observer, identity));
        LIFECYCLE_FAILURE.with(|failure| failure.set(Some(LifecycleFailure::Frame)));
        assert!(page.queue_document_load(realm).is_err());
        page.settle_frame_navigation_executions();
        assert!(results.lock().unwrap().is_empty());
        resume(&mut page);
        page.settle_frame_navigation_executions();
        page.settle_frame_navigation_executions();
        assert_eq!(
            *results.lock().unwrap(),
            vec![oryn_js::navigation::NavigationExecutionOutcome::Committed {
                document_generation: identity.1
            }]
        );
    }
    #[test]
    fn replacement_stream_cancels_exact_frame_execution_receipt() {
        let mut page =
            RustExecutableDocument::load("<iframe srcdoc='<p>child</p>'></iframe>").unwrap();
        let realm = *page.frame_realms.keys().next().unwrap();
        let results = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = results.clone();
        let observer = oryn_js::navigation::NavigationExecutionObserver::new(move |value| {
            sink.lock().unwrap().push(value)
        });
        observer.loader_owned();
        let identity = page.agent.host.automation_realm_identity(realm).unwrap();
        page.frame_realms.get_mut(&realm).unwrap().execution = Some((observer, identity));
        page.agent.host.activate_realm(realm).unwrap();
        page.agent.host.execute("document.open()").unwrap();
        page.settle_frame_navigation_executions();
        assert_eq!(
            *results.lock().unwrap(),
            vec![oryn_js::navigation::NavigationExecutionOutcome::Canceled]
        );
    }
}
