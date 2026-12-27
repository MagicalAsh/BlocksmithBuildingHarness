//! Transport-independent build-session coordination for server adapters.

use crate::config::ServerPolicy;
use crate::registry::{
    SessionError, SessionHandle, SessionRegistry, SessionRegistryConfig, SharedWorld,
};
#[cfg(any(feature = "web", feature = "mcp"))]
use crate::runtime::{BuildRuntime, RunningAgent};
#[cfg(any(feature = "web", feature = "mcp"))]
use blocksmith_harness::io::HarnessIo;
use blocksmith_world_manager::World;
use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

#[cfg(feature = "render")]
use std::sync::atomic::AtomicU64;
#[cfg(feature = "render")]
use tokio::sync::Mutex as AsyncMutex;

#[cfg(feature = "render")]
#[cfg_attr(not(feature = "web"), allow(dead_code))]
pub(crate) struct DefaultResourcePack {
    pub(crate) name: String,
    pub(crate) bytes: Arc<[u8]>,
    pub(crate) pack: Arc<blocksmith_render::ResourcePack>,
}

#[cfg(feature = "render")]
pub(crate) struct RenderResources {
    pub(crate) resource_pack: Arc<Mutex<Option<DefaultResourcePack>>>,
    pub(crate) pack_revision: Arc<AtomicU64>,
    pub(crate) render_lock: Arc<AsyncMutex<()>>,
}

#[cfg(feature = "render")]
impl RenderResources {
    pub(crate) fn new() -> Self {
        Self {
            resource_pack: Arc::new(Mutex::new(None)),
            pack_revision: Arc::new(AtomicU64::new(0)),
            render_lock: Arc::new(AsyncMutex::new(())),
        }
    }
}

struct CoordinatorInner {
    registry: SessionRegistry,
    policy: ServerPolicy,
    builds: Mutex<HashMap<String, Arc<BuildSession>>>,
    output_root: PathBuf,
    #[cfg(feature = "render")]
    render_resources: Arc<RenderResources>,
}

/// Owns the shared build registry, runtimes, startup reservations, and output
/// lifecycle used by all transports in one server process.
#[derive(Clone)]
pub struct ServerCoordinator {
    inner: Arc<CoordinatorInner>,
}

impl ServerCoordinator {
    pub fn from_env() -> Result<Self, String> {
        let output_root =
            std::env::temp_dir().join(format!("blocksmith-server-{}", uuid::Uuid::new_v4()));
        Self::new(session_registry_config_from_env()?, output_root)
            .map_err(|error| error.to_string())
    }

    pub fn from_policy(policy: ServerPolicy) -> Result<Self, String> {
        policy.validate()?;
        let output_root =
            std::env::temp_dir().join(format!("blocksmith-server-{}", uuid::Uuid::new_v4()));
        let registry = SessionRegistry::new(policy.session_registry_config())
            .map_err(|error| error.to_string())?;
        Ok(Self::with_registry_and_policy(
            registry,
            output_root,
            policy,
        ))
    }

    pub fn new(config: SessionRegistryConfig, output_root: PathBuf) -> Result<Self, SessionError> {
        let registry = SessionRegistry::new(config.clone())?;
        let policy = ServerPolicy::default().with_session_registry_config(&config);
        Ok(Self::with_registry_and_policy(
            registry,
            output_root,
            policy,
        ))
    }

    pub fn with_registry(registry: SessionRegistry, output_root: PathBuf) -> Self {
        Self::with_registry_and_policy(registry, output_root, ServerPolicy::default())
    }

    pub fn with_registry_and_policy(
        registry: SessionRegistry,
        output_root: PathBuf,
        policy: ServerPolicy,
    ) -> Self {
        Self {
            inner: Arc::new(CoordinatorInner {
                registry,
                policy,
                builds: Mutex::new(HashMap::new()),
                output_root,
                #[cfg(feature = "render")]
                render_resources: Arc::new(RenderResources::new()),
            }),
        }
    }

    pub fn registry(&self) -> &SessionRegistry {
        &self.inner.registry
    }

    pub fn policy(&self) -> &ServerPolicy {
        &self.inner.policy
    }

    pub fn new_world(&self) -> Result<World, String> {
        World::with_policy(self.inner.policy.world_policy()).map_err(|error| error.to_string())
    }

    pub fn output_root(&self) -> &Path {
        &self.inner.output_root
    }

    #[cfg(feature = "render")]
    pub(crate) fn render_resources(&self) -> Arc<RenderResources> {
        self.inner.render_resources.clone()
    }

    #[cfg(feature = "render")]
    pub fn set_default_resource_pack_from_path(&self, path: &Path) -> Result<(), String> {
        const MAX_RESOURCE_PACK_BYTES: u64 = 64 * 1024 * 1024;
        let metadata = std::fs::metadata(path)
            .map_err(|error| format!("cannot read resource pack {}: {error}", path.display()))?;
        if !metadata.is_file() {
            return Err(format!(
                "resource pack path must point to a ZIP file: {}",
                path.display()
            ));
        }
        if metadata.len() > MAX_RESOURCE_PACK_BYTES {
            return Err(format!(
                "resource pack exceeds the {MAX_RESOURCE_PACK_BYTES}-byte limit"
            ));
        }
        let bytes = std::fs::read(path)
            .map_err(|error| format!("cannot read resource pack {}: {error}", path.display()))?;
        if bytes.len() as u64 > MAX_RESOURCE_PACK_BYTES {
            return Err(format!(
                "resource pack exceeds the {MAX_RESOURCE_PACK_BYTES}-byte limit"
            ));
        }
        let pack = blocksmith_render::ResourcePack::from_zip(&bytes)?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(safe_resource_pack_name)
            .unwrap_or_else(|| "resource-pack.zip".to_string());
        *self
            .inner
            .render_resources
            .resource_pack
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(DefaultResourcePack {
            name,
            bytes: Arc::from(bytes),
            pack: Arc::new(pack),
        });
        self.inner
            .render_resources
            .pack_revision
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    /// Creates a world and its browser-visible runtime record atomically from
    /// the perspective of other coordinator callers.
    pub fn create(&self, world: World) -> Result<Arc<BuildSession>, SessionError> {
        self.create_shared_world(Arc::new(Mutex::new(world)))
    }

    pub fn create_shared_world(
        &self,
        world: SharedWorld,
    ) -> Result<Arc<BuildSession>, SessionError> {
        let mut builds = self
            .inner
            .builds
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let handle = self.inner.registry.create_with_shared_world(world)?;
        let build = Arc::new(BuildSession::new(
            handle.clone(),
            self.inner.registry.clone(),
            self.inner.output_root.clone(),
        ));
        builds.insert(handle.id().to_owned(), build.clone());
        Ok(build)
    }

    /// Resolves an existing, unexpired build without refreshing its activity.
    pub fn lookup(&self, id: &str) -> Result<Arc<BuildSession>, SessionError> {
        let handle = self.inner.registry.lookup(id)?;
        self.build_for(handle)
    }

    /// Explicitly rejoins a build and refreshes its activity timestamp.
    pub fn join(&self, id: &str) -> Result<Arc<BuildSession>, SessionError> {
        let handle = self.inner.registry.join(id)?;
        self.build_for(handle)
    }

    /// Removes expired runtimes and returns their output directories for
    /// asynchronous filesystem cleanup by the hosting process.
    pub fn cleanup_expired(&self) -> Result<Vec<ExpiredBuild>, SessionError> {
        let expired_ids = self.inner.registry.cleanup_expired()?;
        if expired_ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut builds = self
            .inner
            .builds
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(expired_ids
            .into_iter()
            .filter_map(|id| {
                builds.remove(&id)?;
                Some(ExpiredBuild {
                    output_dir: self.inner.output_root.join(&id),
                    id,
                })
            })
            .collect())
    }

    fn build_for(&self, handle: SessionHandle) -> Result<Arc<BuildSession>, SessionError> {
        self.inner
            .builds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(handle.id())
            .cloned()
            .ok_or(SessionError::SessionNotFound)
    }
}

pub fn session_registry_config_from_env() -> Result<SessionRegistryConfig, String> {
    let mut config = SessionRegistryConfig::default();
    if let Ok(value) = std::env::var("WEB_SESSION_IDLE_SECS") {
        let seconds = value
            .parse::<u64>()
            .map_err(|_| "WEB_SESSION_IDLE_SECS must be a positive number")?;
        if seconds == 0 {
            return Err("WEB_SESSION_IDLE_SECS must be a positive number".into());
        }
        config.idle_timeout = Duration::from_secs(seconds);
    }
    if let Ok(value) = std::env::var("WEB_MAX_SESSIONS") {
        config.max_sessions = value
            .parse()
            .map_err(|_| "WEB_MAX_SESSIONS must be a positive number")?;
    }
    if let Ok(value) = std::env::var("WEB_MAX_AGENTS_PER_SESSION") {
        config.max_agents_per_session = value
            .parse()
            .map_err(|_| "WEB_MAX_AGENTS_PER_SESSION must be a positive number")?;
    }
    if config.max_sessions == 0 || config.max_agents_per_session == 0 {
        return Err("WEB_MAX_SESSIONS and WEB_MAX_AGENTS_PER_SESSION must be positive".into());
    }
    Ok(config)
}

#[cfg(feature = "render")]
fn safe_resource_pack_name(name: &str) -> String {
    let safe: String = name
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || ".-_".contains(*character))
        .take(100)
        .collect();
    if safe.is_empty() {
        "resource-pack.zip".to_string()
    } else {
        safe
    }
}

pub struct ExpiredBuild {
    pub id: String,
    pub output_dir: PathBuf,
}

struct StartupState {
    established: bool,
    initializing: bool,
    active_mutations: usize,
}

/// One build's transport-independent runtime and initialization state.
pub struct BuildSession {
    session: SessionHandle,
    #[cfg(any(feature = "web", feature = "mcp"))]
    runtime: BuildRuntime,
    startup: Mutex<StartupState>,
}

impl BuildSession {
    fn new(session: SessionHandle, _registry: SessionRegistry, _output_root: PathBuf) -> Self {
        #[cfg(any(feature = "web", feature = "mcp"))]
        let runtime = BuildRuntime::new(session.clone(), _registry, _output_root);
        Self {
            session,
            #[cfg(any(feature = "web", feature = "mcp"))]
            runtime,
            startup: Mutex::new(StartupState {
                established: false,
                initializing: false,
                active_mutations: 0,
            }),
        }
    }

    pub fn id(&self) -> &str {
        self.session.id()
    }

    pub fn handle(&self) -> &SessionHandle {
        &self.session
    }

    #[cfg(any(feature = "web", feature = "mcp"))]
    pub fn runtime(&self) -> &BuildRuntime {
        &self.runtime
    }

    /// Serializes browser schematic initialization with world mutations and
    /// prevents the build from expiring while initialization is in flight.
    pub fn reserve_initialization(
        self: &Arc<Self>,
        continuation: bool,
    ) -> Result<InitializationReservation, CoordinatorError> {
        let operation = self.handle().begin_operation()?;
        let mut startup = self.startup.lock().unwrap_or_else(PoisonError::into_inner);
        if startup.initializing || startup.active_mutations > 0 {
            return Err(CoordinatorError::InitializationInProgress);
        }
        if continuation && startup.established {
            return Err(CoordinatorError::SessionEstablished);
        }
        startup.initializing = true;
        drop(startup);
        Ok(InitializationReservation {
            build: self.clone(),
            operation: Some(operation),
        })
    }

    /// Holds the build alive while an adapter performs a mutation. Multiple
    /// mutations may overlap at this level; actual world access is serialized
    /// by the shared world lock.
    pub fn reserve_mutation(self: &Arc<Self>) -> Result<MutationReservation, CoordinatorError> {
        let operation = self.handle().begin_operation()?;
        let mut startup = self.startup.lock().unwrap_or_else(PoisonError::into_inner);
        if startup.initializing {
            return Err(CoordinatorError::InitializationInProgress);
        }
        startup.active_mutations += 1;
        drop(startup);
        Ok(MutationReservation {
            build: self.clone(),
            operation: Some(operation),
            established: false,
        })
    }

    pub fn is_established(&self) -> bool {
        self.startup
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .established
    }

    #[cfg(any(feature = "web", feature = "mcp"))]
    pub fn reserve_agent(&self, io: Arc<dyn HarnessIo>) -> Result<RunningAgent, SessionError> {
        self.runtime.reserve_agent(io)
    }
}

#[derive(Debug)]
pub enum CoordinatorError {
    Session(SessionError),
    InitializationInProgress,
    SessionEstablished,
}

impl fmt::Display for CoordinatorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Session(error) => error.fmt(formatter),
            Self::InitializationInProgress => {
                formatter.write_str("build initialization is already in progress")
            }
            Self::SessionEstablished => formatter.write_str("build session is already established"),
        }
    }
}

impl Error for CoordinatorError {}

impl From<SessionError> for CoordinatorError {
    fn from(error: SessionError) -> Self {
        Self::Session(error)
    }
}

pub struct InitializationReservation {
    build: Arc<BuildSession>,
    operation: Option<crate::registry::SessionOperation>,
}

impl InitializationReservation {
    pub fn establish(&self) {
        self.build
            .startup
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .established = true;
    }
}

impl Drop for InitializationReservation {
    fn drop(&mut self) {
        self.build
            .startup
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .initializing = false;
        self.operation.take();
    }
}

pub struct MutationReservation {
    build: Arc<BuildSession>,
    operation: Option<crate::registry::SessionOperation>,
    established: bool,
}

impl MutationReservation {
    /// Marks the build established after the operation has successfully
    /// changed it. Failed operations should simply drop this reservation.
    pub fn establish(&mut self) {
        self.established = true;
        self.build
            .startup
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .established = true;
    }
}

impl Drop for MutationReservation {
    fn drop(&mut self) {
        let mut startup = self
            .build
            .startup
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        startup.active_mutations = startup.active_mutations.saturating_sub(1);
        if self.established {
            startup.established = true;
        }
        drop(startup);
        self.operation.take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::Duration;

    fn config(idle_timeout: Duration) -> SessionRegistryConfig {
        SessionRegistryConfig {
            idle_timeout,
            max_sessions: 4,
            max_agents_per_session: 2,
        }
    }

    #[test]
    fn coordinator_shares_a_build_but_isolates_other_builds() {
        let coordinator =
            ServerCoordinator::new(config(Duration::from_secs(30)), PathBuf::from("outputs"))
                .unwrap();
        let first = coordinator.create(World::new()).unwrap();
        let second = coordinator.create(World::new()).unwrap();
        let joined = coordinator.join(first.id()).unwrap();
        assert!(Arc::ptr_eq(&first, &joined));

        {
            let mut world = joined.handle().lock_world().unwrap();
            world.place("stone", [1, 2, 3]).unwrap();
            world.mark_changed();
        }
        assert_eq!(first.handle().revision().unwrap(), 1);
        assert_eq!(
            second
                .handle()
                .lock_world()
                .unwrap()
                .composite_at([1, 2, 3]),
            None
        );
    }

    #[test]
    fn coordinator_retains_policy_and_uses_its_session_capacity() {
        let mut policy = ServerPolicy::default();
        policy.world_min = [-1_000_000, 0, -1_000_000];
        policy.world_max = [1_000_000, 5, 1_000_000];
        policy.max_fill_blocks = 11;
        policy.max_shape_blocks = 7;
        policy.sessions.max_sessions = 1;
        policy.sessions.max_agents_per_session = 2;
        policy.sessions.idle_timeout = Duration::from_secs(45);
        let coordinator = ServerCoordinator::from_policy(policy.clone()).unwrap();
        assert_eq!(coordinator.policy(), &policy);
        let mut world = coordinator.new_world().unwrap();
        assert_eq!(
            world.world_bounds(),
            [-1_000_000, 0, -1_000_000, 1_000_000, 5, 1_000_000]
        );
        world.place("stone", [900_000, 5, -900_000]).unwrap();
        assert!(world.place("stone", [1_000_001, 5, 0]).is_err());
        assert!(world.place("stone", [0, 6, 0]).is_err());
        assert_eq!(world.max_fill_blocks(), 11);
        assert_eq!(world.max_shape_blocks(), 7);
        coordinator.create(world).unwrap();
        assert!(matches!(
            coordinator.create(World::new()),
            Err(SessionError::SessionLimitReached)
        ));
    }

    #[cfg(feature = "render")]
    #[test]
    fn coordinator_clones_share_the_render_lock_and_resource_pack() {
        let coordinator =
            ServerCoordinator::new(config(Duration::from_secs(30)), PathBuf::from("outputs"))
                .unwrap();
        let first = coordinator.render_resources();
        let second = coordinator.clone().render_resources();
        assert!(Arc::ptr_eq(&first.render_lock, &second.render_lock));
        assert!(Arc::ptr_eq(&first.resource_pack, &second.resource_pack));
    }

    #[cfg(feature = "render")]
    #[tokio::test]
    async fn render_lock_serializes_coordinator_clients() {
        let coordinator =
            ServerCoordinator::new(config(Duration::from_secs(30)), PathBuf::from("outputs"))
                .unwrap();
        let first = coordinator.render_resources();
        let second = coordinator.clone().render_resources();
        let held = first.render_lock.clone().lock_owned().await;
        assert!(second.render_lock.try_lock().is_err());
        drop(held);
        let acquired =
            tokio::time::timeout(Duration::from_secs(1), second.render_lock.lock()).await;
        assert!(acquired.is_ok());
    }

    #[test]
    fn startup_reservations_wait_for_mutations_and_preserve_established_state() {
        let coordinator =
            ServerCoordinator::new(config(Duration::from_secs(30)), PathBuf::from("outputs"))
                .unwrap();
        let build = coordinator.create(World::new()).unwrap();
        let mutation = build.reserve_mutation().unwrap();
        assert!(matches!(
            build.reserve_initialization(true),
            Err(CoordinatorError::InitializationInProgress)
        ));
        drop(mutation);
        let failed_mutation_continuation = build.reserve_initialization(true).unwrap();
        drop(failed_mutation_continuation);

        let initialization = build.reserve_initialization(false).unwrap();
        assert!(matches!(
            build.reserve_initialization(false),
            Err(CoordinatorError::InitializationInProgress)
        ));
        initialization.establish();
        drop(initialization);
        assert!(matches!(
            build.reserve_initialization(true),
            Err(CoordinatorError::SessionEstablished)
        ));

        let other_build = coordinator.create(World::new()).unwrap();
        let mut successful_mutation = other_build.reserve_mutation().unwrap();
        successful_mutation.establish();
        drop(successful_mutation);
        assert!(matches!(
            other_build.reserve_initialization(true),
            Err(CoordinatorError::SessionEstablished)
        ));
    }

    #[test]
    fn reservations_keep_build_alive_and_cleanup_removes_runtime_records() {
        let coordinator =
            ServerCoordinator::new(config(Duration::from_millis(25)), PathBuf::from("outputs"))
                .unwrap();
        let build = coordinator.create(World::new()).unwrap();
        let reservation = build.reserve_initialization(false).unwrap();
        thread::sleep(Duration::from_millis(40));
        assert!(coordinator.lookup(build.id()).is_ok());
        drop(reservation);
        thread::sleep(Duration::from_millis(40));

        let expired = coordinator.cleanup_expired().unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].id, build.id());
        assert!(coordinator.lookup(build.id()).is_err());
    }
}
