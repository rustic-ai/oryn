//! Native inline style authorization. Retain the exact source decision until a
//! DOM edit changes it; later meta policies do not retroactively disable CSS.
type InlineStylePolicy =
    Rc<dyn Fn(&V8BindingState, &str, Option<&str>, bool) -> Result<bool, String>>;

use super::*;
pub(super) type Policy = dyn Fn(&V8BindingState, &str, Option<&str>, bool) -> Result<bool, String>;
static RETAINED_STYLE_SOURCE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
// Orders refusals only; it carries no authority.
static REFUSAL_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
pub(super) struct Check {
    document: NodeId,
    epoch: u64,
    revision: u64,
    source: String,
    nonce: Option<String>,
    cssom: bool,
    charged: usize,
    /// Set while an enforced refusal of this source still awaits its
    /// violation event. Not part of the decision identity.
    refusal: Option<u64>,
}
impl PartialEq for Check {
    fn eq(&self, other: &Self) -> bool {
        self.document == other.document
            && self.epoch == other.epoch
            && self.revision == other.revision
            && self.source == other.source
            && self.nonce == other.nonce
            && self.cssom == other.cssom
    }
}
impl Eq for Check {}
impl Drop for Check {
    fn drop(&mut self) {
        RETAINED_STYLE_SOURCE.fetch_sub(self.charged, std::sync::atomic::Ordering::AcqRel);
    }
}
/// What the last completed reconcile walk read, so that a call that would
/// read the same things again can return without walking the document.
///
/// The walk reads node records and per-node stylesheet revisions of one
/// arena (`DomArena::write_revision` covers both, including writes that are
/// never journaled: the nonce IDL value, CSSOM ownership of a style
/// attribute, parser readiness of a style element), the document root and
/// stream epoch of this binding, and three things owned by this binding: the
/// policy callback, the snapshot boundary and the retained decisions. Every
/// writer of those three outside the walk calls `invalidate`. The walk's own
/// writes to them are not counted: the inputs are read before the walk, so
/// any record the walk changes makes the next call walk again, and a walk
/// that changes no record leaves nothing for a second walk to do.
#[derive(Default)]
pub(super) struct Reconciled {
    writes: Cell<u64>,
    inputs: Cell<Option<(oryn_dom::ArenaId, u64, NodeId, u64, u64)>>,
}
impl Reconciled {
    /// The policy, the snapshot boundary or the retained decisions changed
    /// outside a reconcile walk.
    pub(super) fn invalidate(&self) {
        self.writes.set(self.writes.get().wrapping_add(1));
        self.inputs.set(None);
    }
}
#[cfg(test)]
thread_local! {
    /// Reconcile calls on this thread that walked the document.
    static WALKS: Cell<u64> = const { Cell::new(0) };
    /// Walk on every call, as before the walk was keyed on its inputs.
    static ALWAYS_WALK: Cell<bool> = const { Cell::new(false) };
}
#[cfg(test)]
fn always_walk() -> bool {
    ALWAYS_WALK.with(Cell::get)
}
#[cfg(not(test))]
fn always_walk() -> bool {
    false
}
impl Check {
    fn retain(&mut self) -> Result<(), V8BindingError> {
        let bytes = self
            .source
            .len()
            .saturating_add(self.nonce.as_ref().map_or(0, String::len));
        RETAINED_STYLE_SOURCE
            .fetch_update(
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
                |used| {
                    used.checked_add(bytes)
                        .filter(|next| *next <= 32 * 1024 * 1024)
                },
            )
            .map_err(|_| V8BindingError::Allocation("shared inline style policy source budget"))?;
        self.charged = bytes;
        Ok(())
    }
}

fn stylesheet_text(dom: &DomRuntime, node: NodeId) -> Result<String, V8BindingError> {
    let mut stack = vec![node];
    let mut output = String::new();
    while let Some(node) = stack.pop() {
        let record = dom.arena().get(node)?;
        match &record.kind {
            NodeKind::Text { data } | NodeKind::CDataSection { data } => {
                if output.len().saturating_add(data.len()) > 8 * 1024 * 1024 {
                    return Err(V8BindingError::Allocation("inline stylesheet source size"));
                }
                output.push_str(data);
            }
            NodeKind::Comment { .. } | NodeKind::ProcessingInstruction { .. } => {}
            _ => stack.extend(record.children.iter().rev().copied()),
        }
    }
    Ok(output)
}
impl V8BindingState {
    pub fn set_inline_style_policy(&self, policy: InlineStylePolicy) {
        self.inline_publication_cursor.set(None);
        self.inline_style_reconciled.invalidate();
        *self.inline_style_policy.borrow_mut() = Some(policy);
    }
    pub fn stage_snapshot_inline_styles(&self, nodes: &[NodeId]) -> Result<(), V8BindingError> {
        if nodes.len() > 8192 {
            return Err(V8BindingError::Allocation(
                "snapshot stylesheet boundary capacity",
            ));
        }
        let mut pending = self.snapshot_inline_styles.borrow_mut();
        self.inline_publication_cursor.set(None);
        self.inline_style_reconciled.invalidate();
        let mut dom = self.dom.borrow_mut();
        for node in nodes {
            let revision = dom.arena().stylesheet_revision(*node)?;
            let owner = dom.arena().is_css_stylesheet_owner(*node)?;
            let record = dom.arena_mut().get_mut(*node)?;
            pending.insert(*node, (record.style_attribute_revision, revision));
            if record.attributes.contains_null("style") {
                record.style_attribute_policy_allowed = false;
            }
            if owner {
                record.stylesheet_parser_ready = false;
            }
        }
        Ok(())
    }
    pub fn release_snapshot_inline_style(&self, node: NodeId) -> Result<(), V8BindingError> {
        self.inline_publication_cursor.set(None);
        self.inline_style_reconciled.invalidate();
        if self
            .snapshot_inline_styles
            .borrow_mut()
            .remove(&node)
            .is_some()
        {
            self.dom
                .borrow_mut()
                .arena_mut()
                .get_mut(node)?
                .stylesheet_parser_ready = true;
        }
        self.reconcile_inline_style_policy()
    }
    /// The retained decision for the style element source at `revision`:
    /// `None` when the last reconcile walk did not decide that revision.
    /// Without a policy every source is admitted.
    pub(super) fn inline_stylesheet_decision(
        &self,
        node: NodeId,
        revision: u64,
    ) -> Result<Option<bool>, V8BindingError> {
        let allowed = self
            .dom
            .borrow()
            .arena()
            .get(node)?
            .stylesheet_policy_allowed;
        if self.inline_style_policy.borrow().is_none() {
            return Ok(Some(allowed));
        }
        Ok(self
            .inline_style_checks
            .borrow()
            .get(&(node, false))
            .filter(|check| {
                check.revision == revision
                    && check.document == self.document_root()
                    && check.epoch == self.document_stream_epoch()
            })
            .map(|_| allowed))
    }
    pub fn reconcile_inline_style_policy(&self) -> Result<(), V8BindingError> {
        if self.execution_retired() {
            return Ok(());
        }
        let Some(policy) = self.inline_style_policy.borrow().clone() else {
            return Ok(());
        };
        let document = self.document_root();
        let epoch = self.document_stream_epoch();
        // Read before the walk: see `Reconciled`. A walk that fails leaves
        // nothing recorded, so the next call walks again.
        let reading = {
            let (arena, records) = self.dom.borrow().arena().write_revision();
            let writes = self.inline_style_reconciled.writes.get();
            (arena, records, document, epoch, writes)
        };
        if self.inline_style_reconciled.inputs.get() == Some(reading) && !always_walk() {
            return Ok(());
        }
        self.inline_style_reconciled.inputs.set(None);
        #[cfg(test)]
        WALKS.with(|walks| walks.set(walks.get() + 1));
        self.inline_style_checks
            .borrow_mut()
            .retain(|_, check| check.document == document && check.epoch == epoch);
        let nodes = self.dom.borrow().arena().descendants_inclusive(document)?;
        let mut live = BTreeSet::new();
        let mut bytes = 0usize;
        for node in nodes {
            let waiting = self.snapshot_inline_styles.borrow().get(&node).copied();
            if let Some((attribute, sheet)) = waiting {
                let unchanged = {
                    let dom = self.dom.borrow();
                    dom.arena().get(node)?.style_attribute_revision == attribute
                        && dom.arena().stylesheet_revision(node)? == sheet
                };
                if unchanged {
                    continue;
                }
                self.snapshot_inline_styles.borrow_mut().remove(&node);
                self.inline_publication_cursor.set(None);
                self.dom
                    .borrow_mut()
                    .arena_mut()
                    .get_mut(node)?
                    .stylesheet_parser_ready = true;
            }
            {
                let dom = self.dom.borrow();
                let record = dom.arena().get(node)?;
                let sheet = matches!(&record.kind, NodeKind::Element { name }
                    if name.local.as_ref() == "style" && matches!(name.ns.as_ref(), "http://www.w3.org/1999/xhtml" | "http://www.w3.org/2000/svg"));
                if !sheet
                    && !record.attributes.contains_null("style")
                    && record.rare.cryptographic_nonce.is_none()
                    && !record.attributes.contains_null("nonce")
                {
                    // Plain markup has no CSS policy input. Snapshot readiness
                    // above and removal of obsolete decisions below still run.
                    // Keep nonce-bearing nodes on the bounded validation path.
                    continue;
                }
            }
            let inputs = (|| {
                let dom = self.dom.borrow();
                let record = dom.arena().get(node)?;
                if record
                    .attributes
                    .get_null("style")
                    .is_some_and(|source| source.len() > 8 * 1024 * 1024)
                    || dom
                        .element_nonce_for_csp(node)?
                        .is_some_and(|nonce| nonce.len() > 4096)
                {
                    return Err(V8BindingError::Allocation("inline style policy input size"));
                }
                let sheet = matches!(&record.kind,NodeKind::Element{name} if name.local.as_ref()=="style" && matches!(name.ns.as_ref(),"http://www.w3.org/1999/xhtml"|"http://www.w3.org/2000/svg"));
                Ok((
                    record.attributes.get_null("style").cloned(),
                    if sheet && record.stylesheet_parser_ready {
                        Some(stylesheet_text(&dom, node)?)
                    } else {
                        None
                    },
                    dom.element_nonce_for_csp(node)?.map(str::to_owned),
                    record.style_attribute_cssom,
                    record.style_attribute_revision,
                ))
            })();
            let (attribute, sheet, nonce, cssom, revision) = match inputs {
                Ok(inputs) => inputs,
                Err(error) => {
                    let mut dom = self.dom.borrow_mut();
                    let record = dom.arena_mut().get_mut(node)?;
                    record.style_attribute_policy_allowed = false;
                    record.stylesheet_policy_allowed = false;
                    return Err(error);
                }
            };
            for (attribute, source) in [(true, attribute), (false, sheet)] {
                let Some(source) = source else { continue };
                bytes = bytes
                    .saturating_add(source.len())
                    .saturating_add(nonce.as_ref().map_or(0, String::len));
                if bytes > 32 * 1024 * 1024 {
                    let mut dom = self.dom.borrow_mut();
                    let record = dom.arena_mut().get_mut(node)?;
                    if attribute {
                        record.style_attribute_policy_allowed = false;
                    } else {
                        record.stylesheet_policy_allowed = false;
                    }
                    return Err(V8BindingError::Allocation(
                        "inline style policy source budget",
                    ));
                }
                let key = (node, attribute);
                live.insert(key);
                let mut check = Check {
                    charged: 0,
                    refusal: None,
                    document,
                    epoch,
                    revision: if attribute {
                        revision
                    } else {
                        self.dom.borrow().arena().stylesheet_revision(node)?
                    },
                    source,
                    nonce: if attribute { None } else { nonce.clone() },
                    cssom: attribute && cssom,
                };
                if self.inline_style_checks.borrow().get(&key) == Some(&check) {
                    continue;
                }
                self.inline_style_checks.borrow_mut().remove(&key);
                {
                    let mut dom = self.dom.borrow_mut();
                    let record = dom.arena_mut().get_mut(node)?;
                    if attribute {
                        record.style_attribute_policy_allowed = false;
                    } else {
                        record.stylesheet_policy_allowed = false;
                    }
                }
                check.retain()?;
                let allowed = check.cssom
                    || policy(self, &check.source, check.nonce.as_deref(), attribute)
                        .map_err(V8BindingError::EventCallback)?;
                if !allowed {
                    check.refusal =
                        Some(REFUSAL_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
                }
                {
                    let mut dom = self.dom.borrow_mut();
                    let record = dom.arena_mut().get_mut(node)?;
                    if attribute {
                        record.style_attribute_policy_allowed = allowed;
                    } else {
                        record.stylesheet_policy_allowed = allowed;
                    }
                }
                self.inline_publication_cursor.set(None);
                self.layout_cache_key.borrow_mut().take();
                let refused_sheet = (!attribute && !allowed).then_some(check.revision);
                self.inline_style_checks.borrow_mut().insert(key, check);
                // A stylesheet owner whose inline source the policy refused
                // creates no sheet. Report that to the element as a failed
                // load, as other engines do (HTML names no event here). One
                // task per refused source revision: the decision above is
                // retained until the source changes. Like any queued
                // stylesheet task it is delivered even if the source is
                // edited before it runs. Admission of the style is not
                // affected by a full queue.
                if let Some(revision) = refused_sheet
                    && self.dom.borrow().arena().is_css_stylesheet_owner(node)?
                    && self.stylesheet_event_tasks.borrow().len() < 1024
                    && let Ok(task) = stylesheet_event_task::Task::new(self, node, revision, false)
                {
                    self.stylesheet_event_tasks.borrow_mut().push_back(task);
                    stylesheet_event_task::event_queued(self, node, revision);
                }
            }
        }
        self.inline_style_checks
            .borrow_mut()
            .retain(|key, _| live.contains(key));
        // `invalidate` during the walk advanced `writes`, so these inputs can
        // no longer match.
        self.inline_style_reconciled.inputs.set(Some(reading));
        Ok(())
    }
}

/// The element whose refused inline style produced `event`, when that is
/// still known: the oldest refusal of the same kind (style element or style
/// attribute) in the current document that awaits its violation and whose
/// source begins with the reported sample. CSP fires an inline violation at
/// its element (wording relied on from memory); anything else keeps the
/// document target. This selects an event target only, never a decision.
pub(super) fn violation_target(
    state: &V8BindingState,
    event: &crate::platform_control::CspEvent,
) -> Option<(NodeId, bool)> {
    if event.blocked_uri != "inline" || event.disposition != "enforce" {
        return None;
    }
    let attribute = match event.effective_directive.as_str() {
        "style-src-attr" => true,
        "style-src-elem" => false,
        _ => return None,
    };
    let document = state.document_root();
    let epoch = state.document_stream_epoch();
    let key = state
        .inline_style_checks
        .borrow()
        .iter()
        .filter(|((_, kind), check)| {
            *kind == attribute
                && check.refusal.is_some()
                && check.document == document
                && check.epoch == epoch
                && check.source.starts_with(event.sample.as_str())
        })
        .min_by_key(|(_, check)| check.refusal)
        .map(|(key, _)| *key)?;
    let dom = state.dom.borrow();
    (dom.node_document(key.0).ok().flatten() == Some(document)
        && dom.is_connected(key.0).unwrap_or(false))
    .then_some(key)
}
/// The violation for this refusal has been prepared for dispatch.
pub(super) fn violation_target_used(state: &V8BindingState, key: (NodeId, bool)) {
    if let Some(check) = state.inline_style_checks.borrow_mut().get_mut(&key) {
        check.refusal = None;
    }
}

impl V8BindingState {
    pub fn queue_native_csp_event(
        &self,
        event: crate::platform_control::CspEvent,
    ) -> Result<(), String> {
        if self.execution_retired() {
            return Err("retired CSP document".into());
        }
        let mut tasks = self.native_csp_tasks.borrow_mut();
        if tasks.len() >= 256 {
            return Err("native CSP event capacity".into());
        }
        tasks.push_back((self.document_root(), self.document_authority_epoch(), event));
        Ok(())
    }
    pub fn has_pending_native_csp_event(&self) -> bool {
        !self.execution_retired() && !self.native_csp_tasks.borrow().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_markup_fast_path_preserves_style_transitions_and_nonce_limits() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let dom = Rc::new(RefCell::new(
            html::parse("<head><style id=s>p{color:red}</style></head><body><p id=p></p></body>")
                .into_runtime()
                .unwrap(),
        ));
        let state =
            install_generated_bindings(scope, context, dom.clone(), RealmId(940), 1).unwrap();
        let plain = dom.borrow().find_by_id("p").unwrap();
        let sheet = dom.borrow().find_by_id("s").unwrap();
        let calls = Rc::new(Cell::new(0));
        let allowed = Rc::new(Cell::new(false));
        state.set_inline_style_policy(Rc::new({
            let calls = calls.clone();
            let allowed = allowed.clone();
            move |_, _, _, _| {
                calls.set(calls.get() + 1);
                Ok(allowed.get())
            }
        }));
        state.reconcile_inline_style_policy().unwrap();
        assert!(
            !dom.borrow()
                .arena()
                .get(sheet)
                .unwrap()
                .stylesheet_policy_allowed
        );
        state.stage_snapshot_inline_styles(&[plain]).unwrap();
        state.reconcile_inline_style_policy().unwrap();
        assert!(state.snapshot_inline_styles.borrow().contains_key(&plain));
        dom.borrow_mut()
            .set_attribute(plain, "style", "color:blue")
            .unwrap();
        state.reconcile_inline_style_policy().unwrap();
        assert!(!state.snapshot_inline_styles.borrow().contains_key(&plain));
        assert!(
            !dom.borrow()
                .arena()
                .get(plain)
                .unwrap()
                .style_attribute_policy_allowed
        );
        let before = calls.get();
        allowed.set(true);
        state.reconcile_inline_style_policy().unwrap();
        assert_eq!(
            calls.get(),
            before,
            "unchanged source retains its policy decision"
        );
        dom.borrow_mut().remove_attribute(plain, "style").unwrap();
        state.reconcile_inline_style_policy().unwrap();
        assert!(
            !state
                .inline_style_checks
                .borrow()
                .contains_key(&(plain, true))
        );
        dom.borrow_mut()
            .set_attribute(plain, "style", "color:green")
            .unwrap();
        state.reconcile_inline_style_policy().unwrap();
        assert!(
            dom.borrow()
                .arena()
                .get(plain)
                .unwrap()
                .style_attribute_policy_allowed
        );
        dom.borrow_mut().remove_attribute(plain, "style").unwrap();
        dom.borrow_mut()
            .set_element_nonce(plain, "x".repeat(4097))
            .unwrap();
        assert!(matches!(
            state.reconcile_inline_style_policy(),
            Err(V8BindingError::Allocation("inline style policy input size"))
        ));
    }

    fn walks() -> u64 {
        WALKS.with(Cell::get)
    }
    /// Reconcile once; whether that call walked the document.
    fn walked(state: &V8BindingState) -> bool {
        let before = walks();
        state.reconcile_inline_style_policy().unwrap();
        walks() != before
    }
    /// A walk that wrote a decision into a record is followed by one more
    /// walk, which writes nothing; after that calls return without walking.
    fn settle(state: &V8BindingState) {
        let mut extra = 0;
        while walked(state) {
            extra += 1;
            assert!(extra <= 1, "reconcile does not reach a fixed point");
        }
        assert!(!walked(state));
    }

    #[test]
    fn reconcile_walks_only_after_one_of_its_inputs_changed() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let dom = Rc::new(RefCell::new(
            html::parse(
                "<head><style id=s>p{color:red}</style></head><body><p id=p style=\"color:blue\"></p></body>",
            )
            .into_runtime()
            .unwrap(),
        ));
        let state =
            install_generated_bindings(scope, context, dom.clone(), RealmId(943), 1).unwrap();
        let sheet = dom.borrow().find_by_id("s").unwrap();
        let styled = dom.borrow().find_by_id("p").unwrap();
        let body = dom.borrow().arena().get(styled).unwrap().parent.unwrap();
        let calls = Rc::new(Cell::new(0));
        state.set_inline_style_policy(Rc::new({
            let calls = calls.clone();
            move |_, _, _, _| {
                calls.set(calls.get() + 1);
                Ok(false)
            }
        }));
        // First walk: one decision for the sheet, one for the attribute, both
        // written into their records. The second walk finds them retained
        // and writes nothing; from then on nothing is walked.
        assert!(walked(&state));
        assert_eq!(calls.get(), 2);
        assert!(walked(&state));
        assert_eq!(calls.get(), 2);
        assert!(!walked(&state));
        assert!(!walked(&state));
        let allowed = |node: NodeId| {
            let dom = dom.borrow();
            let record = dom.arena().get(node).unwrap();
            (
                record.stylesheet_policy_allowed,
                record.style_attribute_policy_allowed,
            )
        };
        assert!(!allowed(sheet).0 && !allowed(styled).1);

        // A journaled attribute write.
        dom.borrow_mut()
            .set_attribute(styled, "style", "color:green")
            .unwrap();
        assert!(walked(&state));
        assert_eq!(calls.get(), 3);
        assert!(!allowed(styled).1);
        settle(&state);

        // CSSOM ownership of the attribute is a record field with no journal
        // entry; a CSSOM-owned declaration is not subject to the policy.
        dom.borrow_mut()
            .arena_mut()
            .get_mut(styled)
            .unwrap()
            .style_attribute_cssom = true;
        assert!(walked(&state));
        assert_eq!(calls.get(), 3);
        assert!(allowed(styled).1);
        settle(&state);

        // The nonce IDL value is not journaled either.
        dom.borrow_mut()
            .set_element_nonce(sheet, "abc".into())
            .unwrap();
        assert!(walked(&state));
        assert_eq!(calls.get(), 4);
        settle(&state);

        // Text under a style element.
        dom.borrow_mut()
            .set_text_content(sheet, "p{color:green}")
            .unwrap();
        assert!(walked(&state));
        assert_eq!(calls.get(), 5);
        assert!(!allowed(sheet).0);
        settle(&state);

        // A replaced policy is walked once; retained decisions stay.
        let later = Rc::new(Cell::new(0));
        state.set_inline_style_policy(Rc::new({
            let later = later.clone();
            move |_, _, _, _| {
                later.set(later.get() + 1);
                Ok(true)
            }
        }));
        assert!(walked(&state));
        assert_eq!((calls.get(), later.get()), (5, 0));
        assert!(!allowed(sheet).0);
        settle(&state);

        // Parser readiness of a style element: a record field, not journaled.
        dom.borrow_mut()
            .arena_mut()
            .get_mut(sheet)
            .unwrap()
            .stylesheet_parser_ready = false;
        assert!(walked(&state));
        assert!(
            !state
                .inline_style_checks
                .borrow()
                .contains_key(&(sheet, false))
        );
        settle(&state);

        // The snapshot boundary.
        state.stage_snapshot_inline_styles(&[styled]).unwrap();
        assert!(walked(&state));
        assert!(state.snapshot_inline_styles.borrow().contains_key(&styled));
        settle(&state);
        state.release_snapshot_inline_style(styled).unwrap();
        assert!(!state.snapshot_inline_styles.borrow().contains_key(&styled));
        settle(&state);

        // A removed subtree.
        assert!(
            state
                .inline_style_checks
                .borrow()
                .contains_key(&(styled, true))
        );
        dom.borrow_mut().set_text_content(body, "").unwrap();
        assert!(walked(&state));
        assert!(
            !state
                .inline_style_checks
                .borrow()
                .contains_key(&(styled, true))
        );
        settle(&state);
        assert_eq!(later.get(), 0);
    }

    /// One reconcile per step, as a lifecycle checkpoint makes; returns what
    /// the records and the binding hold after each step, and the walks made.
    fn reconcile_script(realm: u32, always: bool) -> (Vec<String>, u64) {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let dom = Rc::new(RefCell::new(
            html::parse(
                "<head><style id=s>p{color:red}</style></head><body><p id=p style=\"color:blue\"></p><p id=q></p></body>",
            )
            .into_runtime()
            .unwrap(),
        ));
        let state =
            install_generated_bindings(scope, context, dom.clone(), RealmId(realm), 1).unwrap();
        let sheet = dom.borrow().find_by_id("s").unwrap();
        let styled = dom.borrow().find_by_id("p").unwrap();
        let plain = dom.borrow().find_by_id("q").unwrap();
        let body = dom.borrow().arena().get(styled).unwrap().parent.unwrap();
        let calls = Rc::new(Cell::new(0));
        let verdict = Rc::new(Cell::new(false));
        let install_policy = || {
            state.set_inline_style_policy(Rc::new({
                let calls = calls.clone();
                let verdict = verdict.clone();
                move |_, _, _, _| {
                    calls.set(calls.get() + 1);
                    Ok(verdict.get())
                }
            }));
        };
        let steps: Vec<Box<dyn Fn() + '_>> = vec![
            Box::new(&install_policy),
            Box::new(|| {}),
            Box::new(|| {}),
            Box::new(|| {
                dom.borrow_mut()
                    .set_attribute(plain, "style", "color:green")
                    .unwrap();
            }),
            Box::new(|| {
                verdict.set(true);
                dom.borrow_mut()
                    .set_attribute(styled, "style", "color:red")
                    .unwrap();
            }),
            Box::new(|| verdict.set(false)),
            Box::new(|| {
                dom.borrow_mut()
                    .arena_mut()
                    .get_mut(plain)
                    .unwrap()
                    .style_attribute_cssom = true;
            }),
            Box::new(|| {
                dom.borrow_mut()
                    .set_element_nonce(sheet, "abc".into())
                    .unwrap();
            }),
            Box::new(|| {
                dom.borrow_mut()
                    .set_text_content(sheet, "p{color:green}")
                    .unwrap();
            }),
            Box::new(|| {
                verdict.set(true);
                install_policy();
            }),
            Box::new(|| {
                state
                    .stage_snapshot_inline_styles(&[styled, sheet])
                    .unwrap()
            }),
            Box::new(|| {
                dom.borrow_mut()
                    .set_attribute(styled, "style", "color:blue")
                    .unwrap();
            }),
            Box::new(|| {}),
            Box::new(|| {
                dom.borrow_mut()
                    .set_text_content(sheet, "p{color:blue}")
                    .unwrap();
            }),
            Box::new(|| {
                dom.borrow_mut().remove_attribute(plain, "style").unwrap();
            }),
            Box::new(|| {
                dom.borrow_mut().set_text_content(body, "").unwrap();
            }),
            Box::new(|| {}),
        ];
        ALWAYS_WALK.with(|flag| flag.set(always));
        let before = walks();
        let mut seen = Vec::new();
        for step in &steps {
            step();
            state.reconcile_inline_style_policy().unwrap();
            let dom = dom.borrow();
            let records = [sheet, styled, plain]
                .into_iter()
                .map(|node| match dom.arena().get(node) {
                    Ok(record) => format!(
                        "{}{}{}",
                        u8::from(record.stylesheet_policy_allowed),
                        u8::from(record.style_attribute_policy_allowed),
                        u8::from(record.stylesheet_parser_ready)
                    ),
                    Err(_) => "gone".into(),
                })
                .collect::<Vec<_>>()
                .join(",");
            let checks = state
                .inline_style_checks
                .borrow()
                .iter()
                .map(|((node, attribute), check)| {
                    format!(
                        "{}:{}:{}:{}:{:?}:{}",
                        [sheet, styled, plain]
                            .iter()
                            .position(|known| known == node)
                            .unwrap(),
                        attribute,
                        check.source,
                        check.cssom,
                        check.nonce,
                        check.refusal.is_some()
                    )
                })
                .collect::<Vec<_>>()
                .join(";");
            seen.push(format!(
                "{records}|{checks}|waiting={}|calls={}|events={}",
                state.snapshot_inline_styles.borrow().len(),
                calls.get(),
                state.stylesheet_event_tasks.borrow().len()
            ));
        }
        ALWAYS_WALK.with(|flag| flag.set(false));
        (seen, walks() - before)
    }

    #[test]
    fn keyed_reconcile_leaves_the_same_state_as_walking_every_time() {
        let (reference, every) = reconcile_script(944, true);
        let (keyed, fewer) = reconcile_script(945, false);
        assert_eq!(keyed, reference);
        assert_eq!(every, 17);
        assert!(fewer < every, "{fewer} walks");
        // The script does refuse and admit sources, so it compares something.
        assert!(reference.iter().any(|step| step.contains("None:true")));
        assert_ne!(reference.first(), reference.last());
    }

    #[test]
    fn refused_inline_stylesheet_queues_one_error_event_per_source_revision() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let dom = Rc::new(RefCell::new(
            html::parse(
                "<head><style id=s>p{color:red}</style></head><body><p id=p style=\"color:blue\"></p></body>",
            )
            .into_runtime()
            .unwrap(),
        ));
        let state =
            install_generated_bindings(scope, context, dom.clone(), RealmId(941), 1).unwrap();
        fn eval(scope: &mut v8::PinScope, source: &str) -> bool {
            let source = v8::String::new(scope, source).unwrap();
            v8::Script::compile(scope, source, None)
                .unwrap()
                .run(scope)
                .unwrap()
                .is_true()
        }
        assert!(eval(
            scope,
            "globalThis.seen=[];for(const id of ['s','p'])for(const name of ['load','error'])document.getElementById(id).addEventListener(name,e=>seen.push(id+':'+name+':'+e.isTrusted));true",
        ));
        state.set_inline_style_policy(Rc::new(|_, _, _, _| Ok(false)));
        state.reconcile_inline_style_policy().unwrap();
        // The refused style attribute has no event; the refused sheet has one.
        assert_eq!(state.stylesheet_event_tasks.borrow().len(), 1);
        state.reconcile_inline_style_policy().unwrap();
        assert_eq!(state.stylesheet_event_tasks.borrow().len(), 1);
        assert!(deliver_stylesheet_event(scope, &state).unwrap());
        assert!(!state.has_pending_stylesheet_event());
        assert!(eval(scope, "seen.join()==='s:error:true'"));
        // A changed source is a new decision and a new failed load.
        let sheet = dom.borrow().find_by_id("s").unwrap();
        dom.borrow_mut()
            .set_text_content(sheet, "p{color:green}")
            .unwrap();
        state.reconcile_inline_style_policy().unwrap();
        assert_eq!(state.stylesheet_event_tasks.borrow().len(), 1);
        assert!(deliver_stylesheet_event(scope, &state).unwrap());
        assert!(eval(scope, "seen.join()==='s:error:true,s:error:true'"));
    }

    #[test]
    fn refused_inline_style_violation_is_dispatched_at_its_element() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let dom = Rc::new(RefCell::new(
            html::parse(
                "<head><style id=s>p{color:red}</style></head><body><p id=p style=\"color:blue\"></p><p id=q style=\"color:green\"></p></body>",
            )
            .into_runtime()
            .unwrap(),
        ));
        let state = install_generated_bindings(scope, context, dom, RealmId(942), 1).unwrap();
        fn eval(scope: &mut v8::PinScope, source: &str) -> bool {
            let source = v8::String::new(scope, source).unwrap();
            v8::Script::compile(scope, source, None)
                .unwrap()
                .run(scope)
                .unwrap()
                .is_true()
        }
        assert!(eval(
            scope,
            "globalThis.seen=[];for(const id of ['s','p','q'])document.getElementById(id).addEventListener('securitypolicyviolation',e=>seen.push(id+':'+(e.target===document.getElementById(id))+':'+e.sample));document.addEventListener('securitypolicyviolation',e=>seen.push('document:'+(e.target.id||'document')));true",
        ));
        state.set_inline_style_policy(Rc::new(|_, _, _, _| Ok(false)));
        state.reconcile_inline_style_policy().unwrap();
        // The sample selects the refusal; without one the oldest pending
        // refusal of that kind is used, once. After that no refusal is
        // pending, and other violations never had one.
        for (id, (directive, blocked, sample)) in [
            ("style-src-attr", "inline", "color:green"),
            ("style-src-attr", "inline", ""),
            ("style-src-elem", "inline", "p{color"),
            ("style-src-attr", "inline", ""),
            ("img-src", "https://example.test/image", ""),
        ]
        .into_iter()
        .enumerate()
        {
            state
                .queue_native_csp_event(crate::platform_control::CspEvent {
                    id: id as u64 + 1,
                    document_uri: "https://example.test/".into(),
                    referrer: String::new(),
                    blocked_uri: blocked.into(),
                    effective_directive: directive.into(),
                    original_policy: "style-src 'none'".into(),
                    source_file: String::new(),
                    sample: sample.into(),
                    disposition: "enforce".into(),
                    status_code: 200,
                    line_number: 0,
                    column_number: 0,
                })
                .unwrap();
            assert!(deliver_native_csp_event(scope, &state).unwrap(), "{id}");
        }
        assert!(eval(
            scope,
            "seen.join()==='q:true:color:green,document:q,p:true:,document:p,s:true:p{color,document:s,document:document,document:document'",
        ));
    }
}
