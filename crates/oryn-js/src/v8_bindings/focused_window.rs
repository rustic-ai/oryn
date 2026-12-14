//! The focused window of a page.
//!
//! A page has one focused window: the Window of the document that holds the
//! deepest focus. It is the only Window of the page that is told `focus` and
//! `blur`, both when focus moves between the documents of the page and when
//! the page loses or regains system focus, and its focused element is the only
//! element told about a system focus change. The embedding frame elements and
//! the Windows of the embedders above it hear nothing: their `activeElement`
//! is derived from where the focus is.
//!
//! Frame documents either share the DOM of their embedder, where one focused
//! node serves every document of that DOM, or keep a DOM of their own, where
//! the embedder's focused node is the embedding frame element. A DOM that the
//! focus leaves altogether has its focused node cleared, as the focus chain of
//! the page no longer runs through it.
use super::*;

fn live_states(scope: &mut v8::PinScope) -> Vec<Rc<V8BindingState>> {
    scope
        .get_slot::<BindingStateRegistry>()
        .map(|registry| {
            let states = registry.instances.borrow();
            states
                .values()
                .filter_map(RcWeak::upgrade)
                .filter(|state| !state.execution_retired())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

/// The live embedder link of a frame document: the embedder and the frame
/// element. `None` for a root document and for a link that went stale.
fn embedder(state: &Rc<V8BindingState>) -> Option<(Rc<V8BindingState>, NodeId)> {
    let (parent, frame, connection) = state.frame_viewport_parent.borrow().clone()?;
    let parent = parent.upgrade()?;
    if Rc::ptr_eq(&parent, state) || parent.execution_retired() {
        return None;
    }
    {
        let dom = parent.dom.try_borrow().ok()?;
        if !dom.is_connected(frame).unwrap_or(false)
            || dom.frame_context_generation(frame) != connection
        {
            return None;
        }
    }
    Some((parent, frame))
}

fn is_frame_document(state: &V8BindingState) -> bool {
    state.frame_viewport_parent.borrow().is_some()
}

/// The root document of the page `state` belongs to. `None` while `state` is
/// retired or is a frame document whose embedder chain is not live.
fn page_root(state: &Rc<V8BindingState>) -> Option<Rc<V8BindingState>> {
    let mut current = state.clone();
    let mut seen = BTreeSet::new();
    loop {
        if current.execution_retired() || !seen.insert(current.instance_id) {
            return None;
        }
        if !is_frame_document(&current) {
            return Some(current);
        }
        current = embedder(&current)?.0;
    }
}

/// The document a node of `like`'s DOM belongs to, as its Window state.
fn document_window(
    scope: &mut v8::PinScope,
    like: &Rc<V8BindingState>,
    node: NodeId,
) -> Option<Rc<V8BindingState>> {
    let document = like
        .dom
        .borrow()
        .arena()
        .node_document(node)
        .ok()
        .flatten()?;
    if like.document_root() == document {
        return Some(like.clone());
    }
    live_states(scope)
        .into_iter()
        .filter(|state| Rc::ptr_eq(&state.dom, &like.dom) && state.document_root() == document)
        .max_by_key(|state| state.instance_id)
}

/// The live document inside `frame`, an embedding element of `owner`.
fn framed_window(
    scope: &mut v8::PinScope,
    owner: &Rc<V8BindingState>,
    frame: NodeId,
) -> Option<Rc<V8BindingState>> {
    let hosted = owner.dom.borrow().arena().hosted_document(frame);
    live_states(scope)
        .into_iter()
        .filter(|child| {
            embedder(child)
                .is_some_and(|(parent, node)| node == frame && Rc::ptr_eq(&parent, owner))
                // A document inside the embedder's DOM is the hosted one.
                && (!Rc::ptr_eq(&child.dom, &owner.dom) || hosted == Some(child.document_root()))
        })
        .max_by_key(|child| child.instance_id)
}

/// The Window that holds the focus when `focused` is the focused node of
/// `owner`'s DOM and the focus chain of the page reaches `owner`.
fn descend(
    scope: &mut v8::PinScope,
    owner: &Rc<V8BindingState>,
    focused: Option<NodeId>,
) -> Rc<V8BindingState> {
    let mut window = owner.clone();
    let mut focused = focused;
    // Frame nesting is bounded by the engine; the bound only ends a walk over
    // links that changed underneath it.
    for _ in 0..64 {
        let Some(node) = focused else {
            break;
        };
        let Some(holder) = document_window(scope, &window, node) else {
            break;
        };
        if holder.dom.borrow().embedded_content_kind(node).is_none() {
            return holder;
        }
        let Some(child) = framed_window(scope, &holder, node) else {
            return holder;
        };
        if Rc::ptr_eq(&child.dom, &holder.dom) {
            // The frame element is the deepest focus of the shared DOM.
            return child;
        }
        focused = child.dom.borrow().focused();
        window = child;
    }
    window
}

/// The Window last told that it holds the focus of the page. A page that has
/// not moved focus between its documents yet holds it in its root Window.
fn published(root: &Rc<V8BindingState>) -> Option<Rc<V8BindingState>> {
    let recorded = root.page_focused_window.borrow().clone();
    match recorded {
        None => Some(root.clone()),
        Some(window) => window.upgrade().filter(|window| {
            !window.execution_retired()
                && page_root(window).is_some_and(|page| Rc::ptr_eq(&page, root))
        }),
    }
}

/// Whether `state` is the focused window of its page. A recorded window that
/// is gone (its document was replaced) is superseded by the window the focus
/// of the page resolves to now, without any event.
pub(super) fn holds_page_focus(scope: &mut v8::PinScope, state: &Rc<V8BindingState>) -> bool {
    let Some(root) = page_root(state) else {
        return false;
    };
    let window = match published(&root) {
        Some(window) => window,
        None => {
            let focused = root.dom.borrow().focused();
            let window = descend(scope, &root, focused);
            *root.page_focused_window.borrow_mut() = Some(Rc::downgrade(&window));
            window
        }
    };
    Rc::ptr_eq(&window, state)
}

/// Whether `focused`, the focused node of `state`'s DOM, is a focus of
/// `state`'s own document rather than a frame element standing for the
/// Window inside it.
pub(super) fn is_own_focus(
    scope: &mut v8::PinScope,
    state: &Rc<V8BindingState>,
    focused: Option<NodeId>,
) -> bool {
    Rc::ptr_eq(&descend(scope, state, focused), state)
}

/// Whether `node` belongs to another document of `state`'s DOM.
pub(super) fn in_other_document(state: &V8BindingState, node: NodeId) -> bool {
    state
        .dom
        .borrow()
        .arena()
        .node_document(node)
        .ok()
        .flatten()
        .is_some_and(|document| document != state.document_root())
}

fn window_event(
    scope: &mut v8::PinScope,
    window: &Rc<V8BindingState>,
    event_type: &str,
) -> Result<(), V8BindingError> {
    if window.execution_retired() || native_platform::system_focus_published(window) == Some(false)
    {
        // A page without system focus already told its focused window.
        return Ok(());
    }
    let Some(context) = window
        .global_object
        .to_local(scope)
        .and_then(|global| global.get_creation_context(scope))
    else {
        return Ok(());
    };
    let scope = &mut v8::ContextScope::new(scope, context);
    dispatch_system_focus_window_event(scope, window, event_type)
}

/// `node` stopped being the focused node of `like`'s DOM without a transition
/// of its own document: its document is told in its own realm. Documents and
/// frame elements are not elements that held the focus themselves.
pub(super) fn notify_displaced(
    scope: &mut v8::PinScope,
    like: &Rc<V8BindingState>,
    node: NodeId,
) -> Result<(), V8BindingError> {
    let Some(owner) = document_window(scope, like, node) else {
        return Ok(());
    };
    {
        let dom = owner.dom.borrow();
        if node == owner.document_root()
            || dom.embedded_content_kind(node).is_some()
            || !matches!(dom.arena().get(node)?.kind, NodeKind::Element { .. })
        {
            return Ok(());
        }
    }
    let Some(context) = owner
        .global_object
        .to_local(scope)
        .and_then(|global| global.get_creation_context(scope))
    else {
        return Ok(());
    };
    let scope = &mut v8::ContextScope::new(scope, context);
    owner
        .focus_transition_revision
        .set(owner.focus_transition_revision.get().wrapping_add(1));
    commit_control_change(scope, &owner, node)?;
    for name in ["blur", "focusout"] {
        // A listener that retired the document or took the focus back ends
        // the notification.
        if owner.execution_retired()
            || owner.dom.borrow().focused() == Some(node)
            || !owner.dom.borrow().is_connected(node).unwrap_or(false)
        {
            break;
        }
        let event = create_focus_event_object(scope, &owner, name, None)?;
        dispatch_event(scope, &owner, node, event)?;
    }
    Ok(())
}

/// `previous` stops being the focused window in favour of `next`.
fn leave(
    scope: &mut v8::PinScope,
    previous: &Rc<V8BindingState>,
    next: &Rc<V8BindingState>,
) -> Result<(), V8BindingError> {
    // The DOMs the focus chain still runs through: `next`'s and those of its
    // embedders.
    let mut kept = vec![next.clone()];
    while kept.len() < 64 {
        let Some((parent, _)) = embedder(&kept[kept.len() - 1]) else {
            break;
        };
        kept.push(parent);
    }
    let on_chain =
        |state: &Rc<V8BindingState>| kept.iter().any(|on| Rc::ptr_eq(&on.dom, &state.dom));
    if !on_chain(previous) {
        // The focus left this DOM altogether: nothing in it is focused any
        // longer. Inside a kept DOM the transition of that DOM replaces the
        // focused node itself.
        let focused = previous.dom.borrow().focused();
        if let Some(node) = focused {
            previous.dom.borrow_mut().focus(None)?;
            notify_displaced(scope, previous, node)?;
        }
    }
    window_event(scope, previous, "blur")?;
    // Embedders below the kept chain held the focus only through their frame
    // element; they are not focused windows and are not told.
    let mut current = previous.clone();
    for _ in 0..64 {
        let Some((parent, frame)) = embedder(&current) else {
            break;
        };
        if on_chain(&parent) {
            break;
        }
        if !Rc::ptr_eq(&parent.dom, &current.dom) && parent.dom.borrow().focused() == Some(frame) {
            parent
                .focus_transition_revision
                .set(parent.focus_transition_revision.get().wrapping_add(1));
            parent.dom.borrow_mut().focus(None)?;
        }
        current = parent;
    }
    Ok(())
}

/// Whether every embedder with a DOM of its own above `state` has its focus
/// at or inside the frame that leads to `state`.
fn embedders_focused(state: &Rc<V8BindingState>) -> Result<bool, V8BindingError> {
    let mut current = state.clone();
    for _ in 0..64 {
        if !is_frame_document(&current) {
            return Ok(true);
        }
        let Some((parent, frame)) = embedder(&current) else {
            return Ok(false);
        };
        if !Rc::ptr_eq(&parent.dom, &current.dom)
            && !focus_path_contains(&parent.dom.borrow(), frame)?
        {
            return Ok(false);
        }
        current = parent;
    }
    Ok(false)
}

/// Makes `window` the focused window of its page: the Window that held the
/// focus is told `blur`, then `window` is told `focus`. Nothing happens when
/// it already is the focused window. Returns false when a listener moved the
/// focus of the page on to another window meanwhile.
fn switch(scope: &mut v8::PinScope, window: &Rc<V8BindingState>) -> Result<bool, V8BindingError> {
    let Some(root) = page_root(window) else {
        return Ok(true);
    };
    let previous = published(&root);
    if previous
        .as_ref()
        .is_some_and(|previous| Rc::ptr_eq(previous, window))
    {
        return Ok(true);
    }
    *root.page_focused_window.borrow_mut() = Some(Rc::downgrade(window));
    let holds = |root: &Rc<V8BindingState>| {
        published(root).is_some_and(|current| Rc::ptr_eq(&current, window))
    };
    if let Some(previous) = previous {
        leave(scope, &previous, window)?;
    }
    if !holds(&root) {
        return Ok(false);
    }
    window_event(scope, window, "focus")?;
    Ok(holds(&root))
}

/// The document of `window` took the focus of its DOM (`Window.focus()`): it
/// becomes the focused window of the page when the focus chain of the page
/// reaches it.
pub(super) fn enter(
    scope: &mut v8::PinScope,
    window: &Rc<V8BindingState>,
) -> Result<(), V8BindingError> {
    if embedders_focused(window)? {
        switch(scope, window)?;
    }
    Ok(())
}

/// `node` of `state`'s DOM is about to become its focused node: the Window
/// that then holds the focus becomes the focused window of the page when the
/// focus chain of the page reaches `state`. For a frame element that is the
/// Window inside the frame. Returns false when a listener moved the focus of
/// the page on to another window meanwhile.
pub(super) fn enter_for(
    scope: &mut v8::PinScope,
    state: &Rc<V8BindingState>,
    node: NodeId,
) -> Result<bool, V8BindingError> {
    if !embedders_focused(state)? {
        return Ok(true);
    }
    let window = descend(scope, state, Some(node));
    switch(scope, &window)
}

/// `frame`, the focused frame element of `state`'s DOM, was blurred. The
/// focus of its document is the viewport again, so the Window of that
/// document takes the focus of the page from the Window inside the frame.
pub(super) fn frame_blurred(
    scope: &mut v8::PinScope,
    state: &Rc<V8BindingState>,
    frame: NodeId,
) -> Result<(), V8BindingError> {
    if state.dom.borrow().embedded_content_kind(frame).is_none()
        || state.dom.borrow().focused().is_some()
    {
        return Ok(());
    }
    let Some(owner) = document_window(scope, state, frame) else {
        return Ok(());
    };
    if owner.execution_retired() {
        return Ok(());
    }
    enter(scope, &owner)
}

/// A click landed on content of a document that is not focusable. Inside the
/// focused window nothing changes. In any other document of the page the
/// focus moves to that document's viewport, as `Window.focus()` moves it.
pub(super) fn document_clicked(
    scope: &mut v8::PinScope,
    state: &Rc<V8BindingState>,
    target: NodeId,
) -> Result<(), V8BindingError> {
    let Some(owner) = document_window(scope, state, target) else {
        return Ok(());
    };
    if owner.execution_retired() || holds_page_focus(scope, &owner) {
        return Ok(());
    }
    let Some(context) = owner
        .global_object
        .to_local(scope)
        .and_then(|global| global.get_creation_context(scope))
    else {
        return Ok(());
    };
    let scope = &mut v8::ContextScope::new(scope, context);
    focus_embedding_frame_of_separate_dom(scope, &owner)?;
    if owner.execution_retired() {
        return Ok(());
    }
    focus_browsing_context(scope, &owner)
}

/// HTML autofocus for a nested document: the root document of the page when
/// an element of `state`'s document may still be focused by `autofocus`.
/// That takes a page whose root document has neither processed autofocus nor
/// a focused area of its own, embedders that all are same origin with the
/// document (they share its DOM), no sandbox that withholds automatic
/// features, and no embedder with a target element.
pub(super) fn autofocus_page(
    state: &Rc<V8BindingState>,
) -> Result<Option<Rc<V8BindingState>>, V8BindingError> {
    let mut current = state.clone();
    for _ in 0..64 {
        if !is_frame_document(&current) {
            let dom = current.dom.borrow();
            let document = current.document_root();
            return Ok((!Rc::ptr_eq(&current, state)
                && !dom.autofocus_processed(document)
                && dom
                    .focused()
                    .is_none_or(|node| node == document || node == state.document_root()))
            .then(|| current.clone()));
        }
        let Some((parent, frame)) = embedder(&current) else {
            return Ok(None);
        };
        {
            let dom = parent.dom.borrow();
            if !Rc::ptr_eq(&parent.dom, &state.dom)
                || dom.document_target(parent.document_root())?.is_some()
                || dom
                    .attribute_in_null_namespace(frame, "sandbox")?
                    .is_some_and(|tokens| {
                        !tokens
                            .split_ascii_whitespace()
                            .any(|token| token.eq_ignore_ascii_case("allow-scripts"))
                    })
            {
                return Ok(None);
            }
        }
        current = parent;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(scope: &mut v8::PinScope, source: &str) -> String {
        let source = v8::String::new(scope, source).unwrap();
        let value = v8::Script::compile(scope, source, None)
            .unwrap()
            .run(scope)
            .unwrap();
        value.to_rust_string_lossy(scope)
    }

    const LISTEN: &str = "globalThis.seen=[];addEventListener('focus',()=>seen.push(who+':window:focus'));addEventListener('blur',()=>seen.push(who+':window:blur'));for(const field of document.querySelectorAll('input'))for(const type of ['focus','blur'])field.addEventListener(type,e=>seen.push(who+':'+field.id+':'+type+':'+document.activeElement.tagName));";

    #[test]
    fn focus_between_documents_with_their_own_dom_moves_the_focused_window() {
        super::super::tests::initialize_v8();
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body><input id=own><iframe id=a></iframe></body>")
                .into_runtime()
                .unwrap(),
        ));
        let middle_dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body><input id=mid><iframe id=b></iframe></body>")
                .into_runtime()
                .unwrap(),
        ));
        let inner_dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body><input id=field></body>")
                .into_runtime()
                .unwrap(),
        ));
        let own = dom.borrow().find_by_id("own").unwrap();
        let a = dom.borrow().find_by_id("a").unwrap();
        let b = middle_dom.borrow().find_by_id("b").unwrap();
        let field = inner_dom.borrow().find_by_id("field").unwrap();
        dom.borrow_mut().track_frame_context(a);
        middle_dom.borrow_mut().track_frame_context(b);
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope,&mut isolate);
        // The events one realm recorded since it was last asked.
        macro_rules! seen {
            ($context:expr) => {{
                let scope = &mut v8::ContextScope::new(scope, $context);
                run(scope, "seen.splice(0).join(',')")
            }};
        }
        let root_context = v8::Context::new(scope, Default::default());
        let root = {
            let scope = &mut v8::ContextScope::new(scope, root_context);
            let state = install_generated_bindings(scope, root_context, dom.clone(), RealmId(0), 1)
                .unwrap();
            run(scope, "globalThis.who='root';");
            run(scope, LISTEN);
            state
        };
        let middle_context = v8::Context::new(scope, Default::default());
        let middle = {
            let scope = &mut v8::ContextScope::new(scope, middle_context);
            let state = install_generated_bindings(
                scope,
                middle_context,
                middle_dom.clone(),
                RealmId(1),
                1,
            )
            .unwrap();
            run(scope, "globalThis.who='middle';");
            run(scope, LISTEN);
            state
        };
        let inner_context = v8::Context::new(scope, Default::default());
        let inner = {
            let scope = &mut v8::ContextScope::new(scope, inner_context);
            let state =
                install_generated_bindings(scope, inner_context, inner_dom.clone(), RealmId(2), 1)
                    .unwrap();
            run(scope, "globalThis.who='inner';");
            run(scope, LISTEN);
            state
        };
        middle.set_frame_viewport_parent(&root, a).unwrap();
        inner.set_frame_viewport_parent(&middle, b).unwrap();
        // The root Window holds the focus of a page that never moved it.
        {
            let scope = &mut v8::ContextScope::new(scope, root_context);
            assert!(holds_page_focus(scope, &root));
            assert!(!holds_page_focus(scope, &inner));
            notify_native_control(scope, &root, own, NativeControlNotification::Focus).unwrap();
        }
        assert_eq!(seen!(root_context), "root:own:focus:INPUT");
        // Focus moves into the innermost document: the root's element and
        // Window are told blur, the innermost Window focus before its
        // element, and the Window in between nothing.
        {
            let scope = &mut v8::ContextScope::new(scope, inner_context);
            notify_native_control(scope, &inner, field, NativeControlNotification::Focus).unwrap();
            assert!(holds_page_focus(scope, &inner));
            assert!(!holds_page_focus(scope, &middle));
            assert!(!holds_page_focus(scope, &root));
        }
        assert_eq!(dom.borrow().focused(), Some(a));
        assert_eq!(middle_dom.borrow().focused(), Some(b));
        assert_eq!(inner_dom.borrow().focused(), Some(field));
        assert_eq!(seen!(root_context), "root:own:blur:BODY,root:window:blur");
        assert_eq!(seen!(middle_context), "");
        assert_eq!(
            seen!(inner_context),
            "inner:window:focus,inner:field:focus:INPUT"
        );
        // A system focus change is told to the focused window and its
        // focused element only.
        {
            let scope = &mut v8::ContextScope::new(scope, root_context);
            assert_eq!(system_focus_update(scope, &root, false).unwrap(), 0);
        }
        {
            let scope = &mut v8::ContextScope::new(scope, middle_context);
            assert_eq!(system_focus_update(scope, &middle, false).unwrap(), 0);
        }
        {
            let scope = &mut v8::ContextScope::new(scope, inner_context);
            assert_eq!(system_focus_update(scope, &inner, false).unwrap(), 3);
            assert_eq!(system_focus_update(scope, &inner, true).unwrap(), 3);
        }
        assert_eq!(seen!(root_context), "");
        assert_eq!(seen!(middle_context), "");
        assert_eq!(
            seen!(inner_context),
            "inner:field:blur:INPUT,inner:window:blur,inner:window:focus,inner:field:focus:INPUT"
        );
        // The root takes the focus back: the element in the frame is told
        // blur and is no longer the focused element of its document, its
        // Window is told blur, and the document in between drops its frame
        // element without being told anything.
        {
            let scope = &mut v8::ContextScope::new(scope, root_context);
            notify_native_control(scope, &root, own, NativeControlNotification::Focus).unwrap();
            assert!(holds_page_focus(scope, &root));
        }
        assert_eq!(dom.borrow().focused(), Some(own));
        assert_eq!(middle_dom.borrow().focused(), None);
        assert_eq!(inner_dom.borrow().focused(), None);
        assert_eq!(
            seen!(inner_context),
            "inner:field:blur:BODY,inner:window:blur"
        );
        assert_eq!(seen!(middle_context), "");
        assert_eq!(
            seen!(root_context),
            "root:window:focus,root:own:focus:INPUT"
        );
        // Focusing the frame element focuses the Window inside it; doing it
        // again changes nothing.
        {
            let scope = &mut v8::ContextScope::new(scope, root_context);
            focus_html_element(scope, &root, a, false).unwrap();
            assert!(holds_page_focus(scope, &middle));
            focus_html_element(scope, &root, a, false).unwrap();
        }
        assert_eq!(seen!(root_context), "root:own:blur:BODY,root:window:blur");
        assert_eq!(seen!(middle_context), "middle:window:focus");
        assert_eq!(seen!(inner_context), "");
    }

    #[test]
    fn focus_between_documents_of_one_dom_moves_the_focused_window() {
        super::super::tests::initialize_v8();
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body><input id=own><iframe id=a></iframe></body>")
                .into_runtime()
                .unwrap(),
        ));
        let (own, a, child_document, field) = {
            let mut dom = dom.borrow_mut();
            let own = dom.find_by_id("own").unwrap();
            let a = dom.find_by_id("a").unwrap();
            let child_document = dom.create(NodeKind::Document);
            let field = dom.create_element("input");
            dom.append_child(child_document, field).unwrap();
            dom.set_hosted_document(a, Some(child_document)).unwrap();
            dom.track_frame_context(a);
            (own, a, child_document, field)
        };
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope,&mut isolate);
        // The events one realm recorded since it was last asked.
        macro_rules! seen {
            ($context:expr) => {{
                let scope = &mut v8::ContextScope::new(scope, $context);
                run(scope, "seen.splice(0).join(',')")
            }};
        }
        let root_context = v8::Context::new(scope, Default::default());
        let root = {
            let scope = &mut v8::ContextScope::new(scope, root_context);
            install_generated_bindings(scope, root_context, dom.clone(), RealmId(0), 1).unwrap()
        };
        let child_context = v8::Context::new(scope, Default::default());
        let child = {
            let scope = &mut v8::ContextScope::new(scope, child_context);
            install_generated_bindings_with_root(
                scope,
                child_context,
                dom.clone(),
                RealmId(1),
                1,
                child_document,
            )
            .unwrap()
        };
        child.set_frame_viewport_parent(&root, a).unwrap();
        let listen = "globalThis.seen=[];addEventListener('focus',()=>seen.push('window:focus'));addEventListener('blur',()=>seen.push('window:blur'));";
        for context in [root_context, child_context] {
            let scope = &mut v8::ContextScope::new(scope, context);
            run(scope, listen);
        }
        {
            let scope = &mut v8::ContextScope::new(scope, child_context);
            run(
                scope,
                "for(const type of ['focus','blur'])document.querySelector('input').addEventListener(type,e=>seen.push('field:'+type));",
            );
        }
        {
            let scope = &mut v8::ContextScope::new(scope, child_context);
            notify_native_control(scope, &child, field, NativeControlNotification::Focus).unwrap();
            assert!(holds_page_focus(scope, &child));
        }
        assert_eq!(seen!(root_context), "window:blur");
        assert_eq!(seen!(child_context), "window:focus,field:focus");
        // The embedder focuses its own element: the element in the frame is
        // told blur by its own realm, then the Windows change over.
        {
            let scope = &mut v8::ContextScope::new(scope, root_context);
            notify_native_control(scope, &root, own, NativeControlNotification::Focus).unwrap();
            assert!(holds_page_focus(scope, &root));
        }
        assert_eq!(dom.borrow().focused(), Some(own));
        assert_eq!(seen!(child_context), "field:blur,window:blur");
        assert_eq!(seen!(root_context), "window:focus");
        // The frame element stands for the Window inside it.
        {
            let scope = &mut v8::ContextScope::new(scope, root_context);
            focus_html_element(scope, &root, a, false).unwrap();
            assert!(holds_page_focus(scope, &child));
            assert!(!is_own_focus(scope, &root, Some(a)));
            assert!(is_own_focus(scope, &root, Some(own)));
        }
        assert_eq!(seen!(root_context), "window:blur");
        assert_eq!(seen!(child_context), "window:focus");
        // Blurring the frame element returns the focus to the embedder's
        // own Window; focusing it again gives it back.
        {
            let scope = &mut v8::ContextScope::new(scope, root_context);
            run(scope, "document.getElementById('a').blur()");
            assert!(holds_page_focus(scope, &root));
            focus_html_element(scope, &root, a, false).unwrap();
            assert!(holds_page_focus(scope, &child));
        }
        assert_eq!(dom.borrow().focused(), Some(a));
        assert_eq!(seen!(child_context), "window:blur,window:focus");
        assert_eq!(seen!(root_context), "window:focus,window:blur");
        // A click on content that is not focusable changes nothing inside the
        // focused window and moves the focus to any other clicked document.
        {
            let scope = &mut v8::ContextScope::new(scope, child_context);
            document_clicked(scope, &child, field).unwrap();
            assert!(holds_page_focus(scope, &child));
            document_clicked(scope, &child, own).unwrap();
            assert!(holds_page_focus(scope, &root));
            document_clicked(scope, &root, field).unwrap();
            assert!(holds_page_focus(scope, &child));
        }
        assert_eq!(dom.borrow().focused(), Some(child.document_root()));
        assert_eq!(seen!(child_context), "window:blur,window:focus");
        assert_eq!(seen!(root_context), "window:focus,window:blur");
        // Window.focus() of the embedder takes the focus out of the frame.
        {
            let scope = &mut v8::ContextScope::new(scope, root_context);
            focus_browsing_context(scope, &root).unwrap();
            focus_browsing_context(scope, &root).unwrap();
        }
        assert_eq!(dom.borrow().focused(), Some(root.document_root()));
        assert_eq!(seen!(child_context), "window:blur");
        assert_eq!(seen!(root_context), "window:focus");
    }

    #[test]
    fn focus_below_an_embedder_that_shares_the_dom_reaches_the_embedder_with_its_own() {
        super::super::tests::initialize_v8();
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body><input id=own><iframe id=a></iframe></body>")
                .into_runtime()
                .unwrap(),
        ));
        // A cross-origin frame document and, in its DOM, a same-origin
        // frame document of its own.
        let middle_dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body><iframe id=b></iframe></body>")
                .into_runtime()
                .unwrap(),
        ));
        let own = dom.borrow().find_by_id("own").unwrap();
        let a = dom.borrow().find_by_id("a").unwrap();
        dom.borrow_mut().track_frame_context(a);
        let (b, inner_document, field) = {
            let mut dom = middle_dom.borrow_mut();
            let b = dom.find_by_id("b").unwrap();
            let inner_document = dom.create(NodeKind::Document);
            let field = dom.create_element("input");
            dom.append_child(inner_document, field).unwrap();
            dom.set_hosted_document(b, Some(inner_document)).unwrap();
            dom.track_frame_context(b);
            (b, inner_document, field)
        };
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope,&mut isolate);
        let root_context = v8::Context::new(scope, Default::default());
        let root = {
            let scope = &mut v8::ContextScope::new(scope, root_context);
            install_generated_bindings(scope, root_context, dom.clone(), RealmId(0), 1).unwrap()
        };
        let middle_context = v8::Context::new(scope, Default::default());
        let middle = {
            let scope = &mut v8::ContextScope::new(scope, middle_context);
            install_generated_bindings(scope, middle_context, middle_dom.clone(), RealmId(1), 1)
                .unwrap()
        };
        let inner_context = v8::Context::new(scope, Default::default());
        let inner = {
            let scope = &mut v8::ContextScope::new(scope, inner_context);
            install_generated_bindings_with_root(
                scope,
                inner_context,
                middle_dom.clone(),
                RealmId(2),
                1,
                inner_document,
            )
            .unwrap()
        };
        middle.set_frame_viewport_parent(&root, a).unwrap();
        inner.set_frame_viewport_parent(&middle, b).unwrap();
        {
            let scope = &mut v8::ContextScope::new(scope, inner_context);
            notify_native_control(scope, &inner, field, NativeControlNotification::Focus).unwrap();
            assert!(holds_page_focus(scope, &inner));
            assert!(!holds_page_focus(scope, &middle));
        }
        // The root's frame element took the focus although the document's
        // direct embedder has no focused node of its own to change.
        assert_eq!(dom.borrow().focused(), Some(a));
        assert_eq!(middle_dom.borrow().focused(), Some(field));
        // The root takes the focus back: nothing stays focused in the DOM
        // the focus left.
        {
            let scope = &mut v8::ContextScope::new(scope, root_context);
            notify_native_control(scope, &root, own, NativeControlNotification::Focus).unwrap();
            assert!(holds_page_focus(scope, &root));
        }
        assert_eq!(dom.borrow().focused(), Some(own));
        assert_eq!(middle_dom.borrow().focused(), None);
    }

    #[test]
    fn nested_document_autofocus_needs_an_unfocused_same_dom_page() {
        super::super::tests::initialize_v8();
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body><input id=own><iframe id=a></iframe></body>")
                .into_runtime()
                .unwrap(),
        ));
        let (own, a, child_document) = {
            let mut dom = dom.borrow_mut();
            let own = dom.find_by_id("own").unwrap();
            let a = dom.find_by_id("a").unwrap();
            let child_document = dom.create(NodeKind::Document);
            dom.set_hosted_document(a, Some(child_document)).unwrap();
            dom.track_frame_context(a);
            (own, a, child_document)
        };
        let other_dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body><input id=field></body>")
                .into_runtime()
                .unwrap(),
        ));
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope,&mut isolate);
        let root_context = v8::Context::new(scope, Default::default());
        let root = {
            let scope = &mut v8::ContextScope::new(scope, root_context);
            install_generated_bindings(scope, root_context, dom.clone(), RealmId(0), 1).unwrap()
        };
        let child_context = v8::Context::new(scope, Default::default());
        let child = {
            let scope = &mut v8::ContextScope::new(scope, child_context);
            install_generated_bindings_with_root(
                scope,
                child_context,
                dom.clone(),
                RealmId(1),
                1,
                child_document,
            )
            .unwrap()
        };
        let other_context = v8::Context::new(scope, Default::default());
        let other = {
            let scope = &mut v8::ContextScope::new(scope, other_context);
            install_generated_bindings(scope, other_context, other_dom.clone(), RealmId(2), 1)
                .unwrap()
        };
        // A root document is not a nested one.
        assert!(autofocus_page(&root).unwrap().is_none());
        child.set_frame_viewport_parent(&root, a).unwrap();
        assert!(
            autofocus_page(&child)
                .unwrap()
                .is_some_and(|page| Rc::ptr_eq(&page, &root))
        );
        // A frame document with a DOM of its own is not same origin.
        other.set_frame_viewport_parent(&root, a).unwrap();
        assert!(autofocus_page(&other).unwrap().is_none());
        // A sandbox that withholds scripts withholds automatic features.
        dom.borrow_mut().set_attribute(a, "sandbox", "").unwrap();
        assert!(autofocus_page(&child).unwrap().is_none());
        dom.borrow_mut()
            .set_attribute(a, "sandbox", "allow-scripts allow-same-origin")
            .unwrap();
        assert!(autofocus_page(&child).unwrap().is_some());
        // Something focused in the root document ends autofocus for the page,
        // and so does its processed flag.
        dom.borrow_mut().focus(Some(own)).unwrap();
        assert!(autofocus_page(&child).unwrap().is_none());
        dom.borrow_mut().focus(None).unwrap();
        assert!(autofocus_page(&child).unwrap().is_some());
        let document = root.document_root();
        dom.borrow_mut().set_autofocus_processed(document);
        assert!(autofocus_page(&child).unwrap().is_none());
    }
}
