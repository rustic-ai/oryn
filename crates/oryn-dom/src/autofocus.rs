//! HTML autofocus candidates. An element is recorded when it becomes
//! connected while carrying `autofocus` (parser or script insertion); the
//! rendering step of its document flushes the list. A document without such
//! an element records nothing, and nothing here walks a tree.
use super::*;

/// Recorded identities are not leases. Recording dedupes, and beyond this
/// bound drops identities that can no longer be flushed, then the oldest.
/// HTML names no bound; a page cannot reach it with live candidates unless
/// it connects this many autofocus elements between two rendering steps.
const MAX_CANDIDATES: usize = 256;

impl DomRuntime {
    /// Called for each node that becomes connected. A node without the
    /// attribute costs one attribute-list lookup. An attribute added after
    /// insertion is not an insertion and records nothing.
    pub(super) fn note_autofocus_candidate(&mut self, node: NodeId) {
        let Ok(record) = self.arena.get(node) else {
            return;
        };
        if !record.attributes.contains_null("autofocus")
            || !matches!(record.kind, NodeKind::Element { .. })
        {
            return;
        }
        if record
            .owner_document
            .is_some_and(|document| self.autofocus_processed.contains(&document))
        {
            return;
        }
        // HTML: remove the element from the candidates, then append it.
        self.autofocus_candidates
            .retain(|candidate| *candidate != node);
        if self.autofocus_candidates.len() >= MAX_CANDIDATES {
            let (arena, connected) = (&self.arena, &self.connected);
            self.autofocus_candidates
                .retain(|candidate| connected.contains(candidate) && arena.get(*candidate).is_ok());
            if self.autofocus_candidates.len() >= MAX_CANDIDATES {
                self.autofocus_candidates.remove(0);
            }
        }
        self.autofocus_candidates.push(node);
    }

    /// Whether a rendering step of `document` has autofocus work: its
    /// processed flag is unset and a recorded candidate belongs to it. For a
    /// runtime that never saw an `autofocus` element this is one emptiness test.
    pub fn has_autofocus_candidates(&self, document: NodeId) -> bool {
        !self.autofocus_candidates.is_empty()
            && !self.autofocus_processed.contains(&document)
            && self
                .autofocus_candidates
                .iter()
                .any(|node| self.arena.node_document(*node).ok().flatten() == Some(document))
    }

    pub fn autofocus_processed(&self, document: NodeId) -> bool {
        self.autofocus_processed.contains(&document)
    }

    /// Whether a candidate is recorded for any document of this runtime.
    /// One emptiness test; it does not say which document would flush it.
    pub fn autofocus_candidates_recorded(&self) -> bool {
        !self.autofocus_candidates.is_empty()
    }

    /// Set the document's autofocus processed flag and empty its candidates.
    /// Later insertions into this document record nothing.
    pub fn set_autofocus_processed(&mut self, document: NodeId) {
        let arena = &self.arena;
        self.autofocus_processed
            .retain(|known| arena.get(*known).is_ok());
        self.autofocus_processed.insert(document);
        self.autofocus_candidates.retain(|node| {
            arena
                .node_document(*node)
                .is_ok_and(|owner| owner != Some(document))
        });
    }

    /// Remove this document's candidates and return, in recording order,
    /// those still connected in its document tree (not a shadow tree).
    /// Candidates of other documents stay; dead identities are dropped.
    pub fn take_autofocus_candidates(&mut self, document: NodeId) -> Vec<NodeId> {
        let mut taken = Vec::new();
        for node in std::mem::take(&mut self.autofocus_candidates) {
            match self.arena.node_document(node) {
                Ok(Some(owner)) if owner == document => {
                    if self.connected.contains(&node)
                        && self
                            .control_tree_root(node)
                            .is_ok_and(|root| root == document)
                    {
                        taken.push(node);
                    }
                }
                Ok(_) => self.autofocus_candidates.push(node),
                Err(_) => {}
            }
        }
        taken
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(source: &str) -> DomRuntime {
        crate::html::parse(source).into_runtime().unwrap()
    }

    #[test]
    fn document_without_autofocus_records_nothing_for_parse_insertion_or_attribute_change() {
        let mut dom = parsed("<body id=body><input id=a><p>text</p></body>");
        let document = dom.document();
        assert!(dom.autofocus_candidates.is_empty());
        assert!(!dom.has_autofocus_candidates(document));
        let body = dom.find_by_id("body").unwrap();
        for _ in 0..8 {
            let child = dom.create_element("input");
            dom.append_child(body, child).unwrap();
        }
        // The attribute is processed at insertion only: adding it to a
        // connected element, or to a detached one, records nothing.
        let a = dom.find_by_id("a").unwrap();
        dom.set_attribute(a, "autofocus", "").unwrap();
        let detached = dom.create_element("input");
        dom.set_attribute(detached, "autofocus", "").unwrap();
        assert!(dom.autofocus_candidates.is_empty());
        assert!(!dom.autofocus_candidates_recorded());
        assert!(!dom.has_autofocus_candidates(document));
        assert!(dom.take_autofocus_candidates(document).is_empty());
    }

    #[test]
    fn parser_and_script_insertions_are_recorded_in_order_and_flushed_once() {
        let mut dom = parsed(
            "<body id=body><input id=a autofocus><div><button id=b autofocus></button></div></body>",
        );
        let document = dom.document();
        let body = dom.find_by_id("body").unwrap();
        let a = dom.find_by_id("a").unwrap();
        let b = dom.find_by_id("b").unwrap();
        assert_eq!(dom.autofocus_candidates, vec![a, b]);
        assert!(dom.autofocus_candidates_recorded());
        assert!(dom.has_autofocus_candidates(document));
        // A subtree insertion records its autofocus descendants.
        let wrapper = dom.create_element("div");
        let c = dom.create_element("input");
        dom.set_attribute(c, "autofocus", "").unwrap();
        dom.append_child(wrapper, c).unwrap();
        assert_eq!(dom.autofocus_candidates, vec![a, b]);
        dom.append_child(body, wrapper).unwrap();
        assert_eq!(dom.autofocus_candidates, vec![a, b, c]);
        // Reinsertion moves the element to the end; a removed candidate is
        // not returned by the flush. Native leases keep the test's detached
        // nodes alive independently of the removal journal.
        dom.retain_native(a).unwrap();
        dom.retain_native(c).unwrap();
        dom.append_child(body, a).unwrap();
        assert_eq!(dom.autofocus_candidates, vec![b, c, a]);
        dom.remove_child(wrapper, c).unwrap();
        assert_eq!(dom.take_autofocus_candidates(document), vec![b, a]);
        assert!(dom.autofocus_candidates.is_empty());
        assert!(!dom.has_autofocus_candidates(document));
        // The flag is still unset: a later insertion is a new candidate.
        dom.append_child(body, c).unwrap();
        assert!(dom.has_autofocus_candidates(document));
        dom.set_autofocus_processed(document);
        assert!(dom.autofocus_processed(document));
        assert!(dom.autofocus_candidates.is_empty());
        dom.append_child(body, a).unwrap();
        assert!(dom.autofocus_candidates.is_empty());
        assert!(!dom.has_autofocus_candidates(document));
    }

    #[test]
    fn recording_is_bounded() {
        let mut dom = parsed("<body id=body></body>");
        let body = dom.find_by_id("body").unwrap();
        let mut nodes = Vec::new();
        for _ in 0..MAX_CANDIDATES + 2 {
            let node = dom.create_element("input");
            dom.set_attribute(node, "autofocus", "").unwrap();
            dom.append_child(body, node).unwrap();
            nodes.push(node);
        }
        assert_eq!(dom.autofocus_candidates.len(), MAX_CANDIDATES);
        assert_eq!(dom.autofocus_candidates[0], nodes[2]);
        assert_eq!(dom.autofocus_candidates.last(), nodes.last());
    }
}
