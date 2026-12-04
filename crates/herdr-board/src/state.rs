use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::board::Secret;
use crate::config::Scope;

pub const SCHEMA_VERSION: u32 = 1;
pub const AUDIT_LIMIT: usize = 2000;

#[derive(Clone, Serialize, Deserialize)]
pub struct State {
    pub schema_version: u32,
    pub team: String,
    pub team_epoch: String,
    pub scope: Scope,
    pub agent: String,
    pub profile: String,
    pub principal: String,
    pub actor: String,
    pub progress: Option<Progress>,
    pub watermarks: BTreeMap<String, u64>,
    pub last_seq: u64,
    pub messages: BTreeMap<String, MessageRecord>,
    pub items: BTreeMap<String, ItemRecord>,
    pub acks: BTreeMap<String, AckRecord>,
    pub tasks: BTreeMap<String, TaskRecord>,
    pub pending: BTreeMap<String, PendingRecord>,
    pub attempts: BTreeMap<String, AttemptRecord>,
    pub handoffs: BTreeMap<String, HandoffRecord>,
    pub waits: BTreeMap<String, WaitRecord>,
    pub acceptances: BTreeMap<String, AcceptanceRecord>,
    pub managed_terminals: BTreeMap<String, ManagedTerminal>,
    pub stopped_epoch: Option<String>,
    pub audit: Vec<AuditRecord>,
    #[serde(default)]
    pub gaps: Vec<String>,
    #[serde(default)]
    pub local_generation: u64,
    #[serde(default)]
    pub authorizations: BTreeMap<String, String>,
    #[serde(default)]
    pub operations: BTreeMap<String, serde_json::Value>,
}
impl State {
    pub fn new(scope: Scope, actor: String) -> Result<Self> {
        Ok(Self {
            schema_version: SCHEMA_VERSION,
            team: scope.team.clone(),
            team_epoch: scope.team_epoch()?,
            agent: scope.agent.clone(),
            profile: scope.profile.clone(),
            principal: scope.principal.clone(),
            actor,
            scope,
            progress: None,
            watermarks: BTreeMap::new(),
            last_seq: 0,
            messages: BTreeMap::new(),
            items: BTreeMap::new(),
            acks: BTreeMap::new(),
            tasks: BTreeMap::new(),
            pending: BTreeMap::new(),
            attempts: BTreeMap::new(),
            handoffs: BTreeMap::new(),
            waits: BTreeMap::new(),
            acceptances: BTreeMap::new(),
            managed_terminals: BTreeMap::new(),
            stopped_epoch: None,
            audit: Vec::new(),
            gaps: Vec::new(),
            local_generation: 0,
            authorizations: BTreeMap::new(),
            operations: BTreeMap::new(),
        })
    }
    pub fn check_scope(&self, scope: &Scope, actor: &str) -> Result<()> {
        if self.schema_version != SCHEMA_VERSION {
            bail!("schema_changed: unsupported state schema; migrate or remove the state file before continuing");
        }
        if self.scope.signature()? != scope.signature()?
            || self.team_epoch != scope.team_epoch()?
            || self.team != scope.team
            || self.agent != scope.agent
            || self.profile != scope.profile
            || self.principal != scope.principal
            || self.actor != actor
        {
            bail!("scope_changed: Board, team, permissions or identity changed; verify identity and pending attempts/acks, then remove the state file; next --reset only resets progress within the same scope; cursors were not reused");
        }
        Ok(())
    }
    pub fn append_audit(&mut self, mut record: AuditRecord) {
        for field in [
            &mut record.command,
            &mut record.target,
            &mut record.thread,
            &mut record.task,
            &mut record.attempt,
            &mut record.op,
            &mut record.evidence,
            &mut record.outcome,
            &mut record.at,
        ] {
            for attempt in self.attempts.values() {
                *field = field.replace(attempt.token.expose(), "[redacted]");
            }
            truncate(field, 512);
        }
        self.audit.push(record);
        if self.audit.len() > AUDIT_LIMIT {
            self.audit.drain(..self.audit.len() - AUDIT_LIMIT);
        }
    }
}
fn truncate(value: &mut String, limit: usize) {
    let mut end = value.len().min(limit);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Progress {
    pub cursor: Option<String>,
    pub baseline: Option<Baseline>,
    pub task_scan: TaskScan,
    pub initialised: bool,
    pub last_observed_at: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Baseline {
    pub message_after: Option<String>,
    pub tasks_after: Option<String>,
    pub complete: bool,
    pub started_at: String,
    pub counts: BTreeMap<String, u64>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TaskScan {
    pub first_cursor: Option<String>,
    pub next_after: Option<String>,
    pub completed_pass: bool,
    pub checked_ids: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MessageRecord {
    pub id: String,
    pub root_id: String,
    pub channel: String,
    pub text: String,
    pub by_actor: String,
    pub by_principal: String,
    pub profile: Option<String>,
    pub author_handle: Option<String>,
    pub revision: i64,
    pub version: i64,
    pub created_at: String,
    pub edited_at: Option<String>,
    pub deleted: bool,
    pub labels: BTreeMap<String, String>,
    pub re: Option<String>,
    pub reply_to: Option<String>,
    pub visible: bool,
    pub route_reason: String,
    pub first_seq: u64,
    pub last_seq: u64,
    pub routed_to_us: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Message,
    Task,
    TaskLost,
    Pending,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ItemRecord {
    pub id: String,
    pub seq: u64,
    pub kind: ItemKind,
    pub target: String,
    pub revision: Option<i64>,
    pub summary: String,
    pub observed_at: String,
    pub returned_at: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AckRecord {
    pub revision: i64,
    pub at: String,
    pub by: String,
    pub receipt: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Adoption {
    pub plan: String,
    pub digest: String,
    pub manifest: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: String,
    pub channel: String,
    pub state: String,
    pub owner: String,
    pub by_actor: String,
    pub for_actor: Option<String>,
    pub epoch: u64,
    pub needs: Vec<String>,
    pub result: Option<String>,
    pub reason: Option<String>,
    pub updated_at: String,
    pub last_seq: u64,
    pub eligible: bool,
    pub eligibility_reason: String,
    pub adopted: Option<Adoption>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingRecord {
    pub id: String,
    pub root_id: Option<String>,
    pub revision: Option<i64>,
    pub version: Option<i64>,
    pub reason: String,
    pub observed_at: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptStatus {
    Active,
    Frozen,
    Released,
    Completed,
    Failed,
    Unknown,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct AttemptRecord {
    pub attempt: String,
    pub task: String,
    pub channel: String,
    pub board_epoch: u64,
    #[serde(serialize_with = "store_secret", deserialize_with = "load_secret")]
    pub token: Secret,
    pub actor: String,
    pub principal: String,
    pub created_at: String,
    pub lease_until: String,
    pub progress_deadline: String,
    pub hard_deadline: String,
    pub status: AttemptStatus,
    pub frozen_reason: Option<String>,
    pub last_progress_at: Option<String>,
    pub result_digest: Option<String>,
    pub manifest_id: Option<String>,
}
fn store_secret<S: Serializer>(token: &Secret, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(token.expose())
}
fn load_secret<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Secret, D::Error> {
    Secret::new(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitStatus {
    Active,
    Canceled,
    Expired,
    Done,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WaitRecord {
    pub wait_id: String,
    pub pid: u32,
    pub actor: String,
    pub thread: Option<String>,
    pub since: Option<String>,
    pub started_at: String,
    pub deadline: String,
    pub status: WaitStatus,
    pub last_seen_seq: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HandoffRecord {
    pub op: String,
    pub parent: String,
    pub parent_epoch: u64,
    pub plan_digest: String,
    pub chunk_ids: Vec<String>,
    pub entries: BTreeMap<String, String>,
    pub status: String,
    pub created_at: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcceptanceRecord {
    pub task: String,
    pub manifest_id: String,
    pub manifest_revision: i64,
    pub digest: String,
    pub branches: Vec<String>,
    pub verdict: String,
    pub created_at: String,
    pub stale: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManagedTerminal {
    pub agent: String,
    pub machine: String,
    pub instance: String,
    pub address: String,
    pub name: String,
    pub started_at: String,
    pub team_epoch: String,
    pub status: String,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AuditRecord {
    pub command: String,
    pub target: String,
    pub thread: String,
    pub task: String,
    pub attempt: String,
    pub op: String,
    pub evidence: String,
    pub outcome: String,
    pub at: String,
}

pub struct StateStore {
    path: PathBuf,
    deadline: std::cell::Cell<Option<std::time::Instant>>,
}
struct Lock(File);
impl Drop for Lock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}
impl StateStore {
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        if path.file_name().is_none() {
            bail!("state path must name a file");
        }
        Ok(Self {
            path,
            deadline: std::cell::Cell::new(None),
        })
    }
    pub fn set_deadline(&self, deadline: Option<std::time::Instant>) {
        self.deadline.set(deadline);
    }
    pub fn reset_scope(&self, scope: &Scope, actor: &str) -> Result<()> {
        let _lock = self.lock()?;
        let previous = self.load_local()?;
        let mut state = State::new(scope.clone(), actor.into())?;
        if let Some(old) = previous {
            if old.actor == actor
                && old.scope.board_url == scope.board_url
                && old.scope.channel == scope.channel
            {
                state.acks = old.acks;
                state.messages = old.messages;
                state.tasks = old.tasks;
                state.attempts = old.attempts;
                state.waits = old.waits;
                state.handoffs = old.handoffs;
                state.acceptances = old.acceptances;
                state.managed_terminals = old.managed_terminals;
                state.operations = old.operations;
                state.authorizations = old.authorizations;
                state.stopped_epoch = old.stopped_epoch;
                state.last_seq = old.last_seq;
                state.audit = old.audit;
            }
        }
        state.gaps.push(format!(
            "{} explicit reset: historical coverage gap",
            crate::poll::now()
        ));
        self.commit(&state)
    }

    pub fn load_local(&self) -> Result<Option<State>> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => bail!("cannot read local state"),
        };
        if bytes.len() > 64 * 1024 * 1024 {
            bail!("local state exceeds size limit");
        }
        let state: State = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow!("corrupt state JSON; restore or migrate state"))?;
        state.check_scope(&state.scope, &state.actor)?;
        Ok(Some(state))
    }

    pub fn load(&self, scope: &Scope, actor: &str) -> Result<Option<State>> {
        let file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => bail!("cannot read state file; check permissions"),
        };
        let mut bytes = Vec::new();
        file.take(64 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| anyhow!("cannot read state file"))?;
        if bytes.len() > 64 * 1024 * 1024 {
            bail!("state file exceeds the 64 MiB limit");
        }
        let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| {
            anyhow!("corrupt state JSON; restore a backup or remove the state file")
        })?;
        if value.get("schema_version").and_then(|v| v.as_u64()) != Some(u64::from(SCHEMA_VERSION)) {
            bail!("schema_changed: migrate or remove the state file before continuing");
        }
        let state: State = serde_json::from_value(value)
            .map_err(|_| anyhow!("invalid state records; migrate or restore the state file"))?;
        state.check_scope(scope, actor)?;
        Ok(Some(state))
    }
    fn lock(&self) -> Result<Lock> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| anyhow!("state file needs a parent directory"))?;
        create_private_dirs(parent)?;
        let lock_path = self.path.with_extension("lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(lock_path)
            .map_err(|_| anyhow!("cannot open state lock"))?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        loop {
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if result == 0 {
                return Ok(Lock(file));
            }
            let error = std::io::Error::last_os_error();
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
            ) {
                if self
                    .deadline
                    .get()
                    .is_some_and(|deadline| std::time::Instant::now() >= deadline)
                {
                    bail!("unavailable: foreground deadline reached while waiting for state lock");
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            } else {
                bail!("cannot acquire state lock");
            }
        }
    }
    pub fn with_lock<T>(
        &self,
        scope: &Scope,
        actor: &str,
        apply: impl FnOnce(&mut State) -> Result<(T, bool)>,
    ) -> Result<T> {
        let _lock = self.lock()?;
        let mut state = match self.load(scope, actor)? {
            Some(state) => state,
            None => State::new(scope.clone(), actor.to_owned())?,
        };
        let (result, dirty) = apply(&mut state)?;
        if dirty {
            state.check_scope(scope, actor)?;
            state.local_generation = state
                .local_generation
                .checked_add(1)
                .ok_or_else(|| anyhow!("state generation exhausted"))?;
            self.commit(&state)?;
        }
        Ok(result)
    }
    fn commit(&self, state: &State) -> Result<()> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| anyhow!("state file needs a parent directory"))?;
        let temp = parent.join(format!(
            ".state-{}-{:016x}.tmp",
            std::process::id(),
            rand::random::<u64>()
        ));
        let result = (|| -> Result<()> {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&temp)
                .map_err(|_| anyhow!("cannot create private state temporary file"))?;
            serde_json::to_writer(&mut file, state).map_err(|_| anyhow!("cannot encode state"))?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            fs::rename(&temp, &self.path)?;
            File::open(parent)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result.map_err(|_| {
            anyhow!("cannot atomically commit state; check directory permissions and disk space")
        })
    }
    pub fn compare_and_swap_cursor<T>(
        &self,
        scope: &Scope,
        actor: &str,
        expected: Option<&str>,
        expected_team_epoch: &str,
        apply: impl FnOnce(&mut State) -> Result<T>,
    ) -> Result<T> {
        self.with_lock(scope, actor, |state| {
            let cursor = state.progress.as_ref().and_then(|p| p.cursor.as_deref());
            if state.team_epoch != expected_team_epoch || cursor != expected {
                bail!("stale_cursor: state changed; discard the response and fetch again");
            }
            apply(state).map(|value| (value, true))
        })
    }
}
fn create_private_dirs(path: &Path) -> Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_private_dirs(parent)?;
    }
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        Err(_) => bail!("cannot create private state directory"),
    }
}

pub fn probe_writable(state_path: &Path) -> Result<()> {
    let parent = state_path
        .parent()
        .ok_or_else(|| anyhow!("state path needs a parent directory"))?;
    create_private_dirs(parent)?;
    let suffix = format!("{:016x}", rand::random::<u64>());
    let probe = parent.join(format!(".doctor-probe-{suffix}.tmp"));
    let lock_path = parent.join(format!(".doctor-lock-{suffix}.lock"));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&probe)
            .map_err(|_| anyhow!("cannot create a 0600 probe file"))?;
        file.write_all(b"herdr-board doctor probe")?;
        file.sync_all()?;
        drop(file);
        let lock = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&lock_path)
            .map_err(|_| anyhow!("cannot create a 0600 probe lock"))?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            bail!("cannot acquire the probe lock");
        }
        Ok(())
    })();
    let _ = fs::remove_file(&probe);
    let _ = fs::remove_file(&lock_path);
    result.map_err(|_| {
        anyhow!(
            "state directory or lock probe failed; check permissions, lock support and free space"
        )
    })
}
