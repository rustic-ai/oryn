//! Blob URL entries captured when a load is started.
//!
//! URL and File API resolve a blob URL entry when the URL is parsed, so a
//! navigation or script load begun before `URL.revokeObjectURL()` still
//! succeeds. The parent keeps the resolved entry for that one load. A capture
//! is never a value a worker can present: it is found again only from
//! identities the parent verifies itself (the initiating document, or the
//! navigable being navigated) plus the URL.
//!
//! Every capture has an owner (the initiating document), one use, a deadline,
//! a per-owner count bound and a byte bound shared with the blob URL store.
use super::NativeBlobResource;
use crate::agent_registry::AgentOwner;
use oryn_common::v3::PageId;
use oryn_js::message_wire::WindowTarget;
use std::{sync::Arc, time::Instant};

/// Outstanding captures one document may hold.
pub(crate) const MAX_PER_OWNER: usize = 16;
/// The blob URL store byte budget enforced by `register_native_blob`.
/// Captured bytes are charged to the same total; this is not a second budget.
pub(crate) const STORE_BYTES: usize = 64 * 1024 * 1024;

/// Who may use a capture. No variant is derived from worker-supplied data
/// other than identities the parent has already authenticated.
pub(crate) enum Consumer {
    /// The root navigation the parent queued for `page`. `pending` is true
    /// only while that queued navigation is still the latest one of the page
    /// and has not reached a terminal result.
    Queued {
        page: PageId,
        pending: Arc<dyn Fn() -> bool + Send + Sync>,
    },
    /// A script navigation of exactly this document's navigable.
    Target(AgentOwner),
    /// The first navigation of a page created by the same open request, while
    /// no root document has been published for it since the capture.
    Initial { page: PageId, epoch: u64 },
    /// An iframe/frame element load started by the initiating document.
    FrameElement,
    /// A classic or module script element load started by the initiating
    /// document.
    Script,
    /// The page open of a hyperlink the initiating document followed.
    LinkOpen,
}
impl Consumer {
    /// The navigable a navigation capture is for: page and frame token.
    fn navigable(&self) -> Option<(PageId, Option<&str>)> {
        match self {
            Self::Queued { page, .. } | Self::Initial { page, .. } => Some((*page, None)),
            Self::Target(AgentOwner::Window { page, target, .. }) => Some((
                *page,
                match target {
                    WindowTarget::Root => None,
                    WindowTarget::Frame(token) => Some(token.as_str()),
                },
            )),
            Self::Target(AgentOwner::Agent(_))
            | Self::FrameElement
            | Self::Script
            | Self::LinkOpen => None,
        }
    }
    fn pending(&self) -> bool {
        match self {
            Self::Queued { pending, .. } => pending(),
            _ => true,
        }
    }
}

/// What the parent has authenticated about the request asking for the bytes.
pub(crate) enum Claim<'a> {
    /// A navigation whose current target document is `target`; `root_epoch`
    /// is the current root security epoch of that page.
    Navigation {
        target: &'a AgentOwner,
        root_epoch: u64,
    },
    FrameElement(&'a AgentOwner),
    Script(&'a AgentOwner),
    /// A link page open whose source document is this one.
    LinkOpen(&'a AgentOwner),
}

/// A blob destination admitted for a page open, resolved once for the opener.
pub(crate) struct BlobPageOpen {
    pub(crate) initiator: AgentOwner,
    pub(crate) url: String,
    pub(crate) resource: NativeBlobResource,
}

pub(crate) struct Capture {
    initiator: AgentOwner,
    url: String,
    consumer: Consumer,
    resource: NativeBlobResource,
    deadline: Instant,
}
impl Capture {
    pub(crate) fn new(
        initiator: AgentOwner,
        url: &str,
        consumer: Consumer,
        resource: NativeBlobResource,
        deadline: Instant,
    ) -> Self {
        Self {
            initiator,
            url: key(url).to_owned(),
            consumer,
            resource,
            deadline,
        }
    }
    fn matches(&self, claim: &Claim<'_>) -> bool {
        match (&self.consumer, claim) {
            (
                Consumer::Queued { page, .. },
                Claim::Navigation {
                    target:
                        AgentOwner::Window {
                            page: claimed,
                            target: WindowTarget::Root,
                            ..
                        },
                    ..
                },
            ) => page == claimed,
            (Consumer::Target(owner), Claim::Navigation { target, .. }) => owner == *target,
            (
                Consumer::Initial { page, epoch },
                Claim::Navigation {
                    target:
                        AgentOwner::Window {
                            page: claimed,
                            target: WindowTarget::Root,
                            ..
                        },
                    root_epoch,
                },
            ) => page == claimed && epoch == root_epoch,
            (Consumer::FrameElement, Claim::FrameElement(owner))
            | (Consumer::Script, Claim::Script(owner))
            | (Consumer::LinkOpen, Claim::LinkOpen(owner)) => &self.initiator == *owner,
            _ => false,
        }
    }
}

/// The store key of a blob URL: the fragment belongs to the consumer.
fn key(url: &str) -> &str {
    url.split_once('#').map_or(url, |(base, _)| base)
}
fn owned_by_page(owner: &AgentOwner, page: PageId) -> bool {
    matches!(owner, AgentOwner::Window { page: owned, .. } if *owned == page)
}

#[derive(Default)]
pub(crate) struct Captures {
    entries: Vec<Capture>,
}
impl Captures {
    /// Bytes retained by captures; part of the blob URL store total.
    pub(crate) fn bytes(&self) -> usize {
        self.entries.iter().fold(0usize, |total, capture| {
            total.saturating_add(capture.resource.bytes.len())
        })
    }
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
    /// Deadline, and a queued navigation that was superseded, settled or
    /// whose page retired.
    pub(crate) fn prune(&mut self, now: Instant) {
        self.entries
            .retain(|capture| now < capture.deadline && capture.consumer.pending());
    }
    /// `store_bytes` is the byte total of the live blob URL entries.
    pub(crate) fn insert(
        &mut self,
        capture: Capture,
        store_bytes: usize,
        now: Instant,
    ) -> Result<(), &'static str> {
        self.prune(now);
        if !matches!(capture.initiator, AgentOwner::Window { .. }) {
            return Err("blob capture requires a Window initiator");
        }
        if now >= capture.deadline {
            return Err("blob capture deadline has passed");
        }
        // A navigable has one pending navigation; a later blob navigation of
        // the same navigable replaces the earlier capture.
        if let Some((page, frame)) = capture.consumer.navigable() {
            self.release_navigable(page, frame);
        }
        if self
            .entries
            .iter()
            .filter(|held| held.initiator == capture.initiator)
            .count()
            >= MAX_PER_OWNER
        {
            return Err("blob capture limit for this document");
        }
        if store_bytes
            .saturating_add(self.bytes())
            .saturating_add(capture.resource.bytes.len())
            > STORE_BYTES
        {
            return Err("blob URL registry limit");
        }
        self.entries
            .try_reserve(1)
            .map_err(|_| "blob capture allocation")?;
        self.entries.push(capture);
        Ok(())
    }
    /// Single use: a matching capture is removed and returned with the
    /// document that started the load.
    pub(crate) fn take(
        &mut self,
        claim: Claim<'_>,
        url: &str,
        now: Instant,
    ) -> Option<(AgentOwner, NativeBlobResource)> {
        self.prune(now);
        if let Claim::Navigation {
            target:
                AgentOwner::Window {
                    page: claimed,
                    target: WindowTarget::Root,
                    ..
                },
            root_epoch,
        } = &claim
        {
            // A root document was published for the page after the open.
            self.entries.retain(|capture| {
                !matches!(&capture.consumer, Consumer::Initial { page, epoch }
                    if page == claimed && epoch != root_epoch)
            });
        }
        let url = key(url);
        let index = self
            .entries
            .iter()
            .position(|capture| capture.url == url && capture.matches(&claim))?;
        let capture = self.entries.remove(index);
        Some((capture.initiator, capture.resource))
    }
    /// A document retired: drop what it started, what was to navigate it, and
    /// entries it created.
    pub(crate) fn release_owner(&mut self, owner: &AgentOwner) {
        self.entries.retain(|capture| {
            &capture.initiator != owner
                && &capture.resource.owner != owner
                && !matches!(&capture.consumer, Consumer::Target(target) if target == owner)
        });
    }
    pub(crate) fn release_page(&mut self, page: PageId) {
        self.entries.retain(|capture| {
            !owned_by_page(&capture.initiator, page)
                && !owned_by_page(&capture.resource.owner, page)
                && capture
                    .consumer
                    .navigable()
                    .is_none_or(|(target, _)| target != page)
        });
    }
    /// Another navigation of this navigable was started.
    pub(crate) fn release_navigable(&mut self, page: PageId, frame: Option<&str>) {
        self.entries
            .retain(|capture| capture.consumer.navigable() != Some((page, frame)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oryn_js::worker_wire::{AgentOrigin, AgentPolicy};
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };

    fn window(page: u64, target: WindowTarget, generation: u64) -> AgentOwner {
        AgentOwner::Window {
            page: PageId(page),
            target,
            generation,
            epoch: 0,
        }
    }
    fn root(page: u64) -> AgentOwner {
        window(page, WindowTarget::Root, 1)
    }
    fn resource(owner: &AgentOwner, bytes: usize) -> NativeBlobResource {
        NativeBlobResource {
            owner: owner.clone(),
            partition: "partition".into(),
            origin: AgentOrigin {
                serialized: "https://a.test".into(),
                authority: "https://a.test".into(),
                opaque: false,
            },
            policy: AgentPolicy::default(),
            bytes: vec![7; bytes],
            media_type: "text/html".into(),
        }
    }
    const URL: &str = "blob:https://a.test/0b9a3c5e-1111-4222-8333-444455556666";
    fn load(script: bool, owner: &AgentOwner) -> Claim<'_> {
        if script {
            Claim::Script(owner)
        } else {
            Claim::FrameElement(owner)
        }
    }
    fn navigation(target: &AgentOwner, root_epoch: u64) -> Claim<'_> {
        Claim::Navigation { target, root_epoch }
    }
    fn insert(
        captures: &mut Captures,
        initiator: &AgentOwner,
        consumer: Consumer,
        now: Instant,
    ) -> Result<(), &'static str> {
        captures.insert(
            Capture::new(
                initiator.clone(),
                URL,
                consumer,
                resource(initiator, 3),
                now + Duration::from_secs(30),
            ),
            0,
            now,
        )
    }
    /// A capture by `initiator` of `bytes` bytes created by `creator`.
    fn sized(
        initiator: AgentOwner,
        url: &str,
        consumer: Consumer,
        creator: &AgentOwner,
        bytes: usize,
        deadline: Instant,
    ) -> Capture {
        Capture::new(initiator, url, consumer, resource(creator, bytes), deadline)
    }

    #[test]
    fn script_and_frame_element_captures_are_single_use_and_owner_bound() {
        let now = Instant::now();
        let owner = root(1);
        for script in [true, false] {
            let consumer = || {
                if script {
                    Consumer::Script
                } else {
                    Consumer::FrameElement
                }
            };
            let mut captures = Captures::default();
            insert(&mut captures, &owner, consumer(), now).unwrap();
            // Another page, another realm of the page, a later document of
            // the realm, the other kind of load, and another URL do not match.
            for foreign in [
                root(2),
                window(1, WindowTarget::Frame("f".into()), 1),
                window(1, WindowTarget::Root, 2),
            ] {
                assert!(captures.take(load(script, &foreign), URL, now).is_none());
            }
            assert!(captures.take(load(!script, &owner), URL, now).is_none());
            assert!(
                captures
                    .take(load(script, &owner), "blob:https://a.test/other", now)
                    .is_none()
            );
            assert!(captures.take(navigation(&owner, 0), URL, now).is_none());
            assert_eq!(captures.len(), 1);
            // The fragment is not part of the key.
            let (initiator, taken) = captures
                .take(load(script, &owner), &format!("{URL}#fragment"), now)
                .unwrap();
            assert_eq!(initiator, owner);
            assert_eq!(taken.bytes, vec![7; 3]);
            assert!(
                captures.take(load(script, &owner), URL, now).is_none(),
                "replay"
            );
            assert_eq!(captures.len(), 0);
            assert_eq!(captures.bytes(), 0);
        }
    }

    #[test]
    fn link_open_capture_is_single_use_and_bound_to_the_activating_document() {
        let now = Instant::now();
        let owner = root(1);
        let mut captures = Captures::default();
        insert(&mut captures, &owner, Consumer::LinkOpen, now).unwrap();
        // Another page, another realm of the page and a later document of
        // the realm do not match.
        for foreign in [
            root(2),
            window(1, WindowTarget::Frame("f".into()), 1),
            window(1, WindowTarget::Root, 2),
        ] {
            assert!(captures.take(Claim::LinkOpen(&foreign), URL, now).is_none());
        }
        // It is not an element load or a navigation capture of the document,
        // and an element load capture is not a link capture.
        for script in [true, false] {
            assert!(captures.take(load(script, &owner), URL, now).is_none());
        }
        assert!(captures.take(navigation(&owner, 0), URL, now).is_none());
        assert!(
            captures
                .take(Claim::LinkOpen(&owner), "blob:https://a.test/other", now)
                .is_none()
        );
        assert_eq!(captures.len(), 1);
        let mut elements = Captures::default();
        insert(&mut elements, &owner, Consumer::FrameElement, now).unwrap();
        assert!(elements.take(Claim::LinkOpen(&owner), URL, now).is_none());
        // It does not belong to a navigable: another navigation of the
        // document's own navigable leaves it in place.
        captures.release_navigable(PageId(1), None);
        assert_eq!(captures.len(), 1);
        let (initiator, taken) = captures
            .take(Claim::LinkOpen(&owner), &format!("{URL}#fragment"), now)
            .unwrap();
        assert_eq!(initiator, owner);
        assert_eq!(taken.bytes, vec![7; 3]);
        assert!(
            captures.take(Claim::LinkOpen(&owner), URL, now).is_none(),
            "replay"
        );
        assert_eq!(captures.bytes(), 0);
        // Deadline and retirement of the activating document end it.
        insert(&mut captures, &owner, Consumer::LinkOpen, now).unwrap();
        assert!(
            captures
                .take(Claim::LinkOpen(&owner), URL, now + Duration::from_secs(30))
                .is_none()
        );
        insert(&mut captures, &owner, Consumer::LinkOpen, now).unwrap();
        captures.release_owner(&owner);
        assert_eq!(captures.len(), 0);
    }

    #[test]
    fn capture_expires_at_its_deadline() {
        let now = Instant::now();
        let owner = root(1);
        let mut captures = Captures::default();
        insert(&mut captures, &owner, Consumer::Script, now).unwrap();
        let late = now + Duration::from_secs(30);
        assert!(captures.take(Claim::Script(&owner), URL, late).is_none());
        assert_eq!(captures.len(), 0, "the expired capture is released");
        assert_eq!(
            captures.insert(
                sized(owner.clone(), URL, Consumer::Script, &owner, 1, now),
                0,
                now
            ),
            Err("blob capture deadline has passed")
        );
    }

    #[test]
    fn per_owner_cap_and_shared_store_budget_bound_captures() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(30);
        let owner = root(1);
        let mut captures = Captures::default();
        for _ in 0..MAX_PER_OWNER {
            insert(&mut captures, &owner, Consumer::Script, now).unwrap();
        }
        assert_eq!(
            insert(&mut captures, &owner, Consumer::Script, now),
            Err("blob capture limit for this document")
        );
        // The cap is per document, and consumption frees a slot.
        insert(&mut captures, &root(2), Consumer::Script, now).unwrap();
        captures.take(Claim::Script(&owner), URL, now).unwrap();
        insert(&mut captures, &owner, Consumer::Script, now).unwrap();

        let mut captures = Captures::default();
        let four = 4 * 1024 * 1024;
        // 56 MiB of live entries leave room for two 4 MiB clones, not three.
        let store = STORE_BYTES - 2 * four;
        for page in [1, 2] {
            captures
                .insert(
                    sized(
                        root(page),
                        URL,
                        Consumer::Script,
                        &root(page),
                        four,
                        deadline,
                    ),
                    store,
                    now,
                )
                .unwrap();
        }
        assert_eq!(captures.bytes(), 2 * four);
        assert_eq!(
            captures.insert(
                sized(root(3), URL, Consumer::Script, &root(3), 1, deadline),
                store,
                now
            ),
            Err("blob URL registry limit")
        );
        // Captures alone never exceed the store budget either.
        assert_eq!(
            captures.insert(
                sized(root(3), URL, Consumer::Script, &root(3), four, deadline),
                STORE_BYTES - 3 * four + 1,
                now
            ),
            Err("blob URL registry limit")
        );
        assert_eq!(
            captures.insert(
                sized(
                    AgentOwner::Agent(oryn_js::worker_wire::AgentId(1)),
                    URL,
                    Consumer::Script,
                    &root(3),
                    1,
                    deadline
                ),
                0,
                now
            ),
            Err("blob capture requires a Window initiator")
        );
    }

    #[test]
    fn script_navigation_capture_is_bound_to_the_exact_target_document() {
        let now = Instant::now();
        let opener = root(1);
        let target = window(2, WindowTarget::Root, 1);
        let mut captures = Captures::default();
        insert(
            &mut captures,
            &opener,
            Consumer::Target(target.clone()),
            now,
        )
        .unwrap();
        // The initiator itself, another page, a frame of the page and the
        // document that replaced the target (after commit) are refused.
        for foreign in [
            opener.clone(),
            root(3),
            window(2, WindowTarget::Frame("f".into()), 1),
            window(2, WindowTarget::Root, 2),
        ] {
            assert!(captures.take(navigation(&foreign, 5), URL, now).is_none());
        }
        assert!(captures.take(Claim::Script(&opener), URL, now).is_none());
        assert!(captures.take(navigation(&target, 5), URL, now).is_some());
        assert!(
            captures.take(navigation(&target, 5), URL, now).is_none(),
            "replay"
        );

        // A frame navigable: frame token and document generation both bind.
        let frame = window(1, WindowTarget::Frame("f".into()), 4);
        insert(&mut captures, &opener, Consumer::Target(frame.clone()), now).unwrap();
        assert!(captures.take(navigation(&opener, 5), URL, now).is_none());
        assert!(
            captures
                .take(
                    navigation(&window(1, WindowTarget::Frame("g".into()), 4), 5),
                    URL,
                    now
                )
                .is_none()
        );
        assert!(captures.take(navigation(&frame, 5), URL, now).is_some());
    }

    #[test]
    fn another_navigation_of_the_navigable_releases_the_capture() {
        let now = Instant::now();
        let opener = root(1);
        let target = window(2, WindowTarget::Root, 1);
        let frame = window(2, WindowTarget::Frame("f".into()), 1);
        let mut captures = Captures::default();
        insert(
            &mut captures,
            &opener,
            Consumer::Target(target.clone()),
            now,
        )
        .unwrap();
        insert(&mut captures, &opener, Consumer::Target(frame.clone()), now).unwrap();
        // Root and frame are different navigables.
        captures.release_navigable(PageId(2), Some("f"));
        assert_eq!(captures.len(), 1);
        captures.release_navigable(PageId(2), None);
        assert_eq!(captures.len(), 0);
        // A later blob navigation of the same navigable replaces the capture.
        insert(
            &mut captures,
            &opener,
            Consumer::Target(target.clone()),
            now,
        )
        .unwrap();
        captures
            .insert(
                sized(
                    root(3),
                    "blob:https://a.test/second",
                    Consumer::Initial {
                        page: PageId(2),
                        epoch: 0,
                    },
                    &root(3),
                    1,
                    now + Duration::from_secs(30),
                ),
                0,
                now,
            )
            .unwrap();
        assert_eq!(captures.len(), 1);
        assert!(
            captures
                .take(
                    Claim::Navigation {
                        target: &target,
                        root_epoch: 0
                    },
                    URL,
                    now
                )
                .is_none()
        );
    }

    #[test]
    fn queued_capture_follows_its_queued_navigation() {
        let now = Instant::now();
        let opener = root(1);
        let live = Arc::new(AtomicBool::new(true));
        let pending = {
            let live = live.clone();
            Arc::new(move || live.load(Ordering::SeqCst)) as Arc<dyn Fn() -> bool + Send + Sync>
        };
        let consumer = || Consumer::Queued {
            page: PageId(2),
            pending: pending.clone(),
        };
        let mut captures = Captures::default();
        insert(&mut captures, &opener, consumer(), now).unwrap();
        // Only the root of the destination page, whatever its current
        // document identity, may use it.
        assert!(captures.take(navigation(&root(3), 9), URL, now).is_none());
        assert!(
            captures
                .take(
                    navigation(&window(2, WindowTarget::Frame("f".into()), 1), 9),
                    URL,
                    now
                )
                .is_none()
        );
        assert!(
            captures
                .take(navigation(&window(2, WindowTarget::Root, 7), 9), URL, now)
                .is_some()
        );
        assert!(
            captures
                .take(navigation(&window(2, WindowTarget::Root, 7), 9), URL, now)
                .is_none(),
            "replay"
        );
        // Superseded, settled (committed or failed) or retired navigation.
        insert(&mut captures, &opener, consumer(), now).unwrap();
        live.store(false, Ordering::SeqCst);
        assert!(
            captures
                .take(navigation(&window(2, WindowTarget::Root, 7), 9), URL, now)
                .is_none()
        );
        assert_eq!(captures.len(), 0);
    }

    #[test]
    fn initial_capture_ends_with_the_first_root_publication() {
        let now = Instant::now();
        let opener = root(1);
        let consumer = || Consumer::Initial {
            page: PageId(2),
            epoch: 0,
        };
        let popup = window(2, WindowTarget::Root, 1);
        let mut captures = Captures::default();
        insert(&mut captures, &opener, consumer(), now).unwrap();
        assert!(captures.take(navigation(&root(3), 0), URL, now).is_none());
        assert!(
            captures
                .take(
                    navigation(&window(2, WindowTarget::Frame("f".into()), 1), 0),
                    URL,
                    now
                )
                .is_none()
        );
        assert!(captures.take(navigation(&popup, 0), URL, now).is_some());
        assert!(
            captures.take(navigation(&popup, 0), URL, now).is_none(),
            "replay"
        );
        // After a root document was published for the page (commit).
        insert(&mut captures, &opener, consumer(), now).unwrap();
        assert!(captures.take(navigation(&popup, 1), URL, now).is_none());
        assert_eq!(captures.len(), 0);
        assert!(captures.take(navigation(&popup, 0), URL, now).is_none());
    }

    #[test]
    fn retirement_of_either_side_releases_captures() {
        let now = Instant::now();
        let opener = root(1);
        let target = window(2, WindowTarget::Root, 1);
        let fill = |captures: &mut Captures| {
            insert(captures, &opener, Consumer::Script, now).unwrap();
            insert(captures, &opener, Consumer::Target(target.clone()), now).unwrap();
        };
        let mut captures = Captures::default();
        fill(&mut captures);
        // The initiating document.
        captures.release_owner(&opener);
        assert_eq!(captures.len(), 0);
        // The target document: only the navigation to it.
        fill(&mut captures);
        captures.release_owner(&target);
        assert_eq!(captures.len(), 1);
        assert!(captures.take(Claim::Script(&opener), URL, now).is_some());
        // The document that created the entry.
        let creator = window(1, WindowTarget::Frame("f".into()), 1);
        captures
            .insert(
                sized(
                    opener.clone(),
                    URL,
                    Consumer::Script,
                    &creator,
                    1,
                    now + Duration::from_secs(30),
                ),
                0,
                now,
            )
            .unwrap();
        captures.release_owner(&creator);
        assert_eq!(captures.len(), 0);
        // Either page.
        fill(&mut captures);
        captures.release_page(PageId(2));
        assert_eq!(captures.len(), 1);
        captures.release_page(PageId(1));
        assert_eq!(captures.len(), 0);
        fill(&mut captures);
        captures.release_page(PageId(3));
        assert_eq!(captures.len(), 2);
    }
}
