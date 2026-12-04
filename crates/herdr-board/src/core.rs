use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::AgentConfig;
use crate::poll::{now, Poller};
use crate::state::ManagedTerminal;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Terminal {
    pub address: String,
    pub created_ms: u64,
    pub name: Option<String>,
    pub argv: Vec<String>,
    pub parent: Option<String>,
    pub notify: bool,
    pub template: Option<String>,
    pub die_with_parent: bool,
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
}
impl Terminal {
    pub fn instance(&self) -> String {
        format!("{}:{}", self.address, self.created_ms)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Machine {
    pub id: String,
    pub name: String,
}
pub struct Core {
    pub path: PathBuf,
    pub version: String,
}
impl Core {
    pub fn discover() -> Result<Self> {
        let path = if let Some(path) = std::env::var_os("HERDR_BOARD_HC") {
            PathBuf::from(path)
        } else {
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|dir| dir.join("hc"))
                .find(|path| path.is_file())
                .ok_or_else(|| {
                    anyhow!("hc unavailable; set HERDR_BOARD_HC to an absolute executable")
                })?
        };
        if !path.is_absolute() {
            bail!("hc path must be absolute");
        }
        Self::at(path)
    }
    pub fn at(path: PathBuf) -> Result<Self> {
        if !path.is_absolute() {
            bail!("hc path must be absolute");
        }
        let version_text = output(&path, &["--version".into()])?;
        let version = version_text
            .split_whitespace()
            .find(|v| v.bytes().next().is_some_and(|c| c.is_ascii_digit()))
            .ok_or_else(|| anyhow!("cannot determine hc version"))?
            .to_owned();
        let parts: Vec<u32> = version
            .split('.')
            .map(|v| v.parse::<u32>().unwrap_or(0))
            .collect();
        if parts.as_slice() < [0, 1, 23].as_slice() {
            bail!("hc >= 0.1.23 is required");
        }
        let help = output(&path, &["run".into(), "--help".into()])?;
        if [
            "--no-parent",
            "--no-notify",
            "--cwd",
            "--on",
            "--name",
            "--label",
        ]
        .iter()
        .any(|flag| !help.contains(flag))
        {
            bail!("hc lacks required independent-start capability flags");
        }
        Ok(Self { path, version })
    }
    fn json<T: serde::de::DeserializeOwned>(&self, args: &[String]) -> Result<T> {
        serde_json::from_str(&output(&self.path, args)?)
            .map_err(|_| anyhow!("hc returned invalid metadata JSON"))
    }
    pub fn machines(&self) -> Result<Vec<Machine>> {
        #[derive(Deserialize)]
        struct Machines {
            machines: Vec<Machine>,
        }
        let response: Machines = self.json(&["machine".into(), "ls".into(), "--json".into()])?;
        Ok(response.machines)
    }
    pub fn get(&self, address: &str) -> Result<Terminal> {
        self.json(&["get".into(), "--json".into(), address.into()])
    }
    pub fn kill_owned(
        &self,
        terminal: &ManagedTerminal,
        labels: &BTreeMap<String, String>,
    ) -> Result<()> {
        let current = self.get(&terminal.address)?;
        if current.state != "live" {
            bail!(
                "not_live: terminal is {:?}; nothing was killed",
                current.state
            );
        }
        self.kill_after_ownership(terminal, labels, &current)
    }
    fn kill_after_ownership(
        &self,
        terminal: &ManagedTerminal,
        labels: &BTreeMap<String, String>,
        current: &Terminal,
    ) -> Result<()> {
        if current.instance() != terminal.instance
            || !labels.iter().all(|(k, v)| current.labels.get(k) == Some(v))
        {
            bail!(
                "ownership_mismatch: refusing to kill terminal with different labels or instance"
            );
        }
        let _: Value = self.json(&["kill".into(), "--json".into(), terminal.address.clone()])?;
        Ok(())
    }
    pub fn start(
        &self,
        config: &AgentConfig,
        machine: Option<&str>,
        name: &str,
        labels: &BTreeMap<String, String>,
    ) -> Result<Terminal> {
        if name.is_empty()
            || name.len() > 32
            || !name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_'))
        {
            bail!("invalid managed terminal name; use 1..=32 lowercase safe characters");
        }
        let argv = config
            .command
            .as_ref()
            .filter(|args| args.len() == 1 && Path::new(&args[0]).is_absolute())
            .ok_or_else(|| anyhow!("managed start requires one absolute executable path"))?;
        let mut args = vec![
            "run".into(),
            "--json".into(),
            "--bg".into(),
            "--no-parent".into(),
            "--no-notify".into(),
        ];
        if let Some(machine) = machine {
            args.extend(["--on".into(), machine.into()]);
        }
        if let Some(cwd) = &config.cwd {
            args.extend(["--cwd".into(), cwd.to_string_lossy().into_owned()]);
        }
        args.extend(["--name".into(), name.into()]);
        for (key, value) in labels {
            args.extend(["--label".into(), format!("{key}={value}")]);
        }
        args.extend(["--".into(), argv[0].clone()]);
        #[derive(Deserialize)]
        struct Started {
            address: String,
        }
        let started: Started = self.json(&args).map_err(|_| anyhow!("start_unknown: hc start response unavailable; persisted intent prevents duplicate starts; inspect immutable instance metadata before retrying"))?;
        let inspected = self.get(&started.address)?;
        if inspected.state != "live" {
            let owned = ManagedTerminal {
                agent: String::new(),
                machine: String::new(),
                instance: inspected.instance(),
                address: started.address.clone(),
                name: name.into(),
                started_at: now(),
                team_epoch: String::new(),
                status: "failed".into(),
            };
            let _ = self.kill_after_ownership(&owned, labels, &inspected);
            let exit = inspected
                .exit_code
                .map(|code| format!(", exit_code {code}"))
                .unwrap_or_default();
            bail!("unsafe_terminal: managed terminal is not live (state {:?}{exit}); not recorded as running", inspected.state);
        }
        if inspected.argv != *argv
            || inspected.parent.is_some()
            || inspected.notify
            || inspected.template.is_some()
            || inspected.die_with_parent
            || !labels
                .iter()
                .all(|(k, v)| inspected.labels.get(k) == Some(v))
        {
            let owned = ManagedTerminal {
                agent: String::new(),
                machine: String::new(),
                instance: inspected.instance(),
                address: started.address,
                name: name.into(),
                started_at: now(),
                team_epoch: String::new(),
                status: "invalid".into(),
            };
            let _ = self.kill_owned(&owned, labels);
            bail!("unsafe_terminal: startup metadata failed isolation checks; owned terminal cleanup attempted");
        }
        Ok(inspected)
    }
}
fn output(path: &Path, args: &[String]) -> Result<String> {
    // Output goes to a private temporary file, not an unread pipe that can deadlock a child.
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;
    let temp = std::env::temp_dir().join(format!("herdr-board-hc-{:016x}", rand::random::<u64>()));
    let file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&temp)?;
    let mut child = Command::new(path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| anyhow!("cannot execute hc"))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let result = loop {
        match child.try_wait()? {
            Some(status) => {
                break if status.success() {
                    std::fs::read(&temp).map_err(|_| anyhow!("cannot read hc metadata"))
                } else {
                    Err(anyhow!("hc operation failed; metadata unavailable"))
                }
            }
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(anyhow!("hc operation timed out; outcome unknown"));
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    let _ = std::fs::remove_file(temp);
    let bytes = result?;
    if bytes.len() > 2 * 1024 * 1024 {
        bail!("hc metadata exceeds limit");
    }
    String::from_utf8(bytes).map_err(|_| anyhow!("hc returned invalid UTF-8"))
}
fn labels(poller: &Poller<'_>, agent: &str, instance: &str) -> Result<BTreeMap<String, String>> {
    Ok(BTreeMap::from([
        ("herdr.module".into(), "board".into()),
        ("herdr.team".into(), poller.identity.scope.team.clone()),
        ("herdr.epoch".into(), poller.identity.scope.team_epoch()?),
        ("herdr.agent".into(), agent.into()),
        ("herdr.instance".into(), instance.into()),
    ]))
}
fn stored_labels_in(
    state: &crate::state::State,
    terminal: &ManagedTerminal,
) -> Result<BTreeMap<String, String>> {
    state
        .operations
        .get(&format!("terminal-labels/{}", terminal.instance))
        .cloned()
        .map(serde_json::from_value)
        .transpose()?
        .ok_or_else(|| anyhow!("ownership_mismatch: immutable terminal label receipt is missing"))
}
fn stored_labels(
    poller: &Poller<'_>,
    terminal: &ManagedTerminal,
) -> Result<BTreeMap<String, String>> {
    stored_labels_in(&poller.snapshot()?, terminal)
}

pub fn down_cached(
    store: &crate::state::StateStore,
    scope: &crate::config::Scope,
    actor: &str,
) -> Result<Value> {
    let snapshot = store
        .load(scope, actor)?
        .ok_or_else(|| anyhow!("no cached state; run ps while Board is reachable"))?;
    store.with_lock(scope, actor, |state| {
        state.stopped_epoch = Some(state.team_epoch.clone());
        for wait in state.waits.values_mut() {
            wait.status = crate::state::WaitStatus::Canceled;
        }
        for attempt in state.attempts.values_mut() {
            if matches!(
                attempt.status,
                crate::state::AttemptStatus::Active | crate::state::AttemptStatus::Frozen
            ) {
                attempt.status = crate::state::AttemptStatus::Unknown;
                attempt.frozen_reason =
                    Some("release pending: Board unavailable during down".into());
            }
        }
        crate::tasks::audit(state, "down", "", "", "cached stop; Board unreachable");
        Ok(((), true))
    })?;
    let core = Core::discover().ok();
    let mut terminals = Vec::new();
    let mut pending = Vec::new();
    for terminal in snapshot.managed_terminals.values() {
        let Some(core) = core.as_ref() else {
            pending.push(json!({"agent":terminal.agent,"status":"unknown; hc unavailable"}));
            continue;
        };
        let expected = match stored_labels_in(&snapshot, terminal) {
            Ok(labels) => labels,
            Err(_) => {
                pending.push(
                    json!({"agent":terminal.agent,"status":"unknown; ownership receipt missing"}),
                );
                continue;
            }
        };
        match core.get(&terminal.address) {
            Ok(current) if current.state != "live" => {
                store.with_lock(scope, actor, |state| {
                    state.managed_terminals.remove(&terminal.agent);
                    Ok(((), true))
                })?;
                terminals.push(json!({"agent":terminal.agent,"status":current.state,"exit_code":current.exit_code}));
            }
            Ok(_) => match core.kill_owned(terminal, &expected) {
                Ok(()) => {
                    store.with_lock(scope, actor, |state| {
                        state.managed_terminals.remove(&terminal.agent);
                        Ok(((), true))
                    })?;
                    terminals.push(json!({"agent":terminal.agent,"status":"stopped"}));
                }
                Err(_) => pending.push(json!({"agent":terminal.agent,"status":"unknown; ownership or machine unavailable"})),
            },
            Err(_) => pending.push(json!({"agent":terminal.agent,"status":"unknown; machine unreachable or metadata unavailable"})),
        }
    }
    Ok(json!({
        "ok":true,
        "source":"cache",
        "board":"unreachable",
        "stopped_epoch":snapshot.team_epoch,
        "terminals":terminals,
        "pending":pending,
        "board_service":"unchanged",
        "external_sessions":"unchanged"
    }))
}

pub fn up(poller: &Poller<'_>, dry_run: bool) -> Result<Value> {
    up_with_core(poller, dry_run, None)
}
pub fn up_with_core(poller: &Poller<'_>, dry_run: bool, provided: Option<Core>) -> Result<Value> {
    poller.identity.require_write(&[])?;
    let managed = poller
        .identity
        .manifest
        .agents
        .values()
        .any(|agent| agent.command.is_some());
    let core = if managed && !dry_run {
        Some(match provided {
            Some(core) => core,
            None => Core::discover()?,
        })
    } else {
        None
    };
    let machines = core
        .as_ref()
        .map(Core::machines)
        .transpose()?
        .unwrap_or_default();
    let mut actions = Vec::new();
    for (agent, config) in &poller.identity.manifest.agents {
        let scope = crate::config::Scope {
            agent: agent.clone(),
            profile: config.profile.clone(),
            accepts: config.accepts.clone(),
            ..poller.identity.scope.clone()
        };
        let descriptor_path = poller
            .identity
            .state_path
            .parent()
            .ok_or_else(|| anyhow!("invalid state descriptor directory"))?
            .join("agents")
            .join(agent)
            .join("runtime.json");
        let descriptor = json!({"version":1,"team":scope.team,"team_epoch":scope.team_epoch()?,"board_url":scope.board_url,"channel":scope.channel,"allowed_owners":scope.allowed_owners,"acceptors":scope.acceptors,"agent":agent,"profile":config.profile,"expected_actor":format!("{}+{}",poller.identity.me.principal,config.profile),"machine":config.machine,"cwd":config.cwd,"state":poller.identity.state_path.with_file_name(format!("{agent}.json")),"connection":poller.identity.manifest.board.connection,"command":config.command,"created_at":now()});
        if dry_run {
            actions.push(json!({"agent":agent,"descriptor":descriptor_path,"action":if config.command.is_some() {"would_start"} else {"external"}}));
            continue;
        }
        write_descriptor(&descriptor_path, &descriptor)?;
        if config.command.is_none() {
            actions.push(json!({"agent":agent,"descriptor":descriptor_path,"status":"external session; no terminal managed"}));
            continue;
        }
        let core = core.as_ref().ok_or_else(|| anyhow!("hc unavailable"))?;
        let machine = config
            .machine
            .as_ref()
            .map(|name| {
                machines
                    .iter()
                    .find(|m| &m.id == name || &m.name == name)
                    .map(|m| m.name.clone())
                    .ok_or_else(|| anyhow!("configured machine is not registered"))
            })
            .transpose()?;
        if let Some(existing) = poller.snapshot()?.managed_terminals.get(agent).cloned() {
            let inspected = core.get(&existing.address)?;
            if inspected.state != "live" {
                poller.update(|state| {
                    state.managed_terminals.remove(agent);
                    crate::tasks::audit(
                        state,
                        "up",
                        &existing.name,
                        "",
                        &format!(
                            "removed stale terminal {} in state {}",
                            existing.instance, inspected.state
                        ),
                    );
                    Ok(())
                })?;
                actions.push(json!({"agent":agent,"status":"replaced_stale","previous_instance":existing.instance,"previous_state":inspected.state}));
            } else {
                let expected = stored_labels(poller, &existing)?;
                if inspected.instance() != existing.instance
                    || !expected
                        .iter()
                        .all(|(k, v)| inspected.labels.get(k) == Some(v))
                {
                    bail!("ownership_mismatch: managed terminal changed; refusing duplicate start");
                }
                actions.push(
                    json!({"agent":agent,"status":"reattached","instance":existing.instance}),
                );
                continue;
            }
        }
        let key = format!("terminal-start/{agent}");
        if poller.snapshot()?.operations.contains_key(&key) {
            bail!("start_unknown: previous start intent unresolved; inspect hc metadata before retrying; no duplicate was started");
        }
        let instance = format!("{:016x}", rand::random::<u64>());
        let short = |value: &str, limit: usize| {
            value
                .chars()
                .map(|c| {
                    if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' {
                        c
                    } else {
                        '-'
                    }
                })
                .take(limit)
                .collect::<String>()
        };
        let name = format!(
            "hb-{}-{}-{}",
            short(&poller.identity.scope.team, 6),
            short(agent, 8),
            &instance[..6]
        );
        let labels = labels(poller, agent, &instance)?;
        poller.update(|state| {
            state.operations.insert(
                key.clone(),
                json!({"name":name,"labels":labels,"machine":machine,"status":"starting"}),
            );
            Ok(())
        })?;
        let terminal = match core.start(config, machine.as_deref(), &name, &labels) {
            Ok(terminal) => terminal,
            Err(error) => {
                if error.to_string().starts_with("unsafe_terminal:") {
                    poller.update(|state| {
                        state.operations.remove(&key);
                        crate::tasks::audit(
                            state,
                            "up",
                            &name,
                            "",
                            "managed start was not live; intent cleared",
                        );
                        Ok(())
                    })?;
                }
                return Err(error);
            }
        };
        poller.update(|state| {
            state.managed_terminals.insert(
                agent.clone(),
                ManagedTerminal {
                    agent: agent.clone(),
                    machine: machine.clone().unwrap_or_else(|| "local".into()),
                    instance: terminal.instance(),
                    address: terminal.address.clone(),
                    name: name.clone(),
                    started_at: now(),
                    team_epoch: scope.team_epoch()?,
                    status: "running".into(),
                },
            );
            state.operations.insert(
                format!("terminal-labels/{}", terminal.instance()),
                serde_json::to_value(&labels)?,
            );
            state.operations.remove(&key);
            Ok(())
        })?;
        actions.push(json!({"agent":agent,"descriptor":descriptor_path,"status":"running","instance":terminal.instance()}));
    }
    if !dry_run {
        poller.update(|state| {
            state.stopped_epoch = None;
            Ok(())
        })?;
    }
    Ok(
        json!({"ok":true,"dry_run":dry_run,"actions":actions,"board_service":"user-managed; unchanged"}),
    )
}
fn write_descriptor(path: &Path, descriptor: &Value) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(
            path.parent()
                .ok_or_else(|| anyhow!("descriptor path missing parent"))?,
        )?;
    let temp = path.with_extension(format!("{:016x}.tmp", rand::random::<u64>()));
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temp)?;
    serde_json::to_writer(&mut file, descriptor)?;
    file.sync_all()?;
    std::fs::rename(temp, path)?;
    Ok(())
}
pub fn down(poller: &Poller<'_>) -> Result<Value> {
    down_with_core(poller, None)
}
pub fn down_with_core(poller: &Poller<'_>, provided: Option<Core>) -> Result<Value> {
    poller.update(|state| {
        state.stopped_epoch = Some(state.team_epoch.clone());
        for wait in state.waits.values_mut() {
            wait.status = crate::state::WaitStatus::Canceled;
        }
        Ok(())
    })?;
    let snapshot = poller.snapshot()?;
    let mut pending = Vec::new();
    for record in snapshot.attempts.values().filter(|a| {
        matches!(
            a.status,
            crate::state::AttemptStatus::Active | crate::state::AttemptStatus::Frozen
        )
    }) {
        if crate::tasks::settle(poller, &record.task, &record.attempt, "release", None).is_err() {
            pending.push(json!({"attempt":record.attempt,"status":"release pending"}));
        }
    }
    let core = if snapshot.managed_terminals.is_empty() {
        None
    } else {
        match provided {
            Some(core) => Some(core),
            None => Core::discover().ok(),
        }
    };
    let mut terminals = Vec::new();
    for terminal in snapshot.managed_terminals.values() {
        let Some(core) = core.as_ref() else {
            pending.push(json!({"agent":terminal.agent,"status":"unknown; hc unavailable or machine unreachable"}));
            continue;
        };
        match core.get(&terminal.address) {
            Ok(current) if current.state != "live" => {
                poller.update(|state| {
                    state.managed_terminals.remove(&terminal.agent);
                    crate::tasks::audit(state, "down", &terminal.name, "", &format!("terminal already {}; record removed without kill", current.state));
                    Ok(())
                })?;
                terminals.push(json!({"agent":terminal.agent,"status":current.state,"exit_code":current.exit_code}));
            }
            Ok(_) => {
                let expected = stored_labels(poller, terminal)?;
                match core.kill_owned(terminal, &expected) {
                    Ok(()) => {
                        poller.update(|state| {
                            state.managed_terminals.remove(&terminal.agent);
                            Ok(())
                        })?;
                        terminals.push(json!({"agent":terminal.agent,"status":"stopped"}));
                    }
                    Err(_) => pending.push(json!({"agent":terminal.agent,"status":"unknown; ownership or machine unavailable"})),
                }
            }
            Err(_) => pending.push(json!({"agent":terminal.agent,"status":"unknown; machine unreachable or metadata unavailable"})),
        }
    }
    Ok(
        json!({"ok":true,"stopped_epoch":snapshot.team_epoch,"terminals":terminals,"pending":pending,"board_service":"unchanged","external_sessions":"unchanged"}),
    )
}
