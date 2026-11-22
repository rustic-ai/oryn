//! Engine-neutral state shared by generated V8 DOM bindings.
//!
//! V8 objects carry only [`WrapperId`] values. Resolution revalidates the
//! realm, document generation, node generation, and interface brand before a
//! behavioral implementation can touch the Rust DOM.

use std::collections::{BTreeMap, VecDeque};

use oryn_dom::{ArenaId, DomError, DomRuntime, NodeId, NodeKind, NodeRef};
use serde::{Deserialize, Serialize};

use crate::realm::RealmId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct WrapperId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterfaceBrand {
    EventTarget,
    Node,
    Document,
    Element,
    HtmlElement,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WrapperMetadata {
    pub id: WrapperId,
    pub arena: ArenaId,
    pub node: NodeId,
    pub realm: RealmId,
    pub document_generation: u64,
    pub brand: InterfaceBrand,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum BindingError {
    #[error("wrapper identity space exhausted")]
    IdentityExhausted,
    #[error("unknown or collected JavaScript wrapper {0:?}")]
    UnknownWrapper(WrapperId),
    #[error("wrapper belongs to realm {actual:?}, not {expected:?}")]
    WrongRealm { expected: RealmId, actual: RealmId },
    #[error("wrapper belongs to document generation {actual}, not {expected}")]
    StaleDocument { expected: u64, actual: u64 },
    #[error("wrapper has interface brand {actual:?}, not {expected:?}")]
    WrongBrand {
        expected: InterfaceBrand,
        actual: InterfaceBrand,
    },
    #[error(transparent)]
    Dom(#[from] DomError),
}

#[derive(Debug, Default)]
pub struct WrapperRegistry {
    next_id: u64,
    by_identity: BTreeMap<(ArenaId, RealmId, NodeId), WrapperId>,
    wrappers: BTreeMap<WrapperId, WrapperMetadata>,
    pending_release: VecDeque<WrapperId>,
}

impl WrapperRegistry {
    pub fn get_or_create(
        &mut self,
        dom: &mut DomRuntime,
        realm: RealmId,
        document_generation: u64,
        node: NodeId,
        brand: InterfaceBrand,
    ) -> Result<WrapperId, BindingError> {
        validate_node_brand(dom, node, brand)?;
        let identity = (dom.arena().id(), realm, node);
        if let Some(wrapper) = self.by_identity.get(&identity) {
            let wrapper = *wrapper;
            let metadata = self
                .wrappers
                .get(&wrapper)
                .ok_or(BindingError::UnknownWrapper(wrapper))?;
            if metadata.document_generation != document_generation {
                return Err(BindingError::StaleDocument {
                    expected: document_generation,
                    actual: metadata.document_generation,
                });
            }
            // A weak callback for an earlier V8 object may already be queued
            // when the same Rust node is wrapped again. The replacement is a
            // live lease and must cancel that stale release notification.
            self.cancel_weak_release(wrapper);
            return Ok(wrapper);
        }
        let next_id = self
            .next_id
            .checked_add(1)
            .ok_or(BindingError::IdentityExhausted)?;
        dom.retain_wrapper(node)?;
        let id = WrapperId(self.next_id);
        self.next_id = next_id;
        self.by_identity.insert(identity, id);
        self.wrappers.insert(
            id,
            WrapperMetadata {
                id,
                arena: dom.arena().id(),
                node,
                realm,
                document_generation,
                brand,
            },
        );
        Ok(id)
    }

    pub fn resolve(
        &self,
        dom: &DomRuntime,
        wrapper: WrapperId,
        expected_realm: RealmId,
        expected_document_generation: u64,
        expected_brand: InterfaceBrand,
    ) -> Result<NodeId, BindingError> {
        let metadata = self
            .wrappers
            .get(&wrapper)
            .ok_or(BindingError::UnknownWrapper(wrapper))?;
        if metadata.realm != expected_realm {
            return Err(BindingError::WrongRealm {
                expected: expected_realm,
                actual: metadata.realm,
            });
        }
        if metadata.document_generation != expected_document_generation {
            return Err(BindingError::StaleDocument {
                expected: expected_document_generation,
                actual: metadata.document_generation,
            });
        }
        if !brand_inherits(metadata.brand, expected_brand) {
            return Err(BindingError::WrongBrand {
                expected: expected_brand,
                actual: metadata.brand,
            });
        }
        dom.arena().resolve(NodeRef {
            arena: metadata.arena,
            node: metadata.node,
        })?;
        Ok(metadata.node)
    }

    /// Called from a V8 weak callback. The callback itself performs no DOM
    /// mutation; leases are released at the next safe scheduler checkpoint.
    /// Observe deferred finalizers without consuming their retained DOM leases.
    pub fn has_pending_weak_releases(&self) -> bool {
        !self.pending_release.is_empty()
    }

    pub fn enqueue_weak_release(&mut self, wrapper: WrapperId) {
        self.pending_release.push_back(wrapper);
    }

    pub fn cancel_weak_release(&mut self, wrapper: WrapperId) {
        self.pending_release.retain(|queued| *queued != wrapper);
    }

    #[cfg(feature = "v8-host")]
    pub(crate) fn cancel_live_weak_releases(
        &mut self,
        live: &std::collections::BTreeSet<WrapperId>,
    ) {
        self.pending_release.retain(|queued| !live.contains(queued));
    }

    pub fn process_weak_releases(&mut self, dom: &mut DomRuntime) -> Result<usize, BindingError> {
        let pending = std::mem::take(&mut self.pending_release);
        let arena = dom.arena().id();
        // One lease per wrapper, however often its finalizer was queued.
        let mut queued = std::collections::BTreeSet::new();
        let mut batch = Vec::new();
        for id in pending {
            let Some(metadata) = self.wrappers.get(&id).copied() else {
                continue;
            };
            if metadata.arena != arena {
                self.pending_release.push_back(id);
                continue;
            }
            if queued.insert(id) {
                batch.push(metadata);
            }
        }
        // The runtime releases every lease before it looks for unreachable
        // trees, so the walk from all leases that a tree holding a Document
        // needs runs once for the batch, not once per collected wrapper.
        let nodes = batch
            .iter()
            .map(|metadata| metadata.node)
            .collect::<Vec<_>>();
        let (released, result) = dom.release_wrappers(&nodes);
        for metadata in &batch[..released] {
            self.wrappers.remove(&metadata.id);
            self.by_identity
                .remove(&(metadata.arena, metadata.realm, metadata.node));
        }
        // A lease that could not be released stays queued with those after it.
        self.pending_release
            .extend(batch[released..].iter().map(|metadata| metadata.id));
        result?;
        Ok(released)
    }

    #[cfg(feature = "v8-host")]
    pub(crate) fn lookup(&self, arena: ArenaId, realm: RealmId, node: NodeId) -> Option<WrapperId> {
        self.by_identity.get(&(arena, realm, node)).copied()
    }

    /// Reserve wrapper identity capacity before native node relocation. No DOM
    /// leases move here, and failure leaves both registries unchanged.
    #[cfg(feature = "v8-host")]
    pub(crate) fn preflight_migration(&self, count: usize) -> Result<(), BindingError> {
        let count = u64::try_from(count).map_err(|_| BindingError::IdentityExhausted)?;
        self.next_id
            .checked_add(count)
            .ok_or(BindingError::IdentityExhausted)?;
        Ok(())
    }

    /// Rehome an already-moved native wrapper lease. The native migration
    /// transfers its root counter; this must neither retain nor release it.
    #[cfg(feature = "v8-host")]
    pub(crate) fn accept_migrated(
        &mut self,
        mut metadata: WrapperMetadata,
        arena: ArenaId,
        realm: RealmId,
        generation: u64,
        node: NodeId,
    ) -> Result<WrapperId, BindingError> {
        let next = self
            .next_id
            .checked_add(1)
            .ok_or(BindingError::IdentityExhausted)?;
        let id = WrapperId(self.next_id);
        self.next_id = next;
        metadata.id = id;
        metadata.arena = arena;
        metadata.realm = realm;
        metadata.document_generation = generation;
        metadata.node = node;
        self.by_identity.insert((arena, realm, node), id);
        self.wrappers.insert(id, metadata);
        Ok(id)
    }

    #[cfg(feature = "v8-host")]
    pub(crate) fn remove_migrated(
        &mut self,
        id: WrapperId,
    ) -> Result<WrapperMetadata, BindingError> {
        let metadata = self
            .wrappers
            .remove(&id)
            .ok_or(BindingError::UnknownWrapper(id))?;
        self.by_identity
            .remove(&(metadata.arena, metadata.realm, metadata.node));
        self.cancel_weak_release(id);
        Ok(metadata)
    }

    pub fn metadata(&self, wrapper: WrapperId) -> Option<WrapperMetadata> {
        self.wrappers.get(&wrapper).copied()
    }

    pub fn invalidate_document(&mut self, realm: RealmId, document_generation: u64) {
        self.pending_release.extend(
            self.wrappers
                .values()
                .filter(|metadata| {
                    metadata.realm == realm && metadata.document_generation == document_generation
                })
                .map(|metadata| metadata.id),
        );
    }

    pub fn release_all(&mut self, dom: &mut DomRuntime) -> Result<usize, BindingError> {
        self.pending_release.extend(self.wrappers.keys().copied());
        self.process_weak_releases(dom)
    }
}

fn validate_node_brand(
    dom: &DomRuntime,
    node: NodeId,
    brand: InterfaceBrand,
) -> Result<(), BindingError> {
    let kind = &dom.arena().get(node)?.kind;
    let valid = match brand {
        InterfaceBrand::EventTarget | InterfaceBrand::Node => true,
        InterfaceBrand::Document => matches!(kind, NodeKind::Document),
        InterfaceBrand::Element | InterfaceBrand::HtmlElement => {
            matches!(kind, NodeKind::Element { .. })
        }
    };
    if valid {
        Ok(())
    } else {
        Err(BindingError::WrongBrand {
            expected: brand,
            actual: InterfaceBrand::Node,
        })
    }
}

const fn brand_inherits(actual: InterfaceBrand, expected: InterfaceBrand) -> bool {
    actual as u8 >= expected as u8
        && match expected {
            InterfaceBrand::EventTarget | InterfaceBrand::Node => true,
            InterfaceBrand::Document => matches!(actual, InterfaceBrand::Document),
            InterfaceBrand::Element => {
                matches!(
                    actual,
                    InterfaceBrand::Element | InterfaceBrand::HtmlElement
                )
            }
            InterfaceBrand::HtmlElement => matches!(actual, InterfaceBrand::HtmlElement),
        }
}

#[cfg(test)]
mod tests {
    use markup5ever::{QualName, local_name, ns};

    use super::*;

    #[test]
    fn matching_local_node_ids_in_different_arenas_do_not_resolve() {
        let mut first = DomRuntime::new();
        let mut second = DomRuntime::new();
        let first_node = first.create_text("first");
        let second_node = second.create_text("second");
        assert_eq!(first_node, second_node, "local slots intentionally collide");
        let mut wrappers = WrapperRegistry::default();
        let wrapper = wrappers
            .get_or_create(&mut first, RealmId(0), 1, first_node, InterfaceBrand::Node)
            .unwrap();
        assert!(
            wrappers
                .resolve(&second, wrapper, RealmId(0), 1, InterfaceBrand::Node)
                .is_err(),
            "a wrapper must never resolve against an unrelated arena"
        );
        let other_wrapper = wrappers
            .get_or_create(
                &mut second,
                RealmId(0),
                1,
                second_node,
                InterfaceBrand::Node,
            )
            .unwrap();
        assert_ne!(wrapper, other_wrapper);
        wrappers.enqueue_weak_release(wrapper);
        assert_eq!(wrappers.process_weak_releases(&mut second).unwrap(), 0);
        assert!(wrappers.metadata(wrapper).is_some());
        assert_eq!(wrappers.process_weak_releases(&mut first).unwrap(), 1);
        assert!(
            wrappers
                .resolve(&second, other_wrapper, RealmId(0), 1, InterfaceBrand::Node)
                .is_ok()
        );
    }

    #[test]
    fn exhausted_wrapper_ids_do_not_overwrite_or_acquire_a_root() {
        let mut dom = DomRuntime::new();
        let node = dom.create_text("unrooted");
        let mut wrappers = WrapperRegistry {
            next_id: u64::MAX,
            ..Default::default()
        };
        assert_eq!(
            wrappers.get_or_create(&mut dom, RealmId(0), 1, node, InterfaceBrand::Node),
            Err(BindingError::IdentityExhausted)
        );
        assert!(wrappers.wrappers.is_empty());
        dom.remove(node).unwrap();
        let mutations = dom.drain_mutations();
        dom.release_mutation_roots(&mutations).unwrap();
        assert!(
            dom.arena().get(node).is_err(),
            "failed allocation must not retain a wrapper root"
        );
    }

    #[test]
    fn wrappers_preserve_identity_and_validate_realm_generation_and_brand() {
        let mut dom = DomRuntime::new();
        let node = dom.create(NodeKind::Element {
            name: QualName::new(None, ns!(html), local_name!("button")),
        });
        dom.append_child(dom.document(), node).unwrap();
        let mut wrappers = WrapperRegistry::default();
        let wrapper = wrappers
            .get_or_create(&mut dom, RealmId(2), 7, node, InterfaceBrand::HtmlElement)
            .unwrap();
        assert_eq!(
            wrapper,
            wrappers
                .get_or_create(&mut dom, RealmId(2), 7, node, InterfaceBrand::HtmlElement,)
                .unwrap()
        );
        assert_eq!(
            wrapper,
            wrappers
                .get_or_create(&mut dom, RealmId(2), 7, node, InterfaceBrand::Node)
                .unwrap(),
            "one node has one JavaScript identity per realm"
        );
        assert_eq!(
            wrappers.resolve(&dom, wrapper, RealmId(2), 7, InterfaceBrand::Node),
            Ok(node)
        );
        assert!(matches!(
            wrappers.resolve(&dom, wrapper, RealmId(3), 7, InterfaceBrand::Node),
            Err(BindingError::WrongRealm { .. })
        ));
        assert!(matches!(
            wrappers.resolve(&dom, wrapper, RealmId(2), 8, InterfaceBrand::Node),
            Err(BindingError::StaleDocument { .. })
        ));
        assert!(matches!(
            wrappers.resolve(&dom, wrapper, RealmId(2), 7, InterfaceBrand::Document),
            Err(BindingError::WrongBrand { .. })
        ));
    }

    #[test]
    fn weak_release_is_deferred_until_a_safe_checkpoint() {
        let mut dom = DomRuntime::new();
        let node = dom.create(NodeKind::Text { data: "x".into() });
        let mut wrappers = WrapperRegistry::default();
        let wrapper = wrappers
            .get_or_create(&mut dom, RealmId(0), 1, node, InterfaceBrand::Node)
            .unwrap();
        dom.remove(node).unwrap();
        assert!(dom.arena().get(node).is_ok());
        assert!(!wrappers.has_pending_weak_releases());
        wrappers.enqueue_weak_release(wrapper);
        assert!(wrappers.has_pending_weak_releases());
        assert!(
            wrappers.has_pending_weak_releases(),
            "readiness must not consume a finalizer"
        );
        assert!(dom.arena().get(node).is_ok());
        assert_eq!(wrappers.process_weak_releases(&mut dom).unwrap(), 1);
        assert!(!wrappers.has_pending_weak_releases());
        let mutations = dom.drain_mutations();
        dom.release_mutation_roots(&mutations).unwrap();
        assert_eq!(dom.arena().get(node), Err(DomError::StaleNode(node)));
    }

    #[cfg(feature = "v8-host")]
    #[test]
    fn bulk_cancellation_keeps_live_wrappers_and_releases_only_dead_ones() {
        let mut dom = DomRuntime::new();
        let mut wrappers = WrapperRegistry::default();
        let mut nodes = Vec::new();
        let mut live = std::collections::BTreeSet::new();
        for index in 0..32 {
            let node = dom.create_text("node");
            let wrapper = wrappers
                .get_or_create(&mut dom, RealmId(0), 1, node, InterfaceBrand::Node)
                .unwrap();
            wrappers.enqueue_weak_release(wrapper);
            if index % 2 == 0 {
                live.insert(wrapper);
            }
            nodes.push((node, wrapper));
        }
        wrappers.cancel_live_weak_releases(&live);
        assert_eq!(wrappers.process_weak_releases(&mut dom).unwrap(), 16);
        for (node, wrapper) in nodes {
            assert_eq!(dom.arena().get(node).is_ok(), live.contains(&wrapper));
        }
    }

    #[test]
    fn a_batch_releases_each_wrapper_once_and_reclaims_the_documents_they_kept() {
        let mut dom = DomRuntime::new();
        let mut wrappers = WrapperRegistry::default();
        let mut created = Vec::new();
        let mut queue = Vec::new();
        // Each round is what a script leaves behind after creating a document
        // and nodes for it: a wrapped Document with a wrapped child, and a
        // wrapped detached node whose node document is that Document.
        for _ in 0..24 {
            let document = dom.create(NodeKind::Document);
            let child = dom.create_element("p");
            let detached = dom.create_text("detached");
            dom.set_node_document(child, document).unwrap();
            dom.set_node_document(detached, document).unwrap();
            dom.append_child(document, child).unwrap();
            for node in [document, child, detached] {
                let brand = if node == document {
                    InterfaceBrand::Document
                } else {
                    InterfaceBrand::Node
                };
                queue.push(
                    wrappers
                        .get_or_create(&mut dom, RealmId(0), 1, node, brand)
                        .unwrap(),
                );
                created.push(node);
            }
        }
        let kept = dom.create_text("kept");
        let kept_wrapper = wrappers
            .get_or_create(&mut dom, RealmId(0), 1, kept, InterfaceBrand::Node)
            .unwrap();
        for wrapper in &queue {
            wrappers.enqueue_weak_release(*wrapper);
        }
        // A finalizer queued twice releases one lease.
        wrappers.enqueue_weak_release(queue[0]);
        assert_eq!(wrappers.process_weak_releases(&mut dom).unwrap(), 72);
        assert!(!wrappers.has_pending_weak_releases());
        for node in created {
            assert!(dom.arena().get(node).is_err());
        }
        for wrapper in queue {
            assert!(wrappers.metadata(wrapper).is_none());
        }
        assert_eq!(
            wrappers.resolve(&dom, kept_wrapper, RealmId(0), 1, InterfaceBrand::Node),
            Ok(kept)
        );
    }

    #[test]
    fn a_lease_that_cannot_be_released_stays_queued_with_those_after_it() {
        let mut dom = DomRuntime::new();
        let mut wrappers = WrapperRegistry::default();
        let nodes = [
            dom.create_text("first"),
            dom.create_text("second"),
            dom.create_text("third"),
        ];
        let ids = nodes.map(|node| {
            wrappers
                .get_or_create(&mut dom, RealmId(0), 1, node, InterfaceBrand::Node)
                .unwrap()
        });
        // The runtime no longer holds the second wrapper's lease.
        dom.release_wrapper(nodes[1]).unwrap();
        for id in ids {
            wrappers.enqueue_weak_release(id);
        }
        assert!(wrappers.process_weak_releases(&mut dom).is_err());
        assert!(wrappers.metadata(ids[0]).is_none());
        assert!(dom.arena().get(nodes[0]).is_err());
        assert!(wrappers.metadata(ids[1]).is_some());
        assert!(wrappers.metadata(ids[2]).is_some());
        assert!(dom.arena().get(nodes[2]).is_ok());
        assert!(wrappers.has_pending_weak_releases());
    }

    #[test]
    fn recreating_a_wrapper_cancels_an_older_weak_release() {
        let mut dom = DomRuntime::new();
        let node = dom.create(NodeKind::Text { data: "x".into() });
        let mut wrappers = WrapperRegistry::default();
        let wrapper = wrappers
            .get_or_create(&mut dom, RealmId(0), 1, node, InterfaceBrand::Node)
            .unwrap();
        wrappers.enqueue_weak_release(wrapper);
        assert_eq!(
            wrappers
                .get_or_create(&mut dom, RealmId(0), 1, node, InterfaceBrand::Node)
                .unwrap(),
            wrapper
        );
        assert_eq!(wrappers.process_weak_releases(&mut dom).unwrap(), 0);
        assert_eq!(
            wrappers.resolve(&dom, wrapper, RealmId(0), 1, InterfaceBrand::Node),
            Ok(node)
        );
    }
}
