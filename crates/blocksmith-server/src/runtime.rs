//! Per-session agent records and run lifetimes.

use crate::registry::{AgentLease, SessionError, SessionHandle, SessionRegistry};
use blocksmith_harness::io::HarnessIo;
use blocksmith_harness::session::AgentCompletion;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentStatus {
    Starting,
    Running,
    Completed(PathBuf),
    Failed(String),
    Stopped,
}

pub struct AgentRecord {
    id: String,
    io: Arc<dyn HarnessIo>,
    completion: AgentCompletion,
    output_path: PathBuf,
    session_id: String,
    registry: SessionRegistry,
    lease: Mutex<Option<AgentLease>>,
    status: Mutex<AgentStatus>,
    message: Mutex<Option<String>>,
    #[cfg(feature = "web")]
    web_io: Mutex<Option<Arc<crate::web::WebIo>>>,
}

impl AgentRecord {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn io(&self) -> &Arc<dyn HarnessIo> {
        &self.io
    }

    pub fn completion(&self) -> &AgentCompletion {
        &self.completion
    }

    pub fn output_path(&self) -> &Path {
        &self.output_path
    }

    #[cfg(feature = "web")]
    pub(crate) fn set_web_io(&self, io: Arc<crate::web::WebIo>) {
        *self.web_io.lock().unwrap_or_else(PoisonError::into_inner) = Some(io);
    }

    #[cfg(feature = "web")]
    pub(crate) fn web_io(&self) -> Option<Arc<crate::web::WebIo>> {
        self.web_io
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn status(&self) -> AgentStatus {
        self.status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_message(&self, message: impl Into<String>) {
        *self.message.lock().unwrap_or_else(PoisonError::into_inner) = Some(message.into());
    }

    pub fn message(&self) -> Option<String> {
        self.message
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn pause(&self) {
        self.lease
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }

    pub fn resume(&self) -> Result<bool, SessionError> {
        let mut lease = self.lease.lock().unwrap_or_else(PoisonError::into_inner);
        if lease.is_some() {
            return Ok(false);
        }
        *lease = Some(self.registry.lease_agent(&self.session_id)?);
        Ok(true)
    }

    fn release_lease(&self) {
        self.lease
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}

/// Owns the agent records belonging to one isolated session.
pub struct BuildRuntime {
    session: SessionHandle,
    registry: SessionRegistry,
    output_root: PathBuf,
    agents: Mutex<HashMap<String, Arc<AgentRecord>>>,
}

impl BuildRuntime {
    pub fn new(session: SessionHandle, registry: SessionRegistry, output_root: PathBuf) -> Self {
        Self {
            session,
            registry,
            output_root,
            agents: Mutex::new(HashMap::new()),
        }
    }

    pub fn session(&self) -> &SessionHandle {
        &self.session
    }

    pub fn agent(&self, id: &str) -> Option<Arc<AgentRecord>> {
        self.agents
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    pub fn agents(&self) -> Vec<Arc<AgentRecord>> {
        self.agents
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    /// Reserves an agent slot before any startup work. Dropping the returned
    /// run releases the slot even when startup fails or a task is aborted.
    pub fn reserve_agent(&self, io: Arc<dyn HarnessIo>) -> Result<RunningAgent, SessionError> {
        let lease = self.registry.lease_agent(self.session.id())?;
        let mut agents = self.agents.lock().unwrap_or_else(PoisonError::into_inner);
        let id = loop {
            let candidate = Uuid::new_v4().simple().to_string();
            if !agents.contains_key(&candidate) {
                break candidate;
            }
        };
        let record = Arc::new(AgentRecord {
            output_path: self
                .output_root
                .join(self.session.id())
                .join(&id)
                .join("build.litematic"),
            id: id.clone(),
            io,
            completion: AgentCompletion::default(),
            session_id: self.session.id().to_owned(),
            registry: self.registry.clone(),
            lease: Mutex::new(Some(lease)),
            status: Mutex::new(AgentStatus::Starting),
            message: Mutex::new(None),
            #[cfg(feature = "web")]
            web_io: Mutex::new(None),
        });
        agents.insert(id, record.clone());
        Ok(RunningAgent {
            record,
            finished: false,
        })
    }
}

pub struct RunningAgent {
    record: Arc<AgentRecord>,
    finished: bool,
}

impl RunningAgent {
    pub fn record(&self) -> &Arc<AgentRecord> {
        &self.record
    }

    pub fn mark_running(&self) {
        *self
            .record
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = AgentStatus::Running;
    }

    pub fn finish(mut self, status: AgentStatus) {
        assert!(matches!(
            status,
            AgentStatus::Completed(_) | AgentStatus::Failed(_) | AgentStatus::Stopped
        ));
        *self
            .record
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = status;
        self.record.release_lease();
        self.finished = true;
    }
}

impl Drop for RunningAgent {
    fn drop(&mut self) {
        if !self.finished {
            *self
                .record
                .status
                .lock()
                .unwrap_or_else(PoisonError::into_inner) =
                AgentStatus::Failed("agent startup or execution was interrupted".into());
            self.record.release_lease();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::SessionRegistryConfig;
    use blocksmith_harness::io::NullIo;
    use std::time::Duration;

    #[test]
    fn agents_are_independent_and_release_leases_on_all_exits() {
        let registry = SessionRegistry::new(SessionRegistryConfig {
            idle_timeout: Duration::from_secs(30),
            max_sessions: 2,
            max_agents_per_session: 2,
        })
        .unwrap();
        let first = registry.create().unwrap();
        let second = registry.create().unwrap();
        let build = BuildRuntime::new(first, registry.clone(), PathBuf::from("outputs"));
        let other = BuildRuntime::new(second, registry.clone(), PathBuf::from("outputs"));
        let one = build.reserve_agent(Arc::new(NullIo::default())).unwrap();
        let two = build.reserve_agent(Arc::new(NullIo::default())).unwrap();
        assert!(matches!(
            build.reserve_agent(Arc::new(NullIo::default())),
            Err(SessionError::AgentLimitReached)
        ));
        let one_record = one.record().clone();
        let two_record = two.record().clone();
        assert_ne!(one_record.output_path(), two_record.output_path());
        assert!(other.agent(one_record.id()).is_none());
        one_record
            .completion()
            .complete(one_record.output_path().to_owned());
        assert!(two_record.completion().completed_path().is_none());
        one.finish(AgentStatus::Completed(one_record.output_path().to_owned()));
        drop(two);
        assert!(matches!(one_record.status(), AgentStatus::Completed(_)));
        assert!(matches!(two_record.status(), AgentStatus::Failed(_)));
        assert!(build.reserve_agent(Arc::new(NullIo::default())).is_ok());
    }

    #[test]
    fn paused_agent_can_resume_before_expiry_and_cannot_afterward() {
        let registry = SessionRegistry::new(SessionRegistryConfig {
            idle_timeout: Duration::from_millis(10),
            max_sessions: 1,
            max_agents_per_session: 1,
        })
        .unwrap();
        let session = registry.create().unwrap();
        let session_id = session.id().to_owned();
        let build = BuildRuntime::new(session, registry.clone(), PathBuf::from("outputs"));
        let run = build.reserve_agent(Arc::new(NullIo::default())).unwrap();
        let record = run.record().clone();

        record.pause();
        assert!(record.resume().unwrap());
        assert!(!record.resume().unwrap());
        std::thread::sleep(Duration::from_millis(20));
        assert!(registry.cleanup_expired().unwrap().is_empty());

        record.pause();
        std::thread::sleep(Duration::from_millis(20));

        let expired = registry.cleanup_expired().unwrap();
        assert_eq!(expired, vec![session_id]);
        assert!(matches!(
            record.resume(),
            Err(SessionError::SessionNotFound)
        ));
        run.finish(AgentStatus::Stopped);
    }

    #[test]
    fn agents_share_layer_and_undo_but_other_sessions_are_isolated() {
        use std::sync::mpsc;
        use std::thread;

        let registry = SessionRegistry::with_defaults();
        let session = registry.create().unwrap();
        let other = registry.create().unwrap();
        let build = BuildRuntime::new(session.clone(), registry, PathBuf::from("outputs"));
        let first = build.reserve_agent(Arc::new(NullIo::default())).unwrap();
        let second = build.reserve_agent(Arc::new(NullIo::default())).unwrap();
        let (ready_send, ready_recv) = mpsc::channel();
        let (done_send, done_recv) = mpsc::channel();
        let shared = session.clone();
        let worker = thread::spawn(move || {
            let _first = first;
            {
                let mut world = shared.lock_world().unwrap();
                world.layer_create("l1").unwrap();
                world.layer_select("l1").unwrap();
                world.mark_changed();
            }
            ready_send.send(()).unwrap();
            done_recv.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        ready_recv.recv_timeout(Duration::from_secs(5)).unwrap();
        {
            let _second = second;
            let mut world = session.lock_world().unwrap();
            assert_eq!(world.active_layer(), "l1");
            world.place("stone", [1, 2, 3]).unwrap();
            world.mark_changed();
        }
        done_send.send(()).unwrap();
        worker.join().unwrap();
        assert_eq!(session.revision().unwrap(), 2);
        assert_eq!(other.lock_world().unwrap().composite_at([1, 2, 3]), None);
        {
            let mut world = session.lock_world().unwrap();
            world.undo().unwrap();
            assert_eq!(world.composite_at([1, 2, 3]), None);
            world.mark_changed();
        }
        assert_eq!(session.revision().unwrap(), 3);
    }
}
