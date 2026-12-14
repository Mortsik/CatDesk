use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::instruction_model::InstructionReport;
use crate::state::SessionProject;

const MAX_TRACKED_SESSIONS: usize = 1_024;
const SESSION_TTL: Duration = Duration::from_secs(60 * 60);

/// Flow id of requests that carry no session id (the anonymous, process-wide context).
pub(crate) const STATELESS_FLOW_ID: &str = "stateless";

/// SHA-256 of `bytes`. The TLS provider already links one; no extra dependency.
pub(crate) fn sha256(bytes: &[u8]) -> [u8; 32] {
    use rustls::crypto::aws_lc_rs::cipher_suite::TLS13_AES_128_GCM_SHA256;
    let suite = TLS13_AES_128_GCM_SHA256
        .tls13()
        .expect("TLS 1.3 suite has a TLS 1.3 view");
    let digest = suite.common.hash_provider.hash(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

/// The TUI's flow id of the session in `namespace`: a domain-separated hash of
/// the namespace and nothing else, so a namespace always yields the same flow
/// id. The reverse holds in practice, not strictly: the id keeps 64 bits of
/// the digest, so distinct namespaces collide only with negligible
/// probability. Flow ids exist only in memory (UI lanes and the context
/// store); nothing persists them, and the namespace cannot be read back.
pub(crate) fn flow_id_for_namespace(namespace: &str) -> String {
    let mut input = Vec::with_capacity(13 + namespace.len());
    input.extend_from_slice(b"catdesk-flow\0");
    input.extend_from_slice(namespace.as_bytes());
    let digest = sha256(&input);
    let hex: String = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("session:{hex}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProjectStateChange {
    Ignored,
    Selected,
    Changed,
    Unchanged,
}

/// Names a session to the store: the raw namespace the contexts are keyed by,
/// and the flow id the TUI knows the session by. The flow id is derived once,
/// by the request layer, and kept next to the context when it is created, so
/// the TUI never has to re-derive it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SessionRef<'a> {
    pub(crate) namespace: Option<&'a str>,
    pub(crate) flow_id: Option<&'a str>,
}

impl<'a> From<Option<&'a str>> for SessionRef<'a> {
    /// A bare namespace: the context works, but the TUI cannot see it.
    fn from(namespace: Option<&'a str>) -> Self {
        Self {
            namespace,
            flow_id: None,
        }
    }
}

/// What the TUI shows for one session, read from the authoritative store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionView {
    pub(crate) project: Option<SessionProject>,
    /// Model display name and environment label.
    pub(crate) report: Option<(String, &'static str)>,
}

#[derive(Clone, Debug)]
struct NamedSessionState {
    instruction_called: bool,
    /// Model and environment from the last successful `catdesk_instruction`.
    instruction_report: Option<InstructionReport>,
    /// The session announced an unlisted model (`others`) and may retry with its ID.
    other_model_pending: bool,
    active_project: Option<PathBuf>,
    /// Identity of the selection that set `active_project`: a store-wide
    /// counter value, new on every selection, even of a path chosen before.
    selection: u64,
    /// TUI-safe description of `active_project` (basename and path hash).
    project_view: Option<SessionProject>,
    /// The flow id the TUI knows this session by, stored when the request
    /// layer first names it.
    flow_id: Option<String>,
    last_seen: Instant,
}

#[derive(Default)]
struct NamedSessionMap {
    sessions: HashMap<String, NamedSessionState>,
    /// Last selection id handed out; ids are never reused, so a project that
    /// is cleared and chosen again is told apart from the one observed before.
    last_selection: u64,
}

#[derive(Clone)]
pub(crate) struct SessionContextStore {
    anonymous_instruction_called: Arc<AtomicBool>,
    anonymous_instruction_report: Arc<Mutex<Option<InstructionReport>>>,
    anonymous_other_model_pending: Arc<AtomicBool>,
    sessions: Arc<Mutex<NamedSessionMap>>,
    ttl: Duration,
    /// Test clock: milliseconds added to the real time, so expiry can be
    /// tested without sleeping. Always zero outside tests.
    skew_ms: Arc<AtomicU64>,
}

/// A session's project as one request saw it: the path and the identity of the
/// selection that put it there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ObservedProject {
    pub(crate) path: PathBuf,
    selection: u64,
}

impl SessionContextStore {
    pub(crate) fn with_anonymous(called: bool) -> Self {
        Self {
            anonymous_instruction_called: Arc::new(AtomicBool::new(called)),
            anonymous_instruction_report: Arc::new(Mutex::new(None)),
            anonymous_other_model_pending: Arc::new(AtomicBool::new(false)),
            sessions: Arc::new(Mutex::new(NamedSessionMap::default())),
            ttl: SESSION_TTL,
            skew_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    fn now(&self) -> Instant {
        Instant::now() + Duration::from_millis(self.skew_ms.load(Ordering::Relaxed))
    }

    /// Moves the store's clock forward, as if `by` had passed.
    #[cfg(test)]
    pub(crate) fn advance_clock(&self, by: Duration) {
        self.skew_ms
            .fetch_add(by.as_millis() as u64, Ordering::Relaxed);
    }

    fn prune_sessions(state: &mut NamedSessionMap, now: Instant, ttl: Duration) {
        state
            .sessions
            .retain(|_, session| now.duration_since(session.last_seen) <= ttl);
    }

    fn ensure_capacity(state: &mut NamedSessionMap, session_id: &str) {
        if state.sessions.contains_key(session_id) || state.sessions.len() < MAX_TRACKED_SESSIONS {
            return;
        }
        if let Some(oldest) = state
            .sessions
            .iter()
            .min_by_key(|(_, session)| session.last_seen)
            .map(|(id, _)| id.clone())
        {
            state.sessions.remove(&oldest);
        }
    }

    fn session_mut<'a>(
        state: &'a mut NamedSessionMap,
        session_id: &str,
        flow_id: Option<&str>,
        now: Instant,
    ) -> &'a mut NamedSessionState {
        Self::ensure_capacity(state, session_id);
        let session = state
            .sessions
            .entry(session_id.to_string())
            .or_insert_with(|| NamedSessionState {
                instruction_called: false,
                instruction_report: None,
                other_model_pending: false,
                active_project: None,
                selection: 0,
                project_view: None,
                flow_id: None,
                last_seen: now,
            });
        session.last_seen = now;
        // The flow id is a function of the namespace (see
        // `flow_id_for_namespace`), so every request naming this context names
        // the same one. A header id and a meta namespace string that are equal
        // are deliberately the same session here, as everywhere else on the
        // server. A context first created without a flow id is bound when it
        // is named.
        if let Some(flow_id) = flow_id
            && session.flow_id.as_deref() != Some(flow_id)
        {
            session.flow_id = Some(flow_id.to_owned());
        }
        session
    }

    pub(crate) fn instruction_called<'a>(&self, session: impl Into<SessionRef<'a>>) -> bool {
        let session = session.into();
        let Some(session_id) = session.namespace else {
            return self.anonymous_instruction_called.load(Ordering::Acquire);
        };
        let now = self.now();
        let mut state = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_sessions(&mut state, now, self.ttl);
        Self::session_mut(&mut state, session_id, session.flow_id, now).instruction_called
    }

    #[cfg(test)]
    pub(crate) fn mark_instruction_called<'a>(&self, session: impl Into<SessionRef<'a>>) {
        let session = session.into();
        let Some(session_id) = session.namespace else {
            self.anonymous_instruction_called
                .store(true, Ordering::Release);
            return;
        };
        let now = self.now();
        let mut state = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_sessions(&mut state, now, self.ttl);
        Self::session_mut(&mut state, session_id, session.flow_id, now).instruction_called = true;
    }

    /// Opens the instruction gate and records the session's reported model. The
    /// report is only ever set here, after a successful `catdesk_instruction`.
    pub(crate) fn complete_instruction<'a>(
        &self,
        session: impl Into<SessionRef<'a>>,
        report: InstructionReport,
    ) {
        let session = session.into();
        let Some(session_id) = session.namespace else {
            *self
                .anonymous_instruction_report
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(report);
            self.anonymous_other_model_pending
                .store(false, Ordering::Release);
            self.anonymous_instruction_called
                .store(true, Ordering::Release);
            return;
        };
        let now = self.now();
        let mut state = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_sessions(&mut state, now, self.ttl);
        let session = Self::session_mut(&mut state, session_id, session.flow_id, now);
        session.instruction_report = Some(report);
        session.other_model_pending = false;
        session.instruction_called = true;
    }

    pub(crate) fn instruction_report<'a>(
        &self,
        session: impl Into<SessionRef<'a>>,
    ) -> Option<InstructionReport> {
        let session = session.into();
        let Some(session_id) = session.namespace else {
            return self
                .anonymous_instruction_report
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
        };
        let now = self.now();
        let mut state = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_sessions(&mut state, now, self.ttl);
        Self::session_mut(&mut state, session_id, session.flow_id, now)
            .instruction_report
            .clone()
    }

    pub(crate) fn mark_other_model_pending<'a>(&self, session: impl Into<SessionRef<'a>>) {
        let session = session.into();
        let Some(session_id) = session.namespace else {
            self.anonymous_other_model_pending
                .store(true, Ordering::Release);
            return;
        };
        let now = self.now();
        let mut state = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_sessions(&mut state, now, self.ttl);
        Self::session_mut(&mut state, session_id, session.flow_id, now).other_model_pending = true;
    }

    pub(crate) fn other_model_pending<'a>(&self, session: impl Into<SessionRef<'a>>) -> bool {
        let session = session.into();
        let Some(session_id) = session.namespace else {
            return self.anonymous_other_model_pending.load(Ordering::Acquire);
        };
        let now = self.now();
        let mut state = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_sessions(&mut state, now, self.ttl);
        Self::session_mut(&mut state, session_id, session.flow_id, now).other_model_pending
    }

    #[cfg(test)]
    pub(crate) fn active_project<'a>(&self, session: impl Into<SessionRef<'a>>) -> Option<PathBuf> {
        let session = session.into();
        let session_id = session.namespace?;
        let now = self.now();
        let mut state = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_sessions(&mut state, now, self.ttl);
        Self::session_mut(&mut state, session_id, session.flow_id, now)
            .active_project
            .clone()
    }

    /// The session's project together with the identity of its selection, for
    /// a later [`Self::clear_active_project_if`].
    pub(crate) fn observe_project<'a>(
        &self,
        session: impl Into<SessionRef<'a>>,
    ) -> Option<ObservedProject> {
        let session = session.into();
        let session_id = session.namespace?;
        let now = self.now();
        let mut state = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_sessions(&mut state, now, self.ttl);
        // Looking must not create a context: an expired or forgotten one
        // stays gone, and no other context is evicted to make room.
        let session = state.sessions.get_mut(session_id)?;
        session.last_seen = now;
        Some(ObservedProject {
            path: session.active_project.clone()?,
            selection: session.selection,
        })
    }

    pub(crate) fn set_active_project<'a>(
        &self,
        session: impl Into<SessionRef<'a>>,
        project: PathBuf,
    ) -> ProjectStateChange {
        let session = session.into();
        let Some(session_id) = session.namespace else {
            return ProjectStateChange::Ignored;
        };
        // The path is hashed and named before the lock: it may touch the disk.
        let view = SessionProject::from_path(&project);
        let now = self.now();
        let mut state = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_sessions(&mut state, now, self.ttl);
        // Every selection is a new one, even of the path already held: a clear
        // aimed at an earlier selection of the same path must not hit it.
        state.last_selection += 1;
        let selection = state.last_selection;
        let session = Self::session_mut(&mut state, session_id, session.flow_id, now);
        session.selection = selection;
        match session.active_project.as_ref() {
            None => {
                session.active_project = Some(project);
                session.project_view = view;
                ProjectStateChange::Selected
            }
            Some(current) if current == &project => {
                // Same path, possibly renamed or newly resolvable on disk.
                session.project_view = view;
                ProjectStateChange::Unchanged
            }
            Some(_) => {
                session.active_project = Some(project);
                session.project_view = view;
                ProjectStateChange::Changed
            }
        }
    }

    /// Drops the session's project only while it is still the very selection
    /// `observed`: a stale project found invalid must not erase one that a
    /// concurrent request has selected since, not even the same path chosen
    /// again. Returns whether it cleared anything.
    pub(crate) fn clear_active_project_if<'a>(
        &self,
        session: impl Into<SessionRef<'a>>,
        observed: &ObservedProject,
    ) -> bool {
        let session = session.into();
        let Some(session_id) = session.namespace else {
            return false;
        };
        let now = self.now();
        let mut state = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_sessions(&mut state, now, self.ttl);
        // Only an existing context can hold the observed selection; a missing
        // one is not recreated (nor another evicted for it) by a failed clear.
        let Some(session) = state.sessions.get_mut(session_id) else {
            return false;
        };
        if session.selection != observed.selection
            || session.active_project.as_deref() != Some(observed.path.as_path())
        {
            return false;
        }
        session.active_project = None;
        session.project_view = None;
        true
    }

    pub(crate) fn forget<'a>(&self, session: impl Into<SessionRef<'a>>) {
        let session = session.into();
        let Some(session_id) = session.namespace else {
            self.anonymous_instruction_called
                .store(false, Ordering::Release);
            self.anonymous_other_model_pending
                .store(false, Ordering::Release);
            *self
                .anonymous_instruction_report
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
            return;
        };
        let mut state = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.sessions.remove(session_id);
    }

    pub(crate) fn has_named_sessions(&self) -> bool {
        let now = self.now();
        let mut state = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_sessions(&mut state, now, self.ttl);
        !state.sessions.is_empty()
    }

    /// What the TUI should draw for these flows, read from the contexts
    /// themselves in one pass: no events, so no ordering to get wrong. Expired
    /// and evicted contexts are simply absent, and so are contexts with nothing
    /// to show. Reading does not count as session activity. The lock covers only
    /// the scan; names are built after it.
    pub(crate) fn snapshot_for_flows(&self, flow_ids: &[&str]) -> HashMap<String, SessionView> {
        let mut found: Vec<(String, Option<SessionProject>, Option<InstructionReport>)> =
            Vec::new();
        {
            let mut state = self
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Self::prune_sessions(&mut state, self.now(), self.ttl);
            for session in state.sessions.values() {
                let Some(flow_id) = session.flow_id.as_deref() else {
                    continue;
                };
                if !flow_ids.contains(&flow_id)
                    || (session.project_view.is_none() && session.instruction_report.is_none())
                {
                    continue;
                }
                found.push((
                    flow_id.to_owned(),
                    session.project_view.clone(),
                    session.instruction_report.clone(),
                ));
            }
        }
        let mut views: HashMap<String, SessionView> = found
            .into_iter()
            .map(|(flow_id, project, report)| {
                let report = report.map(|report| (report.model_name(), report.environment.label()));
                (flow_id, SessionView { project, report })
            })
            .collect();
        if flow_ids.contains(&STATELESS_FLOW_ID)
            && let Some(report) = self
                .anonymous_instruction_report
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        {
            views.insert(
                STATELESS_FLOW_ID.to_owned(),
                SessionView {
                    project: None,
                    report: Some((report.model_name(), report.environment.label())),
                },
            );
        }
        views
    }

    #[cfg(test)]
    pub(crate) fn contains_named_session(&self, session_id: &str) -> bool {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .sessions
            .contains_key(session_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instruction_model::Environment;
    use std::path::{Path, PathBuf};

    #[test]
    fn named_sessions_keep_independent_active_projects() {
        let store = SessionContextStore::with_anonymous(false);
        let repo_a = PathBuf::from("/workspace/repo-a");
        let repo_b = PathBuf::from("/workspace/repo-b");

        assert_eq!(
            store.set_active_project(Some("session-a"), repo_a.clone()),
            ProjectStateChange::Selected
        );
        assert_eq!(
            store.set_active_project(Some("session-b"), repo_b.clone()),
            ProjectStateChange::Selected
        );

        assert_eq!(store.active_project(Some("session-a")), Some(repo_a));
        assert_eq!(store.active_project(Some("session-b")), Some(repo_b));
    }

    fn named<'a>(namespace: &'a str, flow_id: &'a str) -> SessionRef<'a> {
        SessionRef {
            namespace: Some(namespace),
            flow_id: Some(flow_id),
        }
    }

    fn project_of(views: &HashMap<String, SessionView>, flow_id: &str) -> Option<String> {
        views
            .get(flow_id)?
            .project
            .as_ref()
            .map(|project| project.label.clone())
    }

    fn model_of(views: &HashMap<String, SessionView>, flow_id: &str) -> Option<String> {
        views.get(flow_id)?.report.as_ref().map(|r| r.0.clone())
    }

    #[test]
    fn snapshot_follows_selection_change_clear_eviction_and_recreation_with_no_events() {
        let store = SessionContextStore::with_anonymous(false);
        let repo_a = PathBuf::from("/workspace/repo-a");
        let repo_b = PathBuf::from("/workspace/repo-b");
        let ids = ["session:s"];
        let s = || named("s", "session:s");

        // A context that exists but has nothing to show is absent.
        store.mark_instruction_called(s());
        assert!(store.snapshot_for_flows(&ids).is_empty());

        store.set_active_project(s(), repo_a.clone());
        assert_eq!(
            project_of(&store.snapshot_for_flows(&ids), "session:s").as_deref(),
            Some("repo-a")
        );
        store.set_active_project(s(), repo_b.clone());
        assert_eq!(
            project_of(&store.snapshot_for_flows(&ids), "session:s").as_deref(),
            Some("repo-b")
        );

        store.complete_instruction(s(), report("gpt-6.2", Environment::Work));
        let views = store.snapshot_for_flows(&ids);
        // Project and report come out of the same pass.
        assert_eq!(project_of(&views, "session:s").as_deref(), Some("repo-b"));
        assert_eq!(model_of(&views, "session:s").as_deref(), Some("GPT-6.2"));
        assert_eq!(views["session:s"].report.as_ref().unwrap().1, "Work");

        let observed = store.observe_project(s()).expect("observed");
        assert!(store.clear_active_project_if(s(), &observed));
        let views = store.snapshot_for_flows(&ids);
        assert_eq!(project_of(&views, "session:s"), None);
        assert!(model_of(&views, "session:s").is_some());

        // Eviction (here: forget) removes the session entirely...
        store.forget(s());
        assert!(store.snapshot_for_flows(&ids).is_empty());
        // ...and a re-created context under the same id starts clean.
        store.set_active_project(s(), repo_a);
        let views = store.snapshot_for_flows(&ids);
        assert_eq!(project_of(&views, "session:s").as_deref(), Some("repo-a"));
        assert_eq!(model_of(&views, "session:s"), None);
    }

    #[test]
    fn snapshot_returns_only_requested_flows_and_keys_by_the_stored_flow_id() {
        let store = SessionContextStore::with_anonymous(false);
        // The flow id is whatever the request layer derived, not the namespace:
        // a header id may even look like an "openai:" namespace.
        store.set_active_project(named("openai:abc", "session:one"), PathBuf::from("/w/one"));
        store.set_active_project(named("plain", "session:two"), PathBuf::from("/w/two"));
        // A context created without a flow id is invisible to the TUI.
        store.set_active_project(Some("bare"), PathBuf::from("/w/bare"));

        let views = store.snapshot_for_flows(&["session:one", "session:missing"]);
        assert_eq!(views.len(), 1);
        assert_eq!(project_of(&views, "session:one").as_deref(), Some("one"));
        let all = store.snapshot_for_flows(&["session:one", "session:two"]);
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn snapshot_includes_the_anonymous_report_under_the_stateless_flow() {
        let store = SessionContextStore::with_anonymous(false);
        assert!(store.snapshot_for_flows(&[STATELESS_FLOW_ID]).is_empty());
        store.complete_instruction(None, report("gpt-6.2", Environment::Chat));
        let views = store.snapshot_for_flows(&[STATELESS_FLOW_ID]);
        assert!(model_of(&views, STATELESS_FLOW_ID).is_some());
        assert_eq!(views[STATELESS_FLOW_ID].project, None);
        // Not asked for: not returned.
        assert!(store.snapshot_for_flows(&["session:x"]).is_empty());
        store.forget(None);
        assert!(store.snapshot_for_flows(&[STATELESS_FLOW_ID]).is_empty());
    }

    #[test]
    fn capacity_eviction_drops_the_oldest_context_from_the_snapshot() {
        let store = SessionContextStore::with_anonymous(false);
        store.set_active_project(named("first", "session:first"), PathBuf::from("/w/first"));
        for index in 0..MAX_TRACKED_SESSIONS {
            store.set_active_project(
                named(
                    &format!("filler-{index}"),
                    &format!("session:filler-{index}"),
                ),
                PathBuf::from("/w/filler"),
            );
        }
        assert!(store.snapshot_for_flows(&["session:first"]).is_empty());
        assert_eq!(
            store
                .snapshot_for_flows(&[
                    format!("session:filler-{}", MAX_TRACKED_SESSIONS - 1).as_str()
                ])
                .len(),
            1
        );
    }

    #[test]
    fn snapshots_are_not_session_activity() {
        let store = SessionContextStore::with_anonymous(false);
        store.set_active_project(named("s", "session:s"), PathBuf::from("/w/one"));
        let before = store.sessions.lock().unwrap().sessions["s"].last_seen;
        let _ = store.snapshot_for_flows(&["session:s"]);
        let after = store.sessions.lock().unwrap().sessions["s"].last_seen;
        assert_eq!(before, after);
    }

    #[test]
    fn conditional_clear_leaves_a_project_selected_since_it_was_observed() {
        let store = SessionContextStore::with_anonymous(false);
        let invalid_x = PathBuf::from("/workspace/gone");
        let valid_y = PathBuf::from("/workspace/repo-y");
        let s = || named("s", "session:s");

        store.set_active_project(s(), invalid_x.clone());
        // Request 1 observes X and finds it invalid; request 2 selects Y first.
        let observed = store.observe_project(s()).expect("observed project");
        assert_eq!(observed.path, invalid_x);
        store.set_active_project(s(), valid_y.clone());

        assert!(!store.clear_active_project_if(s(), &observed));
        assert_eq!(store.active_project(s()), Some(valid_y.clone()));
        assert_eq!(
            project_of(&store.snapshot_for_flows(&["session:s"]), "session:s").as_deref(),
            Some("repo-y")
        );

        // Still the observed selection: cleared, view included.
        let current = store.observe_project(s()).expect("current");
        assert!(store.clear_active_project_if(s(), &current));
        assert_eq!(store.active_project(s()), None);
        assert!(store.snapshot_for_flows(&["session:s"]).is_empty());
        assert!(!store.clear_active_project_if(s(), &current));
        assert!(!store.clear_active_project_if(None, &current));
    }

    #[test]
    fn conditional_clear_tells_a_reselected_same_path_from_the_one_observed() {
        let store = SessionContextStore::with_anonymous(false);
        let x = PathBuf::from("/workspace/x");
        let s = || named("s", "session:s");

        // A observes X; X is cleared and chosen again by B, or simply chosen again.
        store.set_active_project(s(), x.clone());
        let observed = store.observe_project(s()).expect("observed");
        store.set_active_project(s(), x.clone());
        let again = store.observe_project(s()).expect("again");
        assert_eq!(again.path, observed.path);
        assert_ne!(again, observed);
        assert!(!store.clear_active_project_if(s(), &observed));
        assert_eq!(store.active_project(s()), Some(x.clone()));

        // Cleared and re-selected: a third identity, ids are never reused.
        assert!(store.clear_active_project_if(s(), &again));
        store.set_active_project(s(), x.clone());
        let third = store.observe_project(s()).expect("third");
        assert!(!store.clear_active_project_if(s(), &again));
        assert!(!store.clear_active_project_if(s(), &observed));
        assert!(store.clear_active_project_if(s(), &third));

        // A context evicted and re-created never matches an old observation.
        store.set_active_project(s(), x.clone());
        let before = store.observe_project(s()).expect("before");
        store.forget(s());
        store.set_active_project(s(), x.clone());
        assert!(!store.clear_active_project_if(s(), &before));
        assert_eq!(store.active_project(s()), Some(x));
    }

    #[test]
    fn flow_ids_depend_on_the_namespace_alone_and_are_domain_separated() {
        let id = flow_id_for_namespace("ns");
        assert_eq!(id, flow_id_for_namespace("ns"));
        assert_ne!(id, flow_id_for_namespace("ns2"));
        assert!(id.starts_with("session:") && id.len() == "session:".len() + 16);
        assert!(
            id["session:".len()..]
                .chars()
                .all(|c| c.is_ascii_hexdigit())
        );
        // Not the bare digest of the namespace: the domain tag is part of the input.
        let bare: String = sha256(b"ns")[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_ne!(id, format!("session:{bare}"));
        assert_ne!(id, STATELESS_FLOW_ID);
    }

    #[test]
    fn reselecting_the_same_path_refreshes_its_view_and_not_the_selection_change() {
        let store = SessionContextStore::with_anonymous(false);
        let s = || named("s", "session:s");
        let x = PathBuf::from("/workspace/x");
        assert_eq!(
            store.set_active_project(s(), x.clone()),
            ProjectStateChange::Selected
        );
        // Corrupt the cached view, as if it had been computed before the path existed.
        store
            .sessions
            .lock()
            .unwrap()
            .sessions
            .get_mut("s")
            .unwrap()
            .project_view = None;
        assert_eq!(
            store.set_active_project(s(), x),
            ProjectStateChange::Unchanged
        );
        assert_eq!(
            project_of(&store.snapshot_for_flows(&["session:s"]), "session:s").as_deref(),
            Some("x")
        );
    }

    #[test]
    fn contexts_expire_after_the_ttl_and_come_back_clean() {
        let store = SessionContextStore::with_anonymous(false);
        let s = || named("s", "session:s");
        store.set_active_project(s(), PathBuf::from("/workspace/x"));
        store.complete_instruction(s(), report("gpt-6.2", Environment::Work));
        assert_eq!(store.snapshot_for_flows(&["session:s"]).len(), 1);

        // Just inside the TTL it is still there...
        store.advance_clock(SESSION_TTL - Duration::from_secs(1));
        assert_eq!(store.snapshot_for_flows(&["session:s"]).len(), 1);
        // ...and past it, expired: gone from the snapshot, and nothing of it
        // survives re-creation. (Snapshots are not activity, so the clock
        // runs from the last real request.)
        store.advance_clock(Duration::from_secs(2));
        assert!(store.snapshot_for_flows(&["session:s"]).is_empty());
        assert!(!store.has_named_sessions());
        assert!(!store.instruction_called(s()));
        assert_eq!(store.instruction_report(s()), None);
        assert_eq!(store.active_project(s()), None);
        assert!(store.snapshot_for_flows(&["session:s"]).is_empty());
    }

    #[test]
    fn a_failed_or_stale_clear_never_creates_or_evicts_a_context() {
        let store = SessionContextStore::with_anonymous(false);
        let s = || named("s", "session:s");
        store.set_active_project(s(), PathBuf::from("/workspace/x"));
        let observed = store.observe_project(s()).expect("observed");

        // Forgotten: a clear (and a re-observation) leaves nothing behind.
        store.forget(s());
        assert!(!store.clear_active_project_if(s(), &observed));
        assert_eq!(store.observe_project(s()), None);
        assert!(!store.contains_named_session("s"));
        assert!(!store.has_named_sessions());

        // Expired: the same.
        store.set_active_project(s(), PathBuf::from("/workspace/x"));
        let observed = store.observe_project(s()).expect("observed");
        store.advance_clock(SESSION_TTL + Duration::from_secs(1));
        assert!(!store.clear_active_project_if(s(), &observed));
        assert_eq!(store.observe_project(s()), None);
        assert!(!store.contains_named_session("s"));

        // At capacity, a clear aimed at a missing context evicts nobody.
        for index in 0..MAX_TRACKED_SESSIONS {
            store.set_active_project(
                named(&format!("n{index}"), &format!("session:n{index}")),
                PathBuf::from("/workspace/y"),
            );
        }
        assert!(!store.clear_active_project_if(s(), &observed));
        assert_eq!(store.observe_project(s()), None);
        assert!(!store.contains_named_session("s"));
        for index in 0..MAX_TRACKED_SESSIONS {
            assert!(
                store.contains_named_session(&format!("n{index}")),
                "n{index} was evicted"
            );
        }
    }

    #[test]
    fn anonymous_session_never_keeps_active_project() {
        let store = SessionContextStore::with_anonymous(false);

        assert_eq!(
            store.set_active_project(None, PathBuf::from("/workspace/repo")),
            ProjectStateChange::Ignored
        );
        assert_eq!(store.active_project(None), None);
    }

    #[test]
    fn instruction_state_survives_project_clear_and_forget_removes_both() {
        let store = SessionContextStore::with_anonymous(false);
        store.mark_instruction_called(Some("session-a"));
        store.set_active_project(Some("session-a"), PathBuf::from("/workspace/repo"));

        assert!(store.instruction_called(Some("session-a")));
        let observed = store.observe_project(Some("session-a")).expect("observed");
        assert_eq!(observed.path, Path::new("/workspace/repo"));
        assert!(store.clear_active_project_if(Some("session-a"), &observed));
        assert!(store.instruction_called(Some("session-a")));
        assert_eq!(store.active_project(Some("session-a")), None);

        store.forget(Some("session-a"));
        assert!(!store.instruction_called(Some("session-a")));
        assert_eq!(store.active_project(Some("session-a")), None);
    }

    fn report(model_id: &str, environment: Environment) -> InstructionReport {
        InstructionReport::new(model_id, "unknown", environment)
    }

    #[test]
    fn instruction_reports_are_kept_per_session_and_anonymous_process_wide() {
        let store = SessionContextStore::with_anonymous(false);
        assert_eq!(store.instruction_report(Some("session-a")), None);
        assert_eq!(store.instruction_report(None), None);

        store.complete_instruction(Some("session-a"), report("gpt-6", Environment::Work));
        store.complete_instruction(None, report("unknown", Environment::Dot));

        assert!(store.instruction_called(Some("session-a")));
        assert!(!store.instruction_called(Some("session-b")));
        assert_eq!(
            store.instruction_report(Some("session-a")),
            Some(report("gpt-6", Environment::Work))
        );
        assert_eq!(store.instruction_report(Some("session-b")), None);
        assert_eq!(
            store.instruction_report(None),
            Some(report("unknown", Environment::Dot))
        );

        // A later successful call replaces the report, but only that session's.
        store.complete_instruction(Some("session-a"), report("gpt-6.1", Environment::Chat));
        assert_eq!(
            store.instruction_report(Some("session-a")),
            Some(report("gpt-6.1", Environment::Chat))
        );

        store.forget(Some("session-a"));
        assert_eq!(store.instruction_report(Some("session-a")), None);
        assert!(store.instruction_report(None).is_some());
        store.forget(None);
        assert_eq!(store.instruction_report(None), None);
        assert!(!store.instruction_called(None));
    }

    #[test]
    fn other_model_retry_is_scoped_to_one_session_and_cleared_on_completion() {
        let store = SessionContextStore::with_anonymous(false);
        for session in [Some("session-a"), None] {
            assert!(!store.other_model_pending(session));
            store.mark_other_model_pending(session);
            assert!(store.other_model_pending(session));
        }
        assert!(!store.other_model_pending(Some("session-b")));

        store.complete_instruction(Some("session-a"), report("vendor/m", Environment::Chat));
        assert!(!store.other_model_pending(Some("session-a")));
        assert!(store.other_model_pending(None));
        store.complete_instruction(None, report("vendor/m", Environment::Chat));
        assert!(!store.other_model_pending(None));
    }

    #[test]
    fn changing_one_session_does_not_affect_another() {
        let store = SessionContextStore::with_anonymous(false);
        let repo_a = PathBuf::from("/workspace/repo-a");
        let repo_b = PathBuf::from("/workspace/repo-b");
        let repo_c = PathBuf::from("/workspace/repo-c");
        store.set_active_project(Some("session-a"), repo_a);
        store.set_active_project(Some("session-b"), repo_b.clone());

        assert_eq!(
            store.set_active_project(Some("session-a"), repo_c.clone()),
            ProjectStateChange::Changed
        );
        assert_eq!(store.active_project(Some("session-a")), Some(repo_c));
        assert_eq!(store.active_project(Some("session-b")), Some(repo_b));
    }
}
