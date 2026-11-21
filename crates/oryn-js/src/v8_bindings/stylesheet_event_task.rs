//! Retained networking tasks for native stylesheet load/error publication.
//! The queue owns the target and callback suffix until completion or cancellation.
//!
//! HTML queues the load/error task of a style element when the critical
//! subresources of its sheet are done, and no later "update a style block"
//! takes a queued task back. So a completion is refused only while it is
//! being queued (`Task::admit`: its sheet was replaced before it completed);
//! a queued task stays deliverable when the block changes afterwards.
use super::native_platform::publication;
use super::*;

type Identity = (NodeId, u64, u64, u64);
fn identity(state: &V8BindingState) -> Identity {
    (
        state.document_root(),
        state.document_generation(),
        state.document_stream_epoch(),
        state.document_authority_epoch(),
    )
}
pub(super) struct Task {
    target: oryn_dom::TrackedNodeLease,
    render_blocker: Option<oryn_dom::RenderBlocker>,
    revision: u64,
    success: bool,
    retry: Option<std::time::Instant>,
    dom: SharedDom,
    identity: Identity,
    owner: RcWeak<V8BindingState>,
    notification: Option<publication::Notification>,
    /// Queued by `style_block_updated` for a block that script replaced.
    replaced: bool,
}
/// The last "update a style block" that script ran on a connected style
/// element: whether its sheet was complete as soon as it was created (no
/// `@import`), and whether a load/error task was queued for it.
struct Update {
    revision: u64,
    identity: Identity,
    import_free: bool,
    queued: bool,
}
#[derive(Default)]
pub(super) struct Updates(BTreeMap<NodeId, Update>);
/// Longest source scanned for `@import` on a script update; a longer block
/// is treated as having one, which only keeps the earlier behaviour.
const IMPORT_SCAN_LIMIT: usize = 64 * 1024;
/// True only when the block's child text cannot contain an `@import` rule:
/// no `@import` (in any ASCII case) and no backslash that could spell one.
fn block_import_free(dom: &DomRuntime, node: NodeId) -> Result<bool, V8BindingError> {
    let mut stack = vec![node];
    let mut source = String::new();
    while let Some(node) = stack.pop() {
        let record = dom.arena().get(node)?;
        match &record.kind {
            NodeKind::Text { data } | NodeKind::CDataSection { data } => {
                if source.len().saturating_add(data.len()) > IMPORT_SCAN_LIMIT {
                    return Ok(false);
                }
                source.push_str(data);
            }
            NodeKind::Comment { .. } | NodeKind::ProcessingInstruction { .. } => {}
            _ => stack.extend(record.children.iter().rev().copied()),
        }
    }
    let bytes = source.as_bytes();
    Ok(!bytes.contains(&b'\\')
        && !bytes
            .windows(7)
            .any(|window| window.eq_ignore_ascii_case(b"@import")))
}
/// Script ran "update a style block" for a connected stylesheet owner at a
/// new source revision. The native scheduler reads the owner only after the
/// script returns, so a block replaced within the same script is never
/// scheduled. When that replaced block had no `@import`, its sheet was
/// complete at once and its load task is owed: queue it here, provided the
/// inline style policy is known to have admitted that source (a refused one
/// already has its error task). A replaced block with an `@import` gets no
/// event, like any sheet replaced while its imports are in flight.
///
/// At most one such task waits per element, and only while the queue is
/// under half full: a script that rewrites a block in a loop gets one owed
/// load for that turn, and native completions keep their queue room.
pub(super) fn style_block_updated(
    state: &Rc<V8BindingState>,
    node: NodeId,
    revision: u64,
) -> Result<(), V8BindingError> {
    if state.execution_retired() {
        return Ok(());
    }
    let identity = identity(state);
    if state
        .style_block_updates
        .borrow()
        .0
        .get(&node)
        .is_some_and(|update| update.revision == revision && update.identity == identity)
    {
        return Ok(());
    }
    let import_free = {
        let dom = state.dom.borrow();
        let record = dom.arena().get(node)?;
        let style = matches!(&record.kind, NodeKind::Element { name }
            if name.local.as_ref() == "style"
                && matches!(name.ns.as_ref(), "http://www.w3.org/1999/xhtml" | "http://www.w3.org/2000/svg"));
        if !style {
            // Links, processing instructions and style attributes have no
            // style block.
            return Ok(());
        }
        // A block still owned by a parser fires nothing for script edits.
        record.stylesheet_parser_ready
            && record.parser_open_document.is_none()
            && record.stylesheet_override.is_none()
            && dom.arena().is_css_stylesheet_owner(node)?
            && block_import_free(&dom, node)?
    };
    let previous = {
        let mut updates = state.style_block_updates.borrow_mut();
        if updates.0.len() >= 1024 && !updates.0.contains_key(&node) {
            // Forgetting an update only loses its owed event.
            updates.0.clear();
        }
        updates.0.insert(
            node,
            Update {
                revision,
                identity,
                import_free,
                queued: false,
            },
        )
    };
    if let Some(previous) = previous
        && previous.identity == identity
        && previous.import_free
        && !previous.queued
        && state.inline_stylesheet_decision(node, previous.revision)? == Some(true)
        && state.stylesheet_event_tasks.borrow().len() < 512
        && !state
            .stylesheet_event_tasks
            .borrow()
            .iter()
            .any(|task| task.replaced && task.target.current().1 == node)
        && let Ok(mut task) = Task::new(state, node, previous.revision, true)
    {
        task.replaced = true;
        state.stylesheet_event_tasks.borrow_mut().push_back(task);
    }
    Ok(())
}
/// A load/error task was queued for `revision` of `node` outside
/// `Task::admit` (a source the inline style policy refused).
pub(super) fn event_queued(state: &V8BindingState, node: NodeId, revision: u64) {
    if let Some(update) = state.style_block_updates.borrow_mut().0.get_mut(&node)
        && update.revision == revision
    {
        update.queued = true;
    }
}
impl Task {
    pub(super) fn targets_adopted_nodes(
        &self,
        destination: &SharedDom,
        nodes: &BTreeMap<NodeId, NodeId>,
    ) -> bool {
        let (dom, node) = self.target.current();
        Rc::ptr_eq(&dom, destination) && nodes.values().any(|candidate| *candidate == node)
    }
    pub(super) fn new(
        state: &V8BindingState,
        node: NodeId,
        revision: u64,
        success: bool,
    ) -> Result<Self, V8BindingError> {
        let render_blocker = state.dom.borrow().retain_render_resource(node, revision);
        let target = oryn_dom::TrackedNodeLease::new(&state.dom, node)?;
        Ok(Self {
            render_blocker,
            revision,
            success,
            retry: None,
            target,
            dom: state.dom.clone(),
            identity: identity(state),
            owner: RcWeak::new(),
            notification: None,
            replaced: false,
        })
    }
    /// A native completion may be queued only for the sheet the owner still
    /// has: one that was replaced while its imports were in flight (or whose
    /// owner stopped being one) fires nothing. Records the admitted task so
    /// that `style_block_updated` does not queue a second event for it.
    pub(super) fn admit(&self, state: &V8BindingState, node: NodeId) -> bool {
        if state.dom.borrow().arena().stylesheet_revision(node).ok() != Some(self.revision) {
            return false;
        }
        event_queued(state, node, self.revision);
        true
    }
    /// Whether the task may still be delivered. The source revision is not
    /// compared: a queued task outlives later updates of its style block.
    fn current(&self, state: &V8BindingState) -> bool {
        let (dom, node) = self.target.current();
        !state.execution_retired()
            && identity(state) == self.identity
            && Rc::ptr_eq(&self.dom, &state.dom)
            && (self
                .notification
                .as_ref()
                .is_some_and(|notification| notification.started())
                || Rc::ptr_eq(&dom, &state.dom)
                    && dom.borrow().node_document(node).ok().flatten() == Some(self.identity.0)
                    && dom.borrow().is_connected(node).unwrap_or(false))
    }
    pub(super) fn delay(&self, state: &V8BindingState) -> Option<std::time::Duration> {
        if !self.current(state) {
            return Some(std::time::Duration::ZERO);
        }
        if state.execution_suspended() {
            return None;
        }
        Some(self.retry.map_or(std::time::Duration::ZERO, |retry| {
            retry.saturating_duration_since(std::time::Instant::now())
        }))
    }
    pub(super) fn retry_later(&mut self) {
        self.retry = Some(std::time::Instant::now() + std::time::Duration::from_millis(10));
    }
    pub(super) fn poll(
        &mut self,
        scope: &mut v8::PinScope,
        state: &Rc<V8BindingState>,
    ) -> Result<bool, V8BindingError> {
        if !self.current(state) {
            return Ok(true);
        }
        if state.execution_suspended()
            || state.execution_tasks_stopped()
            || scope.is_execution_terminating()
        {
            return Ok(false);
        }
        if self.delay(state).is_none_or(|delay| !delay.is_zero()) {
            return Ok(false);
        }
        self.retry = None;
        let name = if self.success { "load" } else { "error" };
        if self.notification.is_none() {
            let (_, node) = self.target.current();
            let wrapper = wrap_node(scope, state, node)?;
            let event = create_event_object(scope, state, name, false, false)?;
            let id = event_id(scope, event)?;
            state
                .events
                .borrow_mut()
                .get_mut(&id)
                .ok_or(V8BindingError::Allocation("stylesheet event record"))?
                .is_trusted = true;
            self.owner = Rc::downgrade(state);
            self.notification = Some(
                publication::pending_dom_dispatch(scope, state, wrapper, name, event)
                    .for_parser_stream(self.identity.2),
            );
        }
        let notification = self.notification.as_mut().unwrap();
        if !notification.resume(scope, state)? {
            return Ok(false);
        }
        if identity(state) == self.identity {
            notification.finish(scope, state);
        }
        self.notification = None;
        Ok(true)
    }
}
impl Drop for Task {
    fn drop(&mut self) {
        if let Some(blocker) = &self.render_blocker {
            blocker.release();
        }
        if let (Some(notification), Some(state)) = (&self.notification, self.owner.upgrade()) {
            // Never clean an old event ID out of a replacement Document's map.
            if identity(&state) == self.identity {
                notification.cancel(&state);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn eval(scope: &mut v8::PinScope, source: &str) -> bool {
        let source = v8::String::new(scope, source).unwrap();
        v8::Script::compile(scope, source, None)
            .unwrap()
            .run(scope)
            .unwrap()
            .is_true()
    }
    #[test]
    fn networking_completion_retains_event_suffix_and_schedules_retry() {
        super::super::tests::initialize_v8();
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body><style id=s></style></body>")
                .into_runtime()
                .unwrap(),
        ));
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope,&mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let state = install_generated_bindings(scope, context, dom, RealmId(0), 1).unwrap();
        eval(
            scope,
            "globalThis.calls=[];s.addEventListener('load',e=>{globalThis.saved=e;calls.push('one')});s.addEventListener('load',e=>calls.push(e===saved?'two':'wrong'));true",
        );
        let node = state.dom.borrow().find_by_id("s").unwrap();
        let revision = state
            .dom
            .borrow()
            .arena()
            .stylesheet_revision(node)
            .unwrap();
        queue_stylesheet_event(scope, &state, node, revision, true).unwrap();
        publication::fail_before_next_prepare();
        assert!(deliver_stylesheet_event(scope, &state).is_err());
        assert!(state.has_pending_stylesheet_event());
        assert!(!state.stylesheet_event_ready());
        assert!(eval(scope, "calls.length===0"));
        state
            .stylesheet_event_tasks
            .borrow_mut()
            .front_mut()
            .unwrap()
            .retry = None;
        publication::fail_after_next_callback();
        assert!(deliver_stylesheet_event(scope, &state).is_err());
        assert!(eval(scope, "calls.join()==='one'"));
        state
            .stylesheet_event_tasks
            .borrow_mut()
            .front_mut()
            .unwrap()
            .retry = None;
        assert!(deliver_stylesheet_event(scope, &state).unwrap());
        assert!(!state.has_pending_stylesheet_event());
        assert!(eval(
            scope,
            "calls.join()==='one,two'&&saved.isTrusted&&saved.eventPhase===0"
        ));
    }
    const CREATED: &str = "globalThis.seen=[];globalThis.s=document.createElement('style');s.id='s';for(const name of ['load','error'])s.addEventListener(name,e=>seen.push(name+':'+e.isTrusted));true";
    fn empty_document() -> SharedDom {
        Rc::new(RefCell::new(
            oryn_dom::html::parse("<head></head><body></body>")
                .into_runtime()
                .unwrap(),
        ))
    }
    fn sheet(state: &V8BindingState) -> (NodeId, u64) {
        let node = state.dom.borrow().find_by_id("s").unwrap();
        let revision = state
            .dom
            .borrow()
            .arena()
            .stylesheet_revision(node)
            .unwrap();
        (node, revision)
    }
    fn deliver_all(scope: &mut v8::PinScope, state: &Rc<V8BindingState>) {
        for _ in 0..8 {
            if !state.has_pending_stylesheet_event() {
                return;
            }
            deliver_stylesheet_event(scope, state).unwrap();
        }
        panic!("stylesheet event queue did not drain");
    }
    #[test]
    fn queued_event_survives_a_later_style_block_update() {
        super::super::tests::initialize_v8();
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body><style id=s></style></body>")
                .into_runtime()
                .unwrap(),
        ));
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope,&mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let state = install_generated_bindings(scope, context, dom, RealmId(0), 1).unwrap();
        eval(scope, "globalThis.fired=0;s.onload=()=>fired++;true");
        let (node, revision) = sheet(&state);
        queue_stylesheet_event(scope, &state, node, revision, true).unwrap();
        eval(scope, "s.textContent='body {color:red}';true");
        assert_ne!(sheet(&state).1, revision);
        // The sheet had completed and its task was queued: the update does
        // not take the event back, and adds none of its own.
        assert_eq!(state.stylesheet_event_tasks.borrow().len(), 1);
        assert!(deliver_stylesheet_event(scope, &state).unwrap());
        assert!(!state.has_pending_stylesheet_event());
        assert!(eval(scope, "fired===1"));
        // A completion that arrives for the replaced revision is refused.
        queue_stylesheet_event(scope, &state, node, revision, true).unwrap();
        assert!(!state.has_pending_stylesheet_event());
        // A queued task for a disconnected owner is still discarded.
        let (node, revision) = sheet(&state);
        queue_stylesheet_event(scope, &state, node, revision, true).unwrap();
        eval(scope, "s.remove();true");
        assert!(deliver_stylesheet_event(scope, &state).unwrap());
        assert!(!state.has_pending_stylesheet_event());
        assert!(eval(scope, "fired===1"));
    }
    #[test]
    fn import_free_block_replaced_in_the_same_script_still_fires_load_once() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope,&mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let state =
            install_generated_bindings(scope, context, empty_document(), RealmId(951), 1).unwrap();
        eval(scope, CREATED);
        // style-load-after-mutate.html: connect an empty block, then add an
        // @import and a rule before the script returns.
        eval(
            scope,
            "document.head.appendChild(s);s.appendChild(document.createTextNode('@import url(/support/css-red.txt);'));s.appendChild(document.createTextNode('body {color: green; }'));true",
        );
        // One task: the empty block. The block that ended in an @import was
        // replaced while that import was outstanding and is owed nothing.
        assert_eq!(state.stylesheet_event_tasks.borrow().len(), 1);
        assert_eq!(state.pending_dynamic_stylesheets.borrow().len(), 1);
        let (node, revision) = sheet(&state);
        // A late completion for a replaced revision queues nothing.
        queue_stylesheet_event(scope, &state, node, revision.wrapping_sub(1), true).unwrap();
        assert_eq!(state.stylesheet_event_tasks.borrow().len(), 1);
        deliver_all(scope, &state);
        assert!(eval(scope, "seen.join()==='load:true'"));
        // The final sheet's import fails: its error is still reported.
        queue_stylesheet_event(scope, &state, node, revision, false).unwrap();
        deliver_all(scope, &state);
        assert!(eval(scope, "seen.join()==='load:true,error:true'"));
    }
    #[test]
    fn block_replaced_while_its_import_is_outstanding_fires_only_the_final_event() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope,&mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let state =
            install_generated_bindings(scope, context, empty_document(), RealmId(952), 1).unwrap();
        eval(scope, CREATED);
        eval(
            scope,
            "s.textContent='@import url(a.css);';document.head.appendChild(s);true",
        );
        let (node, first) = sheet(&state);
        assert!(!state.has_pending_stylesheet_event());
        // Replaced in a later script, with the import still outstanding.
        eval(scope, "s.textContent='@IMPORT url(b.css);';true");
        eval(scope, "s.textContent='p{color:green}';true");
        assert!(!state.has_pending_stylesheet_event());
        let (_, last) = sheet(&state);
        assert_ne!(first, last);
        // The first sheet's imports finish now: no event for a replaced sheet.
        queue_stylesheet_event(scope, &state, node, first, false).unwrap();
        assert!(!state.has_pending_stylesheet_event());
        queue_stylesheet_event(scope, &state, node, last, true).unwrap();
        deliver_all(scope, &state);
        assert!(eval(scope, "seen.join()==='load:true'"));
    }
    #[test]
    fn scheduled_block_is_not_given_a_second_event_when_replaced() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope,&mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let state =
            install_generated_bindings(scope, context, empty_document(), RealmId(953), 1).unwrap();
        eval(scope, CREATED);
        eval(
            scope,
            "s.textContent='p{color:red}';document.head.appendChild(s);true",
        );
        let (node, first) = sheet(&state);
        // The native scheduler read this block and queued its load.
        queue_stylesheet_event(scope, &state, node, first, true).unwrap();
        eval(scope, "s.textContent='p{color:green}';true");
        assert_eq!(state.stylesheet_event_tasks.borrow().len(), 1);
        let (_, second) = sheet(&state);
        queue_stylesheet_event(scope, &state, node, second, true).unwrap();
        deliver_all(scope, &state);
        assert!(eval(scope, "seen.join()==='load:true,load:true'"));
    }
    #[test]
    fn owed_load_is_queued_once_per_element_and_turn() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope,&mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let state =
            install_generated_bindings(scope, context, empty_document(), RealmId(956), 1).unwrap();
        eval(scope, CREATED);
        eval(
            scope,
            "document.head.appendChild(s);for(const text of ['a{}','b{}','c{}'])s.textContent=text;true",
        );
        assert_eq!(state.stylesheet_event_tasks.borrow().len(), 1);
        let (node, revision) = sheet(&state);
        queue_stylesheet_event(scope, &state, node, revision, true).unwrap();
        deliver_all(scope, &state);
        assert!(eval(scope, "seen.join()==='load:true,load:true'"));
    }
    #[test]
    fn failed_import_error_survives_a_later_style_block_update() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope,&mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let state =
            install_generated_bindings(scope, context, empty_document(), RealmId(954), 1).unwrap();
        eval(scope, CREATED);
        eval(
            scope,
            "s.textContent='@import url(nonexistent.css);';document.head.appendChild(s);true",
        );
        let (node, revision) = sheet(&state);
        queue_stylesheet_event(scope, &state, node, revision, false).unwrap();
        deliver_all(scope, &state);
        assert!(eval(scope, "seen.join()==='error:true'"));
        queue_stylesheet_event(scope, &state, node, revision, false).unwrap();
        eval(scope, "s.appendChild(document.createTextNode('p{}'));true");
        // The replaced block had an @import, so the update queues nothing.
        assert_eq!(state.stylesheet_event_tasks.borrow().len(), 1);
        deliver_all(scope, &state);
        assert!(eval(scope, "seen.join()==='error:true,error:true'"));
    }
    #[test]
    fn refused_block_replaced_in_the_same_script_gets_errors_and_no_load() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope,&mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let state =
            install_generated_bindings(scope, context, empty_document(), RealmId(955), 1).unwrap();
        eval(scope, CREATED);
        state.set_inline_style_policy(Rc::new(|_, _, _, _| Ok(false)));
        // Each insertion reconciles the policy: the empty block is refused
        // and has its error task before the script replaces it.
        eval(
            scope,
            "document.head.appendChild(s);s.textContent='p{color:red}';true",
        );
        assert_eq!(state.stylesheet_event_tasks.borrow().len(), 2);
        deliver_all(scope, &state);
        assert!(eval(scope, "seen.join()==='error:true,error:true'"));
    }
    #[test]
    fn import_scan_is_conservative() {
        let dom = oryn_dom::html::parse(
            "<body><style id=a>p{color:red} @media print{p{}}</style><style id=b>@ImPoRt 'x.css';</style><style id=c>@\\69mport 'x.css';</style><style id=d></style></body>",
        )
        .into_runtime()
        .unwrap();
        let free = |id: &str| block_import_free(&dom, dom.find_by_id(id).unwrap()).unwrap();
        assert!(free("a"));
        assert!(!free("b"));
        assert!(!free("c"));
        assert!(free("d"));
    }
}
