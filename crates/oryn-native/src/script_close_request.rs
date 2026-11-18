//! Public close admission. The synchronous method sets logical closing only
//! after exact native eligibility; its retained job performs departure later.
use super::*;
use oryn_js::worker_wire::Creator;
/// One record per refused `window.close()`: the refusal is an ordinary
/// successful reply, so nothing else shows why a page stayed open.
fn close_refused(
    source: PageId,
    target: PageId,
    reason: &'static str,
    web_created: Option<bool>,
    history_entries: Option<usize>,
) {
    crate::native_timing::point(
        "script_close_refused",
        serde_json::json!({
            "source_page_id": source.0,
            "page_id": target.0,
            "reason": reason,
            "web_created": web_created,
            "history_entries": history_entries,
            "completion_inferred": false
        }),
    );
}
impl BrowserContext {
    pub(crate) fn request_script_close(
        &self,
        source: PageId,
        creator: &Creator,
        target: PageId,
        expected: Option<crate::browsing_groups::GroupToken>,
    ) -> Result<bool, RuntimeError> {
        if self.script_close_state(source, creator, target, expected)? {
            self.ensure_script_close_runner()?;
            self.inner
                .script_close_admissions
                .lock()
                .map_err(|_| {
                    RuntimeError::ContextService("close admission registry poisoned".into())
                })?
                .record_action_close(source, target)?;
            return Ok(true);
        }
        let target_creator = self.root_navigation_creator(target)?;
        if !self.script_close_familiar(source, creator, target, &target_creator, expected)? {
            close_refused(source, target, "not_familiar", None, None);
            return Ok(false);
        }
        if !self.script_close_sandbox_allowed(source, creator, target, &target_creator)? {
            close_refused(source, target, "sandbox", None, None);
            return Ok(false);
        }
        let web_created = self
            .inner
            .group
            .pages
            .lock()
            .map_err(|_| RuntimeError::ContextService("close page registry poisoned".into()))?
            .get(&target)
            .ok_or(RuntimeError::PageNotFound(target))?
            .created_by_web_content;
        if !web_created {
            let entries = self.wait_script_close_history(target, &target_creator)?;
            if entries != 1 {
                close_refused(source, target, "history", Some(false), Some(entries));
                return Ok(false);
            }
        }
        // Establish runnable custody before publishing sticky closing. A
        // resource failure must leave the target eligible for a later attempt.
        self.ensure_script_close_runner()?;
        let Creator::Window {
            target: source_target,
            document_generation,
            stream_epoch,
        } = creator
        else {
            return Err(RuntimeError::ProtocolViolation(
                "close requires an incumbent Window".into(),
            ));
        };
        self.with_window_worker_creator_pages_checked(
            crate::runtime::CheckedWorkerCreatorPagesInputs {
                page_id: source,
                target: source_target,
                generation: *document_generation,
                epoch: *stream_epoch,
                include_urls: false,
                allow_prerender: false,
                checked_root: Some((target, &target_creator)),
            },
            |_, _, _, pages| {
                let groups = self.inner.group.browsing_groups.lock().map_err(|_| {
                    RuntimeError::ContextService("close group registry poisoned".into())
                })?;
                if !groups.related(source, target, expected) {
                    return Err(RuntimeError::NavigationCancelled);
                }
                if pages
                    .get(&source)
                    .is_some_and(|record| record.hidden_prerender)
                {
                    return Err(RuntimeError::NavigationCancelled);
                }
                let record = pages
                    .get_mut(&target)
                    .ok_or(RuntimeError::PageNotFound(target))?;
                if record.hidden_prerender {
                    return Err(RuntimeError::NavigationCancelled);
                }
                if record.is_closing {
                    self.inner
                        .script_close_admissions
                        .lock()
                        .map_err(|_| {
                            RuntimeError::ContextService("close admission registry poisoned".into())
                        })?
                        .record_action_close(source, target)?;
                    return Ok(true);
                }
                if !record.created_by_web_content {
                    match record
                        .history_projection
                        .as_ref()
                        .and_then(|projection| projection.count(&target_creator))
                    {
                        Some(1) => {}
                        Some(entries) => {
                            close_refused(
                                source,
                                target,
                                "history_at_admission",
                                Some(false),
                                Some(entries),
                            );
                            return Ok(false);
                        }
                        None => {
                            return Err(RuntimeError::ContextService(
                                "history projection changed during close admission; retry required"
                                    .into(),
                            ));
                        }
                    }
                }
                let mut registry = self.inner.script_close_admissions.lock().map_err(|_| {
                    RuntimeError::ContextService("close admission registry poisoned".into())
                })?;
                let (admission, _) = registry.admit(source, creator.clone(), target)?;
                registry.preparing(target, admission.token, target_creator.clone())?;
                record.is_closing = true;
                registry.record_action_close(source, target)?;
                Ok(true)
            },
        )
    }
}
