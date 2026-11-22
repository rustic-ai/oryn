//! Trace detached DOM wrapper relationships through V8, without native Global cycles.
use super::*;

fn native_root(
    dom: &DomRuntime,
    node: NodeId,
    roots: &mut BTreeMap<NodeId, NodeId>,
) -> Option<NodeId> {
    let mut current = node;
    let mut path = Vec::new();
    let root = loop {
        if let Some(root) = roots.get(&current) {
            break *root;
        }
        path.push(current);
        match dom.retention_parent(current).ok()? {
            Some(parent) => current = parent,
            None => break current,
        }
    };
    for node in path {
        roots.insert(node, root);
    }
    Some(root)
}

// Enumerate the inverse of retention_parent only in the selected tree.
// Owner-document and template references are separate directed graph edges;
// merging them here would incorrectly join otherwise independent components.
fn retention_component_nodes(dom: &DomRuntime, root: NodeId) -> Vec<NodeId> {
    let mut pending = vec![root];
    let mut seen = BTreeSet::new();
    while let Some(node) = pending.pop() {
        let Ok(record) = dom.arena().get(node) else {
            continue;
        };
        if !seen.insert(node) {
            continue;
        }
        for child in record
            .children
            .iter()
            .copied()
            .chain(dom.arena().attribute_node_ids(node))
            .chain(dom.arena().hosted_document(node))
        {
            if dom.retention_parent(child).ok().flatten() == Some(node) {
                pending.push(child);
            }
        }
    }
    seen.into_iter().collect()
}

pub(super) fn retained_by_document(dom: &DomRuntime, node: NodeId) -> bool {
    let owner = match dom.arena().get(node).map(|record| &record.kind) {
        Ok(NodeKind::Attribute {
            owner: Some(owner), ..
        }) => *owner,
        _ => node,
    };
    dom.is_connected(owner).unwrap_or(false)
}

// A complete insertion-only journal can join two detached wrapper components
// by publishing the source members once, without rewriting the destination.
// All other mutations retain the general former/current-component rebuild.
fn join_detached_components(
    scope: &mut v8::PinScope,
    state: &V8BindingState,
) -> Result<bool, V8BindingError> {
    let Some(previous) = state.wrapper_graph_revision.get() else {
        return Ok(false);
    };
    if state.execution_retired()
        || node_migration::has_publications(scope)
        || !state.wrapper_graph_new_nodes.borrow().is_empty()
        || !state.wrapper_graph_registry_nodes.borrow().is_empty()
        || scope
            .get_slot::<BindingStateRegistry>()
            .is_some_and(|registry| registry.cross_realm_wrappers.get())
    {
        return Ok(false);
    }
    let Ok(dom) = state.dom.try_borrow() else {
        return Ok(false);
    };
    let revision = dom.mutation_cursor().0;
    if previous == revision {
        return Ok(false);
    }
    let batch = dom.mutations_since(oryn_dom::MutationCursor(previous));
    if batch.truncated {
        return Ok(false);
    }
    let (node, parent) = match batch.mutations.as_slice() {
        [
            Mutation::Inserted {
                node,
                parent: Some(parent),
                ..
            },
        ] => (*node, *parent),
        [
            Mutation::Inserted {
                node,
                parent: Some(parent),
                ..
            },
            Mutation::ChildrenReplaced {
                node: target,
                added_nodes,
                removed_nodes,
                ..
            },
        ] if target == parent && added_nodes.as_slice() == [*node] && removed_nodes.is_empty() => {
            (*node, *parent)
        }
        _ => return Ok(false),
    };
    // The complete insertion-only journal cannot have moved the destination
    // or any ancestor. Its last published wrapper component is authoritative.
    // Resolve this before reading the target; every absent/stale cache still
    // falls through to the general graph rebuild.
    let root = {
        let (Ok(wrappers), Ok(objects), Ok(components)) = (
            state.wrappers.try_borrow(),
            state.objects.try_borrow(),
            state.wrapper_graph_components.try_borrow(),
        ) else {
            return Ok(false);
        };
        let Some(parent_id) = wrappers.lookup(dom.arena().id(), state.realm, parent) else {
            return Ok(false);
        };
        let Some(wrapper) = objects.get(&parent_id) else {
            return Ok(false);
        };
        let Some(root) = wrapper.retention_component else {
            return Ok(false);
        };
        if wrapper.connected_root.is_some()
            || !components
                .get(&root)
                .is_some_and(|members| members.contains(&parent_id))
        {
            return Ok(false);
        }
        root
    };
    let (Ok(inserted), Ok(target)) = (dom.arena().get(node), dom.arena().get(root)) else {
        return Ok(false);
    };
    if root == node
        || retained_by_document(&dom, parent)
        || !matches!(
            target.kind,
            NodeKind::Element { .. } | NodeKind::DocumentFragment
        )
        || target.template_host.is_some()
        || inserted.parent != Some(parent)
        || inserted.owner_document.is_none()
        || inserted.owner_document != target.owner_document
    {
        return Ok(false);
    }
    let (target_object, old_array, owner, members, expected_length) = {
        let (Ok(wrappers), Ok(objects), Ok(components)) = (
            state.wrappers.try_borrow(),
            state.objects.try_borrow(),
            state.wrapper_graph_components.try_borrow(),
        ) else {
            return Ok(false);
        };
        let Some(parent_id) = wrappers.lookup(dom.arena().id(), state.realm, parent) else {
            return Ok(false);
        };
        let Some(parent_wrapper) = objects.get(&parent_id) else {
            return Ok(false);
        };
        let (Some(source_members), Some(target_members)) =
            (components.get(&node), components.get(&root))
        else {
            return Ok(false);
        };
        if parent_wrapper.retention_component != Some(root)
            || parent_wrapper.connected_root.is_some()
            || !target_members.contains(&parent_id)
            || source_members.is_empty()
        {
            return Ok(false);
        }
        let Some(target_object) = parent_wrapper.handle.to_local(scope) else {
            return Ok(false);
        };
        let Some(owner) = wrappers
            .lookup(
                dom.arena().id(),
                state.realm,
                target.owner_document.unwrap(),
            )
            .and_then(|id| objects.get(&id))
            .and_then(|object| object.handle.to_local(scope))
        else {
            return Ok(false);
        };
        if target_object.internal_field_count() <= 5 {
            return Ok(false);
        }
        let Some(field) = target_object
            .get_internal_field(scope, 5)
            .and_then(|field| v8::Local::<v8::Value>::try_from(field).ok())
        else {
            return Ok(false);
        };
        let expected_length = target_members.len().checked_add(1);
        let Some(expected_length) = expected_length
            .filter(|length| {
                length
                    .checked_add(source_members.len())
                    .is_some_and(|n| n < u32::MAX as usize)
            })
            .and_then(|length| u32::try_from(length).ok())
        else {
            return Ok(false);
        };
        let old_array = if let Ok(array) = v8::Local::<v8::Array>::try_from(field) {
            if array.length() != expected_length {
                return Ok(false);
            }
            Some(array)
        } else if target_members.len() == 1 && field.strict_equals(owner.into()) {
            None
        } else {
            return Ok(false);
        };
        let mut members = Vec::new();
        let mut roots = BTreeMap::new();
        for id in source_members {
            let (Some(metadata), Some(object)) = (wrappers.metadata(*id), objects.get(id)) else {
                return Ok(false);
            };
            if target_members.contains(id)
                || object.retention_component != Some(node)
                || object.connected_root.is_some()
                || dom.arena().node_document(metadata.node).ok().flatten() != target.owner_document
                || native_root(&dom, metadata.node, &mut roots) != Some(root)
            {
                return Ok(false);
            }
            let Some(local) = object.handle.to_local(scope) else {
                return Ok(false);
            };
            if local.internal_field_count() <= 5 {
                return Ok(false);
            }
            members.push((*id, local));
        }
        (target_object, old_array, owner, members, expected_length)
    };
    drop(dom);
    // Each completed source graph already traces its registry union, including
    // unwrapped descendants. Joining the arrays preserves those directed edges.
    // A later split uses the general rebuild and recomputes exact components.
    let array = old_array.unwrap_or_else(|| {
        v8::Array::new_with_elements(scope, &[target_object.into(), owner.into()])
    });
    for (offset, (_, object)) in members.iter().enumerate() {
        let Some(key) = v8::String::new(scope, &(expected_length + offset as u32).to_string())
        else {
            return Ok(false);
        };
        // Bypass author indexed setters. If publication fails, leave the journal
        // unconsumed so the general rebuild repairs both former components.
        if array.create_data_property(scope, key.into(), (*object).into()) != Some(true) {
            return Ok(false);
        }
    }
    let (Ok(mut objects), Ok(mut components)) = (
        state.objects.try_borrow_mut(),
        state.wrapper_graph_components.try_borrow_mut(),
    ) else {
        return Ok(false);
    };
    let Some(target_members) = components.get_mut(&root) else {
        return Ok(false);
    };
    target_members.extend(members.iter().map(|(id, _)| *id));
    target_object.set_internal_field(5, array.into());
    for (id, local) in members {
        local.set_internal_field(5, array.into());
        objects.get_mut(&id).unwrap().retention_component = Some(root);
    }
    components.remove(&node);
    state.wrapper_graph_revision.set(Some(revision));
    Ok(true)
}

pub(super) fn refresh(scope: &mut v8::PinScope, state: &V8BindingState) -> usize {
    v8::scope!(let scope, scope);
    match join_detached_components(scope, state) {
        Ok(true) => 0,
        Ok(false) => rebuild(scope, state),
        Err(error) => {
            // Repair the whole graph before surfacing the allocation error.
            // Neither a partial registry edge nor its journal becomes cached.
            state.wrapper_graph_revision.set(None);
            let released = rebuild(scope, state);
            state.wrapper_graph_revision.set(None);
            throw_binding_error(scope, &error);
            released
        }
    }
}

fn rebuild(scope: &mut v8::PinScope, state: &V8BindingState) -> usize {
    // Graph observation handles must end with this refresh, not the caller task.
    v8::scope!(let scope, scope);
    let Ok(dom) = state.dom.try_borrow() else {
        state.wrapper_graph_revision.set(None);
        return 0;
    };
    let revision = dom.mutation_cursor().0;
    if state.wrapper_graph_revision.get() == Some(revision)
        && state.wrapper_graph_new_nodes.borrow().is_empty()
        && state.wrapper_graph_registry_nodes.borrow().is_empty()
    {
        return 0;
    }
    let (Ok(wrappers), Ok(mut objects)) =
        (state.wrappers.try_borrow(), state.objects.try_borrow_mut())
    else {
        // Some wrapper factories initialize ownership under a native borrow.
        // Keep the old traced graph until the outer binding checkpoint.
        state.wrapper_graph_revision.set(None);
        return 0;
    };
    let mut affected = BTreeSet::new();
    let mut roots = BTreeMap::new();
    let mut complete_rebuild = state.wrapper_graph_revision.get().is_none();
    let new_nodes = state.wrapper_graph_new_nodes.borrow().clone();
    let registry_nodes = state.wrapper_graph_registry_nodes.borrow().clone();
    // Detached trees may inherit their registry through ownerDocument rather
    // than retention_parent. A Document reassociation still needs every tree.
    complete_rebuild |= registry_nodes.iter().any(|node| {
        dom.arena()
            .get(*node)
            .map_or(true, |record| matches!(record.kind, NodeKind::Document))
    });
    let mut changed = new_nodes.clone();
    changed.extend(&registry_nodes);
    // Nodes allocated since the previous refresh (an allocation is journaled
    // as an insertion without a parent), and whether an Attr node may have
    // changed owner element since then.
    let mut allocated = BTreeSet::new();
    let mut attribute_identities = false;
    if let Some(previous) = state.wrapper_graph_revision.get() {
        let batch = dom.mutations_since(oryn_dom::MutationCursor(previous));
        complete_rebuild |= batch.truncated;
        for mutation in batch.mutations {
            match mutation {
                Mutation::Inserted { node, parent, .. } => {
                    if parent.is_none() {
                        allocated.insert(node);
                    }
                    changed.insert(node);
                    // Connected wrappers have independent roots. Inserting a
                    // detached subtree cannot change its existing siblings.
                    changed.extend(parent.filter(|parent| {
                        state.execution_retired() || !retained_by_document(&dom, *parent)
                    }));
                }
                Mutation::Removed {
                    node,
                    former_parent,
                    ..
                } => {
                    changed.insert(node);
                    changed.extend(former_parent);
                }
                Mutation::ShadowAttached { host, root, .. } => {
                    changed.extend([host, root]);
                }
                Mutation::Attribute {
                    node,
                    namespace,
                    new_value,
                    ..
                } => {
                    // Plain value writes without native Attr identities do
                    // not change the wrapper graph. Removal/replacement and
                    // namespace-backed Attr records retain the general path.
                    if namespace.is_some()
                        || new_value.is_none()
                        || !dom.arena().attribute_node_ids(node).is_empty()
                    {
                        attribute_identities = true;
                        changed.insert(node);
                    }
                }
                Mutation::HostedDocument { .. } => complete_rebuild = true,
                Mutation::DocumentOwnership { node, .. } => {
                    // Ownership journals identify every changed descendant,
                    // including attributes and template contents individually.
                    changed.insert(node);
                }
                Mutation::ChildrenReplaced { .. }
                | Mutation::CharacterData { .. }
                | Mutation::StyleSheets { .. }
                | Mutation::FormState { .. }
                | Mutation::ImageResource { .. }
                | Mutation::EventListener { .. }
                | Mutation::Focus { .. } => {}
            }
        }
    }
    // A newly materialized owner-document wrapper must become reachable from
    // every existing detached component that exposes it through ownerDocument.
    // Ordinary new node wrappers cannot be an ownerDocument target. Avoid
    // scanning every ownership entry for each newly materialized text/element.
    let new_owner_document = new_nodes.iter().any(|node| {
        dom.arena()
            .get(*node)
            .map_or(true, |record| matches!(record.kind, NodeKind::Document))
    });
    // A Document allocated since the previous refresh can be the node
    // document only of nodes that were allocated, adopted or inserted since
    // then, and each of those is journaled: it is in `changed` (or below a
    // node that is) and selects its component in the loop below exactly as
    // the scan would. The one unjournaled change of node document, an Attr
    // node attached to an element, keeps the scan. A script that creates a
    // document per step otherwise pays one walk of the whole arena, and one
    // complete agent publication, for each of them.
    let new_documents = if new_owner_document
        && !complete_rebuild
        && !attribute_identities
        && new_nodes.iter().all(|node| {
            dom.arena().get(*node).is_ok_and(|record| {
                !matches!(record.kind, NodeKind::Document) || allocated.contains(node)
            })
        }) {
        Some(
            new_nodes
                .iter()
                .copied()
                .filter(|node| allocated.contains(node))
                .filter(|node| {
                    dom.arena()
                        .get(*node)
                        .is_ok_and(|record| matches!(record.kind, NodeKind::Document))
                })
                .collect::<BTreeSet<_>>(),
        )
    } else {
        None
    };
    #[cfg(test)]
    {
        if new_owner_document && !complete_rebuild && new_documents.is_none() {
            OWNER_DOCUMENT_SCANS.with(|scans| scans.set(scans.get() + 1));
        }
    }
    // A complete rebuild selects every wrapper whatever the scan finds.
    if new_owner_document && !complete_rebuild && new_documents.is_none() {
        for (node, record) in dom.arena().iter() {
            if record
                .owner_document
                .is_some_and(|owner| new_nodes.contains(&owner))
                && let Some(object) = wrappers
                    .lookup(dom.arena().id(), state.realm, node)
                    .and_then(|id| objects.get(&id))
            {
                affected.extend(object.retention_component);
            }
        }
    }
    for node in changed {
        // Materializing a connected wrapper does not change existing roots.
        // Still select the new wrapper below so its component membership is
        // recorded for a later detach. Documents can add ownerDocument edges,
        // and any intervening mutation must retain the general repair path.
        if state.wrapper_graph_revision.get() == Some(revision)
            && new_nodes.contains(&node)
            && !registry_nodes.contains(&node)
            && retained_by_document(&dom, node)
            && !matches!(
                dom.arena().get(node).map(|node| &node.kind),
                Ok(NodeKind::Document)
            )
        {
            continue;
        }
        // Both the former and current component matter when a subtree moves.
        if let Some(object) = wrappers
            .lookup(dom.arena().id(), state.realm, node)
            .and_then(|id| objects.get(&id))
        {
            affected.extend(object.retention_component);
        } else {
            // An unwrapped endpoint can still contain wrapped descendants.
            // Their cached components identify the former trees without
            // rebuilding every unrelated wrapper in this realm.
            let mut pending = vec![node];
            let mut seen = BTreeSet::new();
            while let Some(descendant) = pending.pop() {
                if !seen.insert(descendant) {
                    continue;
                }
                if let Some(object) = wrappers
                    .lookup(dom.arena().id(), state.realm, descendant)
                    .and_then(|id| objects.get(&id))
                {
                    affected.extend(object.retention_component);
                }
                let Ok(record) = dom.arena().get(descendant) else {
                    complete_rebuild = true;
                    break;
                };
                pending.extend(record.children.iter().copied());
                pending.extend(dom.arena().attribute_node_ids(descendant));
            }
        }
        if state.execution_retired() || !retained_by_document(&dom, node) {
            affected.extend(native_root(&dom, node, &mut roots));
        }
    }
    let mut components = state.wrapper_graph_components.borrow_mut();
    let mut selected = BTreeSet::new();
    if complete_rebuild {
        selected.extend(objects.keys().copied());
        components.clear();
    } else {
        for root in &affected {
            if let Some(members) = components.get(root) {
                selected.extend(members);
            }
        }
        for node in &new_nodes {
            selected.extend(wrappers.lookup(dom.arena().id(), state.realm, *node));
        }
    }
    state.wrapper_graph_new_nodes.borrow_mut().clear();
    state.wrapper_graph_registry_nodes.borrow_mut().clear();
    state.wrapper_graph_revision.set(Some(revision));
    let mut owners = BTreeMap::new();
    let mut released = 0;
    let mut nodes = BTreeMap::new();
    let mut groups = BTreeMap::<NodeId, Vec<(NodeId, v8::Local<v8::Object>)>>::new();
    // The agent step below republishes only the retention trees of wrappers
    // this pass rewrote. A new Document wrapper adds an ownerDocument edge to
    // trees this pass did not select, so it keeps the complete publication.
    // A new Document wrapper that was allocated since the previous refresh
    // is left to the restricted publication, which proves the same against
    // the last agent publication before it publishes anything.
    let mut agent_complete = complete_rebuild || (new_owner_document && new_documents.is_none());
    let mut agent_roots = BTreeSet::new();
    {
        for id in selected {
            let Some(object) = objects.get_mut(&id) else {
                continue;
            };
            let Some(metadata) = wrappers.metadata(id) else {
                continue;
            };
            if let Some(previous) = object.retention_component
                && let Some(members) = components.get_mut(&previous)
            {
                members.remove(&id);
                if members.is_empty() {
                    components.remove(&previous);
                }
            }
            object.retention_component = native_root(&dom, metadata.node, &mut roots);
            if let Some(root) = object.retention_component {
                components.entry(root).or_default().insert(id);
            }
            agent_complete |= object.retention_component.is_none();
            agent_roots.extend(object.retention_component);
            let Some(local) = object.handle.to_local(scope) else {
                continue;
            };
            let connected = !state.execution_retired() && retained_by_document(&dom, metadata.node);
            if connected {
                if object.connected_root.is_none() {
                    object.connected_root = Some(v8::Global::new(scope, local));
                }
                local.set_internal_field(5, v8::undefined(scope).into());
            } else {
                released += usize::from(object.connected_root.take().is_some());
                if let Some(root) = native_root(&dom, metadata.node, &mut roots) {
                    groups.entry(root).or_default().push((metadata.node, local));
                } else {
                    local.set_internal_field(5, v8::undefined(scope).into());
                }
            }
            if let Ok(Some(owner)) = dom.arena().node_document(metadata.node) {
                owners.insert(metadata.node, owner);
            }
            nodes.insert(metadata.node, local);
        }
    }
    for owner in owners.values() {
        if let Some(local) = wrappers
            .lookup(dom.arena().id(), state.realm, *owner)
            .and_then(|id| objects.get(&id))
            .and_then(|object| object.handle.to_local(scope))
        {
            nodes.insert(*owner, local);
        }
    }
    // Detached descendants may have observable registries without wrappers.
    // Visit only affected retention trees rather than every node in the arena.
    let component_nodes = groups
        .keys()
        .map(|root| (*root, retention_component_nodes(&dom, *root)))
        .collect::<BTreeMap<_, _>>();
    drop(components);
    drop(objects);
    drop(wrappers);
    drop(dom);
    for (node, object) in &nodes {
        let result =
            custom_elements::trace_node_registry(scope, state, *node, *object).and_then(|()| {
                custom_elements::trace_component_registries(scope, state, &[], &[(*node, *object)])
            });
        if let Err(error) = result {
            state.wrapper_graph_revision.set(None);
            throw_binding_error(scope, &error);
        }
    }
    for (root, members) in &groups {
        if let Some(component) = component_nodes.get(root)
            && let Err(error) =
                custom_elements::trace_component_registries(scope, state, component, members)
        {
            state.wrapper_graph_revision.set(None);
            throw_binding_error(scope, &error);
        }
        let mut seen = members
            .iter()
            .map(|(node, _)| *node)
            .collect::<BTreeSet<_>>();
        let mut references = members
            .iter()
            .map(|(_, object)| (*object).into())
            .collect::<Vec<v8::Local<v8::Value>>>();
        // Detached nodes still expose their explicitly assigned owner document.
        // Trace that existing wrapper as well; the mapping remains Rust-owned.
        for (node, _) in members {
            if let Some(owner) = owners.get(node).copied()
                && seen.insert(owner)
                && let Some(object) = nodes.get(&owner)
            {
                references.push((*object).into());
            }
        }
        let references: v8::Local<v8::Value> = if references.len() > 1 {
            v8::Array::new_with_elements(scope, &references).into()
        } else {
            v8::undefined(scope).into()
        };
        // Every wrapper in a detached tree can reach every other one through
        // DOM parent/child traversal. One shared traced array preserves those
        // identities and expandos, and an unreachable cycle remains collectable.
        for (_, object) in members {
            object.set_internal_field(5, references.into());
        }
    }
    if agent_complete
        || !publish_agent_groups(scope, state, agent_roots, new_documents.unwrap_or_default())
    {
        refresh_agent(scope, state);
    }
    released
}

/// What the last complete agent publication read: the shared DOM, its journal
/// position and the realms whose wrappers were united.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct AgentGraphStamp {
    dom: usize,
    arena: oryn_dom::ArenaId,
    revision: u64,
    states: Vec<(u64, NodeId)>,
}

fn agent_stamp(
    dom: &DomRuntime,
    state: &V8BindingState,
    states: &[Rc<V8BindingState>],
) -> AgentGraphStamp {
    let mut members = states
        .iter()
        .map(|other| (other.instance_id, other.document_root()))
        .collect::<Vec<_>>();
    members.sort_unstable();
    AgentGraphStamp {
        dom: Rc::as_ptr(&state.dom) as usize,
        arena: dom.arena().id(),
        revision: dom.mutation_cursor().0,
        states: members,
    }
}

fn set_agent_stamp(scope: &mut v8::PinScope, stamp: Option<AgentGraphStamp>) {
    if let Some(registry) = scope.get_slot::<BindingStateRegistry>() {
        *registry.agent_wrapper_graph.borrow_mut() = stamp;
    }
}

// Test-only: [complete publications, restricted publications, skipped reads].
#[cfg(test)]
thread_local! {static AGENT_REFRESHES:Cell<[u64;3]>=const{Cell::new([0;3])};}
#[cfg(test)]
fn count_agent_refresh(kind: usize) {
    AGENT_REFRESHES.with(|counts| {
        let mut next = counts.get();
        next[kind] += 1;
        counts.set(next);
    });
}
#[cfg(not(test))]
fn count_agent_refresh(_kind: usize) {}
// Test-only: rebuilds that walked the arena for a new Document wrapper.
#[cfg(test)]
thread_local! {static OWNER_DOCUMENT_SCANS:Cell<u64>=const{Cell::new(0)};}

/// `wrap_node` returned a wrapper another realm owns. That read changes no
/// wrapper and no tree, so the united arrays are still exact when nothing was
/// journaled since the last complete publication, the same realms share the
/// DOM and no realm holds a wrapper its own rebuild has not published yet
/// (every wrapper insertion stays in `wrapper_graph_new_nodes` until then).
pub(super) fn refresh_agent_after_shared_read(scope: &mut v8::PinScope, state: &V8BindingState) {
    let stamp = scope
        .get_slot::<BindingStateRegistry>()
        .filter(|registry| registry.cross_realm_wrappers.get())
        .and_then(|registry| registry.agent_wrapper_graph.borrow().clone());
    if let Some(stamp) = stamp {
        let states = shared_document_states(scope, state);
        let current = states.iter().all(|other| {
            other
                .wrapper_graph_new_nodes
                .try_borrow()
                .is_ok_and(|nodes| nodes.is_empty())
        }) && state
            .dom
            .try_borrow()
            .is_ok_and(|dom| agent_stamp(&dom, state, &states) == stamp);
        if current {
            count_agent_refresh(2);
            return;
        }
    }
    refresh_agent(scope, state);
}

// The inverse of retention_parent below `root`, abandoned once it has visited
// more nodes than the complete publication would read wrappers.
fn bounded_component_nodes(
    dom: &DomRuntime,
    root: NodeId,
    budget: &mut usize,
) -> Option<Vec<NodeId>> {
    let mut pending = vec![root];
    let mut seen = BTreeSet::new();
    while let Some(node) = pending.pop() {
        let Ok(record) = dom.arena().get(node) else {
            continue;
        };
        if !seen.insert(node) {
            continue;
        }
        *budget = budget.checked_sub(1)?;
        for child in record
            .children
            .iter()
            .copied()
            .chain(dom.arena().attribute_node_ids(node))
            .chain(dom.arena().hosted_document(node))
        {
            if dom.retention_parent(child).ok().flatten() == Some(node) {
                pending.push(child);
            }
        }
    }
    Some(seen.into_iter().collect())
}

type AgentTable<'a> = (
    RealmId,
    std::cell::Ref<'a, WrapperRegistry>,
    std::cell::Ref<'a, BTreeMap<WrapperId, WrapperObject>>,
);

// Live wrappers of one node, in realm order: the last realm wins for a node
// two realms wrapped, as in the complete publication.
fn agent_wrappers<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    tables: &[AgentTable<'_>],
    arena: oryn_dom::ArenaId,
    node: NodeId,
) -> Vec<v8::Local<'s, v8::Object>> {
    let mut found = Vec::new();
    for (realm, wrappers, objects) in tables {
        if let Some(local) = wrappers
            .lookup(arena, *realm, node)
            .and_then(|id| objects.get(&id))
            .and_then(|object| object.handle.to_local(scope))
        {
            found.push(local);
        }
    }
    found
}

/// The agent step of a rebuild that selected only some retention trees.
/// Republish the united array of exactly those trees and of every tree a
/// structural journal entry since the last publication names, reading the
/// current tree and wrapper tables rather than any cached component. Returns
/// false, having published nothing, whenever that set cannot be proved
/// complete; the caller then runs the complete publication.
///
/// `new_documents` are Documents whose wrapper is new in the calling realm.
/// Such a wrapper is an ownerDocument edge of every tree that holds a wrapped
/// node of that document, in any realm. Those trees are all named by the
/// journal only when the document was allocated after the last publication:
/// each of its nodes was then allocated, adopted or inserted after it too
/// (an Attr node attached to an element is the exception and is refused
/// below with the other attribute identity changes).
fn publish_agent_groups(
    scope: &mut v8::PinScope,
    state: &V8BindingState,
    mut roots: BTreeSet<NodeId>,
    mut new_documents: BTreeSet<NodeId>,
) -> bool {
    // Graph observation handles must end with this refresh, not the caller task.
    v8::scope!(let scope, scope);
    let Some(previous) = scope
        .get_slot::<BindingStateRegistry>()
        .filter(|registry| registry.cross_realm_wrappers.get())
        .and_then(|registry| registry.agent_wrapper_graph.borrow().clone())
    else {
        return false;
    };
    let _stage = native_binding_stage(scope, "dom.wrapper_graph.agent");
    let states = shared_document_states(scope, state);
    if states.len() < 2 {
        return false;
    }
    let Ok(dom) = state.dom.try_borrow() else {
        return false;
    };
    let stamp = agent_stamp(&dom, state, &states);
    if previous.dom != stamp.dom || previous.arena != stamp.arena || previous.states != stamp.states
    {
        return false;
    }
    let batch = dom.mutations_since(oryn_dom::MutationCursor(previous.revision));
    if batch.truncated {
        return false;
    }
    let mut endpoints = Vec::new();
    for mutation in &batch.mutations {
        match mutation {
            Mutation::Inserted { node, parent, .. } => {
                if parent.is_none() {
                    new_documents.remove(node);
                }
                endpoints.push(*node);
                endpoints.extend(*parent);
            }
            Mutation::Removed {
                node,
                former_parent,
                ..
            } => {
                endpoints.push(*node);
                endpoints.extend(*former_parent);
            }
            Mutation::ShadowAttached { host, root, .. } => endpoints.extend([*host, *root]),
            Mutation::DocumentOwnership { node, .. } => endpoints.push(*node),
            Mutation::Attribute {
                node,
                namespace,
                new_value,
                ..
            } => {
                // A detached Attr node is not named by its journal entry.
                if namespace.is_some()
                    || new_value.is_none()
                    || !dom.arena().attribute_node_ids(*node).is_empty()
                {
                    return false;
                }
            }
            Mutation::HostedDocument { .. } => return false,
            Mutation::ChildrenReplaced { .. }
            | Mutation::CharacterData { .. }
            | Mutation::StyleSheets { .. }
            | Mutation::FormState { .. }
            | Mutation::ImageResource { .. }
            | Mutation::EventListener { .. }
            | Mutation::Focus { .. } => {}
        }
    }
    // A Document that is older than the last publication.
    if !new_documents.is_empty() {
        return false;
    }
    let mut memo = BTreeMap::new();
    for node in endpoints {
        // A reclaimed endpoint no longer identifies the tree it left.
        if dom.arena().get(node).is_err() {
            return false;
        }
        let Some(root) = native_root(&dom, node, &mut memo) else {
            return false;
        };
        roots.insert(root);
    }
    let arena = dom.arena().id();
    let mut published = Vec::new();
    {
        let mut tables: Vec<AgentTable<'_>> = Vec::new();
        let mut budget = 64usize;
        for other in &states {
            let (Ok(wrappers), Ok(objects)) =
                (other.wrappers.try_borrow(), other.objects.try_borrow())
            else {
                return false;
            };
            budget = budget.saturating_add(objects.len());
            tables.push((other.realm, wrappers, objects));
        }
        let mut owners = BTreeMap::new();
        for root in roots {
            let Some(component) = bounded_component_nodes(&dom, root, &mut budget) else {
                return false;
            };
            let mut members = Vec::new();
            for node in component {
                for local in agent_wrappers(scope, &tables, arena, node) {
                    members.push((node, local));
                }
            }
            if members.is_empty() {
                continue;
            }
            let mut references = BTreeMap::new();
            for (node, object) in &members {
                references.insert(*node, *object);
                if let Ok(Some(owner)) = dom.arena().node_document(*node) {
                    let object = owners
                        .entry(owner)
                        .or_insert_with(|| agent_wrappers(scope, &tables, arena, owner).pop());
                    if let Some(object) = object {
                        references.insert(owner, *object);
                    }
                }
            }
            published.push((references, members));
        }
    }
    drop(dom);
    count_agent_refresh(1);
    for (references, members) in published {
        let values = references
            .values()
            .map(|object| (*object).into())
            .collect::<Vec<v8::Local<v8::Value>>>();
        let array: v8::Local<v8::Value> = v8::Array::new_with_elements(scope, &values).into();
        for (_, object) in members {
            object.set_internal_field(5, array.into());
        }
    }
    set_agent_stamp(scope, Some(stamp));
    true
}

/// V8-traced edges for nodes that have crossed document realms in one arena.
/// Only weak native handles are read; the arrays are ordinary collectable V8
/// cycles. No native Global cycle or cross-arena wrapper lookup is introduced.
pub(super) fn refresh_agent(scope: &mut v8::PinScope, state: &V8BindingState) {
    // Graph observation handles must end with this refresh, not the caller task.
    v8::scope!(let scope, scope);
    if !scope
        .get_slot::<BindingStateRegistry>()
        .is_some_and(|registry| registry.cross_realm_wrappers.get())
    {
        return;
    }
    let _stage = native_binding_stage(scope, "dom.wrapper_graph.agent");
    let states = shared_document_states(scope, state);
    if states.len() < 2 {
        set_agent_stamp(scope, None);
        return;
    }
    let Ok(dom) = state.dom.try_borrow() else {
        set_agent_stamp(scope, None);
        return;
    };
    count_agent_refresh(0);
    // Only a publication that read every realm may be extended or reused.
    let mut complete = true;
    let mut nodes = BTreeMap::new();
    let mut roots = BTreeMap::new();
    let mut groups = BTreeMap::<NodeId, Vec<(NodeId, v8::Local<v8::Object>)>>::new();
    for other in &states {
        let (Ok(wrappers), Ok(objects)) = (other.wrappers.try_borrow(), other.objects.try_borrow())
        else {
            complete = false;
            continue;
        };
        for (id, object) in objects.iter() {
            let Some(metadata) = wrappers.metadata(*id) else {
                continue;
            };
            let Some(local) = object.handle.to_local(scope) else {
                continue;
            };
            if let Some(root) = native_root(&dom, metadata.node, &mut roots) {
                groups.entry(root).or_default().push((metadata.node, local));
                nodes.insert(metadata.node, local);
            }
        }
    }
    for members in groups.values() {
        let mut references = BTreeMap::new();
        for (node, object) in members {
            references.insert(*node, *object);
            if let Ok(Some(owner)) = dom.arena().node_document(*node)
                && let Some(object) = nodes.get(&owner)
            {
                references.insert(owner, *object);
            }
        }
        let values = references
            .values()
            .map(|object| (*object).into())
            .collect::<Vec<v8::Local<v8::Value>>>();
        let array: v8::Local<v8::Value> = v8::Array::new_with_elements(scope, &values).into();
        for (_, object) in members {
            object.set_internal_field(5, array.into());
        }
    }
    let stamp = complete.then(|| agent_stamp(&dom, state, &states));
    drop(dom);
    set_agent_stamp(scope, stamp);
}

// Materializing another wrapper in an unchanged detached tree only adds one
// traced member. Reuse its private reference array instead of walking the tree
// and rewriting every existing wrapper for each member of a query result.
pub(super) fn attach_existing_component(
    scope: &mut v8::PinScope,
    state: &V8BindingState,
    node: NodeId,
    object: v8::Local<v8::Object>,
) -> bool {
    if state.execution_retired()
        || node_migration::has_publications(scope)
        || !state.wrapper_graph_new_nodes.borrow().is_empty()
        || !state.wrapper_graph_registry_nodes.borrow().is_empty()
        || scope
            .get_slot::<BindingStateRegistry>()
            .is_some_and(|registry| registry.cross_realm_wrappers.get())
    {
        return false;
    }
    let Ok(dom) = state.dom.try_borrow() else {
        return false;
    };
    if state.wrapper_graph_revision.get() != Some(dom.mutation_cursor().0)
        || retained_by_document(&dom, node)
        || object.internal_field_count() <= 5
    {
        return false;
    }
    let Some(root) = native_root(&dom, node, &mut BTreeMap::new()) else {
        return false;
    };
    let Ok(Some(owner)) = dom.arena().node_document(node) else {
        return false;
    };
    let (id, array, length) = {
        let (Ok(wrappers), Ok(objects), Ok(components)) = (
            state.wrappers.try_borrow(),
            state.objects.try_borrow(),
            state.wrapper_graph_components.try_borrow(),
        ) else {
            return false;
        };
        let Some(id) = wrappers.lookup(dom.arena().id(), state.realm, node) else {
            return false;
        };
        let Some(members) = components.get(&root) else {
            return false;
        };
        let Some(representative) = members.first() else {
            return false;
        };
        let Some(metadata) = wrappers.metadata(*representative) else {
            return false;
        };
        // An existing member must already trace this node's ownerDocument.
        // New documents and complex cross-document components use rebuild.
        if members.contains(&id)
            || dom.arena().node_document(metadata.node).ok().flatten() != Some(owner)
            || wrappers
                .lookup(dom.arena().id(), state.realm, owner)
                .and_then(|owner| objects.get(&owner))
                .and_then(|owner| owner.handle.to_local(scope))
                .is_none()
        {
            return false;
        }
        let Some(existing) = objects.get(representative) else {
            return false;
        };
        if existing.retention_component != Some(root) || existing.connected_root.is_some() {
            return false;
        }
        let Some(array) = existing
            .handle
            .to_local(scope)
            .and_then(|object| object.get_internal_field(scope, 5))
            .and_then(|field| v8::Local::<v8::Value>::try_from(field).ok())
            .and_then(|value| v8::Local::<v8::Array>::try_from(value).ok())
        else {
            return false;
        };
        let Some(length) = members
            .len()
            .checked_add(1)
            .and_then(|length| u32::try_from(length).ok())
            .filter(|length| *length < u32::MAX)
        else {
            return false;
        };
        if array.length() != length {
            return false;
        }
        (id, array, length)
    };
    drop(dom);
    let Some(key) = v8::String::new(scope, &length.to_string()) else {
        return false;
    };
    let (Ok(mut objects), Ok(mut components)) = (
        state.objects.try_borrow_mut(),
        state.wrapper_graph_components.try_borrow_mut(),
    ) else {
        return false;
    };
    let (Some(wrapper), Some(members)) = (objects.get_mut(&id), components.get_mut(&root)) else {
        return false;
    };
    if wrapper.retention_component.is_some()
        || wrapper.connected_root.is_some()
        || !members.insert(id)
    {
        return false;
    }
    // No wrapper-registry borrow crosses allocation. The private array cannot
    // invoke authored setters; Locals retain its members across a collection.
    if array.create_data_property(scope, key.into(), object.into()) != Some(true) {
        members.remove(&id);
        return false;
    }
    object.set_internal_field(5, array.into());
    wrapper.retention_component = Some(root);
    // Existing members already trace registries throughout the native tree,
    // including its previously unwrapped nodes. The shared array retains them.
    true
}

// A single fresh detached leaf cannot change any existing traced tree.
pub(super) fn attach_new_leaf(
    scope: &mut v8::PinScope,
    state: &V8BindingState,
    node: NodeId,
    object: v8::Local<v8::Object>,
) -> bool {
    // Once realms share wrappers every new wrapper is published through the
    // rebuild: this path neither unites the leaf with an ownerDocument wrapper
    // of another realm nor leaves a trace the agent publication could follow
    // when another realm published after the leaf was allocated.
    if !state.wrapper_graph_registry_nodes.borrow().is_empty()
        || scope
            .get_slot::<BindingStateRegistry>()
            .is_some_and(|registry| registry.cross_realm_wrappers.get())
    {
        return false;
    }
    let Some(previous) = state.wrapper_graph_revision.get() else {
        return false;
    };
    let Ok(dom) = state.dom.try_borrow() else {
        return false;
    };
    let revision = dom.mutation_cursor().0;
    let batch = dom.mutations_since(oryn_dom::MutationCursor(previous));
    if batch.truncated
        || !matches!(batch.mutations.first(), Some(Mutation::Inserted { node: inserted, parent: None, .. }) if *inserted == node)
        || !batch.mutations.iter().skip(1).all(|mutation| {
            matches!(mutation,
            Mutation::DocumentOwnership { node: assigned, .. } if *assigned == node)
        })
    {
        return false;
    }
    let Ok(record) = dom.arena().get(node) else {
        return false;
    };
    if record.parent.is_some()
        || !record.children.is_empty()
        || record.template_content.is_some()
        || !matches!(
            record.kind,
            NodeKind::Element { .. }
                | NodeKind::Attribute { owner: None, .. }
                | NodeKind::DocumentType { .. }
                | NodeKind::Text { .. }
                | NodeKind::Comment { .. }
                | NodeKind::CDataSection { .. }
                | NodeKind::ProcessingInstruction { .. }
        )
    {
        return false;
    }
    let (Ok(wrappers), Ok(objects)) = (state.wrappers.try_borrow(), state.objects.try_borrow())
    else {
        return false;
    };
    let owner = dom
        .arena()
        .node_document(node)
        .ok()
        .flatten()
        .and_then(|owner| wrappers.lookup(dom.arena().id(), state.realm, owner))
        .and_then(|id| objects.get(&id))
        .and_then(|owner| owner.handle.to_local(scope));
    drop(objects);
    drop(wrappers);
    let arena = dom.arena().id();
    drop(dom);
    let reference = owner.map_or_else(|| v8::undefined(scope).into(), |owner| owner.into());
    object.set_internal_field(5, reference);
    if let Some(id) = state.wrappers.borrow().lookup(arena, state.realm, node)
        && let Some(wrapper) = state.objects.borrow_mut().get_mut(&id)
    {
        wrapper.retention_component = Some(node);
        state
            .wrapper_graph_components
            .borrow_mut()
            .entry(node)
            .or_default()
            .insert(id);
    }
    state.wrapper_graph_revision.set(Some(revision));
    true
}

#[cfg(test)]
mod component_traversal_tests {
    use super::*;

    fn compare_with_arena_partition(dom: &DomRuntime) {
        let mut roots = BTreeMap::new();
        let mut expected = BTreeMap::<NodeId, BTreeSet<NodeId>>::new();
        for (node, _) in dom.arena().iter() {
            if let Some(root) = native_root(dom, node, &mut roots) {
                expected.entry(root).or_default().insert(node);
            }
        }
        for (root, members) in expected {
            assert_eq!(
                retention_component_nodes(dom, root)
                    .into_iter()
                    .collect::<BTreeSet<_>>(),
                members,
                "retention tree rooted at {root:?}"
            );
        }
    }

    #[test]
    fn affected_tree_traversal_matches_arena_partition_across_native_edges() {
        let mut dom = oryn_dom::html::parse_inert_with_declarative_shadow(
            "<body><main id=parent><span id=child data-value=kept></span></main><iframe id=frame></iframe><template id=template><b data-value=inert></b></template><div id=shadowhost><template shadowrootmode=open><i>shadow</i></template></div></body>"
        ).into_runtime().unwrap();
        let shadow_host = dom.find_by_id("shadowhost").unwrap();
        let shadow = dom
            .attached_shadow_root(shadow_host, false)
            .unwrap()
            .unwrap();
        let template = dom.find_by_id("template").unwrap();
        let content = dom.arena().get(template).unwrap().template_content.unwrap();
        assert!(!dom.arena().get(content).unwrap().children.is_empty());
        assert!(retention_component_nodes(&dom, dom.document()).contains(&shadow));
        assert!(!retention_component_nodes(&dom, dom.document()).contains(&content));
        compare_with_arena_partition(&dom);
        let child = dom.find_by_id("child").unwrap();
        dom.attribute_node(child, "data-value").unwrap().unwrap();
        let frame = dom.find_by_id("frame").unwrap();
        let hosted = dom.create(NodeKind::Document);
        let hosted_child = dom.create_element("section");
        dom.append_child(hosted, hosted_child).unwrap();
        dom.set_hosted_document(frame, Some(hosted)).unwrap();
        compare_with_arena_partition(&dom);

        let first = dom.create_fragment();
        let second = dom.create_fragment();
        dom.retain_native(first).unwrap();
        dom.retain_native(second).unwrap();
        dom.append_child(first, child).unwrap();
        compare_with_arena_partition(&dom);
        dom.append_child(second, child).unwrap();
        compare_with_arena_partition(&dom);
        dom.append_child(second, frame).unwrap();
        compare_with_arena_partition(&dom);
        assert!(!retention_component_nodes(&dom, first).contains(&child));
        assert!(retention_component_nodes(&dom, second).contains(&hosted_child));
        dom.release_native(first).unwrap();
        dom.release_native(second).unwrap();
    }
}

#[cfg(test)]
mod fragment_growth_tests {
    use super::*;

    #[test]
    fn deep_detached_shadow_construction_preserves_wrappers_after_connection_and_gc() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope,&mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body><div id=X></div></body>")
                .into_runtime()
                .unwrap(),
        ));
        let _state = install_generated_bindings(scope, context, dom, RealmId(319), 1).unwrap();
        assert!(
            eval(
                scope,
                r#"
            globalThis.detachedRoot=document.createElement('div');
            let currentContainer=detachedRoot;
            for(let i=0;i<999;i++) {
                const childHost=document.createElement('div');
                const childShadow=childHost.attachShadow({mode:'open'});
                childHost.saved=i;
                currentContainer.appendChild(childHost);
                currentContainer=childShadow;
            }
            globalThis.deepest=currentContainer;
            document.getElementById('X').appendChild(detachedRoot);
            deepest.appendChild(document.createTextNode('Hello!'));
            deepest.textContent==='Hello!'
        "#
            )
            .is_true()
        );
        scope.low_memory_notification();
        assert!(
            eval(
                scope,
                r#"
            let container=detachedRoot;
            for(let i=0;i<999;i++) {
                const host=container.firstChild;
                if(host.saved!==i)throw Error('wrapper identity lost');
                container=host.shadowRoot;
            }
            container===deepest&&container.textContent==='Hello!'
        "#
            )
            .is_true()
        );
    }

    fn eval<'s>(scope: &mut v8::PinScope<'s, '_>, source: &str) -> v8::Local<'s, v8::Value> {
        let source = v8::String::new(scope, source).unwrap();
        v8::Script::compile(scope, source, None)
            .unwrap()
            .run(scope)
            .unwrap()
    }

    fn graph<'s>(
        scope: &mut v8::PinScope<'s, '_>,
        object: v8::Local<v8::Object>,
    ) -> v8::Local<'s, v8::Array> {
        let field = object.get_internal_field(scope, 5).unwrap();
        let value = v8::Local::<v8::Value>::try_from(field).unwrap();
        v8::Local::<v8::Array>::try_from(value).unwrap()
    }

    #[test]
    fn detached_subtree_joins_preserve_destination_graph_and_split_gc() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body></body>")
                .into_runtime()
                .unwrap(),
        ));
        let state = install_generated_bindings(scope, context, dom, RealmId(313), 1).unwrap();
        let weak = {
            v8::scope!(let scope, scope);
            let root = v8::Local::<v8::Object>::try_from(eval(
                scope,
                r#"
                globalThis.root=document.createElement('section');root.saved=17;
                root.appendChild(document.createElement('b'));
                globalThis.registry=new CustomElementRegistry();registry.saved=42;root
            "#,
            ))
            .unwrap();
            refresh(scope, &state);
            let before = graph(scope, root);
            let length = before.length();
            eval(
                scope,
                &format!(
                    "globalThis.setterCalls=0;Object.defineProperty(Array.prototype,'{length}',{{configurable:true,set(){{setterCalls++}}}})"
                ),
            );
            for _ in 0..40 {
                eval(
                    scope,
                    r#"(()=>{
                    const row=document.createElement('div',{customElementRegistry:registry});
                    row.appendChild(document.createTextNode('result'));root.appendChild(row);
                })()"#,
                );
                refresh(scope, &state);
                assert!(
                    before.strict_equals(graph(scope, root).into()),
                    "joining a complete subtree must preserve the destination array"
                );
            }
            assert_eq!(before.length(), length + 80);
            assert!(eval(scope, "setterCalls===0").is_true());
            eval(scope, &format!("delete Array.prototype['{length}']"));
            assert_eq!(
                before.set_integrity_level(scope, v8::IntegrityLevel::Frozen),
                Some(true)
            );
            eval(
                scope,
                "(()=>{const row=document.createElement('i');row.appendChild(document.createTextNode('fallback'));root.appendChild(row)})()",
            );
            refresh(scope, &state);
            assert!(!before.strict_equals(graph(scope, root).into()));
            eval(
                scope,
                "globalThis.held=root.children[1];root=null;registry=null",
            );
            v8::Weak::new(scope, root)
        };
        scope.low_memory_notification();
        {
            v8::scope!(let scope, scope);
            assert!(weak.to_local(scope).is_some());
            assert!(eval(scope, "held.parentNode.saved===17&&held.parentNode.childNodes.length===42&&held.customElementRegistry.saved===42&&held.firstChild.data==='result'").is_true());
            eval(scope, "held.remove()");
            refresh(scope, &state);
        }
        scope.low_memory_notification();
        assert!(weak.is_empty());
        assert!(eval(scope, "held.parentNode===null&&held.customElementRegistry.saved===42&&held.firstChild.data==='result'").is_true());
    }

    #[test]
    fn registry_stamping_after_insertion_only_refreshes_the_affected_component() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body></body>")
                .into_runtime()
                .unwrap(),
        ));
        let state = install_generated_bindings(scope, context, dom, RealmId(312), 1).unwrap();
        {
            v8::scope!(let scope, scope);
            let root = v8::Local::<v8::Object>::try_from(eval(scope, r#"
                globalThis.root=document.createElement('section');
                root.appendChild(document.createElement('b'));root.firstChild.saved=17;
                globalThis.registry=new CustomElementRegistry();registry.saved=42;
                globalThis.output=document.createElement('div',{customElementRegistry:registry});root
            "#)).unwrap();
            refresh(scope, &state);
            let before = graph(scope, root);
            for _ in 0..40 {
                eval(
                    scope,
                    r#"
                    (()=>{
                        const row=document.createElement('div',{customElementRegistry:registry});
                        row.appendChild(document.createTextNode('result'));
                        output.appendChild(row);
                    })()
                "#,
                );
                refresh(scope, &state);
                assert!(
                    before.strict_equals(graph(scope, root).into()),
                    "text registry stamping must not rebuild an unrelated detached graph"
                );
            }
            eval(
                scope,
                "globalThis.held=output.firstChild;output=null;registry=null",
            );
        }
        scope.low_memory_notification();
        assert!(eval(scope, "root.firstChild.saved===17&&held.parentNode.childNodes.length===40&&held.customElementRegistry.saved===42&&held.firstChild.data==='result'").is_true());
        eval(scope, "held.remove()");
        refresh(scope, &state);
        scope.low_memory_notification();
        assert!(eval(scope, "held.parentNode===null&&held.customElementRegistry.saved===42&&root.firstChild.saved===17").is_true());
    }

    #[test]
    fn fresh_element_registries_preserve_unrelated_graphs_and_remain_traced() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body></body>")
                .into_runtime()
                .unwrap(),
        ));
        let state = install_generated_bindings(scope, context, dom, RealmId(311), 1).unwrap();
        {
            v8::scope!(let scope, scope);
            let root = v8::Local::<v8::Object>::try_from(eval(
                scope,
                r#"
                globalThis.registry=new CustomElementRegistry();registry.saved=42;
                globalThis.root=document.createElement('section');
                root.appendChild(document.createElement('b'));root.firstChild.saved=7;root
            "#,
            ))
            .unwrap();
            refresh(scope, &state);
            let before = graph(scope, root);
            for source in [
                "globalThis.plain=document.createElement('div')",
                "globalThis.namespaced=document.createElementNS('http://www.w3.org/1999/xhtml','span')",
                "globalThis.scoped=document.createElement('x-fresh',{customElementRegistry:registry})",
                "globalThis.empty=document.createElement('i',{customElementRegistry:null})",
            ] {
                eval(scope, source);
                refresh(scope, &state);
                assert!(
                    before.strict_equals(graph(scope, root).into()),
                    "fresh registry assignment rebuilt an unrelated detached component: {source}"
                );
            }
            assert!(eval(scope, "plain.customElementRegistry===customElements&&namespaced.customElementRegistry===customElements&&scoped.customElementRegistry===registry&&empty.customElementRegistry===null").is_true());
            eval(scope, "registry=null");
        }
        scope.low_memory_notification();
        assert!(eval(scope,
            "scoped.customElementRegistry.saved===42&&root.firstChild.saved===7&&scoped.ownerDocument===document"
        ).is_true());
    }

    #[test]
    fn connected_insertions_and_attribute_replacement_keep_exact_wrapper_ownership() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body><i id=existing></i>")
                .into_runtime()
                .unwrap(),
        ));
        let state = install_generated_bindings(scope, context, dom, RealmId(310), 1).unwrap();
        eval(
            scope,
            r#"
            globalThis.kept=document.getElementById('existing');kept.saved=7;
            for(let i=0;i<80;i++) {
                const row=document.createElementNS('http://www.w3.org/1999/xhtml','section');
                row.id='row'+i;row.className='result';row.saved=i;
                const child=document.createTextNode('value');child.saved=i+1;row.appendChild(child);
                document.body.appendChild(row);
            }
            globalThis.last=document.getElementById('row79');
            globalThis.old=last.getAttributeNode('id');old.saved='attribute';
            globalThis.replacement=document.createAttribute('id');replacement.value='changed';
            last.setAttributeNode(replacement);last.remove();
        "#,
        );
        refresh(scope, &state);
        scope.low_memory_notification();
        assert!(
            eval(
                scope,
                r#"
            kept===document.getElementById('existing')&&kept.saved===7&&
            last.saved===79&&last.firstChild.saved===80&&last.parentNode===null&&
            old.ownerElement===null&&old.saved==='attribute'&&
            replacement.ownerElement===last&&last.ownerDocument===document
        "#
            )
            .is_true()
        );
        eval(
            scope,
            "document.body.appendChild(last);last.removeAttributeNode(replacement)",
        );
        refresh(scope, &state);
        scope.low_memory_notification();
        assert!(eval(scope, "last.parentNode===document.body&&replacement.ownerElement===null&&last.firstChild.saved===80").is_true());
    }

    #[test]
    fn materializing_detached_nodes_reuses_graph_and_split_remains_collectable() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body></body>")
                .into_runtime()
                .unwrap(),
        ));
        let state = install_generated_bindings(scope, context, dom, RealmId(309), 1).unwrap();
        let old_root = {
            v8::scope!(let scope, scope);
            let root = v8::Local::<v8::Object>::try_from(eval(
                scope,
                r#"
                globalThis.root=document.createElement('section');
                root.innerHTML='<b>first</b><i>last</i>';root.saved='root';root
            "#,
            ))
            .unwrap();
            refresh(scope, &state);
            let before = graph(scope, root);
            let length = before.length();
            eval(
                scope,
                &format!(
                    "globalThis.setterCalls=0;Object.defineProperty(Array.prototype,'{length}',{{configurable:true,set(){{setterCalls++}}}})"
                ),
            );
            let child = v8::Local::<v8::Object>::try_from(eval(scope,
                "globalThis.held=root.firstChild;held.saved='child';root.lastChild.saved='sibling';held"
            )).unwrap();
            let after = graph(scope, child);
            assert!(before.strict_equals(after.into()));
            assert_eq!(after.length(), length + 2);
            assert!(eval(scope, "setterCalls===0 && held.ownerDocument===document").is_true());
            eval(
                scope,
                &format!("delete Array.prototype['{length}'];root=null"),
            );
            v8::Weak::new(scope, root)
        };
        scope.low_memory_notification();
        {
            v8::scope!(let scope, scope);
            assert!(old_root.to_local(scope).is_some());
            assert!(eval(scope,
                "held.parentNode.saved==='root' && held.nextSibling.saved==='sibling' && held.saved==='child'"
            ).is_true());
            eval(scope, "held.remove()");
        }
        scope.low_memory_notification();
        assert!(old_root.is_empty());
        assert!(
            eval(
                scope,
                "held.parentNode===null && held.saved==='child' && held.ownerDocument===document"
            )
            .is_true()
        );
    }

    #[test]
    fn materializing_node_rebuilds_when_existing_graph_cannot_grow() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body></body>")
                .into_runtime()
                .unwrap(),
        ));
        let state = install_generated_bindings(scope, context, dom, RealmId(310), 1).unwrap();
        let root = v8::Local::<v8::Object>::try_from(eval(
            scope,
            "globalThis.root=document.createElement('section');root.innerHTML='<b></b>';root",
        ))
        .unwrap();
        refresh(scope, &state);
        let before = graph(scope, root);
        assert_eq!(
            before.set_integrity_level(scope, v8::IntegrityLevel::Frozen),
            Some(true)
        );
        let child = v8::Local::<v8::Object>::try_from(eval(scope, "root.firstChild")).unwrap();
        let after = graph(scope, child);
        assert!(!before.strict_equals(after.into()));
        assert!(after.strict_equals(graph(scope, root).into()));
        assert!(eval(scope, "root.firstChild.parentNode===root").is_true());
    }

    #[test]
    fn fragment_growth_reuses_graph_without_setters_and_split_releases_old_component() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body></body>")
                .into_runtime()
                .unwrap(),
        ));
        let state = install_generated_bindings(scope, context, dom, RealmId(306), 1).unwrap();
        let old_fragment = {
            v8::scope!(let scope, scope);
            let fragment = v8::Local::<v8::Object>::try_from(eval(
                scope,
                r#"
                (()=>{globalThis.fragment=document.createDocumentFragment();
                const seed=document.createElement('i');seed.saved='seed';fragment.appendChild(seed);
                globalThis.held=document.createElement('b');held.saved='leaf';return fragment;})()
            "#,
            ))
            .unwrap();
            let leaf = v8::Local::<v8::Object>::try_from(eval(scope, "held")).unwrap();
            let parent = resolve_receiver(scope, &state, fragment, "Node").unwrap();
            let node = resolve_receiver(scope, &state, leaf, "Node").unwrap();
            let before = graph(scope, fragment);
            let length = before.length();
            eval(
                scope,
                &format!(
                    "globalThis.setterCalls=0;Object.defineProperty(Array.prototype,'{length}',{{configurable:true,set(){{setterCalls++}}}})"
                ),
            );
            state
                .dom
                .borrow_mut()
                .insert_dom_node(parent, node, None)
                .unwrap();
            assert!(join_detached_components(scope, &state).unwrap());
            let after = graph(scope, leaf);
            assert!(before.strict_equals(after.into()));
            assert_eq!(after.length(), length + 1);
            assert!(
                eval(
                    scope,
                    "setterCalls===0 && held.parentNode===fragment && held.ownerDocument===document"
                )
                .is_true()
            );
            eval(
                scope,
                &format!("delete Array.prototype['{length}'];fragment=null"),
            );
            v8::Weak::new(scope, fragment)
        };
        scope.low_memory_notification();
        {
            v8::scope!(let scope, scope);
            assert!(old_fragment.to_local(scope).is_some());
            assert!(
                eval(
                    scope,
                    "held.parentNode.firstChild.saved==='seed' && held.saved==='leaf'"
                )
                .is_true()
            );
            eval(scope, "held.remove()");
        }
        scope.low_memory_notification();
        assert!(old_fragment.is_empty());
        assert!(
            eval(
                scope,
                "held.parentNode===null && held.saved==='leaf' && held.ownerDocument===document"
            )
            .is_true()
        );
    }

    #[test]
    fn failed_graph_append_preserves_singleton_index_and_pending_journal_for_rebuild() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body></body>")
                .into_runtime()
                .unwrap(),
        ));
        let state = install_generated_bindings(scope, context, dom, RealmId(307), 1).unwrap();
        let fragment = v8::Local::<v8::Object>::try_from(eval(scope, "globalThis.fragment=document.createDocumentFragment();fragment.appendChild(document.createTextNode('seed'));globalThis.leaf=document.createElement('b');fragment")).unwrap();
        let leaf = v8::Local::<v8::Object>::try_from(eval(scope, "leaf")).unwrap();
        let parent = resolve_receiver(scope, &state, fragment, "Node").unwrap();
        let node = resolve_receiver(scope, &state, leaf, "Node").unwrap();
        let old = graph(scope, fragment);
        assert_eq!(
            old.set_integrity_level(scope, v8::IntegrityLevel::Frozen),
            Some(true)
        );
        let previous = state.wrapper_graph_revision.get();
        state
            .dom
            .borrow_mut()
            .insert_dom_node(parent, node, None)
            .unwrap();
        assert!(!join_detached_components(scope, &state).unwrap());
        assert_eq!(state.wrapper_graph_revision.get(), previous);
        let id = state
            .wrappers
            .borrow()
            .lookup(state.dom.borrow().arena().id(), state.realm, node)
            .unwrap();
        assert_eq!(
            state.objects.borrow().get(&id).unwrap().retention_component,
            Some(node)
        );
        assert!(
            state
                .wrapper_graph_components
                .borrow()
                .get(&node)
                .unwrap()
                .contains(&id)
        );
        assert!(
            !state
                .wrapper_graph_components
                .borrow()
                .get(&parent)
                .unwrap()
                .contains(&id)
        );
        refresh(scope, &state);
        let repaired = graph(scope, fragment);
        let leaf_graph = graph(scope, leaf);
        assert!(!old.strict_equals(repaired.into()));
        assert!(repaired.strict_equals(leaf_graph.into()));
        assert_eq!(
            state.wrapper_graph_revision.get(),
            Some(state.dom.borrow().mutation_cursor().0)
        );
        assert!(eval(scope, "leaf.parentNode===fragment && fragment.lastChild===leaf && leaf.ownerDocument===document").is_true());
    }
    #[test]
    fn growth_unites_new_leaf_registry_with_existing_unwrapped_descendant_registry() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body></body>")
                .into_runtime()
                .unwrap(),
        ));
        let state = install_generated_bindings(scope, context, dom, RealmId(308), 1).unwrap();
        {
            v8::scope!(let scope, scope);
            let fragment = v8::Local::<v8::Object>::try_from(eval(scope, r#"(()=>{
                const oldRegistry=new CustomElementRegistry();
                oldRegistry.define('x-old',class extends HTMLElement{ping(){return 42}});
                const source=document.createElement('section');
                source.appendChild(document.createElement('x-old',{customElementRegistry:oldRegistry}));
                globalThis.fragment=document.createDocumentFragment();
                fragment.appendChild(source.cloneNode(true));
                const newRegistry=new CustomElementRegistry();
                newRegistry.define('x-new',class extends HTMLElement{ping(){return 73}});
                globalThis.held=document.createElement('x-new',{customElementRegistry:newRegistry});
                return fragment;
            })()"#)).unwrap();
            let leaf = v8::Local::<v8::Object>::try_from(eval(scope, "held")).unwrap();
            let parent = resolve_receiver(scope, &state, fragment, "Node").unwrap();
            let node = resolve_receiver(scope, &state, leaf, "Node").unwrap();
            let old = graph(scope, fragment);
            state
                .dom
                .borrow_mut()
                .insert_dom_node(parent, node, None)
                .unwrap();
            assert!(join_detached_components(scope, &state).unwrap());
            let current = graph(scope, leaf);
            assert!(old.strict_equals(current.into()));
            eval(scope, "fragment=null");
        }
        scope.low_memory_notification();
        scope.low_memory_notification();
        {
            v8::scope!(let scope, scope);
            assert!(
                eval(
                    scope,
                    r#"(()=>{
                const old=held.parentNode.firstChild.firstChild;
                return old.ping()===42 && held.ping()===73
                    && old.customElementRegistry.get('x-old')===old.constructor
                    && held.customElementRegistry.get('x-new')===held.constructor;
            })()"#
                )
                .is_true()
            );
        }
    }
}

#[cfg(test)]
mod agent_publication_tests {
    use super::*;

    fn counts() -> [u64; 3] {
        AGENT_REFRESHES.with(Cell::get)
    }

    fn graph<'s>(
        scope: &mut v8::PinScope<'s, '_>,
        object: v8::Local<v8::Object>,
    ) -> v8::Local<'s, v8::Array> {
        let field = object.get_internal_field(scope, 5).unwrap();
        let value = v8::Local::<v8::Value>::try_from(field).unwrap();
        v8::Local::<v8::Array>::try_from(value).unwrap()
    }

    fn contains(
        scope: &mut v8::PinScope,
        array: v8::Local<v8::Array>,
        object: v8::Local<v8::Object>,
    ) -> bool {
        (0..array.length()).any(|index| {
            array
                .get_index(scope, index)
                .is_some_and(|value| value.strict_equals(object.into()))
        })
    }

    fn same_members(
        scope: &mut v8::PinScope,
        left: v8::Local<v8::Array>,
        right: v8::Local<v8::Array>,
    ) -> bool {
        left.length() == right.length()
            && (0..left.length()).all(|index| {
                let value = left.get_index(scope, index).unwrap();
                (0..right.length()).any(|other| {
                    right
                        .get_index(scope, other)
                        .is_some_and(|candidate| candidate.strict_equals(value))
                })
            })
    }

    #[test]
    fn shared_reads_reuse_the_publication_and_mutations_republish_only_their_trees() {
        super::super::tests::initialize_v8();
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body></body>")
                .into_runtime()
                .unwrap(),
        ));
        let parsed = oryn_dom::html::parse("<section id=kept><span>text</span></section>");
        let child_document = dom
            .borrow_mut()
            .import_subtree(&parsed.dom, parsed.document)
            .unwrap();
        let kept = dom
            .borrow()
            .get_element_by_id(child_document, "kept")
            .unwrap()
            .unwrap();
        let (section, bold) = {
            let mut dom = dom.borrow_mut();
            let section = dom.create_element("section");
            let bold = dom.create_element("b");
            dom.append_child(section, bold).unwrap();
            dom.retain_native(section).unwrap();
            dom.retain_native(bold).unwrap();
            (section, bold)
        };
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let handles, &mut isolate);
        let root_context = v8::Context::new(handles, Default::default());
        let child_context = v8::Context::new(handles, Default::default());
        let root_state = {
            let scope = &mut v8::ContextScope::new(handles, root_context);
            install_generated_bindings(scope, root_context, dom.clone(), RealmId(921), 1).unwrap()
        };
        let child_state = {
            let scope = &mut v8::ContextScope::new(handles, child_context);
            install_generated_bindings_with_root(
                scope,
                child_context,
                dom.clone(),
                RealmId(922),
                2,
                child_document,
            )
            .unwrap()
        };
        let scope = &mut v8::ContextScope::new(handles, root_context);

        // One node wrapped by the root realm and then read through the child
        // realm: the first read unites the realms, the next fifty change
        // nothing and must not read every wrapper again.
        let first = wrap_node(scope, &root_state, kept).unwrap();
        let before = counts();
        let shared = wrap_node(scope, &child_state, kept).unwrap();
        assert!(shared.strict_equals(first.into()));
        let published = counts();
        assert_eq!(published[0], before[0] + 1);
        for _ in 0..50 {
            let again = wrap_node(scope, &child_state, kept).unwrap();
            assert!(again.strict_equals(first.into()));
        }
        let reused = counts();
        assert_eq!(reused[0], published[0]);
        assert_eq!(reused[1], published[1]);
        assert_eq!(reused[2], published[2] + 50);

        // A detached tree wrapped by both realms: each new wrapper republishes
        // that tree only, and both wrappers share one united array.
        let section_wrapper = wrap_node(scope, &root_state, section).unwrap();
        let bold_wrapper = wrap_node(scope, &child_state, bold).unwrap();
        let joined = counts();
        assert_eq!(joined[0], reused[0]);
        assert_eq!(joined[1], reused[1] + 2);
        let united = graph(scope, section_wrapper);
        assert!(united.strict_equals(graph(scope, bold_wrapper).into()));
        assert!(contains(scope, united, section_wrapper));
        assert!(contains(scope, united, bold_wrapper));
        assert!(!contains(scope, united, first));

        // Splitting the tree names both halves in the journal: neither half
        // may keep tracing the other.
        dom.borrow_mut().remove_child(section, bold).unwrap();
        refresh(scope, &root_state);
        let split = counts();
        assert_eq!(split[0], joined[0]);
        assert_eq!(split[1], joined[1] + 1);
        let alone = graph(scope, bold_wrapper);
        assert!(contains(scope, alone, bold_wrapper));
        assert!(!contains(scope, alone, section_wrapper));
        let rest = graph(scope, section_wrapper);
        assert!(contains(scope, rest, section_wrapper));
        assert!(!contains(scope, rest, bold_wrapper));

        // The complete publication computes the same members.
        refresh_agent(scope, &root_state);
        assert_eq!(counts()[0], split[0] + 1);
        let complete = graph(scope, bold_wrapper);
        assert!(same_members(scope, alone, complete));
        let complete = graph(scope, section_wrapper);
        assert!(same_members(scope, rest, complete));

        // It is reusable in turn: the child realm first consumes the removal
        // for its own wrapper, then the shared read finds nothing to publish.
        let again = wrap_node(scope, &child_state, kept).unwrap();
        assert!(again.strict_equals(first.into()));
        let last = counts();
        assert_eq!(last[0], split[0] + 1);
        assert_eq!(last[2], reused[2] + 1);
        let alone = graph(scope, bold_wrapper);
        assert!(contains(scope, alone, bold_wrapper));
        assert!(!contains(scope, alone, section_wrapper));
    }

    // Two realms over one arena, entered in the root document's context: the
    // root document's realm and the realm of an imported, unhosted document.
    macro_rules! two_realms {
        ($root:expr, $child:expr => $dom:ident, $child_document:ident, $root_context:ident,
            $root_state:ident, $child_state:ident, $scope:ident) => {
            super::super::tests::initialize_v8();
            let $dom = Rc::new(RefCell::new(
                oryn_dom::html::parse($root).into_runtime().unwrap(),
            ));
            let parsed = oryn_dom::html::parse($child);
            let $child_document = $dom
                .borrow_mut()
                .import_subtree(&parsed.dom, parsed.document)
                .unwrap();
            let mut isolate = v8::Isolate::new(Default::default());
            v8::scope!(let handles, &mut isolate);
            let $root_context = v8::Context::new(handles, Default::default());
            let child_context = v8::Context::new(handles, Default::default());
            let token = v8::String::new(handles, "agent-publication").unwrap();
            $root_context.set_security_token(token.into());
            child_context.set_security_token(token.into());
            let $root_state = {
                let scope = &mut v8::ContextScope::new(handles, $root_context);
                install_generated_bindings(scope, $root_context, $dom.clone(), RealmId(931), 1)
                    .unwrap()
            };
            let $child_state = {
                let scope = &mut v8::ContextScope::new(handles, child_context);
                install_generated_bindings_with_root(
                    scope,
                    child_context,
                    $dom.clone(),
                    RealmId(932),
                    2,
                    $child_document,
                )
                .unwrap()
            };
            let $scope = &mut v8::ContextScope::new(handles, $root_context);
        };
    }

    fn registry_stamp(scope: &mut v8::PinScope) -> AgentGraphStamp {
        scope
            .get_slot::<BindingStateRegistry>()
            .unwrap()
            .agent_wrapper_graph
            .borrow()
            .clone()
            .expect("a complete publication leaves a stamp")
    }

    // (binding instance, wrapper) of a node wrapper object.
    type Member = (u64, WrapperId);

    fn live_wrappers<'s>(
        scope: &mut v8::PinScope<'s, '_>,
        states: &[&Rc<V8BindingState>],
    ) -> Vec<(Member, v8::Local<'s, v8::Object>)> {
        let mut live = Vec::new();
        for state in states {
            for (id, object) in state.objects.borrow().iter() {
                if let Some(local) = object.handle.to_local(scope) {
                    live.push(((state.instance_id, *id), local));
                }
            }
        }
        live
    }

    // What each wrapper traces through internal field 5; None when the field
    // holds no array.
    fn retention_sets(
        scope: &mut v8::PinScope,
        live: &[(Member, v8::Local<v8::Object>)],
    ) -> BTreeMap<Member, Option<BTreeSet<Member>>> {
        let mut sets = BTreeMap::new();
        for (member, object) in live {
            let array = object
                .get_internal_field(scope, 5)
                .and_then(|field| v8::Local::<v8::Value>::try_from(field).ok())
                .and_then(|value| v8::Local::<v8::Array>::try_from(value).ok());
            let mut traced = None;
            if let Some(array) = array {
                let mut members = BTreeSet::new();
                for index in 0..array.length() {
                    let value = array.get_index(scope, index).unwrap();
                    let found = live
                        .iter()
                        .find(|(_, candidate)| value.strict_equals((*candidate).into()))
                        .map(|(member, _)| *member)
                        .expect("a retention array holds only live node wrappers");
                    members.insert(found);
                }
                traced = Some(members);
            }
            sets.insert(*member, traced);
        }
        sets
    }

    /// The retention sets the incremental path left on every live wrapper of
    /// `states` must be the ones a complete publication computes from the
    /// current tree and wrapper tables. The complete publication is then in
    /// force (same members, current stamp), so later steps start from it.
    fn assert_matches_complete_publication(
        scope: &mut v8::PinScope,
        states: &[&Rc<V8BindingState>],
        step: &str,
    ) {
        v8::scope!(let scope, scope);
        let live = live_wrappers(scope, states);
        let incremental = retention_sets(scope, &live);
        let before = counts();
        refresh_agent(scope, states[0]);
        assert_eq!(
            counts()[0],
            before[0] + 1,
            "no complete publication to compare with after {step}"
        );
        let complete = retention_sets(scope, &live);
        assert_eq!(incremental, complete, "retention sets after {step}");
    }

    // Run in the root realm. `other` is the child realm's document, so
    // other.createElement and methods of nodes it created run in, and wrap
    // into, the child realm.
    const SCRIPTED_MUTATIONS: &[(&str, &str)] = &[
        (
            "wrappers in both realms",
            "globalThis.host=document.createElement('div');document.body.appendChild(host);\
             globalThis.foreign=other.createElement('section');foreign.marker=1;\
             globalThis.leaf=document.createElement('b');\
             globalThis.para=other.getElementById('para');",
        ),
        (
            "append",
            "host.appendChild(foreign);foreign.appendChild(leaf);",
        ),
        ("remove", "host.removeChild(foreign);"),
        (
            "move between parents",
            "globalThis.frag=document.createDocumentFragment();frag.appendChild(leaf);\
             globalThis.second=other.createElement('article');second.appendChild(leaf);\
             foreign.appendChild(second);",
        ),
        (
            "adopt into the other document",
            "other.adoptNode(foreign);para.parentNode.appendChild(foreign);",
        ),
        (
            "clone",
            "globalThis.copy=foreign.cloneNode(true);\
             globalThis.copied=copy.firstChild.firstChild;host.appendChild(copy);",
        ),
        (
            "shadow root attach",
            "globalThis.shadow=host.attachShadow({mode:'open'});\
             globalThis.inner=other.createElement('span');shadow.appendChild(inner);",
        ),
        (
            "template content",
            "globalThis.template=document.createElement('template');\
             template.innerHTML='<i>inert</i>';globalThis.inert=template.content.firstChild;\
             template.content.appendChild(other.createElement('u'));host.appendChild(template);",
        ),
        (
            "text split",
            "globalThis.text=other.createTextNode('abcdef');leaf.appendChild(text);\
             globalThis.tail=text.splitText(3);",
        ),
        ("text merge", "leaf.normalize();"),
        (
            "replaceChildren",
            "globalThis.emphasis=other.createElement('em');host.replaceChildren(leaf,emphasis);",
        ),
        (
            "range extract",
            "globalThis.range=document.createRange();range.selectNodeContents(host);\
             globalThis.extracted=range.extractContents();\
             globalThis.first=extracted.firstChild;",
        ),
        ("remove from the other document", "foreign.remove();"),
        (
            "attribute node",
            "globalThis.attribute=document.createAttribute('data-k');attribute.value='v';\
             leaf.setAttributeNode(attribute);",
        ),
        (
            "attribute node removal",
            "leaf.removeAttributeNode(attribute);",
        ),
        (
            "reinsert",
            "document.body.appendChild(extracted);host.appendChild(foreign);",
        ),
    ];

    fn run_scripted_mutations(compare_each_step: bool) {
        two_realms!("<body></body>", "<body><p id=para>text</p></body>"
            => _dom, child_document, root_context, root_state, child_state, scope);
        let states = [&root_state, &child_state];
        let other = wrap_node(scope, &child_state, child_document).unwrap();
        let key = v8::String::new(scope, "other").unwrap();
        root_context
            .global(scope)
            .set(scope, key.into(), other.into());
        // The root realm reads the child realm's wrapper: the realms are united.
        let before = counts();
        let shared = wrap_node(scope, &root_state, child_document).unwrap();
        assert!(shared.strict_equals(other.into()));
        assert!(counts()[0] > before[0]);
        let mut restricted = 0;
        for (step, source) in SCRIPTED_MUTATIONS {
            let before = counts();
            super::super::test_eval::eval(scope, source);
            // The engine refreshes the realm that ran the operation; the other
            // realm's graph may lag, as it does between its own operations.
            refresh(scope, &root_state);
            restricted += counts()[1] - before[1];
            if compare_each_step {
                assert_matches_complete_publication(scope, &states, step);
            }
        }
        assert_matches_complete_publication(scope, &states, "the whole sequence");
        assert!(
            restricted > 0,
            "the sequence never took the restricted publication"
        );
        assert!(
            super::super::test_eval::eval(
                scope,
                "foreign.marker===1&&first===leaf&&leaf.parentNode===document.body\
                 &&foreign.parentNode===host&&leaf.firstChild.data==='abcdef'"
            )
            .is_true()
        );
    }

    #[test]
    fn scripted_mutations_leave_the_retention_sets_of_a_complete_publication_at_each_step() {
        run_scripted_mutations(true);
    }

    #[test]
    fn scripted_mutations_accumulate_to_the_retention_sets_of_a_complete_publication() {
        run_scripted_mutations(false);
    }

    #[test]
    fn restricted_publications_keep_another_realms_wrapper_and_expando_through_gc() {
        two_realms!("<body><section id=tree><i id=leaf></i></section></body>", "<body></body>"
            => dom, _child_document, _root_context, root_state, child_state, scope);
        let (tree, leaf) = {
            let dom = dom.borrow();
            (
                dom.find_by_id("tree").unwrap(),
                dom.find_by_id("leaf").unwrap(),
            )
        };
        let body = dom.borrow().arena().get(tree).unwrap().parent.unwrap();
        // The leaf is wrapped by the child realm and carries an expando; the
        // test keeps the root realm's wrapper of its parent and nothing else.
        let (held, weak) = {
            v8::scope!(let scope, scope);
            let tree_wrapper = wrap_node(scope, &root_state, tree).unwrap();
            let leaf_wrapper = wrap_node(scope, &child_state, leaf).unwrap();
            let shared = wrap_node(scope, &root_state, leaf).unwrap();
            assert!(shared.strict_equals(leaf_wrapper.into()));
            let key = v8::String::new(scope, "saved").unwrap();
            let value = v8::Integer::new(scope, 73);
            assert_eq!(
                leaf_wrapper.set(scope, key.into(), value.into()),
                Some(true)
            );
            (
                v8::Global::new(scope, tree_wrapper),
                v8::Weak::new(scope, leaf_wrapper),
            )
        };
        scope.low_memory_notification();
        assert!(!weak.is_empty());

        // Disconnecting the tree releases the leaf's own root in the child
        // realm. Each realm's rebuild publishes only the trees it touched.
        let before = counts();
        dom.borrow_mut().remove_child(body, tree).unwrap();
        refresh(scope, &root_state);
        refresh(scope, &child_state);
        let after = counts();
        assert_eq!(
            after[0], before[0],
            "the removal fell back to a complete publication"
        );
        assert_eq!(after[1], before[1] + 2);
        let arena = dom.borrow().arena().id();
        let id = child_state
            .wrappers
            .borrow()
            .lookup(arena, child_state.realm, leaf)
            .unwrap();
        assert!(
            child_state
                .objects
                .borrow()
                .get(&id)
                .unwrap()
                .connected_root
                .is_none()
        );
        scope.low_memory_notification();
        {
            v8::scope!(let scope, scope);
            let survivor = weak
                .to_local(scope)
                .expect("the detached tree lost the other realm's wrapper");
            let key = v8::String::new(scope, "saved").unwrap();
            let expected = v8::Integer::new(scope, 73);
            assert!(
                survivor
                    .get(scope, key.into())
                    .is_some_and(|value| value.strict_equals(expected.into()))
            );
            let again = wrap_node(scope, &root_state, leaf).unwrap();
            assert!(again.strict_equals(survivor.into()));
            let tree_wrapper = v8::Local::new(scope, &held);
            let united = graph(scope, tree_wrapper);
            assert!(contains(scope, united, survivor));
        }

        // Reconnected and disconnected once more, still without a complete
        // publication, the same object and expando survive another collection.
        let before = counts();
        dom.borrow_mut().append_child(body, tree).unwrap();
        refresh(scope, &root_state);
        refresh(scope, &child_state);
        dom.borrow_mut().remove_child(body, tree).unwrap();
        refresh(scope, &child_state);
        refresh(scope, &root_state);
        assert_eq!(counts()[0], before[0]);
        scope.low_memory_notification();
        {
            v8::scope!(let scope, scope);
            let survivor = weak
                .to_local(scope)
                .expect("the second removal lost the other realm's wrapper");
            let key = v8::String::new(scope, "saved").unwrap();
            let expected = v8::Integer::new(scope, 73);
            assert!(
                survivor
                    .get(scope, key.into())
                    .is_some_and(|value| value.strict_equals(expected.into()))
            );
        }
    }

    #[test]
    fn restricted_publications_release_a_removed_subtree_of_another_realm() {
        two_realms!("<body></body>", "<body></body>"
            => dom, _child_document, _root_context, root_state, child_state, scope);
        let (section, bold) = {
            let mut dom = dom.borrow_mut();
            let section = dom.create_element("section");
            let bold = dom.create_element("b");
            dom.append_child(section, bold).unwrap();
            dom.retain_native(section).unwrap();
            dom.retain_native(bold).unwrap();
            (section, bold)
        };
        // One detached tree: its root wrapped by the root realm and kept, its
        // child wrapped by the child realm and dropped.
        let (held, weak) = {
            v8::scope!(let scope, scope);
            let section_wrapper = wrap_node(scope, &root_state, section).unwrap();
            let bold_wrapper = wrap_node(scope, &child_state, bold).unwrap();
            let shared = wrap_node(scope, &root_state, bold).unwrap();
            assert!(shared.strict_equals(bold_wrapper.into()));
            let united = graph(scope, section_wrapper);
            assert!(contains(scope, united, bold_wrapper));
            (
                v8::Global::new(scope, section_wrapper),
                v8::Weak::new(scope, bold_wrapper),
            )
        };
        scope.low_memory_notification();
        assert!(
            !weak.is_empty(),
            "the united tree must keep the other realm's wrapper"
        );

        let before = counts();
        dom.borrow_mut().remove_child(section, bold).unwrap();
        refresh(scope, &root_state);
        refresh(scope, &child_state);
        let after = counts();
        assert_eq!(
            after[0], before[0],
            "the removal fell back to a complete publication"
        );
        assert_eq!(after[1], before[1] + 2);
        scope.low_memory_notification();
        assert!(
            weak.is_empty(),
            "the former tree still traces the removed subtree"
        );
        v8::scope!(let scope, scope);
        let section_wrapper = v8::Local::new(scope, &held);
        let rest = graph(scope, section_wrapper);
        assert!(contains(scope, rest, section_wrapper));
    }

    fn object<'s>(scope: &mut v8::PinScope<'s, '_>, expression: &str) -> v8::Local<'s, v8::Object> {
        let value = super::super::test_eval::eval(scope, expression);
        v8::Local::<v8::Object>::try_from(value).unwrap()
    }

    #[test]
    fn a_document_wrapper_is_published_completely_only_when_the_document_is_older() {
        two_realms!("<body></body>", "<body><section id=kept></section></body>"
            => dom, child_document, _root_context, root_state, child_state, scope);
        let kept = dom
            .borrow()
            .get_element_by_id(child_document, "kept")
            .unwrap()
            .unwrap();
        let first = wrap_node(scope, &root_state, kept).unwrap();
        let shared = wrap_node(scope, &child_state, kept).unwrap();
        assert!(shared.strict_equals(first.into()));
        // The root document and its implementation object exist beforehand.
        super::super::test_eval::eval(scope, "document.implementation");

        // A document created by the operation that returns its wrapper: no
        // wrapped node can have it as node document yet, so neither the arena
        // nor every wrapper of the agent is read.
        let before = counts();
        let scans = OWNER_DOCUMENT_SCANS.with(Cell::get);
        super::super::test_eval::eval(
            scope,
            "globalThis.created=document.implementation.createHTMLDocument('');",
        );
        let after = counts();
        assert_eq!(after[0], before[0], "a complete publication ran");
        assert!(after[1] > before[1]);
        assert_eq!(OWNER_DOCUMENT_SCANS.with(Cell::get), scans);
        // Its later nodes are united with it as they are wrapped.
        super::super::test_eval::eval(scope, "globalThis.owned=created.createTextNode('owned');");
        let created = object(scope, "created");
        let owned = object(scope, "owned");
        let united = graph(scope, owned);
        assert!(contains(scope, united, owned));
        assert!(contains(scope, united, created));
        assert_eq!(counts()[0], before[0], "a complete publication ran");

        let document_with_node = || {
            let mut dom = dom.borrow_mut();
            let document = dom.create(NodeKind::Document);
            let text = dom.create_text("text");
            dom.set_node_document(text, document).unwrap();
            dom.retain_native(document).unwrap();
            dom.retain_native(text).unwrap();
            (document, text)
        };

        // Another realm wrapped a node of the document and published before
        // the document itself got a wrapper: the journal since that
        // publication does not name the node's tree, so only the complete
        // publication gives it the new ownerDocument edge.
        let (document, text) = document_with_node();
        let text_wrapper = wrap_node(scope, &child_state, text).unwrap();
        let before = counts();
        let document_wrapper = wrap_node(scope, &root_state, document).unwrap();
        assert_eq!(counts()[0], before[0] + 1);
        let united = graph(scope, text_wrapper);
        assert!(contains(scope, united, text_wrapper));
        assert!(contains(scope, united, document_wrapper));

        // The same realm wrapped the node in an earlier refresh: the document
        // is older than that refresh and the scan finds the node's tree.
        let (document, text) = document_with_node();
        let text_wrapper = wrap_node(scope, &root_state, text).unwrap();
        let scans = OWNER_DOCUMENT_SCANS.with(Cell::get);
        let before = counts();
        let document_wrapper = wrap_node(scope, &root_state, document).unwrap();
        assert_eq!(OWNER_DOCUMENT_SCANS.with(Cell::get), scans + 1);
        assert_eq!(counts()[0], before[0] + 1);
        let united = graph(scope, text_wrapper);
        assert!(contains(scope, united, text_wrapper));
        assert!(contains(scope, united, document_wrapper));
    }

    #[test]
    fn unprovable_restrictions_fall_back_to_the_complete_publication() {
        two_realms!("<body></body>", "<body><section id=kept></section></body>"
            => dom, child_document, _root_context, root_state, child_state, scope);
        let kept = dom
            .borrow()
            .get_element_by_id(child_document, "kept")
            .unwrap()
            .unwrap();
        let parsed = oryn_dom::html::parse("<body></body>");
        let replacement = dom
            .borrow_mut()
            .import_subtree(&parsed.dom, parsed.document)
            .unwrap();
        let _replacement_custody = oryn_dom::TrackedNodeLease::new(&dom, replacement).unwrap();
        let first = wrap_node(scope, &root_state, kept).unwrap();
        let shared = wrap_node(scope, &child_state, kept).unwrap();
        assert!(shared.strict_equals(first.into()));
        // With a current stamp and nothing journaled, restricting to no tree
        // at all is provably complete.
        let united = counts();
        assert!(publish_agent_groups(
            scope,
            &root_state,
            BTreeSet::new(),
            BTreeSet::new()
        ));
        assert_eq!(counts()[1], united[1] + 1);

        // A tree larger than the walk budget (64 nodes plus the number of
        // wrapper objects): the rebuild of its first wrapper abandons the walk.
        let large = {
            let mut dom = dom.borrow_mut();
            let large = dom.create_element("ul");
            dom.retain_native(large).unwrap();
            for _ in 0..200 {
                let item = dom.create_element("li");
                dom.append_child(large, item).unwrap();
            }
            large
        };
        let before = counts();
        let large_wrapper = wrap_node(scope, &root_state, large).unwrap();
        let after = counts();
        assert_eq!(after[0], before[0] + 1);
        assert_eq!(after[1], before[1]);
        let published = graph(scope, large_wrapper);
        assert!(contains(scope, published, large_wrapper));

        // More entries than the journal keeps (16,384) since the stamp.
        let overflow = || {
            let mut dom = dom.borrow_mut();
            for _ in 0..16_400 {
                let _ = dom.create_text("overflow");
            }
        };
        overflow();
        let before = counts();
        assert!(!publish_agent_groups(
            scope,
            &root_state,
            BTreeSet::new(),
            BTreeSet::new()
        ));
        assert_eq!(counts(), before, "a refused restriction publishes nothing");
        refresh_agent_after_shared_read(scope, &root_state);
        let after = counts();
        assert_eq!(after[0], before[0] + 1);
        assert_eq!(after[2], before[2]);
        refresh_agent_after_shared_read(scope, &root_state);
        assert_eq!(counts()[0], after[0]);
        assert_eq!(counts()[2], after[2] + 1);
        assert!(publish_agent_groups(
            scope,
            &root_state,
            BTreeSet::new(),
            BTreeSet::new()
        ));
        // The same through the engine's own path: the reading realm's rebuild
        // meets the truncated journal and publishes completely.
        overflow();
        let before = counts();
        let again = wrap_node(scope, &child_state, kept).unwrap();
        assert!(again.strict_equals(first.into()));
        let after = counts();
        assert_eq!(after[0], before[0] + 1);
        assert_eq!(after[1], before[1]);

        // A changed realm set: the child realm's window now shows another
        // document, so the stamp no longer names the realms it united.
        refresh_agent_after_shared_read(scope, &root_state);
        assert!(publish_agent_groups(
            scope,
            &root_state,
            BTreeSet::new(),
            BTreeSet::new()
        ));
        let stamped = registry_stamp(scope);
        child_state
            .replace_initial_document(replacement, 3)
            .unwrap();
        assert_eq!(child_state.document_root(), replacement);
        let before = counts();
        assert!(!publish_agent_groups(
            scope,
            &root_state,
            BTreeSet::new(),
            BTreeSet::new()
        ));
        assert_eq!(counts(), before, "a refused restriction publishes nothing");
        refresh_agent_after_shared_read(scope, &root_state);
        let after = counts();
        assert_eq!(after[0], before[0] + 1);
        assert_eq!(after[2], before[2]);
        let restamped = registry_stamp(scope);
        assert!(restamped.states != stamped.states);
        assert!(restamped.dom == stamped.dom && restamped.arena == stamped.arena);
    }
}
