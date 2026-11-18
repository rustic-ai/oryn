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
    pub fn reconcile_inline_style_policy(&self) -> Result<(), V8BindingError> {
        if self.execution_retired() {
            return Ok(());
        }
        let Some(policy) = self.inline_style_policy.borrow().clone() else {
            return Ok(());
        };
        let document = self.document_root();
        let epoch = self.document_stream_epoch();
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
                // retained until the source changes, and the task is bound to
                // this revision, so a later edit cancels it. Admission of the
                // style is not affected by a full queue.
                if let Some(revision) = refused_sheet
                    && self.dom.borrow().arena().is_css_stylesheet_owner(node)?
                    && self.stylesheet_event_tasks.borrow().len() < 1024
                    && let Ok(task) = stylesheet_event_task::Task::new(self, node, revision, false)
                {
                    self.stylesheet_event_tasks.borrow_mut().push_back(task);
                }
            }
        }
        self.inline_style_checks
            .borrow_mut()
            .retain(|key, _| live.contains(key));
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
