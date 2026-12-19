//! Codex threads behind client conversations, and the lanes that send their requests.
//!
//! A Claude Code session has a root thread and tracks its agents' Codex threads. A lane
//! owns one WebSocket client and the history it last sent. A request takes the idle lane whose
//! history it repeats furthest; a new lane starts from the longest history it repeats, so
//! replays stay identical across lanes, agents and forked sessions.

use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;
use std::time::Instant;

use codex_config::types::ImageGenerationSettings;
use codex_core::ModelClient;
use codex_core::config::Config;
use codex_core::external_harness::ExternalThread;
use codex_core::external_harness::ExternalThreadRole;
use codex_core::external_harness::ExternalThreadState;
use codex_core::external_harness::ExternalTurn;
use codex_image_generation_extension::StandaloneImages;
use codex_login::AuthManager;
use codex_models_manager::manager::SharedModelsManager;
use codex_protocol::AgentPath;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::CatalogModel;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_git_discovery::GitRootDiscovery;
use codex_web_search_extension::StandaloneSearch;
use tokio::sync::Mutex;
use tokio::sync::OwnedMutexGuard;

use crate::align::common_prefix;
use crate::align::is_model_output;
use crate::auto_review::Reviewers;
use crate::auto_review::Reviews;
use crate::compactions;
use crate::error::ApiError;
use crate::executor::Executor;
use crate::executor::ExecutorState;
use crate::mcp_connector::McpConnector;
use crate::persist;
use crate::persist::LaneKey;
use crate::persist::LoggedPrompt;
use crate::persist::Restored;
use crate::persist::RestoredLane;
use crate::persist::SessionLog;
use crate::respond::Identity;
use crate::watchdog::CacheStreak;
use crate::watchdog::Watchdog;

/// Sessions idle this long release their threads and sockets.
const SESSION_IDLE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// Period of idle-session eviction and session log pruning.
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// Lanes a thread keeps per instructions before a request repeating none of them takes the
/// least recently used idle one.
const LANES_PER_INSTRUCTIONS: usize = 4;

pub(crate) struct Backend {
    pub(crate) config: Arc<Config>,
    auth_manager: Arc<AuthManager>,
    pub(crate) models: SharedModelsManager,
    installation_id: String,
    pub(crate) originator: String,
    /// Codex's standalone search, when config and provider offer it.
    pub(crate) web_search: Option<StandaloneSearch>,
    /// Codex's Images API, when the provider offers it.
    pub(crate) images: Option<StandaloneImages>,
    pub(crate) mcp: McpConnector,
    git_root_discovery: Arc<GitRootDiscovery>,
    sessions: StdMutex<HashMap<String, Arc<Session>>>,
    pub(crate) watchdog: Arc<Watchdog>,
    /// Claude Code auto mode's checks go to Codex's Guardian reviewer.
    pub(crate) auto_review: bool,
    pub(crate) reviews: Reviews,
    pub(crate) reviewers: Reviewers,
    /// The parent of reviews for actions no resident or logged session holds.
    pub(crate) detached: Arc<ExternalThread>,
}

/// A request's conversation, as lanes are matched against it.
pub(crate) struct Probe<'a> {
    /// Instructions fingerprint: lanes never share histories across instructions.
    pub(crate) fingerprint: u64,
    pub(crate) items: &'a [ResponseItem],
}

struct Session {
    root: Arc<Thread>,
    agents: StdMutex<HashMap<String, Arc<Thread>>>,
    last_used: StdMutex<Instant>,
    log: Arc<SessionLog>,
}

pub(crate) struct Thread {
    pub(crate) external: Arc<ExternalThread>,
    agent: Option<String>,
    log: Arc<SessionLog>,
    lanes: StdMutex<Vec<Slot>>,
}

struct Slot {
    fingerprint: u64,
    index: usize,
    lane: Arc<Mutex<Lane>>,
    shared: Arc<StdMutex<Shared>>,
}

/// What other requests read of a lane, streaming or not.
struct Shared {
    /// The history as last recorded.
    history: Arc<Vec<ResponseItem>>,
    executor: Arc<ExecutorState>,
    last_used: Instant,
}

pub(crate) struct Lane {
    pub(crate) client: ModelClient,
    pub(crate) executor: Executor,
    /// Items last sent plus the outputs that answered them, as Codex history records them.
    pub(crate) history: Arc<Vec<ResponseItem>>,
    pub(crate) turn: Option<ExternalTurn>,
    /// Calls the last response made; their outputs continue the turn.
    pub(crate) pending_calls: Vec<String>,
    /// A mid-turn compaction keeps the turn open for the request that follows it.
    pub(crate) resume_turn: bool,
    pub(crate) prewarmed: bool,
    /// The last request's prompt, as the backend counted it.
    pub(crate) prompt: Option<SentPrompt>,
    pub(crate) cache: CacheStreak,
    key: LaneKey,
    /// Leading history items the session log holds.
    logged: usize,
    /// Executor state reconstructed by the log, including the most recent seed.
    executor_base: Arc<ExecutorState>,
    shared: Arc<StdMutex<Shared>>,
}

pub(crate) struct SentPrompt {
    /// Leading history items it held.
    pub(crate) items: usize,
    pub(crate) input_tokens: i64,
    pub(crate) context: Option<crate::tokens::ContextUsage>,
    /// `None` = restored from the session log: no resident cache chain to judge.
    pub(crate) sent: Option<Instant>,
}

/// `ExternalThread::new` or `ExternalThread::resume`.
type ExternalThreadConstructor<I> =
    fn(Arc<Config>, Arc<AuthManager>, String, String, Arc<GitRootDiscovery>, I) -> ExternalThread;

/// The thread a new session forks, and the history prefix its request repeats.
struct Fork {
    from: ExternalThreadState,
    prefix: Vec<ResponseItem>,
    executor: ExecutorState,
}

impl Backend {
    pub(crate) fn new(
        config: Arc<Config>,
        auth_manager: Arc<AuthManager>,
        models: SharedModelsManager,
        installation_id: String,
        originator: String,
        auto_review: bool,
    ) -> Self {
        let git_root_discovery = Arc::new(GitRootDiscovery::default());
        Self {
            auto_review,
            reviews: Reviews::default(),
            reviewers: Reviewers::default(),
            detached: Arc::new(ExternalThread::new(
                Arc::clone(&config),
                Arc::clone(&auth_manager),
                installation_id.clone(),
                originator.clone(),
                Arc::clone(&git_root_discovery),
                ExternalThreadRole::Root,
            )),
            web_search: StandaloneSearch::from_config(&config, Arc::clone(&auth_manager)),
            images: StandaloneImages::new(
                ImageGenerationSettings::from(config.as_ref()),
                Arc::clone(&auth_manager),
                Some(originator.clone()),
            ),
            mcp: McpConnector::new(&config),
            watchdog: Arc::new(Watchdog::load(&config.codex_home)),
            config,
            auth_manager,
            models,
            installation_id,
            originator,
            git_root_discovery,
            sessions: StdMutex::new(HashMap::new()),
        }
    }

    /// Effective metadata of a catalog model; other names are unknown to the backend.
    pub(crate) async fn model_info(&self, model: &str) -> Result<CatalogModel, ApiError> {
        if !self
            .models
            .get_remote_models()
            .await
            .iter()
            .any(|info| info.slug == model)
        {
            return Err(ApiError::not_found(format!("model: {model}")));
        }
        Ok(self
            .models
            .get_model_info(model, &self.config.to_models_manager_config())
            .await)
    }

    /// Evicts idle sessions and prunes expired session logs and compactions, now and every
    /// `MAINTENANCE_INTERVAL`.
    pub(crate) fn spawn_maintenance(self: &Arc<Self>) {
        let backend = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                let resident = {
                    let mut sessions = backend
                        .sessions
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    sessions.retain(|_, session| session.idle_for() < SESSION_IDLE_TTL);
                    sessions
                        .values()
                        .map(|session| session.log.path().to_path_buf())
                        .collect::<HashSet<_>>()
                };
                persist::prune(&backend.config.codex_home, &resident).await;
                compactions::prune(&backend.config.codex_home).await;
                tokio::time::sleep(MAINTENANCE_INTERVAL).await;
            }
        });
    }

    /// The thread answering a request, and the lane it sends on.
    pub(crate) async fn lane(
        &self,
        identity: &Identity,
        probe: &Probe<'_>,
    ) -> (Arc<Thread>, OwnedMutexGuard<Lane>) {
        let session = self.session(&identity.session_id, probe).await;
        *session
            .last_used
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Instant::now();
        let thread = match &identity.agent_id {
            None => Arc::clone(&session.root),
            Some(agent_id) => self.agent(
                &session,
                agent_id,
                identity.parent_agent_id.as_deref(),
                identity.omit_agent_association,
            ),
        };
        let (mut lane, matched) = match thread.select(probe) {
            Some(selected) => selected,
            None => (thread.add_lane(probe.fingerprint).await, 0),
        };
        if !lane.open() {
            session.seed(&mut lane, probe, matched);
        }
        (thread, lane)
    }

    /// The threads of `session_id`'s resident or logged session, root first; none for an
    /// unidentified or unknown session, which this never starts.
    pub(crate) async fn logged_threads(&self, session_id: &str) -> Vec<Arc<Thread>> {
        if session_id.is_empty() {
            return Vec::new();
        }
        let Ok(session) = self.existing_session(session_id).await else {
            return Vec::new();
        };
        let agents = session
            .agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect::<Vec<_>>();
        std::iter::once(Arc::clone(&session.root))
            .chain(agents)
            .collect()
    }

    /// An independent Codex root, or a child of the known parent agent (the root by default).
    fn agent(
        &self,
        session: &Session,
        agent_id: &str,
        parent_agent_id: Option<&str>,
        omit_association: bool,
    ) -> Arc<Thread> {
        // NUL is excluded from incoming agent headers and keeps both modes distinct in the log.
        let key = if omit_association {
            Cow::Owned(format!("\0{agent_id}"))
        } else {
            Cow::Borrowed(agent_id)
        };
        let mut agents = session
            .agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(thread) = agents.get(key.as_ref()) {
            return Arc::clone(thread);
        }
        let role = if omit_association {
            ExternalThreadRole::Root
        } else {
            let parent = parent_agent_id
                .and_then(|parent| agents.get(parent))
                .unwrap_or(&session.root)
                .external
                .state();
            ExternalThreadRole::Subagent {
                session_id: parent.session_id(),
                parent_thread_id: parent.thread_id,
                depth: parent.depth() + 1,
            }
        };
        let thread = Arc::new(self.new_thread(&session.log, Some(&key), role));
        session.log.thread(Some(&key), thread.external.state());
        agents.insert(key.into_owned(), Arc::clone(&thread));
        thread
    }

    async fn session(&self, session_id: &str, probe: &Probe<'_>) -> Arc<Session> {
        match self.existing_session(session_id).await {
            Ok(session) => session,
            Err(log) => {
                let fork = self.fork(log.path(), probe).await;
                let session = self.new_session(log, fork, probe.fingerprint);
                self.register(session_id, session, /*created*/ true)
            }
        }
    }

    /// `session_id`'s resident session, else the one its log restores; else its empty log.
    async fn existing_session(&self, session_id: &str) -> Result<Arc<Session>, Arc<SessionLog>> {
        if let Some(session) = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
        {
            return Ok(Arc::clone(session));
        }
        let log = Arc::new(SessionLog::new(
            &self.config.codex_home,
            session_id,
            Arc::clone(&self.watchdog),
        ));
        let mut restored = log.restore().await;
        match restored.threads.remove(&None) {
            Some(root) => {
                let session = self.restore_session(log, root, restored);
                Ok(self.register(session_id, session, /*created*/ false))
            }
            None => Err(log),
        }
    }

    /// Keeps `session` unless a concurrent request registered `session_id` first.
    fn register(&self, session_id: &str, session: Session, created: bool) -> Arc<Session> {
        let session = Arc::new(session);
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match sessions.entry(session_id.to_string()) {
            Entry::Occupied(existing) => Arc::clone(existing.get()),
            Entry::Vacant(vacant) => {
                if created {
                    session.log.thread(None, session.root.external.state());
                }
                Arc::clone(vacant.insert(session))
            }
        }
    }

    fn new_session(&self, log: Arc<SessionLog>, fork: Option<Fork>, fingerprint: u64) -> Session {
        let role = match &fork {
            Some(fork) => ExternalThreadRole::Fork {
                session_id: fork.from.session_id(),
                forked_from: fork.from.thread_id,
            },
            None => ExternalThreadRole::Root,
        };
        let root = self.new_thread(&log, None, role);
        if let Some(fork) = fork {
            root.push_lane(
                fingerprint,
                RestoredLane {
                    history: fork.prefix,
                    executor: fork.executor,
                    ..RestoredLane::default()
                },
                /*restored*/ None,
            );
        }
        Session {
            root: Arc::new(root),
            agents: StdMutex::new(HashMap::new()),
            last_used: StdMutex::new(Instant::now()),
            log,
        }
    }

    fn restore_session(
        &self,
        log: Arc<SessionLog>,
        root: ExternalThreadState,
        restored: Restored,
    ) -> Session {
        let Restored { threads, lanes } = restored;
        let root = self.thread(&log, None, ExternalThread::resume, root);
        let agents = threads
            .into_iter()
            .filter_map(|(agent, state)| {
                let agent = agent?;
                let thread = self.thread(&log, Some(&agent), ExternalThread::resume, state);
                Some((agent, Arc::new(thread)))
            })
            .collect::<HashMap<_, _>>();
        for ((agent, fingerprint, index), lane) in lanes {
            let thread = match &agent {
                None => &root,
                Some(agent) => match agents.get(agent) {
                    Some(thread) => thread.as_ref(),
                    None => continue,
                },
            };
            thread.push_lane(fingerprint, lane, Some(index));
        }
        Session {
            root: Arc::new(root),
            agents: StdMutex::new(agents),
            last_used: StdMutex::new(Instant::now()),
            log,
        }
    }

    /// The thread whose recorded history a new session's first request repeats furthest,
    /// past a model output: that session forked it. Resident sessions first, then logs.
    async fn fork(&self, own_log: &Path, probe: &Probe<'_>) -> Option<Fork> {
        let first = probe.items.first()?;
        if !probe.items.iter().any(is_model_output) {
            return None;
        }
        let resident = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut best = resident
            .iter()
            .filter_map(|session| session.longest_prefix(probe))
            .max_by_key(|(_, prefix, _)| prefix.len());
        let mut skip = resident
            .iter()
            .map(|session| session.log.path().to_path_buf())
            .collect::<HashSet<PathBuf>>();
        skip.insert(own_log.to_path_buf());
        for path in
            persist::fork_candidates(&self.config.codex_home, &skip, probe.fingerprint, first).await
        {
            let restored = persist::restore(&path).await;
            for ((agent, fingerprint, _), lane) in &restored.lanes {
                let Some(state) = restored.threads.get(agent) else {
                    continue;
                };
                if *fingerprint != probe.fingerprint {
                    continue;
                }
                let matched = common_prefix(&lane.history, probe.items);
                if best
                    .as_ref()
                    .is_none_or(|(_, prefix, _)| matched > prefix.len())
                {
                    let prefix = lane.history[..matched].to_vec();
                    let executor = lane.executor.prefix(&prefix);
                    best = Some((state.clone(), prefix, executor));
                }
            }
        }
        best.filter(|(_, prefix, _)| prefix.iter().any(is_model_output))
            .map(|(from, prefix, executor)| Fork {
                from,
                prefix,
                executor,
            })
    }

    fn new_thread(
        &self,
        log: &Arc<SessionLog>,
        agent: Option<&str>,
        role: ExternalThreadRole,
    ) -> Thread {
        self.thread(log, agent, ExternalThread::new, role)
    }

    /// A thread whose Codex identity `external` builds from `identity`: `ExternalThread::new`
    /// with a role, `ExternalThread::resume` with a persisted state.
    fn thread<I>(
        &self,
        log: &Arc<SessionLog>,
        agent: Option<&str>,
        external: ExternalThreadConstructor<I>,
        identity: I,
    ) -> Thread {
        let external = external(
            Arc::clone(&self.config),
            Arc::clone(&self.auth_manager),
            self.installation_id.clone(),
            self.originator.clone(),
            Arc::clone(&self.git_root_discovery),
            identity,
        );
        Thread {
            external: Arc::new(match agent {
                Some(agent)
                    if matches!(external.state().role, ExternalThreadRole::Subagent { .. }) =>
                {
                    external.with_agent_path(agent_path(agent))
                }
                _ => external,
            }),
            agent: agent.map(str::to_string),
            log: Arc::clone(log),
            lanes: StdMutex::new(Vec::new()),
        }
    }
}

impl Session {
    fn idle_for(&self) -> Duration {
        self.last_used
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .elapsed()
    }

    /// The longest recorded history prefix `probe` repeats, across the session's threads.
    fn longest_prefix(
        &self,
        probe: &Probe<'_>,
    ) -> Option<(ExternalThreadState, Vec<ResponseItem>, ExecutorState)> {
        let (thread, donor) = self.donor(probe)?;
        let shared = donor
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let matched = common_prefix(&shared.history, probe.items);
        let history = shared.history[..matched].to_vec();
        let executor = shared.executor.prefix(&history);
        Some((thread.external.state(), history, executor))
    }

    /// Restarts `lane` from the longest recorded history `probe` repeats, when that goes past
    /// the `matched` items it repeats of `lane`. The log references the donor lane, read and
    /// referenced under its snapshot lock so both name the same history.
    fn seed(&self, lane: &mut Lane, probe: &Probe<'_>, matched: usize) {
        let Some((_, donor)) = self
            .donor(probe)
            .filter(|(_, donor)| donor.matched > matched)
        else {
            return;
        };
        let shared = donor
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let seed = common_prefix(&shared.history, probe.items);
        if seed <= matched {
            return;
        }
        lane.history = Arc::new(shared.history[..seed].to_vec());
        lane.executor = Executor::restore(shared.executor.prefix(&lane.history));
        self.log.seed(&lane.key, &donor.key, seed, &lane.history[0]);
        lane.logged = seed;
        lane.executor_base = Arc::new(lane.executor.state().clone());
        lane.prompt = None;
    }

    /// The lane whose recorded history `probe` repeats furthest, across the session's threads.
    fn donor(&self, probe: &Probe<'_>) -> Option<(Arc<Thread>, Donor)> {
        let agents = self
            .agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect::<Vec<_>>();
        std::iter::once(Arc::clone(&self.root))
            .chain(agents)
            .filter_map(|thread| {
                let donor = thread.donor(probe)?;
                Some((thread, donor))
            })
            .max_by_key(|(_, donor)| donor.matched)
    }
}

/// A lane other lanes may start from.
struct Donor {
    key: LaneKey,
    shared: Arc<StdMutex<Shared>>,
    /// Leading items of its recorded history the request repeats.
    matched: usize,
}

impl Thread {
    /// Each lane's history as last recorded, with the working directory of its open turn when
    /// the lane is idle.
    pub(crate) fn histories(&self) -> Vec<(Arc<Vec<ResponseItem>>, Option<AbsolutePathBuf>)> {
        self.lanes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|slot| {
                let history = Arc::clone(
                    &slot
                        .shared
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .history,
                );
                let cwd = slot
                    .lane
                    .try_lock()
                    .ok()
                    .and_then(|lane| lane.turn.as_ref().map(|turn| turn.cwd().clone()));
                (history, cwd)
            })
            .collect()
    }

    /// The idle lane `probe` should continue, and how much of its history it repeats: one
    /// whose open turn it continues, else the one it repeats furthest. `None` = a new lane.
    fn select(&self, probe: &Probe<'_>) -> Option<(OwnedMutexGuard<Lane>, usize)> {
        let slots = self
            .lanes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut best: Option<((bool, usize), OwnedMutexGuard<Lane>)> = None;
        // Idle lanes `probe` repeats nothing of, by last use.
        let mut oldest: Option<(Instant, OwnedMutexGuard<Lane>)> = None;
        let mut count = 0;
        for slot in slots
            .iter()
            .filter(|slot| slot.fingerprint == probe.fingerprint)
        {
            count += 1;
            let Ok(lane) = Arc::clone(&slot.lane).try_lock_owned() else {
                continue;
            };
            let matched = common_prefix(&lane.history, probe.items);
            let continues = lane.continued_by(matched, probe.items);
            if lane.open() && !continues {
                continue;
            }
            if continues || matched > 0 {
                let rank = (continues, matched);
                if best.as_ref().is_none_or(|(best, _)| rank > *best) {
                    best = Some((rank, lane));
                }
            } else {
                let used = lane.last_used();
                if oldest.as_ref().is_none_or(|(oldest, _)| used < *oldest) {
                    oldest = Some((used, lane));
                }
            }
        }
        let (lane, matched) = match best {
            Some(((_, matched), lane)) => (lane, matched),
            None if count >= LANES_PER_INSTRUCTIONS => (oldest?.1, 0),
            None => return None,
        };
        lane.touch();
        Some((lane, matched))
    }

    async fn add_lane(&self, fingerprint: u64) -> OwnedMutexGuard<Lane> {
        self.push_lane(fingerprint, RestoredLane::default(), /*restored*/ None)
            .lock_owned()
            .await
    }

    /// Adds a lane holding `state`; `restored` = its index in the session log, which holds
    /// its history.
    fn push_lane(
        &self,
        fingerprint: u64,
        state: RestoredLane,
        restored: Option<usize>,
    ) -> Arc<Mutex<Lane>> {
        let mut slots = self
            .lanes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let index = restored.unwrap_or_else(|| {
            slots
                .iter()
                .filter(|slot| slot.fingerprint == fingerprint)
                .map(|slot| slot.index + 1)
                .max()
                .unwrap_or(0)
        });
        let history = Arc::new(state.history);
        let executor_snapshot = Arc::new(state.executor.clone());
        let executor_base = if restored.is_some() {
            Arc::clone(&executor_snapshot)
        } else {
            Arc::new(ExecutorState::default())
        };
        let shared = Arc::new(StdMutex::new(Shared {
            history: Arc::clone(&history),
            executor: executor_snapshot,
            last_used: Instant::now(),
        }));
        let lane = Arc::new(Mutex::new(Lane {
            client: self.external.model_client(),
            executor: Executor::restore(state.executor),
            logged: if restored.is_some() { history.len() } else { 0 },
            executor_base,
            history,
            turn: None,
            pending_calls: state.pending_calls,
            resume_turn: state.resume_turn,
            prewarmed: false,
            prompt: state.prompt.map(|prompt| SentPrompt {
                items: prompt.items,
                input_tokens: prompt.input_tokens,
                context: prompt.context,
                sent: None,
            }),
            cache: CacheStreak::default(),
            key: (self.agent.clone(), fingerprint, index),
            shared: Arc::clone(&shared),
        }));
        slots.push(Slot {
            fingerprint,
            index,
            lane: Arc::clone(&lane),
            shared,
        });
        lane
    }

    /// This thread's lane whose recorded history `probe` repeats furthest.
    fn donor(&self, probe: &Probe<'_>) -> Option<Donor> {
        self.lanes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|slot| slot.fingerprint == probe.fingerprint)
            .map(|slot| {
                let history = Arc::clone(
                    &slot
                        .shared
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .history,
                );
                Donor {
                    key: (self.agent.clone(), slot.fingerprint, slot.index),
                    shared: Arc::clone(&slot.shared),
                    matched: common_prefix(&history, probe.items),
                }
            })
            .filter(|donor| donor.matched > 0)
            .max_by_key(|donor| donor.matched)
    }

    /// Persists the lane: its first `keep` items stand, the rest of its history follows.
    /// Logged and published under the snapshot lock, so a lane seeded from this one
    /// references the history it copied.
    pub(crate) fn record(&self, lane: &mut Lane, keep: usize) {
        let keep = keep.min(lane.logged).min(lane.history.len());
        let shared = Arc::clone(&lane.shared);
        let mut shared = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let executor_update = lane.executor.state().update(&lane.executor_base);
        self.log.lane_with_executor(
            &lane.key,
            keep,
            lane.logged - keep,
            &lane.history[keep..],
            &lane.pending_calls,
            lane.resume_turn,
            lane.prompt.as_ref().map(|prompt| LoggedPrompt {
                items: prompt.items,
                input_tokens: prompt.input_tokens,
                context: prompt.context,
            }),
            executor_update,
        );
        lane.logged = lane.history.len();
        lane.executor_base = Arc::new(lane.executor.state().clone());
        shared.history = Arc::clone(&lane.history);
        shared.executor = Arc::clone(&lane.executor_base);
    }

    /// Persists the context window a compaction started.
    pub(crate) fn record_window(&self) {
        self.log
            .thread(self.agent.as_deref(), self.external.state());
    }
}

impl Lane {
    pub(crate) fn retain_prefix(&mut self, prefix: &[ResponseItem]) {
        let previous = self.executor.project(&self.history);
        self.executor.retain_prefix(prefix);
        let retained = self.executor.project(prefix);
        let covered = common_prefix(&previous, &retained);
        if self.prompt.as_ref().is_some_and(|prompt| {
            prompt
                .context
                .is_some_and(|context| context.items > covered)
                || prompt.items > prefix.len()
        }) {
            self.prompt = None;
        }
    }

    /// Whether a request repeating `matched` recorded items, then `items[matched..]`, continues
    /// this lane's open turn. Repeating all of it is required: forks (agent summaries) answer
    /// the pending calls too.
    pub(crate) fn continued_by(&self, matched: usize, items: &[ResponseItem]) -> bool {
        self.resume_turn
            || (matched == self.history.len()
                && !self.pending_calls.is_empty()
                && self.pending_calls.iter().all(|call_id| {
                    items.iter().any(|item| {
                        matches!(item, ResponseItem::FunctionCallOutput { call_id: Some(id), .. } if id == call_id)
                    })
                }))
    }

    pub(crate) fn index(&self) -> usize {
        self.key.2
    }

    fn open(&self) -> bool {
        self.resume_turn || !self.pending_calls.is_empty()
    }

    fn last_used(&self) -> Instant {
        self.shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_used
    }

    fn touch(&self) {
        self.shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_used = Instant::now();
    }
}

/// A subagent's place below the root: its Claude Code agent id as an agent name.
fn agent_path(agent_id: &str) -> AgentPath {
    let name = agent_id
        .chars()
        .map(|ch| match ch.to_ascii_lowercase() {
            ch @ ('a'..='z' | '0'..='9') => ch,
            _ => '_',
        })
        .collect::<String>();
    AgentPath::root()
        .join(&name)
        .expect("sanitized agent ids are agent names")
}

#[cfg(test)]
#[path = "backend_tests.rs"]
mod tests;
