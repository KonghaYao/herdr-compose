use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, ChildStderr, ChildStdout};
use tokio::sync::{oneshot, watch, Mutex};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{sleep, timeout};

use crate::types::{Forward, PublishForwards};

const SUPERVISOR_FILE: &str = "supervisor.json";
const FORWARDS_FILE: &str = "forwards.json";
const SUPERVISOR_LOG: &str = "supervisor.log";
const COMPOSE_LOCK: &str = "compose.lock";
const REQUEST_LIMIT: usize = 1 << 20;
const CLIENT_TIMEOUT: Duration = Duration::from_secs(60);
const SPAWN_TIMEOUT: Duration = Duration::from_secs(8);
const START_TIMEOUT: Duration = Duration::from_secs(15);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);

/// Resolves the machine-local Compose state directory.
pub fn state_dir() -> Result<PathBuf> {
    state_dir_with(
        env::var_os("HERDR_COMPOSE_STATE_DIR"),
        env::var_os("XDG_STATE_HOME"),
        env::var_os("HOME"),
    )
}

pub(crate) fn state_dir_with(
    override_dir: Option<std::ffi::OsString>,
    xdg_state_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Result<PathBuf> {
    let dir = match override_dir.filter(|value| !value.is_empty()) {
        Some(value) => PathBuf::from(value),
        None => {
            let base = match xdg_state_home.filter(|value| !value.is_empty()) {
                Some(value) => PathBuf::from(value),
                None => {
                    let home = home
                        .filter(|value| !value.is_empty())
                        .context("HOME is not set")?;
                    PathBuf::from(home).join(".local").join("state")
                }
            };
            base.join("herdr-compose")
        }
    };
    ensure_state_dir(&dir)?;
    Ok(dir)
}

fn ensure_state_dir(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("create state directory {}", dir.display()))?;
    let metadata = fs::symlink_metadata(dir)
        .with_context(|| format!("inspect state directory {}", dir.display()))?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        bail!("Compose state path is not a directory: {}", dir.display());
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("chmod state directory {}", dir.display()))?;
    Ok(())
}

pub(crate) fn look_path_in(path_var: Option<&OsStr>, name: &str) -> Option<PathBuf> {
    let name_path = Path::new(name);
    if name_path.components().count() > 1 {
        return is_executable_file(name_path).then(|| name_path.to_path_buf());
    }
    let path_var = path_var?;
    if path_var.is_empty() {
        return None;
    }
    for directory in env::split_paths(path_var) {
        if directory.as_os_str().is_empty() {
            continue;
        }
        let candidate = directory.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

pub(crate) fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut temp = NamedTempFile::new_in(parent)
        .with_context(|| format!("create temporary file in {}", parent.display()))?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    temp.write_all(data)?;
    temp.flush()?;
    let _ = temp
        .persist(path)
        .map_err(|error| anyhow!("write {}: {}", path.display(), error.error))?;
    Ok(())
}

fn resolve_ssh(ssh: Option<&Path>) -> Result<PathBuf> {
    if let Some(ssh) = ssh {
        return Ok(ssh.to_path_buf());
    }
    let path_var = env::var_os("PATH");
    look_path_in(path_var.as_deref(), "ssh")
        .ok_or_else(|| anyhow!("exec: \"ssh\": executable file not found in $PATH"))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct SupervisorInfo {
    #[allow(dead_code)]
    pid: i32,
    address: String,
    token: String,
}

async fn dial_supervisor(dir: &Path) -> Result<(TcpStream, String)> {
    let data = fs::read(dir.join(SUPERVISOR_FILE))?;
    let info: SupervisorInfo = serde_json::from_slice(&data)?;
    let address: SocketAddr = info
        .address
        .parse()
        .map_err(|_| anyhow!("invalid Compose supervisor state"))?;
    if address.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) || info.token.len() != 64 {
        bail!("invalid Compose supervisor state");
    }
    let stream = timeout(Duration::from_secs(1), TcpStream::connect(address))
        .await
        .map_err(|_| anyhow!("connect Compose supervisor: timed out"))?
        .context("connect Compose supervisor")?;
    Ok((stream, info.token))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ForwardRequest {
    #[serde(rename = "Project", default)]
    project: String,
    #[serde(rename = "Desired", default)]
    desired: Vec<Forward>,
    #[serde(rename = "Token", default)]
    token: String,
    #[serde(rename = "Ping", default)]
    ping: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ForwardResponse {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    error: String,
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right) {
        difference |= a ^ b;
    }
    difference == 0
}

pub fn validate_forwards(project: &str, desired: &[Forward]) -> Result<()> {
    if project.trim().is_empty() {
        bail!("forward project must not be empty");
    }
    let mut seen = BTreeMap::new();
    for forward in desired {
        if forward.local < 1
            || forward.local > 65535
            || forward.remote < 1
            || forward.remote > 65535
        {
            bail!(
                "node {}: forwarding ports must be between 1 and 65535",
                forward.node
            );
        }
        if forward.host.is_empty()
            || forward.host.starts_with('-')
            || forward.host.contains(['\0', '\r', '\n'])
        {
            bail!("node {}: invalid SSH forwarding destination", forward.node);
        }
        if seen.insert(forward.local, true).is_some() {
            bail!(
                "project {project} requests local port {} more than once",
                forward.local
            );
        }
    }
    Ok(())
}

pub async fn reconcile_forwards(project: &str, desired: &[Forward]) -> Result<()> {
    validate_forwards(project, desired)?;
    let dir = state_dir()?;
    request_supervisor_in(&dir, project, desired, false).await
}

pub async fn ensure_supervisor() -> Result<()> {
    let dir = state_dir()?;
    request_supervisor_in(&dir, "", &[], true).await
}

async fn request_supervisor_in(
    dir: &Path,
    project: &str,
    desired: &[Forward],
    ping: bool,
) -> Result<()> {
    let mut connection = dial_supervisor(dir).await.ok();
    if connection.is_none() {
        if desired.is_empty() && !ping {
            let recovered = load_forward_owner(dir, None)?;
            if !recovered.project_has_forwards(project).await {
                return Ok(());
            }
        }
        spawn_supervisor(dir)?;
        let deadline = Instant::now() + SPAWN_TIMEOUT;
        loop {
            if let Ok((stream, token)) = dial_supervisor(dir).await {
                stream.set_nodelay(true).ok();
                connection = Some((stream, token));
                break;
            }
            if Instant::now() >= deadline {
                bail!(
                    "Compose supervisor did not become ready; see {}",
                    dir.join(SUPERVISOR_LOG).display()
                );
            }
            sleep(Duration::from_millis(40)).await;
        }
    }
    let (stream, token) = connection.expect("supervisor connection");
    let request = ForwardRequest {
        project: project.to_string(),
        desired: desired.to_vec(),
        token,
        ping,
    };
    let exchange = async {
        let (read_half, mut write_half) = stream.into_split();
        let mut payload = serde_json::to_vec(&request)?;
        payload.push(b'\n');
        write_half.write_all(&payload).await?;
        write_half.flush().await?;
        let mut reader = BufReader::new(read_half);
        let mut response = Vec::new();
        if reader.read_until(b'\n', &mut response).await? == 0 {
            bail!("Compose supervisor closed without a response");
        }
        let response: ForwardResponse = serde_json::from_slice(&response)?;
        if !response.error.is_empty() {
            bail!("{}", response.error);
        }
        Ok(())
    };
    match timeout(CLIENT_TIMEOUT, exchange).await {
        Ok(result) => result,
        Err(_) => bail!("Compose supervisor request timed out"),
    }
}

fn spawn_supervisor(dir: &Path) -> Result<()> {
    let executable = env::current_exe()?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(dir.join(SUPERVISOR_LOG))
        .with_context(|| format!("open {}", dir.join(SUPERVISOR_LOG).display()))?;
    let mut command = std::process::Command::new(executable);
    command
        .arg("_serve")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = command
        .spawn()
        .map_err(|error| anyhow!("start Compose supervisor: {error}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[async_trait]
pub trait SupervisorTick: Send + Sync {
    async fn tick(&self, dir: &Path);
}

pub async fn run_supervisor() -> Result<()> {
    let dir = state_dir()?;
    let tick: Arc<dyn SupervisorTick> = Arc::new(crate::desktop::TitleTick);
    run_supervisor_in(&dir, Some(tick)).await
}

pub async fn run_supervisor_in(dir: &Path, tick: Option<Arc<dyn SupervisorTick>>) -> Result<()> {
    run_supervisor_with(dir, tick, None).await
}

async fn run_supervisor_with(
    dir: &Path,
    tick: Option<Arc<dyn SupervisorTick>>,
    shutdown: Option<oneshot::Receiver<()>>,
) -> Result<()> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(dir.join(COMPOSE_LOCK))
        .with_context(|| format!("open {}", dir.join(COMPOSE_LOCK).display()))?;
    let locked = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if locked != 0 {
        bail!(
            "Compose supervisor is already running: {}",
            io::Error::last_os_error()
        );
    }

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .context("listen for Compose supervisor clients")?;
    let address = listener.local_addr()?;

    let mut secret = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut secret);
    let token = hex::encode(secret);
    let info = SupervisorInfo {
        pid: std::process::id() as i32,
        address: address.to_string(),
        token: token.clone(),
    };
    let state_path = dir.join(SUPERVISOR_FILE);
    write_atomic(&state_path, &serde_json::to_vec(&info)?)?;
    let state_guard = RemoveFile(state_path);

    let owner = Arc::new(load_forward_owner(dir, None)?);
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let tick_task = tick.map(|tick| {
        let dir = dir.to_path_buf();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(2),
                Duration::from_secs(2),
            );
            loop {
                interval.tick().await;
                tick.tick(&dir).await;
            }
        })
    });

    let mut shutdown = shutdown;
    let mut clients = JoinSet::new();
    let mut outcome = Ok(());
    loop {
        tokio::select! {
            _ = interrupt.recv() => break,
            _ = terminate.recv() => break,
            _ = wait_shutdown(&mut shutdown) => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let owner = Arc::clone(&owner);
                        let token = Arc::new(token.clone());
                        clients.spawn(async move {
                            handle_client(stream, token, owner).await;
                        });
                    }
                    Err(error) => {
                        outcome = Err(anyhow!("accept Compose supervisor connection: {error}"));
                        break;
                    }
                }
            }
        }
    }

    if let Some(task) = tick_task {
        task.abort();
        let _ = task.await;
    }
    while clients.join_next().await.is_some() {}
    owner.close().await;
    drop(state_guard);
    outcome
}

async fn wait_shutdown(shutdown: &mut Option<oneshot::Receiver<()>>) {
    match shutdown {
        Some(receiver) => {
            let _ = receiver.await;
        }
        None => std::future::pending::<()>().await,
    }
}

struct RemoveFile(PathBuf);

impl Drop for RemoveFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

async fn handle_client(mut stream: TcpStream, token: Arc<String>, owner: Arc<ForwardOwner>) {
    let result = async {
        let request = timeout(CLIENT_TIMEOUT, read_request(&mut stream))
            .await
            .map_err(|_| anyhow!("Compose supervisor request timed out"))??;
        if !constant_time_eq(request.token.as_bytes(), token.as_bytes()) {
            bail!("Compose supervisor authentication failed");
        }
        if !request.ping {
            owner.reconcile(&request.project, &request.desired).await?;
        }
        Ok(())
    }
    .await;
    let response = ForwardResponse {
        error: result
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default(),
    };
    if let Ok(payload) = serde_json::to_vec(&response) {
        let _ = timeout(CLIENT_TIMEOUT, async {
            stream.write_all(&payload).await?;
            stream.write_all(b"\n").await?;
            stream.flush().await
        })
        .await;
    }
}

async fn read_request(stream: &mut TcpStream) -> Result<ForwardRequest> {
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        if data.len() + read > REQUEST_LIMIT {
            bail!("Compose supervisor request exceeds 1 MiB");
        }
        data.extend_from_slice(&chunk[..read]);
        match serde_json::from_slice::<ForwardRequest>(&data) {
            Ok(request) => return Ok(request),
            Err(error) if error.is_eof() => {}
            Err(error) => return Err(error.into()),
        }
    }
    if data.is_empty() {
        bail!("Compose supervisor request is empty");
    }
    Ok(serde_json::from_slice(&data)?)
}

struct Inner {
    projects: BTreeMap<String, BTreeMap<i32, ForwardProcess>>,
}

pub struct ForwardOwner {
    dir: PathBuf,
    ssh: Option<PathBuf>,
    start_timeout: Duration,
    cleanup_timeout: Duration,
    inner: Mutex<Inner>,
}

struct ForwardProcess {
    spec: Forward,
    child: Option<Child>,
    control: PathBuf,
    started: bool,
}

impl ForwardProcess {
    fn dead(spec: Forward, control: PathBuf) -> Self {
        Self {
            spec,
            child: None,
            control,
            started: false,
        }
    }

    fn alive(&mut self) -> bool {
        let Some(child) = self.child.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => true,
            _ => {
                self.child = None;
                false
            }
        }
    }

    async fn stop(&mut self, ssh: Option<&Path>, cleanup_timeout: Duration) -> Result<()> {
        if self.started {
            if let Some(mut child) = self.child.take() {
                if child.try_wait().ok().flatten().is_none() {
                    let _ = child.kill().await;
                }
                let _ = child.wait().await;
            }
        } else if fs::symlink_metadata(&self.control).is_ok() {
            let ssh = resolve_ssh(ssh)?;
            let result = timeout(
                cleanup_timeout,
                tokio::process::Command::new(ssh)
                    .arg("-S")
                    .arg(&self.control)
                    .arg("-O")
                    .arg("exit")
                    .arg(&self.spec.host)
                    .kill_on_drop(true)
                    .output(),
            )
            .await;
            match result {
                Ok(Ok(output)) if output.status.success() => {}
                Ok(Ok(output)) => bail!(
                    "clean owned SSH forwarding for {}: {}",
                    self.spec.node,
                    output.status
                ),
                Ok(Err(error)) => {
                    bail!("clean owned SSH forwarding for {}: {error}", self.spec.node)
                }
                Err(_) => bail!(
                    "clean owned SSH forwarding for {}: timed out",
                    self.spec.node
                ),
            }
        }
        let _ = fs::remove_file(&self.control);
        Ok(())
    }
}

impl ForwardOwner {
    pub fn load(dir: &Path, ssh: Option<PathBuf>) -> Result<Self> {
        let mut projects = BTreeMap::new();
        match fs::read(dir.join(FORWARDS_FILE)) {
            Ok(data) => {
                let registry: BTreeMap<String, Vec<Forward>> =
                    serde_json::from_slice::<Option<BTreeMap<String, Vec<Forward>>>>(&data)
                        .map_err(|error| anyhow!("read owned forward registry: {error}"))?
                        .unwrap_or_default();
                for (project, forwards) in registry {
                    validate_forwards(&project, &forwards)?;
                    let mut ports = BTreeMap::new();
                    for forward in forwards {
                        let control = forward_control_path(dir, &project, &forward);
                        ports.insert(forward.local, ForwardProcess::dead(forward, control));
                    }
                    projects.insert(project, ports);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            ssh,
            start_timeout: START_TIMEOUT,
            cleanup_timeout: CLEANUP_TIMEOUT,
            inner: Mutex::new(Inner { projects }),
        })
    }

    async fn project_has_forwards(&self, project: &str) -> bool {
        self.inner
            .lock()
            .await
            .projects
            .get(project)
            .is_some_and(|ports| !ports.is_empty())
    }

    pub async fn reconcile(&self, project: &str, desired: &[Forward]) -> Result<()> {
        validate_forwards(project, desired)?;
        let mut inner = self.inner.lock().await;
        for forward in desired {
            for (name, ports) in &inner.projects {
                if name != project && ports.contains_key(&forward.local) {
                    let _ = self.persist_locked(&inner).await;
                    bail!("local port {} is owned by project {name}", forward.local);
                }
            }
        }
        let mut current = inner.projects.remove(project).unwrap_or_default();
        let result = self.reconcile_project(project, &mut current, desired).await;
        if current.is_empty() {
            inner.projects.remove(project);
        } else {
            inner.projects.insert(project.to_string(), current);
        }
        let persist = self.persist_locked(&inner).await;
        if result.is_ok() {
            persist?;
        }
        result
    }

    async fn reconcile_project(
        &self,
        project: &str,
        current: &mut BTreeMap<i32, ForwardProcess>,
        desired: &[Forward],
    ) -> Result<()> {
        let wanted: BTreeMap<i32, Forward> = desired
            .iter()
            .map(|forward| (forward.local, forward.clone()))
            .collect();
        let ports: Vec<i32> = current.keys().copied().collect();
        for port in ports {
            let should_stop = {
                let process = current.get_mut(&port).expect("collected port");
                match wanted.get(&port) {
                    Some(forward) => *forward != process.spec || !process.alive(),
                    None => true,
                }
            };
            if should_stop {
                let mut process = current.remove(&port).expect("collected port");
                if let Err(error) = process
                    .stop(self.ssh.as_deref(), self.cleanup_timeout)
                    .await
                {
                    current.insert(port, process);
                    return Err(error);
                }
            }
        }
        for forward in desired {
            if current.contains_key(&forward.local) {
                continue;
            }
            let process = self.start(project, forward).await?;
            current.insert(forward.local, process);
        }
        Ok(())
    }

    async fn persist_locked(&self, inner: &Inner) -> Result<()> {
        let mut registry: BTreeMap<String, Vec<Forward>> = BTreeMap::new();
        for (project, ports) in &inner.projects {
            if ports.is_empty() {
                continue;
            }
            registry.insert(
                project.clone(),
                ports.values().map(|process| process.spec.clone()).collect(),
            );
        }
        let data = serde_json::to_vec(&registry)?;
        write_atomic(&self.dir.join(FORWARDS_FILE), &data)
    }

    pub async fn close(&self) {
        let mut inner = self.inner.lock().await;
        let projects = std::mem::take(&mut inner.projects);
        for (_, mut ports) in projects {
            for (_, mut process) in std::mem::take(&mut ports) {
                let _ = process
                    .stop(self.ssh.as_deref(), self.cleanup_timeout)
                    .await;
            }
        }
    }

    async fn start(&self, project: &str, forward: &Forward) -> Result<ForwardProcess> {
        let ssh = resolve_ssh(self.ssh.as_deref())
            .map_err(|error| anyhow!("OpenSSH is required to publish ports: {error}"))?;
        let control = forward_control_path(&self.dir, project, forward);
        let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, forward.local as u16))
            .await
            .map_err(|error| {
                anyhow!(
                    "node {}: local port {} is unavailable: {error}",
                    forward.node,
                    forward.local
                )
            })?;
        drop(probe);

        let mut nonce_bytes = [0u8; 24];
        rand::thread_rng().fill_bytes(&mut nonce_bytes);
        let nonce = format!("herdr-compose-ready-{}", hex::encode(nonce_bytes));

        let mut command = tokio::process::Command::new(ssh);
        command
            .args([
                "-n",
                "-o",
                "ForkAfterAuthentication=no",
                "-o",
                "PermitLocalCommand=yes",
                "-o",
            ])
            .arg(format!("LocalCommand=printf {nonce}"))
            .args(["-v", "-N", "-M", "-S"])
            .arg(&control)
            .args([
                "-o",
                "ControlPersist=no",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "-L",
            ])
            .arg(format!(
                "127.0.0.1:{}:127.0.0.1:{}",
                forward.local, forward.remote
            ))
            .arg(&forward.host)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let output = Arc::new(StdMutex::new(String::new()));
        let (forward_tx, mut forward_rx) = watch::channel(false);
        let (setup_tx, mut setup_rx) = watch::channel(false);
        let stdout_task = tokio::spawn(read_setup_stdout(stdout, nonce, setup_tx));
        let stderr_task = tokio::spawn(read_forward_stderr(
            stderr,
            forward.local,
            Arc::clone(&output),
            forward_tx,
        ));

        let deadline = Instant::now() + self.start_timeout;
        match wait_for_flag(deadline, &mut forward_rx, &mut child).await {
            WaitOutcome::Ready => {}
            WaitOutcome::Timeout => {
                let text =
                    collect_start_failure(child, &control, stdout_task, stderr_task, &output).await;
                bail!(
                    "node {}: SSH forwarding readiness timed out: {text}",
                    forward.node
                );
            }
            WaitOutcome::Exited => {
                let text =
                    collect_start_failure(child, &control, stdout_task, stderr_task, &output).await;
                bail!("node {}: SSH forwarding exited: {text}", forward.node);
            }
        }
        match wait_for_flag(deadline, &mut setup_rx, &mut child).await {
            WaitOutcome::Ready => {}
            WaitOutcome::Timeout => {
                let text =
                    collect_start_failure(child, &control, stdout_task, stderr_task, &output).await;
                bail!(
                    "node {}: SSH authentication/setup readiness timed out: {text}",
                    forward.node
                );
            }
            WaitOutcome::Exited => {
                let text =
                    collect_start_failure(child, &control, stdout_task, stderr_task, &output).await;
                bail!(
                    "node {}: SSH forwarding exited before setup confirmation: {text}",
                    forward.node
                );
            }
        }
        if child.try_wait().ok().flatten().is_some() {
            let text =
                collect_start_failure(child, &control, stdout_task, stderr_task, &output).await;
            bail!("node {}: SSH forwarding exited: {text}", forward.node);
        }
        Ok(ForwardProcess {
            spec: forward.clone(),
            child: Some(child),
            control,
            started: true,
        })
    }
}

enum WaitOutcome {
    Ready,
    Timeout,
    Exited,
}

async fn wait_for_flag(
    deadline: Instant,
    ready: &mut watch::Receiver<bool>,
    child: &mut Child,
) -> WaitOutcome {
    loop {
        if *ready.borrow() {
            return WaitOutcome::Ready;
        }
        match child.try_wait() {
            Ok(Some(_)) => return WaitOutcome::Exited,
            Ok(None) => {}
            Err(_) => return WaitOutcome::Exited,
        }
        let now = Instant::now();
        if now >= deadline {
            return WaitOutcome::Timeout;
        }
        let remaining = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(20));
        let _ = timeout(remaining, ready.changed()).await;
    }
}

async fn read_setup_stdout(mut stdout: ChildStdout, nonce: String, ready: watch::Sender<bool>) {
    let mut exact = vec![0u8; nonce.len()];
    if stdout.read_exact(&mut exact).await.is_ok() && exact == nonce.as_bytes() {
        let _ = ready.send(true);
    }
    let mut sink = [0u8; 4096];
    while matches!(stdout.read(&mut sink).await, Ok(read) if read > 0) {}
}

async fn read_forward_stderr(
    stderr: ChildStderr,
    local: i32,
    output: Arc<StdMutex<String>>,
    ready: watch::Sender<bool>,
) {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end_matches(['\n', '\r']);
        if let Ok(mut output) = output.lock() {
            if output.len() < 16 * 1024 {
                append_limited(&mut output, text, 16 * 1024);
                if output.len() < 16 * 1024 {
                    output.push('\n');
                }
            }
        }
        if text.contains(&format!(
            "Local forwarding listening on 127.0.0.1 port {local}."
        )) {
            let _ = ready.send(true);
        }
    }
}

fn append_limited(output: &mut String, text: &str, limit: usize) {
    for character in text.chars() {
        let length = character.len_utf8();
        if output.len() + length > limit {
            break;
        }
        output.push(character);
    }
}

async fn collect_start_failure(
    mut child: Child,
    control: &Path,
    stdout_task: JoinHandle<()>,
    stderr_task: JoinHandle<()>,
    output: &Arc<StdMutex<String>>,
) -> String {
    let _ = child.kill().await;
    let _ = child.wait().await;
    let _ = timeout(Duration::from_secs(1), stdout_task).await;
    let _ = timeout(Duration::from_secs(1), stderr_task).await;
    let _ = fs::remove_file(control);
    output.lock().map(|text| text.clone()).unwrap_or_default()
}

fn forward_control_path(dir: &Path, project: &str, forward: &Forward) -> PathBuf {
    let seed = format!(
        "{}:{}:{}:{}:{}",
        project, forward.node, forward.host, forward.local, forward.remote
    );
    let hash = Sha256::digest(seed.as_bytes());
    dir.join(format!("ssh-{}", hex::encode(&hash[..8])))
}

pub fn load_forward_owner(dir: &Path, ssh: Option<PathBuf>) -> Result<ForwardOwner> {
    ForwardOwner::load(dir, ssh)
}

pub struct ForwardPublisher;

#[async_trait]
impl PublishForwards for ForwardPublisher {
    async fn publish(&self, project: &str, desired: &[Forward]) -> Result<()> {
        reconcile_forwards(project, desired).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    static PORT_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    const FAKE_SSH: &str = r#"#!/bin/sh
case "$*" in *"-O exit"*) exit 0;; esac
while [ "$#" -gt 0 ]; do
  if [ "$1" = "-L" ]; then shift; port=$(printf '%s' "$1" | cut -d: -f2); fi
  case "$1" in LocalCommand=*) localcmd=${1#LocalCommand=};; esac
  shift
done
echo "debug1: Local forwarding listening on 127.0.0.1 port $port." >&2
eval "$localcmd"
exec sleep 60
"#;

    fn write_script(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn mock_owner(dir: &Path) -> ForwardOwner {
        let ssh = dir.join("ssh");
        write_script(&ssh, FAKE_SSH);
        let mut owner = ForwardOwner::load(dir, Some(ssh)).unwrap();
        owner.start_timeout = Duration::from_secs(10);
        owner
    }

    fn free_port() -> i32 {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.local_addr().unwrap().port() as i32
    }

    async fn process_pid(owner: &ForwardOwner, project: &str, local: i32) -> Option<u32> {
        let mut inner = owner.inner.lock().await;
        inner
            .projects
            .get_mut(project)
            .and_then(|ports| ports.get_mut(&local))
            .and_then(|process| process.child.as_ref())
            .and_then(Child::id)
    }

    async fn process_alive(owner: &ForwardOwner, project: &str, local: i32) -> bool {
        let mut inner = owner.inner.lock().await;
        inner
            .projects
            .get_mut(project)
            .and_then(|ports| ports.get_mut(&local))
            .is_some_and(ForwardProcess::alive)
    }

    async fn kill_process(owner: &ForwardOwner, project: &str, local: i32) {
        let mut inner = owner.inner.lock().await;
        if let Some(child) = inner
            .projects
            .get_mut(project)
            .and_then(|ports| ports.get_mut(&local))
            .and_then(|process| process.child.as_mut())
        {
            let _ = child.start_kill();
        }
    }

    async fn wait_dead(owner: &ForwardOwner, project: &str, local: i32) {
        for _ in 0..200 {
            if !process_alive(owner, project, local).await {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
        panic!("forward process did not exit");
    }

    #[tokio::test]
    async fn forward_ownership_and_reattach() {
        let _guard = PORT_TEST_LOCK.lock().await;
        let dir = TempDir::new().unwrap();
        let owner = mock_owner(dir.path());
        let forward = loop {
            let forward = Forward {
                node: "a".to_string(),
                host: "box-a".to_string(),
                local: free_port(),
                remote: 8081,
            };
            match owner
                .reconcile("first", std::slice::from_ref(&forward))
                .await
            {
                Ok(()) => break forward,
                Err(error) if error.to_string().contains("unavailable") => continue,
                Err(error) => panic!("{error}"),
            }
        };
        let original = process_pid(&owner, "first", forward.local).await;
        assert!(original.is_some());

        owner
            .reconcile("first", std::slice::from_ref(&forward))
            .await
            .unwrap();
        assert_eq!(
            original,
            process_pid(&owner, "first", forward.local).await,
            "unchanged forwarding restarted"
        );

        let error = owner
            .reconcile("second", std::slice::from_ref(&forward))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("first"));
        assert!(process_alive(&owner, "first", forward.local).await);

        owner.reconcile("second", &[]).await.unwrap();
        assert!(process_alive(&owner, "first", forward.local).await);

        kill_process(&owner, "first", forward.local).await;
        wait_dead(&owner, "first", forward.local).await;
        owner
            .reconcile("first", std::slice::from_ref(&forward))
            .await
            .unwrap();
        assert_ne!(
            original,
            process_pid(&owner, "first", forward.local).await,
            "dead SSH was not recreated"
        );

        owner.reconcile("first", &[]).await.unwrap();
        assert!(owner.inner.lock().await.projects.is_empty());
        owner.close().await;
    }

    #[tokio::test]
    async fn forward_port_conflict() {
        let _guard = PORT_TEST_LOCK.lock().await;
        let dir = TempDir::new().unwrap();
        let owner = mock_owner(dir.path());
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let forward = Forward {
            node: "a".to_string(),
            host: "box-a".to_string(),
            local: listener.local_addr().unwrap().port() as i32,
            remote: 8081,
        };
        let error = owner
            .reconcile("p", std::slice::from_ref(&forward))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("unavailable"), "{error}");
        owner.close().await;
    }

    #[test]
    fn forward_validation() {
        let forward = Forward {
            node: String::new(),
            host: "box-a".to_string(),
            local: 10001,
            remote: 8081,
        };
        assert!(validate_forwards("", &[]).is_err());
        assert!(validate_forwards("p", &[forward.clone(), forward.clone()]).is_err());
        assert!(validate_forwards(
            "p",
            &[Forward {
                host: "-oops".to_string(),
                ..forward.clone()
            }]
        )
        .is_err());
        assert!(validate_forwards(
            "p",
            &[Forward {
                local: 0,
                ..forward
            }]
        )
        .is_err());
    }

    #[tokio::test]
    async fn forward_rejects_listening_without_setup_nonce() {
        let _guard = PORT_TEST_LOCK.lock().await;
        let dir = TempDir::new().unwrap();
        let mut owner = mock_owner(dir.path());
        owner.start_timeout = Duration::from_secs(5);
        let ssh = dir.path().join("ssh");
        write_script(
            &ssh,
            r#"#!/bin/sh
while [ "$#" -gt 0 ]; do
  if [ "$1" = "-L" ]; then shift; port=$(printf '%s' "$1" | cut -d: -f2); fi
  shift
done
echo "debug1: Local forwarding listening on 127.0.0.1 port $port." >&2
exec sleep 60
"#,
        );
        let error = loop {
            let forward = Forward {
                node: "a".to_string(),
                host: "box-a".to_string(),
                local: free_port(),
                remote: 8081,
            };
            match owner
                .reconcile("project", std::slice::from_ref(&forward))
                .await
            {
                Ok(()) => panic!("listener log without setup nonce accepted"),
                Err(error) if error.to_string().contains("unavailable") => continue,
                Err(error) => break error,
            }
        };
        assert!(
            error
                .to_string()
                .contains("authentication/setup readiness timed out"),
            "{error}"
        );
        owner.close().await;
    }

    #[tokio::test]
    async fn persisted_owner_protects_and_cleans_only_its_flow() {
        let dir = TempDir::new().unwrap();
        let forward = Forward {
            node: "old".to_string(),
            host: "original-host".to_string(),
            local: free_port(),
            remote: 8081,
        };
        let registry = BTreeMap::from([("first".to_string(), vec![forward.clone()])]);
        fs::write(
            dir.path().join(FORWARDS_FILE),
            serde_json::to_vec(&registry).unwrap(),
        )
        .unwrap();
        let control = forward_control_path(dir.path(), "first", &forward);
        fs::write(&control, []).unwrap();
        let log = dir.path().join("cleanup.log");
        let ssh = dir.path().join("ssh");
        write_script(
            &ssh,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
                log.display()
            ),
        );
        let mut owner = ForwardOwner::load(dir.path(), Some(ssh.clone())).unwrap();
        owner.cleanup_timeout = Duration::from_secs(10);

        let mut changed = forward.clone();
        changed.host = "unrelated-host".to_string();
        let error = owner
            .reconcile("second", std::slice::from_ref(&changed))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("first"));
        assert!(!log.exists(), "collision invoked SSH cleanup");

        owner.reconcile("first", &[]).await.unwrap();
        let cleanup = fs::read_to_string(&log).unwrap();
        assert!(cleanup.contains("original-host"));
        assert!(!cleanup.contains("unrelated-host"));
        assert!(!control.exists());

        let recovered = ForwardOwner::load(dir.path(), Some(ssh)).unwrap();
        assert!(recovered.inner.lock().await.projects.is_empty());
    }

    #[tokio::test]
    async fn supervisor_transport_and_singleton() {
        let dir = TempDir::new().unwrap();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let supervisor_dir = dir.path().to_path_buf();
        let supervisor = tokio::spawn(async move {
            run_supervisor_with(&supervisor_dir, None, Some(shutdown_rx)).await
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if dial_supervisor(dir.path()).await.is_ok() {
                break;
            }
            assert!(Instant::now() < deadline, "supervisor did not become ready");
            sleep(Duration::from_millis(10)).await;
        }
        let info: SupervisorInfo =
            serde_json::from_slice(&fs::read(dir.path().join(SUPERVISOR_FILE)).unwrap()).unwrap();
        assert_eq!(info.token.len(), 64);
        assert!(info.address.starts_with("127.0.0.1:"));

        request_supervisor_in(dir.path(), "empty", &[], false)
            .await
            .unwrap();
        let error = run_supervisor_in(dir.path(), None).await.unwrap_err();
        assert!(error.to_string().contains("already running"));

        let _ = shutdown_tx.send(());
        let result = timeout(Duration::from_secs(3), supervisor)
            .await
            .unwrap()
            .unwrap();
        result.unwrap();
        assert!(!dir.path().join(SUPERVISOR_FILE).exists());
    }

    #[test]
    fn supervisor_request_field_names() {
        let request = ForwardRequest {
            project: "p".to_string(),
            desired: vec![Forward {
                node: "a".to_string(),
                host: "h".to_string(),
                local: 1,
                remote: 2,
            }],
            token: "t".to_string(),
            ping: false,
        };
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            serde_json::json!({
                "Project": "p",
                "Desired": [{"node": "a", "host": "h", "local": 1, "remote": 2}],
                "Token": "t",
                "Ping": false,
            })
        );
        assert_eq!(
            serde_json::to_string(&ForwardResponse::default()).unwrap(),
            "{}"
        );
    }

    #[test]
    fn state_dir_resolution_and_symlink_rejection() {
        let dir = TempDir::new().unwrap();
        let explicit = dir.path().join("explicit");
        let created = state_dir_with(Some(explicit.clone().into_os_string()), None, None).unwrap();
        assert_eq!(created, explicit);
        let mode = fs::metadata(&created).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        let xdg = dir.path().join("xdg");
        let created = state_dir_with(
            None,
            Some(xdg.clone().into_os_string()),
            Some(dir.path().join("home").into_os_string()),
        )
        .unwrap();
        assert_eq!(created, xdg.join("herdr-compose"));

        let home = dir.path().join("home2");
        let created = state_dir_with(None, None, Some(home.clone().into_os_string())).unwrap();
        assert_eq!(created, home.join(".local/state/herdr-compose"));

        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let error = state_dir_with(Some(link.into_os_string()), None, None).unwrap_err();
        assert!(error.to_string().contains("not a directory"));
    }

    #[test]
    fn constant_time_comparison() {
        assert!(constant_time_eq(b"token", b"token"));
        assert!(!constant_time_eq(b"token", b"tokem"));
        assert!(!constant_time_eq(b"token", b"tokens"));
    }

    #[test]
    fn control_path_is_stable() {
        let forward = Forward {
            node: "a".to_string(),
            host: "box-a".to_string(),
            local: 10001,
            remote: 8081,
        };
        let left = forward_control_path(Path::new("/tmp"), "project", &forward);
        let right = forward_control_path(Path::new("/tmp"), "project", &forward);
        assert_eq!(left, right);
        assert!(left
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("ssh-"));
    }
}
