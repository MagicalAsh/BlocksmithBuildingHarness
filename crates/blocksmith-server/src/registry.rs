//! In-memory build sessions managed by the server.

#[cfg(any(feature = "web", feature = "mcp"))]
use blocksmith_harness::tools::WorldObserver;
use blocksmith_world_manager::World;
use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub type SharedWorld = Arc<Mutex<World>>;

const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const DEFAULT_MAX_SESSIONS: usize = 32;
const DEFAULT_MAX_AGENTS_PER_SESSION: usize = 4;

#[derive(Clone, Debug)]
pub struct SessionRegistryConfig {
    pub idle_timeout: Duration,
    pub max_sessions: usize,
    pub max_agents_per_session: usize,
}

impl Default for SessionRegistryConfig {
    fn default() -> Self {
        Self {
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            max_sessions: DEFAULT_MAX_SESSIONS,
            max_agents_per_session: DEFAULT_MAX_AGENTS_PER_SESSION,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    InvalidConfig(&'static str),
    SessionLimitReached,
    AgentLimitReached,
    SessionNotFound,
    LockPoisoned,
}

impl fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(message) => {
                write!(formatter, "invalid session registry config: {message}")
            }
            Self::SessionLimitReached => {
                write!(formatter, "build session capacity has been reached")
            }
            Self::AgentLimitReached => write!(
                formatter,
                "agent capacity for this build session has been reached"
            ),
            Self::SessionNotFound => {
                write!(formatter, "build session was not found or has expired")
            }
            Self::LockPoisoned => write!(formatter, "build session state is unavailable"),
        }
    }
}

impl Error for SessionError {}

struct SessionCore {
    world: SharedWorld,
    revision: AtomicU64,
}

struct SessionEntry {
    core: Arc<SessionCore>,
    last_activity: Instant,
    active_agents: usize,
    active_operations: usize,
}

struct RegistryState {
    sessions: HashMap<String, SessionEntry>,
    expired: Vec<String>,
}

struct RegistryInner {
    config: SessionRegistryConfig,
    state: Mutex<RegistryState>,
}

/// Thread-safe in-memory registry. Registry locks protect lifecycle metadata
/// only and are never held while callers access a world.
#[derive(Clone)]
pub struct SessionRegistry {
    inner: Arc<RegistryInner>,
}

impl SessionRegistry {
    pub fn new(config: SessionRegistryConfig) -> Result<Self, SessionError> {
        if config.idle_timeout.is_zero() {
            return Err(SessionError::InvalidConfig(
                "idle timeout must be greater than zero",
            ));
        }
        if config.max_sessions == 0 {
            return Err(SessionError::InvalidConfig(
                "max_sessions must be greater than zero",
            ));
        }
        if config.max_agents_per_session == 0 {
            return Err(SessionError::InvalidConfig(
                "max_agents_per_session must be greater than zero",
            ));
        }

        Ok(Self {
            inner: Arc::new(RegistryInner {
                config,
                state: Mutex::new(RegistryState {
                    sessions: HashMap::new(),
                    expired: Vec::new(),
                }),
            }),
        })
    }

    pub fn with_defaults() -> Self {
        Self::new(SessionRegistryConfig::default()).expect("default session config is valid")
    }

    pub fn create(&self) -> Result<SessionHandle, SessionError> {
        self.create_with_world(World::new())
    }

    pub fn create_with_world(&self, world: World) -> Result<SessionHandle, SessionError> {
        self.create_with_shared_world(Arc::new(Mutex::new(world)))
    }

    pub fn create_with_shared_world(
        &self,
        world: SharedWorld,
    ) -> Result<SessionHandle, SessionError> {
        self.create_with_shared_world_at(world, Instant::now())
    }

    fn create_with_shared_world_at(
        &self,
        world: SharedWorld,
        now: Instant,
    ) -> Result<SessionHandle, SessionError> {
        let mut state = self.lock_state()?;
        remove_expired(&mut state, now, self.inner.config.idle_timeout);
        if state.sessions.len() >= self.inner.config.max_sessions {
            return Err(SessionError::SessionLimitReached);
        }

        let id = loop {
            let candidate = Uuid::new_v4().simple().to_string();
            if !state.sessions.contains_key(&candidate) && !state.expired.contains(&candidate) {
                break candidate;
            }
        };
        let core = Arc::new(SessionCore {
            world,
            revision: AtomicU64::new(0),
        });
        state.sessions.insert(
            id.clone(),
            SessionEntry {
                core: core.clone(),
                last_activity: now,
                active_agents: 0,
                active_operations: 0,
            },
        );
        Ok(SessionHandle {
            id,
            core,
            registry: self.inner.clone(),
        })
    }

    /// Explicitly rejoin a build, refreshing its activity timestamp.
    pub fn join(&self, id: &str) -> Result<SessionHandle, SessionError> {
        self.join_at(id, Instant::now())
    }

    /// Passive lookup does not refresh the idle timeout.
    pub fn lookup(&self, id: &str) -> Result<SessionHandle, SessionError> {
        self.lookup_at(id, Instant::now())
    }

    /// Atomically validates an unexpired session and reserves an agent slot.
    pub fn lease_agent(&self, id: &str) -> Result<AgentLease, SessionError> {
        self.lease_agent_at(id, Instant::now())
    }

    /// Reserves an in-flight operation without retaining the world lock.
    pub fn begin_operation(&self, id: &str) -> Result<SessionOperation, SessionError> {
        let handle = self.lookup(id)?;
        handle.begin_operation()
    }

    /// Removes idle sessions and returns all IDs awaiting transport cleanup,
    /// including those removed by lookup or capacity checks.
    pub fn cleanup_expired(&self) -> Result<Vec<String>, SessionError> {
        self.cleanup_expired_at(Instant::now())
    }

    pub fn len(&self) -> Result<usize, SessionError> {
        Ok(self.lock_state()?.sessions.len())
    }

    pub fn active_ids(&self) -> Result<Vec<String>, SessionError> {
        let mut state = self.lock_state()?;
        remove_expired(&mut state, Instant::now(), self.inner.config.idle_timeout);
        let mut ids: Vec<String> = state.sessions.keys().cloned().collect();
        ids.sort();
        Ok(ids)
    }

    pub fn is_empty(&self) -> Result<bool, SessionError> {
        Ok(self.lock_state()?.sessions.is_empty())
    }

    fn join_at(&self, id: &str, now: Instant) -> Result<SessionHandle, SessionError> {
        let mut state = self.lock_state()?;
        expire_one(&mut state, id, now, self.inner.config.idle_timeout);
        let entry = state
            .sessions
            .get_mut(id)
            .ok_or(SessionError::SessionNotFound)?;
        entry.last_activity = now;
        Ok(SessionHandle {
            id: id.to_string(),
            core: entry.core.clone(),
            registry: self.inner.clone(),
        })
    }

    fn lookup_at(&self, id: &str, now: Instant) -> Result<SessionHandle, SessionError> {
        let mut state = self.lock_state()?;
        expire_one(&mut state, id, now, self.inner.config.idle_timeout);
        let entry = state
            .sessions
            .get(id)
            .ok_or(SessionError::SessionNotFound)?;
        Ok(SessionHandle {
            id: id.to_string(),
            core: entry.core.clone(),
            registry: self.inner.clone(),
        })
    }

    fn lease_agent_at(&self, id: &str, now: Instant) -> Result<AgentLease, SessionError> {
        let mut state = self.lock_state()?;
        expire_one(&mut state, id, now, self.inner.config.idle_timeout);
        let entry = state
            .sessions
            .get_mut(id)
            .ok_or(SessionError::SessionNotFound)?;
        if entry.active_agents >= self.inner.config.max_agents_per_session {
            return Err(SessionError::AgentLimitReached);
        }
        entry.active_agents += 1;
        entry.last_activity = now;
        let handle = SessionHandle {
            id: id.to_string(),
            core: entry.core.clone(),
            registry: self.inner.clone(),
        };
        Ok(AgentLease {
            session: handle,
            released: false,
        })
    }

    fn cleanup_expired_at(&self, now: Instant) -> Result<Vec<String>, SessionError> {
        let mut state = self.lock_state()?;
        remove_expired(&mut state, now, self.inner.config.idle_timeout);
        Ok(std::mem::take(&mut state.expired))
    }

    fn lock_state(&self) -> Result<MutexGuard<'_, RegistryState>, SessionError> {
        self.inner
            .state
            .lock()
            .map_err(|_| SessionError::LockPoisoned)
    }
}

fn expire_one(state: &mut RegistryState, id: &str, now: Instant, timeout: Duration) {
    if state.sessions.get(id).is_some_and(|entry| {
        entry.active_agents == 0
            && entry.active_operations == 0
            && now.saturating_duration_since(entry.last_activity) >= timeout
    }) {
        state.sessions.remove(id);
        state.expired.push(id.to_owned());
    }
}

fn remove_expired(state: &mut RegistryState, now: Instant, timeout: Duration) {
    let expired: Vec<String> = state
        .sessions
        .iter()
        .filter_map(|(id, entry)| {
            (entry.active_agents == 0
                && entry.active_operations == 0
                && now.saturating_duration_since(entry.last_activity) >= timeout)
                .then(|| id.clone())
        })
        .collect();
    for id in &expired {
        state.sessions.remove(id);
    }
    state.expired.extend(expired);
}

fn release_agent(registry: &RegistryInner, id: &str) -> Result<(), SessionError> {
    let mut state = registry
        .state
        .lock()
        .map_err(|_| SessionError::LockPoisoned)?;
    let entry = state
        .sessions
        .get_mut(id)
        .ok_or(SessionError::SessionNotFound)?;
    entry.active_agents = entry.active_agents.saturating_sub(1);
    entry.last_activity = Instant::now();
    Ok(())
}

#[derive(Clone)]
pub struct SessionHandle {
    id: String,
    core: Arc<SessionCore>,
    registry: Arc<RegistryInner>,
}

impl SessionHandle {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the existing shared-world type for adapters that require it.
    pub fn shared_world(&self) -> SharedWorld {
        self.core.world.clone()
    }

    /// Keeps the build alive while an adapter performs work outside a world
    /// lock, such as GPU rendering or asynchronous initialization.
    pub fn begin_operation(&self) -> Result<SessionOperation, SessionError> {
        let mut state = self
            .registry
            .state
            .lock()
            .map_err(|_| SessionError::LockPoisoned)?;
        expire_one(
            &mut state,
            &self.id,
            Instant::now(),
            self.registry.config.idle_timeout,
        );
        let entry = state
            .sessions
            .get_mut(&self.id)
            .filter(|entry| Arc::ptr_eq(&entry.core, &self.core))
            .ok_or(SessionError::SessionNotFound)?;
        entry.active_operations += 1;
        Ok(SessionOperation {
            session: self.clone(),
        })
    }

    /// Locks the world without holding the registry lock. Call `mark_changed`
    /// after a successful mutation so the revision advances before the world
    /// lock is released.
    pub fn lock_world(&self) -> Result<SessionWorldGuard<'_>, SessionError> {
        {
            let mut state = self
                .registry
                .state
                .lock()
                .map_err(|_| SessionError::LockPoisoned)?;
            expire_one(
                &mut state,
                &self.id,
                Instant::now(),
                self.registry.config.idle_timeout,
            );
            let entry = state
                .sessions
                .get_mut(&self.id)
                .filter(|entry| Arc::ptr_eq(&entry.core, &self.core))
                .ok_or(SessionError::SessionNotFound)?;
            entry.active_operations += 1;
        }
        let world = match self.core.world.lock() {
            Ok(world) => world,
            Err(_) => {
                self.finish_operation(false);
                return Err(SessionError::LockPoisoned);
            }
        };
        Ok(SessionWorldGuard {
            world: Some(world),
            revision: &self.core.revision,
            changed: false,
            id: self.id.clone(),
            core: self.core.clone(),
            registry: self.registry.clone(),
        })
    }

    /// Revision observed while holding the same lock used by world operations.
    pub fn revision(&self) -> Result<u64, SessionError> {
        let world = self.lock_world()?;
        Ok(world.revision())
    }

    /// Explicit user activity; passive polling should use `lookup` instead.
    pub fn record_activity(&self) -> Result<(), SessionError> {
        let mut state = self
            .registry
            .state
            .lock()
            .map_err(|_| SessionError::LockPoisoned)?;
        expire_one(
            &mut state,
            &self.id,
            Instant::now(),
            self.registry.config.idle_timeout,
        );
        let entry = state
            .sessions
            .get_mut(&self.id)
            .filter(|entry| Arc::ptr_eq(&entry.core, &self.core))
            .ok_or(SessionError::SessionNotFound)?;
        entry.last_activity = Instant::now();
        Ok(())
    }

    fn finish_operation(&self, changed: bool) {
        if let Ok(mut state) = self.registry.state.lock() {
            if let Some(entry) = state
                .sessions
                .get_mut(&self.id)
                .filter(|entry| Arc::ptr_eq(&entry.core, &self.core))
            {
                entry.active_operations -= 1;
                if changed {
                    entry.last_activity = Instant::now();
                }
            }
        }
    }
}

/// A lifetime guard that prevents idle cleanup without holding the world lock.
pub struct SessionOperation {
    session: SessionHandle,
}

impl Drop for SessionOperation {
    fn drop(&mut self) {
        self.session.finish_operation(false);
    }
}

#[cfg(any(feature = "web", feature = "mcp"))]
impl WorldObserver for SessionHandle {
    fn on_success(&self, _tool: &str, _world: &World) {
        self.core.revision.fetch_add(1, Ordering::Release);
    }

    fn on_activity(&self, _tool: &str) {
        let _ = self.record_activity();
    }
}

pub struct SessionWorldGuard<'a> {
    world: Option<MutexGuard<'a, World>>,
    revision: &'a AtomicU64,
    changed: bool,
    id: String,
    core: Arc<SessionCore>,
    registry: Arc<RegistryInner>,
}

impl SessionWorldGuard<'_> {
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub fn mark_changed(&mut self) {
        self.changed = true;
    }
}

impl Deref for SessionWorldGuard<'_> {
    type Target = World;

    fn deref(&self) -> &Self::Target {
        self.world.as_deref().expect("world guard is present")
    }
}

impl DerefMut for SessionWorldGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.world.as_deref_mut().expect("world guard is present")
    }
}

impl Drop for SessionWorldGuard<'_> {
    fn drop(&mut self) {
        if self.changed {
            self.revision.fetch_add(1, Ordering::Release);
        }
        drop(self.world.take());
        SessionHandle {
            id: self.id.clone(),
            core: self.core.clone(),
            registry: self.registry.clone(),
        }
        .finish_operation(self.changed);
    }
}

pub struct AgentLease {
    session: SessionHandle,
    released: bool,
}

impl AgentLease {
    pub fn session(&self) -> &SessionHandle {
        &self.session
    }

    pub fn release(mut self) -> Result<(), SessionError> {
        release_agent(&self.session.registry, &self.session.id)?;
        self.released = true;
        Ok(())
    }
}

impl Drop for AgentLease {
    fn drop(&mut self) {
        if !self.released {
            let _ = release_agent(&self.session.registry, &self.session.id);
            self.released = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::thread;

    fn registry(idle_timeout: Duration, max_sessions: usize, max_agents: usize) -> SessionRegistry {
        SessionRegistry::new(SessionRegistryConfig {
            idle_timeout,
            max_sessions,
            max_agents_per_session: max_agents,
        })
        .unwrap()
    }

    #[test]
    fn creates_unique_sessions_with_isolated_worlds_and_join_shares_world() {
        let registry = registry(Duration::from_secs(30), 8, 4);
        let first = registry.create().unwrap();
        let second = registry.create().unwrap();
        assert_ne!(first.id(), second.id());
        assert_eq!(first.id().len(), 32);

        let joined = registry.join(first.id()).unwrap();
        {
            let mut world = joined.lock_world().unwrap();
            world.place("stone", [1, 2, 3]).unwrap();
            world.mark_changed();
        }
        assert_eq!(
            first.lock_world().unwrap().composite_at([1, 2, 3]),
            Some("minecraft:stone")
        );
        assert_eq!(second.lock_world().unwrap().composite_at([1, 2, 3]), None);
        assert_eq!(first.revision().unwrap(), 1);
    }

    #[test]
    fn enforces_session_and_agent_limits_and_releases_leases() {
        let registry = registry(Duration::from_secs(30), 1, 1);
        let session = registry.create().unwrap();
        assert_eq!(
            registry.create().err().unwrap(),
            SessionError::SessionLimitReached
        );

        let lease = registry.lease_agent(session.id()).unwrap();
        assert_eq!(
            registry.lease_agent(session.id()).err().unwrap(),
            SessionError::AgentLimitReached
        );
        drop(lease);
        assert!(registry.lease_agent(session.id()).is_ok());
    }

    #[test]
    fn idle_expiry_is_deterministic_and_passive_lookup_does_not_refresh() {
        let registry = registry(Duration::from_secs(10), 4, 2);
        let created = Instant::now();
        let handle = registry.create_at(created).unwrap();
        registry
            .lookup_at(handle.id(), created + Duration::from_secs(9))
            .unwrap();
        assert!(registry
            .cleanup_expired_at(created + Duration::from_secs(10))
            .unwrap()
            .contains(&handle.id().to_string()));
        assert_eq!(
            registry
                .lookup_at(handle.id(), created + Duration::from_secs(10))
                .err()
                .unwrap(),
            SessionError::SessionNotFound
        );
    }

    #[test]
    fn lookup_and_capacity_expiration_are_reported_for_server_cleanup() {
        let registry = registry(Duration::from_secs(10), 1, 1);
        let start = Instant::now();
        let first = registry.create_at(start).unwrap();
        assert_eq!(
            registry
                .lookup_at(first.id(), start + Duration::from_secs(10))
                .err()
                .unwrap(),
            SessionError::SessionNotFound
        );
        let second = registry.create_at(start + Duration::from_secs(11)).unwrap();
        let third = registry.create_at(start + Duration::from_secs(21)).unwrap();
        let expired = registry
            .cleanup_expired_at(start + Duration::from_secs(21))
            .unwrap();
        assert_eq!(expired.len(), 2);
        assert!(expired.contains(&first.id().to_owned()));
        assert!(expired.contains(&second.id().to_owned()));
        assert!(registry
            .lookup_at(third.id(), start + Duration::from_secs(21))
            .is_ok());
        assert!(registry
            .cleanup_expired_at(start + Duration::from_secs(21))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn join_refreshes_activity_and_leases_prevent_expiry_until_released() {
        let registry = registry(Duration::from_secs(10), 4, 2);
        let created = Instant::now();
        let handle = registry.create_at(created).unwrap();
        registry
            .join_at(handle.id(), created + Duration::from_secs(9))
            .unwrap();
        assert!(registry
            .cleanup_expired_at(created + Duration::from_secs(10))
            .unwrap()
            .is_empty());

        let lease = registry
            .lease_agent_at(handle.id(), created + Duration::from_secs(18))
            .unwrap();
        assert!(registry
            .cleanup_expired_at(created + Duration::from_secs(100))
            .unwrap()
            .is_empty());
        drop(lease);
        assert!(registry
            .cleanup_expired_at(Instant::now() + Duration::from_secs(11))
            .unwrap()
            .contains(&handle.id().to_string()));
    }

    #[test]
    fn world_operations_pin_session_and_expired_handles_cannot_revive_it() {
        let registry = registry(Duration::from_secs(10), 4, 2);
        let session = registry.create().unwrap();
        let world = session.lock_world().unwrap();
        assert!(registry
            .cleanup_expired_at(Instant::now() + Duration::from_secs(11))
            .unwrap()
            .is_empty());
        drop(world);
        assert_eq!(
            registry
                .cleanup_expired_at(Instant::now() + Duration::from_secs(11))
                .unwrap(),
            vec![session.id().to_owned()]
        );
        assert_eq!(
            session.record_activity().err().unwrap(),
            SessionError::SessionNotFound
        );
        assert_eq!(
            session.lock_world().err().unwrap(),
            SessionError::SessionNotFound
        );
    }

    #[test]
    fn expiry_and_lease_acquisition_are_atomic() {
        let registry = registry(Duration::from_secs(1), 4, 1);
        let created = Instant::now();
        let session = registry.create_at(created).unwrap();
        let id = session.id().to_string();
        let lease_at = created + Duration::from_millis(900);
        let cleanup_at = created + Duration::from_secs(1);
        let barrier = Arc::new(Barrier::new(3));

        let cleanup_registry = registry.clone();
        let cleanup_barrier = barrier.clone();
        let cleanup = thread::spawn(move || {
            cleanup_barrier.wait();
            cleanup_registry.cleanup_expired_at(cleanup_at).unwrap()
        });

        let lease_registry = registry.clone();
        let lease_barrier = barrier.clone();
        let lease = thread::spawn(move || {
            lease_barrier.wait();
            lease_registry.lease_agent_at(&id, lease_at)
        });

        barrier.wait();
        let expired = cleanup.join().unwrap();
        let leased = lease.join().unwrap();
        match leased {
            Ok(lease) => {
                assert!(expired.is_empty());
                assert!(registry.lookup_at(session.id(), cleanup_at).is_ok());
                drop(lease);
            }
            Err(error) => {
                assert_eq!(error, SessionError::SessionNotFound);
                assert_eq!(expired, vec![session.id().to_string()]);
                assert_eq!(
                    registry.lookup_at(session.id(), cleanup_at).err().unwrap(),
                    SessionError::SessionNotFound
                );
            }
        }
    }

    impl SessionRegistry {
        fn create_at(&self, now: Instant) -> Result<SessionHandle, SessionError> {
            self.create_with_shared_world_at(Arc::new(Mutex::new(World::new())), now)
        }
    }
}
