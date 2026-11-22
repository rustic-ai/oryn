//! Native leases owned by V8's traced object graph are not independent roots.
//! One refresh snapshot keeps multiplicity and exact arena/generation identity.
use super::*;
#[derive(Default)]
pub(super) struct Snapshot {
    owned: BTreeMap<oryn_dom::ArenaId, BTreeMap<NodeId, u32>>,
    live_documents: BTreeMap<oryn_dom::ArenaId, BTreeSet<NodeId>>,
    leases: BTreeSet<usize>,
    /// When set, only leases of these arenas are recorded. A retention proof
    /// reads the ledger of the arena it runs in and no other, so a snapshot
    /// taken for some arenas need not count the native roots of the rest.
    arenas: Option<BTreeSet<oryn_dom::ArenaId>>,
}
#[cfg(test)]
thread_local! {
    /// Live ranges a snapshot capture read from a binding's range store.
    pub(super) static RANGE_STORE_READS: Cell<usize> = const { Cell::new(0) };
}
impl Snapshot {
    pub(super) fn add_ref(&mut self, node: oryn_dom::NodeRef) -> Result<(), V8BindingError> {
        if self
            .arenas
            .as_ref()
            .is_some_and(|arenas| !arenas.contains(&node.arena))
        {
            return Ok(());
        }
        let count = self
            .owned
            .entry(node.arena)
            .or_default()
            .entry(node.node)
            .or_default();
        *count = count
            .checked_add(1)
            .ok_or(V8BindingError::Allocation("traced native lease overflow"))?;
        Ok(())
    }
    pub(super) fn add(&mut self, dom: &SharedDom, node: NodeId) -> Result<(), V8BindingError> {
        self.add_ref(oryn_dom::NodeRef {
            arena: dom.borrow().arena().id(),
            node,
        })
    }
    pub(super) fn add_lease(
        &mut self,
        lease: &Rc<oryn_dom::TrackedNodeLease>,
    ) -> Result<(), V8BindingError> {
        if self.leases.insert(Rc::as_ptr(lease) as usize) {
            let (dom, node) = lease.current();
            self.add(&dom, node)?;
        }
        Ok(())
    }
    pub(super) fn capture(states: &[Rc<V8BindingState>]) -> Result<Self, V8BindingError> {
        Self::capture_scoped(states, None)
    }
    /// As `capture`, recording only the given arenas when `arenas` is set.
    pub(super) fn capture_scoped(
        states: &[Rc<V8BindingState>],
        arenas: Option<BTreeSet<oryn_dom::ArenaId>>,
    ) -> Result<Self, V8BindingError> {
        let mut roots = Self {
            arenas,
            ..Self::default()
        };
        let mut ranges = BTreeSet::new();
        let mut statics = BTreeSet::new();
        let mut iterators = BTreeSet::new();
        let mut owners = BTreeSet::new();
        // An iterator's root and reference can be nodes of any arena, so its
        // store cannot be skipped by its binding's arena as the range store
        // is. The DOM remembers every arena an iterator position was ever
        // placed in: when none of the recorded arenas is one of them, every
        // lease of every iterator would be discarded by `add_ref`, and the
        // stores are not read. A page that holds thousands of iterators
        // otherwise pays for each of them on every generated operation while
        // a proof is asked for in another arena (a retired document's).
        let iterators_recorded = roots.arenas.as_ref().is_none_or(|arenas| {
            arenas
                .iter()
                .any(|arena| oryn_dom::node_iterator_leases_possible_in(*arena))
        });
        for state in states {
            if !owners.insert(Rc::as_ptr(state) as usize) {
                continue;
            }
            let arena = state.dom.borrow().arena().id();
            if !state.execution_retired() {
                roots
                    .live_documents
                    .entry(arena)
                    .or_default()
                    .insert(state.document_root());
            }
            // Frame states can share the same range store. Native identities,
            // not the number of owners or live wrapper handles, define custody.
            // A live Range of this store is a range of this binding's runtime
            // and both its endpoints are nodes of that arena, so a snapshot
            // scoped to other arenas records none of them: the store is not
            // read at all. (A NodeList, an iterator or a tracked lease can
            // name a node of another arena; those are filtered per node.)
            let recorded = roots
                .arenas
                .as_ref()
                .is_none_or(|arenas| arenas.contains(&arena));
            if recorded {
                for id in state.ranges.borrow().keys() {
                    if state.static_ranges.borrow().contains(id) || !ranges.insert((arena, *id)) {
                        continue;
                    }
                    #[cfg(test)]
                    RANGE_STORE_READS.with(|reads| reads.set(reads.get() + 1));
                    let range = state.dom.borrow().live_range(LiveRangeId(*id))?;
                    roots.add_ref(oryn_dom::NodeRef {
                        arena,
                        node: range.start.container,
                    })?;
                    roots.add_ref(oryn_dom::NodeRef {
                        arena,
                        node: range.end.container,
                    })?;
                }
            }
            if statics.insert(Rc::as_ptr(&state.static_range_custody) as usize) {
                static_range_custody::owned_native_roots(state, &mut roots)?;
            }
            node_lists::owned_native_roots(state, &mut roots)?;
            if iterators_recorded {
                node_iterators::owned_native_roots(state, &mut roots, &mut iterators)?;
            }
            text_tracks::owned_native_roots(state, &mut roots)?;
            let objects = state.platform_objects.borrow();
            let mut edges = state.platform_edges.borrow_mut();
            // Only these platform record kinds own native DOM leases. The
            // identities are candidates, not roots, and collection can remove
            // records between snapshots. Preserve exact lease multiplicity.
            edges
                .native_lease_candidates
                .retain(|id| objects.contains_key(id));
            for record in edges
                .native_lease_candidates
                .iter()
                .filter_map(|id| objects.get(id))
            {
                match record {
                    PlatformObjectRecord::SubmitButtonBehavior(record) => {
                        if let Some(lease) = submit_behavior::owned_native_root(&record.borrow()) {
                            roots.add_lease(&lease)?;
                        }
                    }
                    PlatformObjectRecord::MediaTrackList { _root, .. } => {
                        roots.add_lease(&_root.native_lease())?
                    }
                    _ => {}
                }
            }
            if let Some(lease) = state.selected_text_control.borrow().as_ref() {
                let (dom, node) = lease.current();
                roots.add(&dom, node)?;
            }
        }
        Ok(roots)
    }
    /// Validate the whole ledger once, including entries without a registry.
    /// Never hide an ownership bug by saturating subtraction.
    pub(super) fn validate(&self, dom: &DomRuntime) -> Result<(), V8BindingError> {
        if let Some(nodes) = self.owned.get(&dom.arena().id()) {
            for (node, owned) in nodes {
                if *owned > dom.native_root_count(*node)? {
                    return Err(V8BindingError::Allocation(
                        "traced native leases exceed native custody",
                    ));
                }
            }
        }
        Ok(())
    }
    pub(super) fn independent(
        &self,
        dom: &DomRuntime,
        node: NodeId,
    ) -> Result<bool, V8BindingError> {
        let arena = dom.arena().id();
        let actual = dom.native_root_count(node)?;
        let owned = self
            .owned
            .get(&arena)
            .and_then(|nodes| nodes.get(&node))
            .copied()
            .unwrap_or(0);
        if owned > actual {
            return Err(V8BindingError::Allocation(
                "traced native leases exceed native custody",
            ));
        }
        Ok(actual > owned
            || self
                .live_documents
                .get(&arena)
                .is_some_and(|nodes| nodes.contains(&node)))
    }
}

// A private holder makes owner replacement allocation-free after the native
// Range migration commits. The holder itself belongs to V8's traced graph.
fn owner_key<'s>(
    scope: &mut v8::PinScope<'s, '_>,
) -> Result<v8::Local<'s, v8::Private>, V8BindingError> {
    let name = v8::String::new(scope, "oryn.range.owner")
        .ok_or(V8BindingError::Allocation("Range owner key"))?;
    Ok(v8::Private::for_api(scope, Some(name)))
}
fn range_endpoints<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    state: &V8BindingState,
    range: &RangeRecord,
) -> Result<[v8::Local<'s, v8::Object>; 2], V8BindingError> {
    let owner = scope
        .get_slot::<BindingStateRegistry>()
        .and_then(|registry| {
            registry
                .instances
                .borrow()
                .get(&state.instance_id)
                .and_then(RcWeak::upgrade)
        })
        .ok_or(V8BindingError::Allocation("Range endpoint owner"))?;
    let start = wrap_node(scope, &owner, range.start_container)?;
    let end = if range.end_container == range.start_container {
        start
    } else {
        wrap_node(scope, &owner, range.end_container)?
    };
    Ok([start, end])
}
pub(super) fn initialize_range_owner(
    scope: &mut v8::PinScope,
    state: &V8BindingState,
    object: v8::Local<v8::Object>,
    id: u64,
) -> Result<(), V8BindingError> {
    let owner = state
        .global_object
        .to_local(scope)
        .ok_or(V8BindingError::Allocation("Range owner Window"))?;
    let range: RangeRecord = state.dom.borrow().live_range(LiveRangeId(id))?.into();
    let ends = range_endpoints(scope, state, &range)?;
    let template = v8::ObjectTemplate::new(scope);
    template.set_internal_field_count(3);
    let holder = template
        .new_instance(scope)
        .ok_or(V8BindingError::Allocation("Range owner holder"))?;
    holder.set_internal_field(0, owner.into());
    holder.set_internal_field(1, ends[0].into());
    holder.set_internal_field(2, ends[1].into());
    let key = owner_key(scope)?;
    if object.set_private(scope, key, holder.into()) != Some(true) {
        return Err(V8BindingError::JavaScriptException);
    }
    Ok(())
}
pub(super) struct RangeOwner<'s> {
    holder: v8::Local<'s, v8::Object>,
    window: v8::Local<'s, v8::Object>,
    ends: [v8::Local<'s, v8::Object>; 2],
}
impl RangeOwner<'_> {
    pub(super) fn publish(self) {
        self.holder.set_internal_field(0, self.window.into());
        self.holder.set_internal_field(1, self.ends[0].into());
        self.holder.set_internal_field(2, self.ends[1].into());
    }
}
pub(super) fn prepare_range_owner<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    state: &V8BindingState,
    object: v8::Local<v8::Object>,
    range: &RangeRecord,
) -> Result<RangeOwner<'s>, V8BindingError> {
    let key = owner_key(scope)?;
    let holder = object
        .get_private(scope, key)
        .and_then(|value| value.try_cast::<v8::Object>().ok())
        .ok_or(V8BindingError::Allocation("Range owner holder"))?;
    if holder.internal_field_count() != 3 {
        return Err(V8BindingError::Allocation("Range owner holder shape"));
    }
    let window = state
        .global_object
        .to_local(scope)
        .ok_or(V8BindingError::Allocation("Range owner Window"))?;
    let ends = range_endpoints(scope, state, range)?;
    Ok(RangeOwner {
        holder,
        window,
        ends,
    })
}
/// Native tree mutations can retarget live boundaries without a Range setter.
/// Publish all new endpoints before releasing any registry Global. Cache each
/// endpoint wrapper once for the entire pass across shared range stores.
pub(super) fn refresh_range_endpoints(
    scope: &mut v8::PinScope,
    states: &[Rc<V8BindingState>],
) -> Result<(), V8BindingError> {
    let mut wrappers = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for state in states {
        let revision = state.dom.borrow().range_endpoint_revision();
        if revision.is_some() && state.traced_range_revision.get() == revision {
            continue;
        }
        let arena = state.dom.borrow().arena().id();
        let mut objects = Vec::new();
        for (id, record) in state.range_objects.borrow().iter() {
            if state.static_ranges.borrow().contains(id) {
                continue;
            }
            let range = state.dom.borrow().live_range(LiveRangeId(*id))?;
            let endpoints = [range.start.container, range.end.container]
                .map(|node| oryn_dom::NodeRef { arena, node });
            // Offsets do not affect the traced graph. Native tree mutations
            // and cross-arena adoption still compare the actual endpoints.
            if record.traced_endpoints.get() == Some(endpoints) {
                continue;
            }
            if let Some(object) = record.handle.to_local(scope) {
                objects.push((*id, object, endpoints));
            }
        }
        for (id, object, endpoints) in objects {
            if !seen.insert((arena, id)) {
                continue;
            }
            let key = owner_key(scope)?;
            let holder = object
                .get_private(scope, key)
                .and_then(|value| value.try_cast::<v8::Object>().ok())
                .ok_or(V8BindingError::Allocation("Range owner holder"))?;
            if holder.internal_field_count() != 3 {
                return Err(V8BindingError::Allocation("Range owner holder shape"));
            }
            for (index, endpoint) in endpoints.into_iter().enumerate() {
                let node = endpoint.node;
                let wrapper = if let Some(wrapper) = wrappers.get(&(arena, node)) {
                    *wrapper
                } else {
                    let wrapper = wrap_node(scope, state, node)?;
                    wrappers.insert((arena, node), wrapper);
                    wrapper
                };
                holder.set_internal_field(index + 1, wrapper.into());
            }
            if let Some(record) = state.range_objects.borrow().get(&id) {
                record.traced_endpoints.set(Some(endpoints));
            }
        }
        state.traced_range_revision.set(revision);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn eval<'s>(scope: &mut v8::PinScope<'s, '_>, code: &str) -> v8::Local<'s, v8::Value> {
        let code = v8::String::new(scope, code).unwrap();
        v8::Script::compile(scope, code, None)
            .unwrap()
            .run(scope)
            .unwrap()
    }
    #[test]
    fn exact_multiplicity_preserves_an_extra_native_lease_and_rejects_underflow() {
        let mut dom = oryn_dom::html::parse("<body><i></i></body>")
            .into_runtime()
            .unwrap();
        let body = dom.query_selector(dom.document(), "body").unwrap().unwrap();
        let point = BoundaryPoint {
            container: body,
            offset: 0,
        };
        let id = dom.create_live_range(point, point).unwrap();
        assert_eq!(dom.native_root_count(body).unwrap(), 2);
        let mut roots = Snapshot::default();
        for _ in 0..2 {
            roots
                .add_ref(oryn_dom::NodeRef {
                    arena: dom.arena().id(),
                    node: body,
                })
                .unwrap();
        }
        roots.validate(&dom).unwrap();
        assert!(!roots.independent(&dom, body).unwrap());
        dom.retain_native(body).unwrap();
        assert!(roots.independent(&dom, body).unwrap());
        dom.release_native(body).unwrap();
        assert!(!roots.independent(&dom, body).unwrap());
        roots
            .live_documents
            .entry(dom.arena().id())
            .or_default()
            .insert(dom.document());
        assert!(
            roots.independent(&dom, dom.document()).unwrap(),
            "live execution owns its Document without a native lease"
        );
        roots
            .add_ref(oryn_dom::NodeRef {
                arena: dom.arena().id(),
                node: body,
            })
            .unwrap();
        assert!(matches!(
            roots.validate(&dom),
            Err(V8BindingError::Allocation(
                "traced native leases exceed native custody"
            ))
        ));
        dom.drop_live_range(id).unwrap();
        assert_eq!(dom.native_root_count(body).unwrap(), 0);
    }
    // A snapshot scoped to some arenas is the full snapshot restricted to
    // them, and it does not read the range store of a binding whose arena is
    // outside the scope: a page with hundreds of live Ranges does not pay for
    // them when the proof is about another arena.
    #[test]
    fn scoped_snapshot_reads_only_the_range_stores_of_its_arenas() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let first = v8::Context::new(scope, Default::default());
        let second = v8::Context::new(scope, Default::default());
        let runtime = || {
            Rc::new(RefCell::new(
                oryn_dom::html::parse("<body><p>a</p><p>b</p></body>")
                    .into_runtime()
                    .unwrap(),
            ))
        };
        let ranged = {
            let scope = &mut v8::ContextScope::new(scope, first);
            let state =
                install_generated_bindings(scope, first, runtime(), RealmId(951), 1).unwrap();
            assert!(
                eval(
                    scope,
                    r#"(()=>{
                globalThis.held=[];
                const ps=document.querySelectorAll('p');
                for(let j=0;j<ps.length;j++)for(let i=0;i<4;i++){
                    const range=document.createRange();range.selectNodeContents(ps[j]);held.push(range);
                }
                return held.length===8;
            })()"#
                )
                .is_true()
            );
            state
        };
        let other = {
            let scope = &mut v8::ContextScope::new(scope, second);
            let state =
                install_generated_bindings(scope, second, runtime(), RealmId(952), 2).unwrap();
            assert!(eval(scope, "globalThis.held=document.createRange();true").is_true());
            state
        };
        let ranged_arena = ranged.dom.borrow().arena().id();
        let other_arena = other.dom.borrow().arena().id();
        assert_ne!(ranged_arena, other_arena);
        let live = ranged
            .ranges
            .borrow()
            .keys()
            .filter(|id| !ranged.static_ranges.borrow().contains(id))
            .count();
        assert!(live >= 8);
        let other_live = other
            .ranges
            .borrow()
            .keys()
            .filter(|id| !other.static_ranges.borrow().contains(id))
            .count();
        assert!(other_live >= 1);
        let states = [ranged.clone(), other.clone()];
        let reads = || RANGE_STORE_READS.with(Cell::get);

        let before = reads();
        let full = Snapshot::capture(&states).unwrap();
        assert_eq!(reads(), before + live + other_live);

        let before = reads();
        let scoped =
            Snapshot::capture_scoped(&states, Some(BTreeSet::from([other_arena]))).unwrap();
        assert_eq!(
            reads(),
            before + other_live,
            "the range store of an arena outside the scope is not read"
        );
        assert!(!scoped.owned.contains_key(&ranged_arena));
        assert_eq!(scoped.owned.get(&other_arena), full.owned.get(&other_arena));
        assert_eq!(scoped.live_documents, full.live_documents);

        let before = reads();
        let scoped =
            Snapshot::capture_scoped(&states, Some(BTreeSet::from([ranged_arena]))).unwrap();
        assert_eq!(reads(), before + live);
        assert!(!scoped.owned.contains_key(&other_arena));
        assert_eq!(
            scoped.owned.get(&ranged_arena),
            full.owned.get(&ranged_arena)
        );
        let endpoints = scoped
            .owned
            .get(&ranged_arena)
            .map(|nodes| nodes.values().sum::<u32>())
            .unwrap_or(0);
        assert!(endpoints >= 16, "two endpoints for each live Range");
        scoped.validate(&ranged.dom.borrow()).unwrap();

        let before = reads();
        let empty = Snapshot::capture_scoped(&states, Some(BTreeSet::new())).unwrap();
        assert_eq!(reads(), before);
        assert!(empty.owned.is_empty());
    }
    #[test]
    fn scoped_snapshot_reads_no_iterator_store_for_arenas_without_iterator_positions() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let first = v8::Context::new(scope, Default::default());
        let second = v8::Context::new(scope, Default::default());
        let runtime = || {
            Rc::new(RefCell::new(
                oryn_dom::html::parse("<body><p>a</p><p>b</p></body>")
                    .into_runtime()
                    .unwrap(),
            ))
        };
        let iterating = {
            let scope = &mut v8::ContextScope::new(scope, first);
            let state =
                install_generated_bindings(scope, first, runtime(), RealmId(961), 1).unwrap();
            assert!(
                eval(
                    scope,
                    r#"(()=>{
                globalThis.held=[];
                for(let i=0;i<8;i++){
                    const iterator=document.createNodeIterator(document.body);
                    for(let step=0;step<i;step++)iterator.nextNode();
                    held.push(iterator);
                }
                return held.length===8;
            })()"#
                )
                .is_true()
            );
            state
        };
        let idle = {
            let scope = &mut v8::ContextScope::new(scope, second);
            install_generated_bindings(scope, second, runtime(), RealmId(962), 2).unwrap()
        };
        let iterating_arena = iterating.dom.borrow().arena().id();
        let idle_arena = idle.dom.borrow().arena().id();
        assert_ne!(iterating_arena, idle_arena);
        assert_eq!(iterating.node_iterators.borrow().len(), 8);
        assert!(oryn_dom::node_iterator_leases_possible_in(iterating_arena));
        assert!(!oryn_dom::node_iterator_leases_possible_in(idle_arena));
        let states = [iterating.clone(), idle.clone()];
        let reads = || node_iterators::STORE_READS.with(Cell::get);

        let before = reads();
        let full = Snapshot::capture(&states).unwrap();
        assert_eq!(reads(), before + 8);
        let leases = |snapshot: &Snapshot| {
            snapshot
                .owned
                .get(&iterating_arena)
                .map(|nodes| nodes.values().sum::<u32>())
                .unwrap_or(0)
        };
        assert!(
            leases(&full) >= 16,
            "a root and a reference for each iterator"
        );

        // The proof of another arena: every iterator lease would be discarded.
        let before = reads();
        let scoped = Snapshot::capture_scoped(&states, Some(BTreeSet::from([idle_arena]))).unwrap();
        assert_eq!(
            reads(),
            before,
            "no iterator store is read for an arena that never held an iterator position"
        );
        assert_eq!(scoped.owned.get(&idle_arena), full.owned.get(&idle_arena));
        assert!(!scoped.owned.contains_key(&iterating_arena));
        assert_eq!(scoped.live_documents, full.live_documents);

        // The iterators' own arena is recorded exactly as by a full snapshot.
        let before = reads();
        let scoped =
            Snapshot::capture_scoped(&states, Some(BTreeSet::from([iterating_arena]))).unwrap();
        assert_eq!(reads(), before + 8);
        assert_eq!(
            scoped.owned.get(&iterating_arena),
            full.owned.get(&iterating_arena)
        );
        scoped.validate(&iterating.dom.borrow()).unwrap();
    }
    #[test]
    fn platform_lease_candidates_follow_registration_replacement_and_collection() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let dom = Rc::new(RefCell::new(DomRuntime::new()));
        let state = install_generated_bindings(scope, context, dom, RealmId(941), 1).unwrap();
        for _ in 0..128 {
            register_platform_object(&state, PlatformObjectRecord::EventTarget);
        }
        let id = register_platform_object(
            &state,
            PlatformObjectRecord::SubmitButtonBehavior(Default::default()),
        );
        Snapshot::capture(std::slice::from_ref(&state)).unwrap();
        assert_eq!(
            state.platform_edges.borrow().native_lease_candidates,
            BTreeSet::from([id])
        );
        insert_platform_object(&state, id, PlatformObjectRecord::EventTarget);
        Snapshot::capture(std::slice::from_ref(&state)).unwrap();
        assert!(
            state
                .platform_edges
                .borrow()
                .native_lease_candidates
                .is_empty()
        );
        insert_platform_object(
            &state,
            id,
            PlatformObjectRecord::SubmitButtonBehavior(Default::default()),
        );
        state.platform_objects.borrow_mut().remove(&id);
        Snapshot::capture(std::slice::from_ref(&state)).unwrap();
        assert!(
            state
                .platform_edges
                .borrow()
                .native_lease_candidates
                .is_empty()
        );
    }
    #[test]
    fn retired_graph_preserves_original_constructor_and_extra_endpoint_custody_then_collects() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        let (context, state, document, lease) = {
            v8::scope!(let handles,&mut isolate);
            let context = v8::Context::new(handles, Default::default());
            let scope = &mut v8::ContextScope::new(handles, context);
            let dom = Rc::new(RefCell::new(
                oryn_dom::html::parse(
                    "<head><style>body{color:red}</style></head><body><x-kept></x-kept></body>",
                )
                .into_runtime()
                .unwrap(),
            ));
            let state = install_generated_bindings(scope, context, dom, RealmId(901), 1).unwrap();
            let document=eval(scope,r#"(()=>{
                const Original=HTMLSubmitButtonBehavior;globalThis.HTMLSubmitButtonBehavior=function(){throw Error('replacement')};
                document.makeBehavior=()=>new Original();document.rejectSubclass=()=>{try{new(class extends Original{})();return false}catch(e){return e instanceof TypeError}};
                if(!(document.makeBehavior() instanceof Original)||!document.rejectSubclass())throw Error('constructor identity');
                customElements.define('x-kept',class extends HTMLElement{});
                const range=document.createRange();range.selectNodeContents(document.body);range.collapse(true);
                document.held=[range,new StaticRange({startContainer:document.body,startOffset:0,endContainer:document.body,endOffset:0}),document.body.childNodes,document.createNodeIterator(document.body)];
                document.savedSheet=document.styleSheets[0];
                const media=document.createElement('video'),trackNode=document.createElement('track');media.append(trackNode);document.body.append(media);
                const textTrack=trackNode.track;document.mediaHeld=[textTrack,media.audioTracks,media.videoTracks];media.remove();
                return document;
            })()"#).try_cast::<v8::Object>().unwrap();
            let body = state
                .dom
                .borrow()
                .query_selector(state.document_root(), "body")
                .unwrap()
                .unwrap();
            // Complete the host checkpoint for the removed media subtree.
            // The explicit lease below is then the sole independent custody.
            {
                let mut dom = state.dom.borrow_mut();
                let mutations = dom.drain_mutations();
                dom.release_mutation_roots(&mutations).unwrap();
            }
            let lease = oryn_dom::TrackedNodeLease::new(&state.dom, body).unwrap();
            state.retire_execution();
            state.refresh_connected_wrapper_roots(scope);
            let roots = Snapshot::capture(&[state.clone(), state.clone()]).unwrap();
            roots.validate(&state.dom.borrow()).unwrap();
            assert!(roots.independent(&state.dom.borrow(), body).unwrap());
            (
                v8::Weak::new(scope, context),
                state,
                v8::Global::new(scope, document),
                lease,
            )
        };
        isolate.low_memory_notification();
        isolate.low_memory_notification();
        {
            v8::scope!(let handles,&mut isolate);
            let context = context.to_local(handles).unwrap();
            let scope = &mut v8::ContextScope::new(handles, context);
            assert!(eval(scope,"document.makeBehavior().disabled===false && document.rejectSubclass() && document.held[0].startContainer===document.body && document.held[1].endContainer===document.body && document.held[2][0]===document.body.firstChild && document.held[3].root===document.body && document.savedSheet.cssRules.length===1 && document.mediaHeld[0].kind==='subtitles' && document.mediaHeld[1].length===0 && document.mediaHeld[2].length===0").is_true());
        }
        drop(document);
        isolate.low_memory_notification();
        isolate.low_memory_notification();
        {
            v8::scope!(let handles,&mut isolate);
            assert!(
                context.to_local(handles).is_some(),
                "independent native endpoint owner preserves its registry and realm"
            );
        }
        drop(lease);
        {
            v8::scope!(let handles,&mut isolate);
            let context = context.to_local(handles).unwrap();
            let scope = &mut v8::ContextScope::new(handles, context);
            state.refresh_connected_wrapper_roots(scope);
            let body = state
                .dom
                .borrow()
                .query_selector(state.document_root(), "body")
                .unwrap()
                .unwrap();
            let roots = Snapshot::capture(std::slice::from_ref(&state)).unwrap();
            assert!(!roots.independent(&state.dom.borrow(), body).unwrap());
        }
        isolate.low_memory_notification();
        isolate.low_memory_notification();
        v8::scope!(let handles,&mut isolate);
        assert!(
            context.to_local(handles).is_none(),
            "only collectable JS-owned native leases remain"
        );
    }
    #[test]
    fn cached_range_endpoints_follow_native_tree_removal_and_direct_setters() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let handles, &mut isolate);
        let context = v8::Context::new(handles, Default::default());
        let scope = &mut v8::ContextScope::new(handles, context);
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body><div id=old>text</div><p id=next>next</p></body>")
                .into_runtime()
                .unwrap(),
        ));
        let state = install_generated_bindings(scope, context, dom, RealmId(906), 1).unwrap();
        eval(
            scope,
            "globalThis.r=document.createRange();r.selectNodeContents(document.body);r.collapse(true)",
        );
        refresh_range_endpoints(scope, std::slice::from_ref(&state)).unwrap();
        refresh_range_endpoints(scope, std::slice::from_ref(&state)).unwrap();
        // A setter publishes different endpoints, then native removal returns
        // to the previously cached body before the next explicit refresh.
        eval(
            scope,
            "r.selectNodeContents(document.getElementById('old'));r.collapse(true)",
        );
        let old = state
            .dom
            .borrow()
            .query_selector(state.document_root(), "#old")
            .unwrap()
            .unwrap();
        state.dom.borrow_mut().remove(old).unwrap();
        refresh_range_endpoints(scope, std::slice::from_ref(&state)).unwrap();
        assert!(
            eval(
                scope,
                "r.startContainer===document.body&&r.endContainer===document.body"
            )
            .is_true()
        );
        let object = eval(scope, "r").try_cast::<v8::Object>().unwrap();
        let key = owner_key(scope).unwrap();
        let holder = object
            .get_private(scope, key)
            .unwrap()
            .try_cast::<v8::Object>()
            .unwrap();
        let body = eval(scope, "document.body");
        for index in [1, 2] {
            assert!(
                holder
                    .get_internal_field(scope, index)
                    .unwrap()
                    .try_cast::<v8::Value>()
                    .unwrap()
                    .strict_equals(body)
            );
        }
        eval(
            scope,
            "r.selectNodeContents(document.getElementById('next'));r.collapse(false)",
        );
        refresh_range_endpoints(scope, std::slice::from_ref(&state)).unwrap();
        let range = eval(scope, "r").try_cast::<v8::Object>().unwrap();
        let key = owner_key(scope).unwrap();
        let holder = range
            .get_private(scope, key)
            .unwrap()
            .try_cast::<v8::Object>()
            .unwrap();
        let next = eval(scope, "document.getElementById('next')");
        assert!(
            holder
                .get_internal_field(scope, 1)
                .unwrap()
                .try_cast::<v8::Value>()
                .unwrap()
                .strict_equals(next)
        );
        assert!(
            holder
                .get_internal_field(scope, 2)
                .unwrap()
                .try_cast::<v8::Value>()
                .unwrap()
                .strict_equals(next)
        );
    }

    #[test]
    fn native_range_set_without_tree_mutation_refreshes_traced_endpoints() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let handles, &mut isolate);
        let context = v8::Context::new(handles, Default::default());
        let scope = &mut v8::ContextScope::new(handles, context);
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body><p>next</p>")
                .into_runtime()
                .unwrap(),
        ));
        let state = install_generated_bindings(scope, context, dom, RealmId(907), 1).unwrap();
        let object = eval(
            scope,
            "globalThis.r=document.createRange();r.selectNodeContents(document.body);r",
        )
        .try_cast::<v8::Object>()
        .unwrap();
        refresh_range_endpoints(scope, std::slice::from_ref(&state)).unwrap();
        let id = *state.range_objects.borrow().keys().next().unwrap();
        let node = state
            .dom
            .borrow()
            .query_selector(state.document_root(), "p")
            .unwrap()
            .unwrap();
        let cursor = state.dom.borrow().mutation_cursor();
        let point = BoundaryPoint {
            container: node,
            offset: 0,
        };
        state
            .dom
            .borrow_mut()
            .set_live_range(LiveRangeId(id), point, point)
            .unwrap();
        assert_eq!(state.dom.borrow().mutation_cursor(), cursor);
        refresh_range_endpoints(scope, std::slice::from_ref(&state)).unwrap();
        let key = owner_key(scope).unwrap();
        let holder = object
            .get_private(scope, key)
            .unwrap()
            .try_cast::<v8::Object>()
            .unwrap();
        let expected = eval(scope, "document.querySelector('p')");
        for index in [1, 2] {
            assert!(
                holder
                    .get_internal_field(scope, index)
                    .unwrap()
                    .try_cast::<v8::Value>()
                    .unwrap()
                    .strict_equals(expected)
            );
        }
    }
    #[test]
    fn detached_scoped_range_endpoint_keeps_identity_until_its_last_traced_owner_dies() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let handles,&mut isolate);
        let context = v8::Context::new(handles, Default::default());
        let scope = &mut v8::ContextScope::new(handles, context);
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body></body>")
                .into_runtime()
                .unwrap(),
        ));
        let state = install_generated_bindings(scope, context, dom, RealmId(905), 1).unwrap();
        let (endpoint, registry) = {
            v8::scope!(let temporary,scope);
            let values=eval(temporary,r#"(()=>{
            const registry=new CustomElementRegistry();registry.define('x-range-kept',class extends HTMLElement{});
            const endpoint=document.createElement('x-range-kept',{customElementRegistry:registry});endpoint.marker=137;
            globalThis.retainedRange=document.createRange();retainedRange.selectNodeContents(document.body);retainedRange.setStart(endpoint,0);retainedRange.collapse(true);
            return [endpoint,registry];
        })()"#).try_cast::<v8::Array>().unwrap();
            let endpoint = values
                .get_index(temporary, 0)
                .unwrap()
                .try_cast::<v8::Object>()
                .unwrap();
            let registry = values
                .get_index(temporary, 1)
                .unwrap()
                .try_cast::<v8::Object>()
                .unwrap();
            (
                v8::Weak::new(temporary, endpoint),
                v8::Weak::new(temporary, registry),
            )
        };
        scope.low_memory_notification();
        scope.low_memory_notification();
        {
            v8::scope!(let temporary,scope);
            let object = endpoint.to_local(temporary).unwrap();
            let range = eval(temporary, "retainedRange.startContainer");
            assert!(range.strict_equals(object.into()));
            assert!(eval(temporary,"retainedRange.startContainer.marker===137 && retainedRange.startContainer.customElementRegistry.get('x-range-kept')!==undefined").is_true());
            assert!(registry.to_local(temporary).is_some());
        }
        {
            v8::scope!(let temporary,scope);
            assert!(eval(temporary, "delete globalThis.retainedRange").is_true());
        }
        scope.low_memory_notification();
        scope.low_memory_notification();
        state.process_weak_releases().unwrap();
        custom_elements::refresh_native_registry_roots(scope).unwrap();
        scope.low_memory_notification();
        assert!(endpoint.to_local(scope).is_none());
        assert!(registry.to_local(scope).is_none());
    }
    #[test]
    fn cross_realm_range_rebinding_traces_destination_until_the_range_is_released() {
        cross_realm_range_rebinding_traces_destination(false);
    }
    /// The all-realm release sweep refreshes each realm's own roots and then
    /// republishes the agent's registry roots once, after the last realm.
    #[test]
    fn cross_realm_range_rebinding_survives_one_agent_refresh_after_all_realms() {
        cross_realm_range_rebinding_traces_destination(true);
    }
    fn cross_realm_range_rebinding_traces_destination(one_agent_refresh: bool) {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        let (first, second, a, b, range) = {
            v8::scope!(let handles,&mut isolate);
            let first = v8::Context::new(handles, Default::default());
            let second = v8::Context::new(handles, Default::default());
            let token = v8::String::new(handles, "range-retention").unwrap();
            first.set_security_token(token.into());
            second.set_security_token(token.into());
            let a = {
                let scope = &mut v8::ContextScope::new(handles, first);
                let dom = Rc::new(RefCell::new(
                    oryn_dom::html::parse("<body>source</body>")
                        .into_runtime()
                        .unwrap(),
                ));
                install_generated_bindings(scope, first, dom, RealmId(902), 1).unwrap()
            };
            let b = {
                let scope = &mut v8::ContextScope::new(handles, second);
                let dom = Rc::new(RefCell::new(
                    oryn_dom::html::parse("<body>destination</body>")
                        .into_runtime()
                        .unwrap(),
                ));
                install_generated_bindings(scope, second, dom, RealmId(903), 1).unwrap()
            };
            let scope = &mut v8::ContextScope::new(handles, first);
            let target = wrap_node(scope, &b, b.document_root()).unwrap();
            {
                let global = first.global(scope);
                set_object_property(scope, global, "destination", target.into())
            }
            .unwrap();
            let range=eval(scope,"(()=>{const range=document.createRange();range.selectNodeContents(document.body);range.selectNodeContents(destination.body);delete globalThis.destination;return range})()").try_cast::<v8::Object>().unwrap();
            let (owner, id) = range_boundaries::owner(scope, range).unwrap();
            assert!(Rc::ptr_eq(&owner, &b));
            assert_eq!(
                b.dom
                    .borrow()
                    .live_range(LiveRangeId(id))
                    .unwrap()
                    .start
                    .container,
                b.dom
                    .borrow()
                    .query_selector(b.document_root(), "body")
                    .unwrap()
                    .unwrap()
            );
            b.retire_execution();
            if one_agent_refresh {
                b.refresh_own_wrapper_roots(scope);
            } else {
                b.refresh_connected_wrapper_roots(scope);
            }
            a.retire_execution();
            if one_agent_refresh {
                a.refresh_own_wrapper_roots(scope);
                super::super::refresh_agent_registry_roots(scope);
            } else {
                a.refresh_connected_wrapper_roots(scope);
            }
            (
                v8::Weak::new(scope, first),
                v8::Weak::new(scope, second),
                a,
                b,
                v8::Global::new(scope, range),
            )
        };
        isolate.low_memory_notification();
        isolate.low_memory_notification();
        {
            v8::scope!(let handles,&mut isolate);
            let context = first.to_local(handles).unwrap();
            assert!(second.to_local(handles).is_some());
            let scope = &mut v8::ContextScope::new(handles, context);
            let range = v8::Local::new(scope, &range);
            let (owner, id) = range_boundaries::owner(scope, range).unwrap();
            assert!(Rc::ptr_eq(&owner, &b));
            assert_eq!(
                owner
                    .dom
                    .borrow()
                    .arena()
                    .text_content(
                        owner
                            .dom
                            .borrow()
                            .live_range(LiveRangeId(id))
                            .unwrap()
                            .start
                            .container
                    )
                    .unwrap(),
                "destination"
            );
        }
        drop(range);
        isolate.low_memory_notification();
        isolate.low_memory_notification();
        v8::scope!(let handles,&mut isolate);
        assert!(first.to_local(handles).is_none());
        assert!(second.to_local(handles).is_none());
        drop((a, b));
    }
}
