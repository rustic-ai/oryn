//! Script focus consumes a live caller and native relationship in one admission.
use super::*;
use oryn_js::worker_wire::Creator;
/// What a script `focus()` on a Window of page `target`, called from a
/// document of page `source`, does to the active page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScriptFocus {
    /// `target` is already the live active page: nothing changes, and the
    /// caller may go on to move focus inside that page.
    AlreadyActive,
    /// `target` becomes the active page.
    Raise,
    /// The active page stays where it is. Not an error.
    Refused,
}
/// The active page changes through script only when the page the user is in
/// hands the foreground to a page it opened: `source` must be the opener of
/// `target` and must itself be the live active page. A page never raises
/// itself (root or frame document), a popup never raises its opener, and two
/// pages that merely share a browsing context group never raise each other.
fn script_focus(
    source: PageId,
    target: PageId,
    target_opener: Option<PageId>,
    live_active: Option<PageId>,
) -> ScriptFocus {
    if live_active == Some(target) {
        ScriptFocus::AlreadyActive
    } else if source != target && target_opener == Some(source) && live_active == Some(source) {
        ScriptFocus::Raise
    } else {
        ScriptFocus::Refused
    }
}
impl BrowserContext {
    /// `Ok(true)` when `target` is the active page after the call: it was
    /// already, or `script_focus` admitted the raise. `Ok(false)` when the
    /// raise is refused without being an error: nothing is changed and no
    /// lifecycle event is published. An `Activated` event is published only
    /// when the active page actually changed.
    pub(crate) fn activate_page_from_creator(
        &self,
        source: PageId,
        creator: &Creator,
        target: PageId,
        expected: Option<crate::browsing_groups::GroupToken>,
    ) -> Result<bool, RuntimeError> {
        let Creator::Window {
            target: owner,
            document_generation,
            stream_epoch,
        } = creator
        else {
            return Err(RuntimeError::ProtocolViolation(
                "focus requires a Window creator".into(),
            ));
        };
        let admission = self.with_window_worker_creator_pages(
            crate::runtime::WorkerCreatorPagesInputs {
                page_id: source,
                target: owner,
                generation: *document_generation,
                epoch: *stream_epoch,
                include_urls: false,
                allow_prerender: false,
            },
            |_, _, _, pages| {
                if !pages
                    .get(&target)
                    .is_some_and(|record| record.is_live() && !record.hidden_prerender)
                {
                    return Err(RuntimeError::PageNotFound(target));
                }
                let groups = self.inner.group.browsing_groups.lock().map_err(|_| {
                    RuntimeError::ContextService("browsing group lock poisoned".into())
                })?;
                if !groups.related(source, target, expected) {
                    return Err(RuntimeError::ProtocolViolation(
                        "focus target relationship retired".into(),
                    ));
                }
                let mut active = self.inner.group.active.lock().map_err(|_| {
                    RuntimeError::ContextService("active page lock poisoned".into())
                })?;
                let live_active = (*active).filter(|current| {
                    pages
                        .get(current)
                        .is_some_and(|record| record.is_live() && !record.hidden_prerender)
                });
                let target_opener = pages
                    .get(&target)
                    .and_then(|record| record.descriptor.page.opener_page_id);
                let admission = script_focus(source, target, target_opener, live_active);
                if admission != ScriptFocus::Raise {
                    return Ok(admission);
                }
                for record in pages.values_mut() {
                    record.descriptor.active = record.descriptor.page.page_id == target;
                    if record.descriptor.active
                        && record.descriptor.status == PageStatus::AttentionRequired
                    {
                        record.descriptor.status = PageStatus::Open;
                    }
                }
                *active = Some(target);
                Ok(ScriptFocus::Raise)
            },
        )?;
        match admission {
            ScriptFocus::AlreadyActive => return Ok(true),
            ScriptFocus::Refused => return Ok(false),
            ScriptFocus::Raise => {}
        }
        // A raise is admitted only from the live active page, so `source` is
        // the page that just lost system focus.
        self.inner
            .group
            .wake_system_focus([Some(source), Some(target)]);
        self.inner
            .group
            .push_event(PageLifecycleEvent::Activated { page_id: target });
        self.record_context_diagnostic(ContextEvent::PageLifecycle {
            event: PageLifecycleEvent::Activated { page_id: target },
        });
        Ok(true)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use oryn_js::message_wire::{MessageRequest as Q, WindowTarget as T};
    #[test]
    fn focus_rejects_retired_and_forged_callers_before_mutating_active_page() {
        let context = Browser::in_process_with_config(BrowserConfig::default()).new_context();
        let page = context.new_page();
        let id = page.page_id();
        context
            .install_document_security(id, "https://focus.test/".into(), &[])
            .unwrap();
        context
            .handle_message_wire(
                id,
                Q::RegisterRootDocument {
                    document_generation: 1,
                    stream_epoch: 0,
                },
            )
            .unwrap();
        let creator = Creator::Window {
            target: T::Root,
            document_generation: 1,
            stream_epoch: 0,
        };
        context
            .activate_page_from_creator(id, &creator, id, None)
            .unwrap();
        let active = *context.inner.group.active.lock().unwrap();
        let foreign = Creator::Window {
            target: T::Frame("f".repeat(64)),
            document_generation: 1,
            stream_epoch: 0,
        };
        assert!(
            context
                .activate_page_from_creator(id, &foreign, id, None)
                .is_err()
        );
        context
            .handle_message_wire(
                id,
                Q::RegisterRootDocument {
                    document_generation: 2,
                    stream_epoch: 0,
                },
            )
            .unwrap();
        assert!(
            context
                .activate_page_from_creator(id, &creator, id, None)
                .is_err()
        );
        assert_eq!(*context.inner.group.active.lock().unwrap(), active);
        let current = Creator::Window {
            target: T::Root,
            document_generation: 2,
            stream_epoch: 0,
        };
        let other_context = Browser::in_process_with_config(BrowserConfig::default()).new_context();
        let other = other_context.new_page();
        let other_id = other.page_id();
        other_context
            .install_document_security(other_id, "https://other.test/".into(), &[])
            .unwrap();
        let unrelated = other_context
            .native_window_group(other_id, other_id, None)
            .unwrap()
            .0;
        assert!(unrelated.is_some());
        assert!(
            context
                .activate_page_from_creator(id, &current, id, unrelated)
                .is_err()
        );
        assert!(
            context
                .activate_page_from_creator(id, &current, PageId(u64::MAX), None)
                .is_err()
        );
        assert_eq!(*context.inner.group.active.lock().unwrap(), active);
    }
    #[test]
    fn only_the_active_opener_raises_a_page_through_script() {
        use ScriptFocus::{AlreadyActive, Raise, Refused};
        let (opener, popup, other) = (PageId(7), PageId(8), PageId(9));
        // The active opener focuses the popup it opened.
        assert_eq!(
            script_focus(opener, popup, Some(opener), Some(opener)),
            Raise
        );
        // The opener is not the active page (another page is, or none is).
        assert_eq!(
            script_focus(opener, popup, Some(opener), Some(other)),
            Refused
        );
        assert_eq!(script_focus(opener, popup, Some(opener), None), Refused);
        // A popup does not raise its opener, active or not.
        assert_eq!(script_focus(popup, opener, None, Some(popup)), Refused);
        assert_eq!(script_focus(popup, opener, None, Some(other)), Refused);
        // A page does not raise itself, whether or not it has an opener.
        assert_eq!(
            script_focus(popup, popup, Some(opener), Some(opener)),
            Refused
        );
        assert_eq!(script_focus(opener, opener, None, Some(popup)), Refused);
        assert_eq!(script_focus(opener, opener, None, None), Refused);
        // The active page does not raise a page it did not open.
        assert_eq!(
            script_focus(other, popup, Some(opener), Some(other)),
            Refused
        );
        assert_eq!(script_focus(other, popup, None, Some(other)), Refused);
        // Nothing to raise when the target is already the active page.
        assert_eq!(
            script_focus(popup, popup, Some(opener), Some(popup)),
            AlreadyActive
        );
        assert_eq!(
            script_focus(opener, popup, Some(opener), Some(popup)),
            AlreadyActive
        );
        assert_eq!(
            script_focus(popup, opener, None, Some(opener)),
            AlreadyActive
        );
    }
    #[test]
    fn root_document_cannot_raise_its_own_page_over_another_active_page() {
        let context = Browser::in_process_with_config(BrowserConfig::default()).new_context();
        let page = context.new_page();
        let id = page.page_id();
        context
            .install_document_security(id, "https://focus.test/".into(), &[])
            .unwrap();
        context
            .handle_message_wire(
                id,
                Q::RegisterRootDocument {
                    document_generation: 1,
                    stream_epoch: 0,
                },
            )
            .unwrap();
        let creator = Creator::Window {
            target: T::Root,
            document_generation: 1,
            stream_epoch: 0,
        };
        let other = context.new_page();
        assert_eq!(
            *context.inner.group.active.lock().unwrap(),
            Some(other.page_id())
        );
        assert!(
            !context
                .activate_page_from_creator(id, &creator, id, None)
                .unwrap()
        );
        assert_eq!(
            *context.inner.group.active.lock().unwrap(),
            Some(other.page_id())
        );
        assert!(!context.page_events().iter().any(
            |event| matches!(event, PageLifecycleEvent::Activated { page_id } if *page_id == id)
        ));
        // Once the driver made the page active, its own focus() is admitted
        // as a no-op and publishes nothing further.
        context.activate_page(id).unwrap();
        let events = context.page_events().len();
        assert!(
            context
                .activate_page_from_creator(id, &creator, id, None)
                .unwrap()
        );
        assert_eq!(*context.inner.group.active.lock().unwrap(), Some(id));
        assert_eq!(context.page_events().len(), events);
    }
    #[test]
    fn active_opener_raises_its_popup_and_an_inactive_opener_does_not() {
        let context = Browser::in_process_with_config(BrowserConfig::default()).new_context();
        let page = context.new_page();
        let id = page.page_id();
        context
            .install_document_security(id, "https://focus.test/".into(), &[])
            .unwrap();
        context
            .handle_message_wire(
                id,
                Q::RegisterRootDocument {
                    document_generation: 1,
                    stream_epoch: 0,
                },
            )
            .unwrap();
        let creator = Creator::Window {
            target: T::Root,
            document_generation: 1,
            stream_epoch: 0,
        };
        let popup = context.new_popup(id, None).page_id();
        let other = context.new_page().page_id();
        // Another page is active: the opener cannot hand over a foreground
        // it does not hold.
        assert!(
            !context
                .activate_page_from_creator(id, &creator, popup, None)
                .unwrap()
        );
        assert_eq!(*context.inner.group.active.lock().unwrap(), Some(other));
        context.activate_page(id).unwrap();
        assert!(
            context
                .activate_page_from_creator(id, &creator, popup, None)
                .unwrap()
        );
        assert_eq!(*context.inner.group.active.lock().unwrap(), Some(popup));
        let pages = context.pages();
        let raised = pages
            .iter()
            .find(|entry| entry.page.page_id == popup)
            .unwrap();
        assert!(raised.active);
        assert_eq!(raised.status, PageStatus::Open);
        assert!(
            pages
                .iter()
                .all(|entry| entry.active == (entry.page.page_id == popup))
        );
        assert!(context.page_events().iter().any(
            |event| matches!(event, PageLifecycleEvent::Activated { page_id } if *page_id == popup)
        ));
    }
    #[test]
    fn focus_wire_rejects_legacy_page_only_authority() {
        assert!(serde_json::from_value::<crate::context_service::ContextServiceRequest>(serde_json::json!({"operation":"activate_page","source_page_id":1,"target_page_id":2})).is_err());
    }
}
