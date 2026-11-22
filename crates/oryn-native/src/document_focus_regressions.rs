//! Real document bindings and parent-owned foreground selection.
use super::*;

#[tokio::test]
async fn document_has_focus_tracks_foreground_visibility_and_refuses_script_self_raise() {
    let context = Browser::native_test_with_config(BrowserConfig::default()).new_context();
    let first = context.new_page();
    let second = context.new_page();
    first
        .load_html("https://focus.test/one", "<input id=field>")
        .await
        .unwrap();
    second
        .load_html("https://focus.test/two", "<p>Second</p>")
        .await
        .unwrap();
    context.activate_page(first.page_id()).unwrap();
    assert_eq!(
        first.evaluate("String(document.hasFocus())").await.unwrap(),
        "true"
    );
    assert_eq!(
        second
            .evaluate("String(document.hasFocus())")
            .await
            .unwrap(),
        "false"
    );
    context.activate_page(second.page_id()).unwrap();
    assert_eq!(
        first.evaluate("String(document.hasFocus())").await.unwrap(),
        "false"
    );
    assert_eq!(
        second
            .evaluate("String(document.hasFocus())")
            .await
            .unwrap(),
        "true"
    );
    // A root document cannot raise its own page over the active one.
    first.evaluate("window.focus()").await.unwrap();
    assert_eq!(context.active_page().unwrap().page_id(), second.page_id());
    assert_eq!(
        first.evaluate("String(document.hasFocus())").await.unwrap(),
        "false"
    );
    assert_eq!(
        second
            .evaluate("String(document.hasFocus())")
            .await
            .unwrap(),
        "true"
    );
    context.activate_page(first.page_id()).unwrap();
    assert_eq!(
        first.evaluate("String(document.hasFocus())").await.unwrap(),
        "true"
    );
    context
        .webdriver_set_visibility(first.page_id(), true)
        .unwrap();
    assert_eq!(
        first.evaluate("String(document.hasFocus())").await.unwrap(),
        "false"
    );
    context
        .webdriver_set_visibility(first.page_id(), false)
        .unwrap();
    assert_eq!(
        first.evaluate("String(document.hasFocus())").await.unwrap(),
        "true"
    );
    first.evaluate("globalThis.oldFrame=document.createElement('iframe');document.body.append(oldFrame);globalThis.oldWindow=oldFrame.contentWindow;oldFrame.remove()").await.unwrap();
    context.activate_page(second.page_id()).unwrap();
    first.evaluate("oldWindow.focus()").await.unwrap();
    assert_eq!(context.active_page().unwrap().page_id(), second.page_id());
    assert_eq!(
        second
            .evaluate("String(document.hasFocus())")
            .await
            .unwrap(),
        "true"
    );
    first.close().await.unwrap();
    second.close().await.unwrap();
}

#[tokio::test]
async fn document_has_focus_nested_siblings_and_detached_receivers() {
    let context = Browser::native_test_with_config(BrowserConfig::default()).new_context();
    let page = context.new_page();
    page.load_html("https://focus.test/frames", r#"<iframe id=a srcdoc="<input id=x>"></iframe><iframe id=b srcdoc="<input id=y>"></iframe>"#).await.unwrap();
    context.activate_page(page.page_id()).unwrap();
    assert_eq!(page.evaluate(r#"globalThis.a=document.getElementById('a');globalThis.b=document.getElementById('b'); a.contentWindow.focus(); [document.hasFocus(),a.contentDocument.hasFocus(),b.contentDocument.hasFocus()].join('|')"#).await.unwrap(), "true|true|false");
    assert_eq!(page.evaluate(r#"b.contentWindow.focus(); [document.hasFocus(),a.contentDocument.hasFocus(),b.contentDocument.hasFocus()].join('|')"#).await.unwrap(), "true|false|true");
    assert_eq!(page.evaluate(r#"globalThis.oldFocusDoc=b.contentDocument; b.remove(); String(Document.prototype.hasFocus.call(oldFocusDoc))"#).await.unwrap(), "false");
    assert_eq!(page.evaluate(r#"String(Document.prototype.hasFocus.call(document.implementation.createHTMLDocument('inert')))"#).await.unwrap(), "false");
    assert_eq!(
        page.evaluate(r#"try {Document.prototype.hasFocus.call({}); 'bad'} catch(e) {e.name}"#)
            .await
            .unwrap(),
        "TypeError"
    );
    page.close().await.unwrap();
}

#[test]
fn document_focus_parent_rejects_parked_and_retired_authority() {
    use oryn_js::{
        message_wire::{MessageRequest, WindowTarget},
        platform_control::{Request, Response},
        worker_wire::Creator,
    };
    let context = Browser::in_process_with_config(BrowserConfig::default()).new_context();
    let page = context.new_page();
    let id = page.page_id();
    context
        .install_document_security(id, "https://focus.test/one".into(), &[])
        .unwrap();
    context
        .handle_message_wire(
            id,
            MessageRequest::RegisterRootDocument {
                document_generation: 1,
                stream_epoch: 0,
            },
        )
        .unwrap();
    context.activate_page(id).unwrap();
    let creator = Creator::Window {
        target: WindowTarget::Root,
        document_generation: 1,
        stream_epoch: 0,
    };
    assert!(matches!(
        context
            .native_platform_query(id, creator.clone(), Request::DocumentFocus)
            .unwrap(),
        Response::DocumentFocus { focused: true }
    ));
    let token = context
        .inner
        .group
        .messages
        .lock()
        .unwrap()
        .park_document_authority(id.0, 1, 0)
        .unwrap();
    assert!(matches!(
        context
            .native_platform_query(id, creator.clone(), Request::DocumentFocus)
            .unwrap(),
        Response::WindowSuspended
    ));
    context
        .inner
        .group
        .messages
        .lock()
        .unwrap()
        .discard_parked_document(id.0, &token)
        .unwrap();
    assert!(matches!(
        context
            .native_platform_query(id, creator, Request::DocumentFocus)
            .unwrap(),
        Response::WindowRetired
    ));
}

#[test]
fn system_focus_follows_the_foreground_through_popup_open_and_close() {
    use oryn_js::{
        message_wire::{MessageRequest, WindowTarget},
        platform_control::{Request, Response},
        worker_wire::Creator,
    };
    let context = Browser::in_process_with_config(BrowserConfig::default()).new_context();
    // Registered first: the page a closed popup would fall back to if its
    // opener were not preferred.
    let bystander = context.new_page().page_id();
    let opener = context.new_page().page_id();
    context
        .install_document_security(opener, "https://focus.test/outer".into(), &[])
        .unwrap();
    context
        .handle_message_wire(
            opener,
            MessageRequest::RegisterRootDocument {
                document_generation: 1,
                stream_epoch: 0,
            },
        )
        .unwrap();
    let creator = Creator::Window {
        target: WindowTarget::Root,
        document_generation: 1,
        stream_epoch: 0,
    };
    // WindowState carries the DocumentFocus answer, so a worker poll learns
    // its own page's system focus without a further request.
    let system_focus = |page: PageId, creator: &Creator| {
        let Response::WindowState { focused, .. } = context
            .native_platform_query(page, creator.clone(), Request::WindowState)
            .unwrap()
        else {
            panic!("window state");
        };
        let Response::DocumentFocus { focused: document } = context
            .native_platform_query(page, creator.clone(), Request::DocumentFocus)
            .unwrap()
        else {
            panic!("document focus");
        };
        assert_eq!(focused, document);
        focused
    };
    assert_eq!(*context.inner.group.active.lock().unwrap(), Some(opener));
    assert!(system_focus(opener, &creator));
    // The foreground page opens a popup: the popup takes system focus.
    let popup = context
        .new_popup_from_creator(opener, &creator)
        .unwrap()
        .page_id();
    let popup_creator = context.native_initial_document_creator(popup).unwrap();
    assert_eq!(*context.inner.group.active.lock().unwrap(), Some(popup));
    assert!(!system_focus(opener, &creator));
    assert!(system_focus(popup, &popup_creator));
    // Closing it returns system focus to the live opener, not to the first
    // open page of the group.
    assert!(context.inner.group.close(popup));
    assert_eq!(*context.inner.group.active.lock().unwrap(), Some(opener));
    assert!(system_focus(opener, &creator));
    // The driver moving the foreground is reported the same way.
    context.activate_page(bystander).unwrap();
    assert!(!system_focus(opener, &creator));
    context.activate_page(opener).unwrap();
    assert!(system_focus(opener, &creator));
}

#[tokio::test]
async fn system_focus_loss_and_return_fire_blur_and_focus_on_the_focused_frame_element() {
    let context = Browser::native_test_with_config(BrowserConfig::default()).new_context();
    let outer = context.new_page();
    let other = context.new_page();
    outer
        .load_html(
            "https://focus.test/outer",
            r#"<iframe id=inner srcdoc="<input id=field>"></iframe>"#,
        )
        .await
        .unwrap();
    other
        .load_html("https://focus.test/other", "<p>Other</p>")
        .await
        .unwrap();
    context.activate_page(outer.page_id()).unwrap();
    assert_eq!(
        outer
            .evaluate(
                r#"globalThis.seen=[];globalThis.inner=document.getElementById('inner');globalThis.field=inner.contentDocument.getElementById('field');
                for(const type of ['focus','blur'])field.addEventListener(type,()=>seen.push('field:'+type));
                inner.contentWindow.addEventListener('blur',()=>seen.push('inner:blur'));inner.contentWindow.addEventListener('focus',()=>seen.push('inner:focus'));
                addEventListener('blur',()=>seen.push('outer:blur'));addEventListener('focus',()=>seen.push('outer:focus'));
                field.focus();seen.splice(0);
                [document.hasFocus(),inner.contentDocument.hasFocus(),inner.contentDocument.activeElement===field].join('|')"#
            )
            .await
            .unwrap(),
        "true|true|true"
    );
    // Another page takes system focus: every frame reports no focus, the
    // focused element stays focused in its document and receives blur, and
    // so does the focused window, the Window of its document. The embedder
    // is not the focused window of the page and hears nothing.
    context.activate_page(other.page_id()).unwrap();
    let mut lost = String::new();
    for _ in 0..40 {
        lost = outer
            .evaluate("[document.hasFocus(),inner.contentDocument.hasFocus(),inner.contentDocument.activeElement===field,seen.filter(entry=>entry.endsWith(':blur')).sort().join(',')].join('|')")
            .await
            .unwrap();
        if lost.contains("field:blur") && lost.contains("inner:blur") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(lost, "false|false|true|field:blur,inner:blur");
    // System focus returns: the same element receives focus again.
    outer.evaluate("seen.splice(0)").await.unwrap();
    context.activate_page(outer.page_id()).unwrap();
    let mut regained = String::new();
    for _ in 0..40 {
        regained = outer
            .evaluate("[document.hasFocus(),inner.contentDocument.hasFocus(),inner.contentDocument.activeElement===field,seen.filter(entry=>entry.endsWith(':focus')).sort().join(',')].join('|')")
            .await
            .unwrap();
        if regained.contains("inner:focus") && regained.contains("field:focus") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(regained, "true|true|true|field:focus,inner:focus");
    outer.close().await.unwrap();
    other.close().await.unwrap();
}
