use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::time::{sleep, timeout};

use crate::core::is_missing_terminal;
use crate::ssh::ssh_target_equivalent;
use crate::types::{Config, Forward, Instance, Machine, Port, RunSpec, Terminal, View};

const OWNER: &str = "herdr-compose";
const LABEL_PREFIX: &str = "herdr-compose.";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Registry {
    pub version: i64,
    pub next_slot: i64,
    #[serde(deserialize_with = "deserialize_instances")]
    pub instances: BTreeMap<String, Record>,
}

fn deserialize_instances<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, Record>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<BTreeMap<String, Record>>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    pub project: String,
    pub node: String,
    pub slot: i64,
    pub machine: String,
    pub target: String,
    pub hash: String,
    pub service: String,
    pub viewer: String,
    pub ports: Option<Vec<Port>>,
}

impl Registry {
    fn normalize(mut self) -> Result<Self> {
        if self.version != 0 && self.version != 1 {
            bail!(
                "unsupported herdr-compose registry version {}",
                self.version
            );
        }
        self.version = 1;
        if self.next_slot < 1 {
            self.next_slot = 1;
        }
        for record in self.instances.values() {
            if record.slot >= self.next_slot {
                self.next_slot = record.slot + 1;
            }
        }
        Ok(self)
    }
}

async fn load(core: &dyn crate::types::Core) -> Result<(Registry, u64)> {
    let (version, value) = core.doc_get(OWNER).await?;
    let registry = match value {
        None | Some(Value::Null) => Registry::default(),
        Some(value) => serde_json::from_value(value)?,
    };
    Ok((registry.normalize()?, version))
}

async fn save(core: &dyn crate::types::Core, registry: &Registry, version: &mut u64) -> Result<()> {
    core.doc_set(OWNER, *version, serde_json::to_value(registry)?)
        .await?;
    *version += 1;
    Ok(())
}

fn key(project: &str, node: &str) -> String {
    format!("{project}\0{node}")
}

fn labels(record: &Record, role: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        (format!("{LABEL_PREFIX}owner"), OWNER.to_string()),
        (format!("{LABEL_PREFIX}project"), record.project.clone()),
        (format!("{LABEL_PREFIX}node"), record.node.clone()),
        (format!("{LABEL_PREFIX}slot"), record.slot.to_string()),
        (format!("{LABEL_PREFIX}role"), role.to_string()),
    ])
}

fn hash_string(value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(go_json_quote(value).as_bytes());
    hex::encode(hasher.finalize())
}

fn hash_desired(
    command: &[String],
    env: &Option<BTreeMap<String, String>>,
    machine: &str,
    package: &str,
) -> String {
    let mut payload = String::from("{\"Command\":[");
    for (index, argument) in command.iter().enumerate() {
        if index > 0 {
            payload.push(',');
        }
        payload.push_str(&go_json_quote(argument));
    }
    payload.push_str("],\"Env\":");
    match env {
        None => payload.push_str("null"),
        Some(env) => {
            payload.push('{');
            for (index, (name, value)) in env.iter().enumerate() {
                if index > 0 {
                    payload.push(',');
                }
                payload.push_str(&go_json_quote(name));
                payload.push(':');
                payload.push_str(&go_json_quote(value));
            }
            payload.push('}');
        }
    }
    payload.push_str(",\"Machine\":");
    payload.push_str(&go_json_quote(machine));
    payload.push_str(",\"Package\":");
    payload.push_str(&go_json_quote(package));
    payload.push('}');
    let mut hasher = Sha256::new();
    hasher.update(payload.as_bytes());
    hex::encode(hasher.finalize())
}

/// encoding/json's string escaping, including the HTML-safe escapes used by
/// hash inputs in the Go implementation.
fn go_json_quote(value: &str) -> String {
    let mut output = String::with_capacity(value.len() + 2);
    output.push('"');
    for character in value.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\u{08}' => output.push_str("\\b"),
            '\u{0c}' => output.push_str("\\f"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            '<' => output.push_str("\\u003c"),
            '>' => output.push_str("\\u003e"),
            '&' => output.push_str("\\u0026"),
            '\u{2028}' => output.push_str("\\u2028"),
            '\u{2029}' => output.push_str("\\u2029"),
            character if (character as u32) < 0x20 => {
                write!(output, "\\u{:04x}", character as u32).expect("write to string")
            }
            character => output.push(character),
        }
    }
    output.push('"');
    output
}

fn uuid(seed: &str) -> String {
    let hash = hash_string(seed);
    format!(
        "{}-{}-4{}-8{}-{}",
        &hash[0..8],
        &hash[8..12],
        &hash[13..16],
        &hash[17..20],
        &hash[20..32]
    )
}

fn layout(record: &Record) -> View {
    View {
        space_id: uuid(OWNER),
        tab_id: uuid(&key(&record.project, &record.node)),
        title: format!("{:02} {}", record.slot, record.node),
    }
}

fn live(terminal: &Terminal) -> bool {
    !terminal.address.is_empty()
        && matches!(
            terminal.state.as_str(),
            "live" | "running" | "busy" | "idle" | "active"
        )
}

fn matches(terminal: &Terminal, wanted: &BTreeMap<String, String>) -> bool {
    wanted
        .iter()
        .all(|(key, value)| terminal.labels.get(key) == Some(value))
}

impl crate::types::Runtime {
    async fn owned(&self, record: &Record, role: &str) -> Result<Vec<Terminal>> {
        let wanted = labels(record, role);
        let terminals = self.core.terminals(Some(&wanted)).await?;
        let expected = if role == "viewer" {
            &record.viewer
        } else {
            &record.service
        };
        let mut owned = Vec::new();
        let mut seen = false;
        for terminal in terminals {
            if terminal.address == *expected {
                seen = true;
            }
            if matches(&terminal, &wanted) {
                owned.push(terminal);
            }
        }
        if !expected.is_empty() && !seen {
            match self.core.get(expected).await {
                Ok(terminal) => {
                    if live(&terminal) && matches(&terminal, &wanted) {
                        owned.push(terminal);
                    }
                }
                Err(error) if is_missing_terminal(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(owned)
    }

    async fn stop(&self, record: &mut Record, role: &str) -> Result<()> {
        let terminals = self.owned(record, role).await?;
        for terminal in terminals {
            self.core.kill(&terminal.address).await?;
        }
        if role == "service" {
            record.service.clear();
            record.hash.clear();
        } else {
            record.viewer.clear();
        }
        Ok(())
    }

    async fn stop_in_registry(&self, registry: &mut Registry, key: &str, role: &str) -> Result<()> {
        let Some(mut record) = registry.instances.remove(key) else {
            return Ok(());
        };
        let result = self.stop(&mut record, role).await;
        registry.instances.insert(key.to_string(), record);
        result
    }

    pub async fn up(&self, cfg: &Config) -> Result<Vec<Instance>> {
        if cfg.name.is_empty() {
            for (name, node) in &cfg.nodes {
                if !node.command.is_empty()
                    || node.ports.as_ref().is_some_and(|ports| !ports.is_empty())
                {
                    bail!("node {name}: project name required for workloads");
                }
            }
        }
        let (mut registry, mut version) = load(self.core.as_ref()).await?;

        let mut machines = self.core.machines().await?;
        let mut names: Vec<String> = cfg.nodes.keys().cloned().collect();
        names.sort();

        // Validate all explicit collisions before onboarding or changing workloads.
        for name in &names {
            let node = &cfg.nodes[name];
            for machine in &machines {
                if machine.name == *name
                    && !node.ssh.is_empty()
                    && !machine.target.is_empty()
                    && !machine.via
                    && machine.target != node.ssh
                {
                    let same = ssh_target_equivalent(&node.ssh, &machine.target)
                        .await
                        .map_err(|error| anyhow!("node {name}: compare SSH targets: {error}"))?;
                    if !same {
                        bail!(
                            "node {name}: SSH target {:?} conflicts with registered {:?}",
                            node.ssh,
                            machine.target
                        );
                    }
                }
            }
        }

        let mut views = Vec::new();

        // Wait only for machines this reconciliation will operate on.
        let mut managed_indices = Vec::new();
        for (index, machine) in machines.iter().enumerate() {
            let mut managed = cfg
                .nodes
                .get(&machine.name)
                .is_some_and(|node| node.has_workload());
            if !managed {
                managed = registry.instances.values().any(|record| {
                    record.project == cfg.name
                        && record.machine == machine.id
                        && !record.service.is_empty()
                });
            }
            if managed {
                managed_indices.push(index);
            }
        }
        for index in managed_indices {
            let machine = machines[index].clone();
            machines[index] = self
                .wait_machine_ready(machine, Duration::from_secs(30), Duration::from_millis(100))
                .await?;
        }

        let cleanup_keys: Vec<String> = registry
            .instances
            .iter()
            .filter(|(_, record)| {
                record.project == cfg.name
                    && cfg
                        .nodes
                        .get(&record.node)
                        .is_none_or(|node| node.command.is_empty())
            })
            .map(|(key, _)| key.clone())
            .collect();
        for k in cleanup_keys {
            let Some(mut record) = registry.instances.remove(&k) else {
                continue;
            };
            if record.project != cfg.name
                || !cfg
                    .nodes
                    .get(&record.node)
                    .is_none_or(|node| node.command.is_empty())
            {
                registry.instances.insert(k, record);
                continue;
            }
            self.owned(&record, "service").await?;
            let mut view = layout(&record);
            view.title.clear();
            views.push(view);
            self.stop(&mut record, "viewer").await?;
            self.stop(&mut record, "service").await?;
            record.ports = None;
            registry.instances.insert(k, record);
            save(self.core.as_ref(), &registry, &mut version).await?;
        }

        let mut forwards = Vec::new();
        for name in &names {
            let node = &cfg.nodes[name];
            let mut machine = machines
                .iter()
                .find(|machine| machine.name == *name)
                .cloned()
                .unwrap_or_default();
            let mut target = if node.ssh.is_empty() {
                name.clone()
            } else {
                node.ssh.clone()
            };
            if machine.id.is_empty() {
                if let Some(prepare) = &self.prepare_ssh {
                    target = prepare
                        .prepare(name, &target)
                        .await
                        .map_err(|error| anyhow!("node {name}: {error}"))?;
                }
                machine = self.core.register(name, &target).await?;
                if machine.id.is_empty() || machine.name != *name {
                    bail!("node {name}: invalid registered machine identity");
                }
                machines.push(machine.clone());
                if node.has_workload()
                    && matches!(
                        machine.state.as_str(),
                        "offline"
                            | "disconnected"
                            | "unreachable"
                            | "connecting"
                            | "reconnecting"
                            | "needs_login"
                            | "auth_failed"
                            | "error"
                    )
                {
                    bail!("node {name}: machine is {}", machine.state);
                }
            } else if !machine.target.is_empty() && !machine.via {
                target = machine.target.clone();
            }

            let node_ports = node.ports.clone().unwrap_or_default();
            for port in &node_ports {
                if machine.via && node.ssh.is_empty() {
                    bail!("node {name}: explicit ssh required to forward a via machine");
                }
                forwards.push(Forward {
                    node: name.clone(),
                    host: target.clone(),
                    local: port.local,
                    remote: port.remote,
                });
            }

            if node.command.is_empty() {
                let k = key(&cfg.name, name);
                let mut touched = false;
                if !registry.instances.contains_key(&k) && !node_ports.is_empty() {
                    registry.instances.insert(
                        k.clone(),
                        Record {
                            project: cfg.name.clone(),
                            node: name.clone(),
                            ..Record::default()
                        },
                    );
                    touched = true;
                }
                if let Some(record) = registry.instances.get_mut(&k) {
                    record.ports = node.ports.clone();
                    record.target = target;
                    record.machine = machine.id;
                    touched = true;
                }
                if touched {
                    save(self.core.as_ref(), &registry, &mut version).await?;
                }
                continue;
            }

            let k = key(&cfg.name, name);
            if !registry.instances.contains_key(&k) {
                let slot = registry.next_slot;
                registry.next_slot += 1;
                registry.instances.insert(
                    k.clone(),
                    Record {
                        project: cfg.name.clone(),
                        node: name.clone(),
                        slot,
                        ..Record::default()
                    },
                );
                save(self.core.as_ref(), &registry, &mut version).await?;
            }
            if registry.instances[&k].slot == 0 {
                let slot = registry.next_slot;
                registry.next_slot += 1;
                registry.instances.get_mut(&k).expect("record").slot = slot;
                save(self.core.as_ref(), &registry, &mut version).await?;
            }

            let package_id = if !node.command[0].starts_with('/') {
                self.package_identity(cfg, &machine.name).await?
            } else {
                String::new()
            };
            let desired = hash_desired(&node.command, &node.env, &machine.id, &package_id);

            let record = registry.instances[&k].clone();
            let view = layout(&record);
            let services = self.owned(&record, "service").await?;
            let machine_prefix = format!("{}/", machine.name);
            let id_prefix = format!("{}/", machine.id);
            let mut service = services
                .iter()
                .find(|terminal| {
                    live(terminal)
                        && terminal.labels.get(&format!("{LABEL_PREFIX}hash")) == Some(&desired)
                        && terminal.labels.get("herdr.space") == Some(&view.space_id)
                        && terminal.labels.get("herdr.tab") == Some(&view.tab_id)
                        && (terminal.address.starts_with(&machine_prefix)
                            || terminal.address.starts_with(&id_prefix))
                })
                .cloned();
            let service_reused = service.is_some();
            if service.is_none() {
                let (argv, cwd) = match &self.stage {
                    Some(stage) => {
                        stage
                            .stage(self.core.as_ref(), cfg, node, &machine.name)
                            .await?
                    }
                    None => (node.command.clone(), String::new()),
                };
                self.stop_in_registry(&mut registry, &k, "service").await?;
                let record = registry.instances.get(&k).expect("record");
                let mut service_labels = labels(record, "service");
                service_labels.insert(format!("{LABEL_PREFIX}hash"), desired.clone());
                service_labels.insert("herdr.space".to_string(), view.space_id.clone());
                service_labels.insert("herdr.tab".to_string(), view.tab_id.clone());
                service = Some(
                    self.core
                        .run(RunSpec {
                            on: machine.name.clone(),
                            argv,
                            env: node.env.clone(),
                            labels: Some(service_labels),
                            cwd,
                            ..RunSpec::default()
                        })
                        .await?,
                );
            }
            let service = service.expect("service terminal");
            if service_reused {
                for extra in &services {
                    if extra.address != service.address {
                        self.core.kill(&extra.address).await?;
                    }
                }
            }
            {
                let record = registry.instances.get_mut(&k).expect("record");
                record.service = service.address.clone();
                record.hash = desired;
                record.machine = machine.id.clone();
                record.target = target.clone();
                record.ports = node.ports.clone();
                record.viewer.clear();
            }
            save(self.core.as_ref(), &registry, &mut version).await?;

            self.stop_in_registry(&mut registry, &k, "viewer").await?;
            views.push(view);
            save(self.core.as_ref(), &registry, &mut version).await?;
        }

        if let Some(publish) = &self.publish {
            if !cfg.name.is_empty() {
                publish.publish(&cfg.name, &forwards).await?;
            }
        }
        if let Some(titles) = &self.titles {
            if !cfg.name.is_empty() {
                titles.update(&views).await?;
            }
        }
        self.list(cfg).await
    }

    pub async fn down(&self, cfg: &Config) -> Result<()> {
        if cfg.name.is_empty() {
            return Ok(());
        }
        let (mut registry, version) = load(self.core.as_ref()).await?;
        let mut views = Vec::new();
        let keys: Vec<String> = registry
            .instances
            .iter()
            .filter(|(_, record)| record.project == cfg.name)
            .map(|(key, _)| key.clone())
            .collect();
        for k in keys {
            let Some(mut record) = registry.instances.remove(&k) else {
                continue;
            };
            if record.project != cfg.name {
                registry.instances.insert(k, record);
                continue;
            }
            self.owned(&record, "service").await?;
            let mut view = layout(&record);
            view.title.clear();
            views.push(view);
            self.stop(&mut record, "viewer").await?;
            self.stop(&mut record, "service").await?;
            record.ports = None;
            registry.instances.insert(k, record);
        }
        self.core
            .doc_set(OWNER, version, serde_json::to_value(&registry)?)
            .await?;
        if let Some(publish) = &self.publish {
            publish.publish(&cfg.name, &[]).await?;
        }
        if let Some(titles) = &self.titles {
            titles.update(&views).await?;
        }
        Ok(())
    }

    pub async fn list(&self, cfg: &Config) -> Result<Vec<Instance>> {
        if cfg.name.is_empty() {
            let machines = self.core.machines().await?;
            let mut out = Vec::new();
            for name in cfg.nodes.keys() {
                let mut state = "unregistered".to_string();
                for machine in &machines {
                    if machine.name == *name {
                        state = if machine.state.is_empty() {
                            "registered".to_string()
                        } else {
                            machine.state.clone()
                        };
                    }
                }
                out.push(Instance {
                    node: name.clone(),
                    state,
                    ..Instance::default()
                });
            }
            out.sort_by(|left, right| left.node.cmp(&right.node));
            return Ok(out);
        }

        let (registry, _) = load(self.core.as_ref()).await?;
        let mut out = Vec::new();
        let records: Vec<Record> = registry
            .instances
            .values()
            .filter(|record| record.project == cfg.name)
            .cloned()
            .collect();
        for record in records {
            let mut state = "stopped".to_string();
            if record.ports.as_ref().is_some_and(|ports| !ports.is_empty())
                && record.service.is_empty()
            {
                state = "external".to_string();
            }
            if !record.service.is_empty() {
                let terminals = self.owned(&record, "service").await?;
                for terminal in terminals {
                    if terminal.address == record.service {
                        state = terminal.state;
                    }
                }
            }
            out.push(Instance {
                slot: record.slot,
                node: record.node,
                terminal: record.service,
                state,
                ports: record.ports,
            });
        }
        out.sort_by(|left, right| {
            left.slot
                .cmp(&right.slot)
                .then_with(|| left.node.cmp(&right.node))
        });
        Ok(out)
    }

    /// Includes only the package selected for this machine. Local paths and
    /// unrelated platform packages cannot change the remote launch contract.
    async fn package_identity(&self, cfg: &Config, machine: &str) -> Result<String> {
        let output = self
            .core
            .exec(machine, &["uname".to_string(), "-sm".to_string()])
            .await?;
        let text = String::from_utf8_lossy(&output);
        let fields: Vec<&str> = text.split_whitespace().collect();
        if fields.len() != 2 {
            bail!("node {machine}: invalid platform");
        }
        let arch = match fields[1] {
            "x86_64" => "amd64",
            "aarch64" | "arm64" => "arm64",
            _ => "",
        };
        let platform = format!("{}-{arch}", fields[0].to_lowercase());
        let artifact = cfg
            .artifacts
            .get(&platform)
            .ok_or_else(|| anyhow!("node {machine}: artifact platform {platform} unavailable"))?;
        Ok(format!("{platform}:{}", artifact.sha256.to_lowercase()))
    }

    /// Distinguishes a recovering connection from a stopped service. It never
    /// adopts a replacement registration under the same name.
    async fn wait_machine_ready(
        &self,
        mut machine: Machine,
        limit: Duration,
        poll: Duration,
    ) -> Result<Machine> {
        let deadline = Instant::now() + limit;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!(
                    "wait for machine {}: context deadline exceeded",
                    machine.name
                );
            }
            match machine.state.as_str() {
                "connected" | "" => return Ok(machine),
                "connecting" | "reconnecting" => {}
                _ => bail!("node {}: machine is {}", machine.name, machine.state),
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!(
                    "wait for machine {}: context deadline exceeded",
                    machine.name
                );
            }
            sleep(poll.min(remaining)).await;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!(
                    "wait for machine {}: context deadline exceeded",
                    machine.name
                );
            }
            let machines = match timeout(remaining, self.core.machines()).await {
                Ok(machines) => machines?,
                Err(_) => bail!(
                    "wait for machine {}: context deadline exceeded",
                    machine.name
                ),
            };
            let mut found = false;
            for next in machines {
                if next.name == machine.name {
                    if next.id != machine.id {
                        bail!(
                            "node {}: machine registration changed while connecting",
                            machine.name
                        );
                    }
                    machine = next;
                    found = true;
                    break;
                }
            }
            if !found {
                bail!(
                    "node {}: machine registration disappeared while connecting",
                    machine.name
                );
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn registry_key(project: &str, node: &str) -> String {
    key(project, node)
}

#[cfg(test)]
pub(crate) fn registry_layout(record: &Record) -> View {
    layout(record)
}

#[cfg(test)]
pub(crate) fn launch_hash(
    command: &[String],
    env: &Option<BTreeMap<String, String>>,
    machine: &str,
    package: &str,
) -> String {
    hash_desired(command, env, machine, package)
}

#[cfg(test)]
pub(crate) fn stable_uuid(seed: &str) -> String {
    uuid(seed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        Core, Labels, Node, PrepareSsh, PublishForwards, StageArtifact, UpdateTitles,
    };
    use async_trait::async_trait;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct FakeCore {
        machines: Mutex<Vec<Machine>>,
        terminals: Mutex<BTreeMap<String, Terminal>>,
        doc: Mutex<Option<Value>>,
        version: Mutex<u64>,
        runs: AtomicUsize,
        hide_services: AtomicBool,
        get_err: Mutex<Option<String>>,
        machine_reads: AtomicUsize,
        reconnect_after: AtomicUsize,
    }

    impl FakeCore {
        fn runs(&self) -> usize {
            self.runs.load(Ordering::SeqCst)
        }

        fn terminal(&self, address: &str) -> Terminal {
            self.terminals
                .lock()
                .unwrap()
                .get(address)
                .cloned()
                .unwrap_or_default()
        }

        fn add_terminal(&self, terminal: Terminal) {
            self.terminals
                .lock()
                .unwrap()
                .insert(terminal.address.clone(), terminal);
        }

        fn set_machine_state(&self, name: &str, state: &str) {
            let mut machines = self.machines.lock().unwrap();
            for machine in machines.iter_mut() {
                if machine.name == name {
                    machine.state = state.to_string();
                }
            }
        }

        fn registry(&self) -> Registry {
            self.doc
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|value| serde_json::from_value(value.clone()).ok())
                .unwrap_or_default()
        }
    }

    fn add_legacy_viewer(core: &FakeCore, record: &Record, service: &str) -> String {
        let mut viewer_labels = labels(record, "viewer");
        viewer_labels.insert(format!("{LABEL_PREFIX}target"), service.to_string());
        viewer_labels.insert("herdr.space".to_string(), "legacy-space".to_string());
        viewer_labels.insert("herdr.tab".to_string(), "legacy-tab".to_string());
        let viewer = Terminal {
            address: "local/legacy-viewer".to_string(),
            state: "live".to_string(),
            labels: viewer_labels,
            argv: vec!["hc".to_string(), "attach".to_string(), service.to_string()],
            ..Terminal::default()
        };
        let address = viewer.address.clone();
        core.add_terminal(viewer);
        address
    }

    #[async_trait]
    impl Core for FakeCore {
        async fn machines(&self) -> Result<Vec<Machine>> {
            let read = self.machine_reads.fetch_add(1, Ordering::SeqCst) + 1;
            let threshold = self.reconnect_after.load(Ordering::SeqCst);
            let mut machines = self.machines.lock().unwrap();
            if threshold > 0 && read > threshold {
                if let Some(first) = machines.first_mut() {
                    first.state = "connected".to_string();
                }
            }
            Ok(machines.clone())
        }

        async fn register(&self, name: &str, target: &str) -> Result<Machine> {
            let machine = Machine {
                id: format!("id-{name}"),
                name: name.to_string(),
                target: target.to_string(),
                ..Machine::default()
            };
            self.machines.lock().unwrap().push(machine.clone());
            Ok(machine)
        }

        async fn run(&self, spec: RunSpec) -> Result<Terminal> {
            let number = self.runs.fetch_add(1, Ordering::SeqCst) + 1;
            let on = if spec.on.is_empty() {
                "local".to_string()
            } else {
                spec.on
            };
            let terminal = Terminal {
                address: format!("{on}/t{number}"),
                state: "live".to_string(),
                labels: spec.labels.unwrap_or_default(),
                argv: spec.argv,
                ..Terminal::default()
            };
            self.add_terminal(terminal.clone());
            Ok(terminal)
        }

        async fn terminals(&self, labels: Option<&Labels>) -> Result<Vec<Terminal>> {
            let wanted = labels.cloned().unwrap_or_default();
            Ok(self
                .terminals
                .lock()
                .unwrap()
                .values()
                .filter(|terminal| {
                    !(self.hide_services.load(Ordering::SeqCst)
                        && terminal.labels.get(&format!("{LABEL_PREFIX}role"))
                            == Some(&"service".to_string()))
                        && live(terminal)
                        && matches(terminal, &wanted)
                })
                .cloned()
                .collect())
        }

        async fn get(&self, address: &str) -> Result<Terminal> {
            if let Some(error) = self.get_err.lock().unwrap().clone() {
                bail!("{error}");
            }
            Ok(self.terminal(address))
        }

        async fn kill(&self, address: &str) -> Result<()> {
            if let Some(terminal) = self.terminals.lock().unwrap().get_mut(address) {
                terminal.state = "finished".to_string();
            }
            Ok(())
        }

        async fn doc_get(&self, _name: &str) -> Result<(u64, Option<Value>)> {
            Ok((
                *self.version.lock().unwrap(),
                self.doc.lock().unwrap().clone(),
            ))
        }

        async fn doc_set(&self, _name: &str, version: u64, value: Value) -> Result<()> {
            let mut current = self.version.lock().unwrap();
            if version != *current {
                bail!("version conflict");
            }
            *self.doc.lock().unwrap() = Some(value);
            *current += 1;
            Ok(())
        }

        async fn exec(&self, _on: &str, _argv: &[String]) -> Result<Vec<u8>> {
            Ok(b"Linux x86_64".to_vec())
        }

        async fn write(&self, _on: &str, _path: &str, _data: &[u8]) -> Result<()> {
            Ok(())
        }
    }

    struct RecordingPublisher {
        forwards: Arc<Mutex<Vec<Forward>>>,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl PublishForwards for RecordingPublisher {
        async fn publish(&self, _project: &str, desired: &[Forward]) -> Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            *self.forwards.lock().unwrap() = desired.to_vec();
            Ok(())
        }
    }

    struct RecordingTitles {
        views: Arc<Mutex<Vec<View>>>,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl UpdateTitles for RecordingTitles {
        async fn update(&self, views: &[View]) -> Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            *self.views.lock().unwrap() = views.to_vec();
            Ok(())
        }
    }

    struct FakeStage {
        cwd: String,
    }

    #[async_trait]
    impl StageArtifact for FakeStage {
        async fn stage(
            &self,
            _core: &dyn Core,
            _cfg: &Config,
            node: &Node,
            _machine: &str,
        ) -> Result<(Vec<String>, String)> {
            Ok((node.command.clone(), self.cwd.clone()))
        }
    }

    struct FailingStage;

    #[async_trait]
    impl StageArtifact for FailingStage {
        async fn stage(
            &self,
            _core: &dyn Core,
            _cfg: &Config,
            _node: &Node,
            _machine: &str,
        ) -> Result<(Vec<String>, String)> {
            bail!("bad package")
        }
    }

    struct NoopPrepareSsh;

    #[async_trait]
    impl PrepareSsh for NoopPrepareSsh {
        async fn prepare(&self, _alias: &str, target: &str) -> Result<String> {
            Ok(target.to_string())
        }
    }

    fn fixture() -> (Arc<FakeCore>, crate::types::Runtime, Config) {
        let core = Arc::new(FakeCore::default());
        let runtime = crate::types::Runtime {
            core: core.clone(),
            hc_path: "hc".to_string(),
            prepare_ssh: Some(Arc::new(NoopPrepareSsh)),
            stage: None,
            publish: None,
            titles: None,
        };
        let nodes = BTreeMap::from([
            (
                "a".to_string(),
                Node {
                    ssh: "u@a".to_string(),
                    command: vec!["/a".to_string()],
                    env: None,
                    ports: Some(vec![Port::new(18081, 8081)]),
                },
            ),
            (
                "b".to_string(),
                Node {
                    ssh: "u@b".to_string(),
                    command: vec!["/b".to_string()],
                    env: None,
                    ports: Some(vec![Port::new(18082, 8081)]),
                },
            ),
        ]);
        (
            core,
            runtime,
            Config {
                name: "demo".to_string(),
                dir: String::new(),
                nodes,
                artifacts: BTreeMap::new(),
            },
        )
    }

    fn publish_recorder(
        runtime: &mut crate::types::Runtime,
    ) -> (Arc<Mutex<Vec<Forward>>>, Arc<AtomicUsize>) {
        let forwards = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        runtime.publish = Some(Arc::new(RecordingPublisher {
            forwards: forwards.clone(),
            calls: calls.clone(),
        }));
        (forwards, calls)
    }

    fn title_recorder(
        runtime: &mut crate::types::Runtime,
    ) -> (Arc<Mutex<Vec<View>>>, Arc<AtomicUsize>) {
        let views = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        runtime.titles = Some(Arc::new(RecordingTitles {
            views: views.clone(),
            calls: calls.clone(),
        }));
        (views, calls)
    }

    #[tokio::test]
    async fn lifecycle_two_nodes() {
        let (core, mut runtime, mut cfg) = fixture();
        let (forwards, _) = publish_recorder(&mut runtime);
        let first = runtime.up(&cfg).await.unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].node, "a");
        assert_eq!(first[0].slot, 1);
        assert_eq!(first[1].slot, 2);
        assert_eq!(core.runs(), 2);
        assert_eq!(forwards.lock().unwrap().len(), 2);

        let second = runtime.up(&cfg).await.unwrap();
        assert_eq!(core.runs(), 2);
        assert_eq!(second[0].terminal, first[0].terminal);

        cfg.nodes.get_mut("a").unwrap().ports = Some(vec![Port::new(19081, 8081)]);
        runtime.up(&cfg).await.unwrap();
        assert_eq!(core.runs(), 2, "ports change restarted service");

        cfg.nodes.get_mut("a").unwrap().command = vec!["/a-v2".to_string()];
        let changed = runtime.up(&cfg).await.unwrap();
        assert_ne!(changed[0].terminal, first[0].terminal);
        assert_eq!(changed[0].slot, 1);
        assert_eq!(changed[1].terminal, first[1].terminal);
        assert_eq!(core.runs(), 3);

        cfg.nodes.remove("b");
        runtime.up(&cfg).await.unwrap();
        assert_eq!(
            core.terminal(&first[1].terminal).state,
            "finished",
            "removed node still running"
        );

        let external = Terminal {
            address: "a/external".to_string(),
            state: "live".to_string(),
            ..Terminal::default()
        };
        core.add_terminal(external.clone());
        runtime.down(&cfg).await.unwrap();
        assert!(forwards.lock().unwrap().is_empty());
        assert_eq!(core.terminal(&external.address).state, "live");
        assert_eq!(core.machines.lock().unwrap().len(), 2);

        let restored = runtime.up(&cfg).await.unwrap();
        assert_eq!(restored[0].slot, 1);

        let other = Config {
            name: "second".to_string(),
            nodes: BTreeMap::from([(
                "b".to_string(),
                Node {
                    command: vec!["/other".to_string()],
                    ..Node::default()
                },
            )]),
            ..Config::default()
        };
        let third = runtime.up(&other).await.unwrap();
        assert_eq!(third[0].slot, 3, "slot not global");
    }

    #[tokio::test]
    async fn lifecycle_conflict_and_ports_only() {
        let (core, runtime, mut cfg) = fixture();
        core.machines.lock().unwrap().push(Machine {
            id: "existing".to_string(),
            name: "a".to_string(),
            target: "other".to_string(),
            ..Machine::default()
        });
        assert!(runtime.up(&cfg).await.is_err());
        assert_eq!(core.runs(), 0);

        core.machines.lock().unwrap().clear();
        cfg.nodes = BTreeMap::from([
            (
                "external".to_string(),
                Node {
                    ssh: "host".to_string(),
                    ports: Some(vec![Port::new(10001, 10002)]),
                    ..Node::default()
                },
            ),
            (
                "node-only".to_string(),
                Node {
                    ssh: "host2".to_string(),
                    ..Node::default()
                },
            ),
        ]);
        runtime.up(&cfg).await.unwrap();
        assert_eq!(core.runs(), 0);
        assert_eq!(core.machines.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn lifecycle_reattach_and_restart() {
        let (core, runtime, cfg) = fixture();
        let first = runtime.up(&cfg).await.unwrap();
        let second = runtime.up(&cfg).await.unwrap();
        assert_eq!(core.runs(), 2, "unchanged service restarted");
        assert_eq!(second[0].terminal, first[0].terminal);

        {
            let mut terminals = core.terminals.lock().unwrap();
            terminals.get_mut(&first[0].terminal).unwrap().state = "finished".to_string();
        }
        let next = runtime.up(&cfg).await.unwrap();
        assert_eq!(core.runs(), 3);
        assert_ne!(next[0].terminal, first[0].terminal);
        assert_eq!(next[0].slot, 1);
        assert_eq!(next[1].terminal, first[1].terminal);
    }

    #[tokio::test]
    async fn remote_service_carries_layout_and_no_local_viewer() {
        let (core, runtime, cfg) = fixture();
        runtime.up(&cfg).await.unwrap();
        assert_eq!(core.runs(), 2);
        let registry = core.registry();
        for node in ["a", "b"] {
            let record = registry.instances[&registry_key("demo", node)].clone();
            assert_eq!(record.viewer, "");
            let view = registry_layout(&record);
            let service = core.terminal(&record.service);
            assert_eq!(service.labels.get("herdr.space"), Some(&view.space_id));
            assert_eq!(service.labels.get("herdr.tab"), Some(&view.tab_id));
            assert!(service.labels.contains_key(&format!("{LABEL_PREFIX}hash")));
        }
        let terminals = core.terminals.lock().unwrap();
        assert!(terminals.values().all(|terminal| {
            terminal.labels.get(&format!("{LABEL_PREFIX}role")) != Some(&"viewer".to_string())
        }));
        assert!(terminals.values().all(|terminal| {
            !(terminal.argv.first().map(String::as_str) == Some("hc")
                && terminal.argv.get(1).map(String::as_str) == Some("attach"))
        }));
    }

    #[tokio::test]
    async fn up_rebuilds_service_without_layout_labels() {
        let (core, runtime, cfg) = fixture();
        let first = runtime.up(&cfg).await.unwrap();
        let registry = core.registry();
        let record = registry.instances[&registry_key("demo", "a")].clone();
        let old_service = record.service.clone();
        {
            let mut terminals = core.terminals.lock().unwrap();
            let terminal = terminals.get_mut(&old_service).unwrap();
            terminal.labels.remove("herdr.space");
            terminal.labels.remove("herdr.tab");
        }

        let second = runtime.up(&cfg).await.unwrap();
        assert_eq!(core.runs(), 3, "legacy service was reused");
        let record = core.registry().instances[&registry_key("demo", "a")].clone();
        assert_ne!(record.service, old_service);
        assert_eq!(core.terminal(&old_service).state, "finished");
        assert_eq!(record.slot, 1);
        let view = registry_layout(&record);
        let service = core.terminal(&record.service);
        assert_eq!(service.labels.get("herdr.space"), Some(&view.space_id));
        assert_eq!(service.labels.get("herdr.tab"), Some(&view.tab_id));
        assert_eq!(second[0].slot, 1);
        assert_eq!(second[1].terminal, first[1].terminal);
    }

    #[tokio::test]
    async fn up_stops_legacy_viewer_without_recreating_it() {
        let (core, runtime, cfg) = fixture();
        let first = runtime.up(&cfg).await.unwrap();
        let record = core.registry().instances[&registry_key("demo", "a")].clone();
        let legacy = add_legacy_viewer(&core, &record, &record.service);

        let second = runtime.up(&cfg).await.unwrap();
        assert_eq!(core.runs(), 2, "up recreated a service");
        assert_eq!(second[0].terminal, first[0].terminal);
        assert_eq!(core.terminal(&legacy).state, "finished");
        let record = core.registry().instances[&registry_key("demo", "a")].clone();
        assert_eq!(record.viewer, "");
        assert!(!core
            .terminals
            .lock()
            .unwrap()
            .values()
            .any(|terminal| live(terminal)
                && terminal.labels.get(&format!("{LABEL_PREFIX}role"))
                    == Some(&"viewer".to_string())));
    }

    #[tokio::test]
    async fn down_stops_legacy_viewer() {
        let (core, runtime, cfg) = fixture();
        let first = runtime.up(&cfg).await.unwrap();
        let record = core.registry().instances[&registry_key("demo", "a")].clone();
        let legacy = add_legacy_viewer(&core, &record, &record.service);

        runtime.down(&cfg).await.unwrap();
        assert_eq!(core.terminal(&legacy).state, "finished");
        assert_eq!(core.terminal(&first[0].terminal).state, "finished");
        let record = core.registry().instances[&registry_key("demo", "a")].clone();
        assert_eq!(record.viewer, "");
        assert_eq!(record.service, "");
    }

    #[tokio::test]
    async fn lifecycle_inventory_and_external_transition() {
        let (_core, mut runtime, mut cfg) = fixture();
        let (_, publish_calls) = publish_recorder(&mut runtime);
        let (_, title_calls) = title_recorder(&mut runtime);
        cfg.name.clear();
        for node in cfg.nodes.values_mut() {
            node.command.clear();
            node.ports = None;
        }
        let inventory = runtime.up(&cfg).await.unwrap();
        assert_eq!(inventory.len(), 2);
        assert_eq!(inventory[0].state, "registered");
        assert_eq!(publish_calls.load(Ordering::SeqCst), 0);
        assert_eq!(title_calls.load(Ordering::SeqCst), 0);
        runtime.down(&cfg).await.unwrap();
        assert_eq!(publish_calls.load(Ordering::SeqCst), 0);
        assert_eq!(title_calls.load(Ordering::SeqCst), 0);

        let (core, runtime, mut cfg) = fixture();
        let first = runtime.up(&cfg).await.unwrap();
        cfg.nodes.get_mut("a").unwrap().command.clear();
        let next = runtime.up(&cfg).await.unwrap();
        assert_eq!(next[0].state, "external");
        assert_eq!(next[0].slot, first[0].slot);
        assert_eq!(next[0].terminal, "");
        assert_eq!(core.runs(), 2);
    }

    #[tokio::test]
    async fn lifecycle_launch_hash_scope() {
        let (core, runtime, mut cfg) = fixture();
        runtime.up(&cfg).await.unwrap();
        cfg.dir = "/moved".to_string();
        cfg.artifacts = BTreeMap::from([(
            "linux-arm64".to_string(),
            crate::types::Artifact {
                file: "elsewhere".to_string(),
                sha256: "different".to_string(),
            },
        )]);
        runtime.up(&cfg).await.unwrap();
        assert_eq!(core.runs(), 2, "native command restarted");

        let (core, mut runtime, mut cfg) = fixture();
        for node in cfg.nodes.values_mut() {
            node.command = vec!["bin/service".to_string()];
        }
        cfg.artifacts = BTreeMap::from([
            (
                "linux-amd64".to_string(),
                crate::types::Artifact {
                    file: "first".to_string(),
                    sha256: "abc".to_string(),
                },
            ),
            (
                "linux-arm64".to_string(),
                crate::types::Artifact {
                    file: String::new(),
                    sha256: "other".to_string(),
                },
            ),
        ]);
        runtime.stage = Some(Arc::new(FakeStage {
            cwd: "remote-dir".to_string(),
        }));
        runtime.up(&cfg).await.unwrap();
        cfg.dir = "/moved".to_string();
        cfg.artifacts.get_mut("linux-amd64").unwrap().file = "second".to_string();
        cfg.artifacts.get_mut("linux-arm64").unwrap().sha256 = "changed".to_string();
        runtime.up(&cfg).await.unwrap();
        assert_eq!(core.runs(), 2, "unrelated package/path restarted service");
        cfg.artifacts.get_mut("linux-amd64").unwrap().sha256 = "new".to_string();
        runtime.up(&cfg).await.unwrap();
        assert_eq!(core.runs(), 4, "selected package change not applied");
    }

    #[tokio::test]
    async fn lifecycle_stage_failure_preserves_service() {
        let (core, mut runtime, mut cfg) = fixture();
        let first = runtime.up(&cfg).await.unwrap();
        cfg.nodes.get_mut("a").unwrap().command = vec!["/new".to_string()];
        runtime.stage = Some(Arc::new(FailingStage));
        assert!(runtime.up(&cfg).await.is_err());
        assert_eq!(core.terminal(&first[0].terminal).state, "live");
        assert_eq!(core.runs(), 2);
    }

    #[tokio::test]
    async fn lifecycle_disconnected_and_incomplete_inventory() {
        let (core, runtime, cfg) = fixture();
        let first = runtime.up(&cfg).await.unwrap();
        core.hide_services.store(true, Ordering::SeqCst);
        *core.get_err.lock().unwrap() = Some("disconnected".to_string());
        assert!(runtime.up(&cfg).await.is_err());
        assert_eq!(core.runs(), 2);
        assert_eq!(core.terminal(&first[0].terminal).state, "live");

        *core.get_err.lock().unwrap() = None;
        runtime.up(&cfg).await.unwrap();
        assert_eq!(core.runs(), 2);

        core.set_machine_state("a", "offline");
        assert!(runtime.up(&cfg).await.is_err());
    }

    #[tokio::test]
    async fn lifecycle_title_cancellation_is_scoped() {
        let (_core, mut runtime, mut cfg) = fixture();
        let (views, _) = title_recorder(&mut runtime);
        runtime.up(&cfg).await.unwrap();
        let deleted = views.lock().unwrap()[1].tab_id.clone();
        cfg.nodes.remove("b");
        runtime.up(&cfg).await.unwrap();
        let found = views
            .lock()
            .unwrap()
            .iter()
            .any(|view| view.tab_id == deleted && view.title.is_empty());
        assert!(found, "removed tab title not canceled");

        runtime.down(&cfg).await.unwrap();
        assert!(views
            .lock()
            .unwrap()
            .iter()
            .all(|view| view.title.is_empty()));
    }

    #[tokio::test]
    async fn lifecycle_wait_reconnect() {
        let (core, runtime, cfg) = fixture();
        let first = runtime.up(&cfg).await.unwrap();
        core.set_machine_state("a", "reconnecting");
        let reads = core.machine_reads.load(Ordering::SeqCst);
        core.reconnect_after.store(reads + 1, Ordering::SeqCst);
        let next = runtime.up(&cfg).await.unwrap();
        assert_eq!(core.runs(), 2);
        assert_eq!(next[0].terminal, first[0].terminal);
    }

    #[tokio::test]
    async fn lifecycle_wait_bounded_and_auth_failure() {
        let (core, runtime, _) = fixture();
        core.machines.lock().unwrap().push(Machine {
            id: "a".to_string(),
            name: "a".to_string(),
            state: "connecting".to_string(),
            ..Machine::default()
        });
        let error = runtime
            .wait_machine_ready(
                Machine {
                    id: "a".to_string(),
                    name: "a".to_string(),
                    state: "connecting".to_string(),
                    ..Machine::default()
                },
                Duration::from_millis(5),
                Duration::from_millis(1),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("context deadline exceeded"));

        let before = core.machine_reads.load(Ordering::SeqCst);
        let error = runtime
            .wait_machine_ready(
                Machine {
                    id: "a".to_string(),
                    name: "a".to_string(),
                    state: "needs_login".to_string(),
                    ..Machine::default()
                },
                Duration::from_secs(1),
                Duration::from_millis(1),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("needs_login"));
        assert_eq!(core.machine_reads.load(Ordering::SeqCst), before);

        *core.machines.lock().unwrap() = vec![Machine {
            id: "replacement".to_string(),
            name: "a".to_string(),
            state: "connected".to_string(),
            ..Machine::default()
        }];
        let error = runtime
            .wait_machine_ready(
                Machine {
                    id: "a".to_string(),
                    name: "a".to_string(),
                    state: "connecting".to_string(),
                    ..Machine::default()
                },
                Duration::from_secs(1),
                Duration::from_millis(1),
            )
            .await
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("machine registration changed while connecting"));
    }

    #[tokio::test]
    async fn lifecycle_ignores_other_project_connecting_node() {
        let (core, runtime, mut cfg) = fixture();
        let first = runtime.up(&cfg).await.unwrap();
        let other = Config {
            name: "other".to_string(),
            nodes: BTreeMap::from([(
                "c".to_string(),
                Node {
                    command: vec!["/c".to_string()],
                    ..Node::default()
                },
            )]),
            ..Config::default()
        };
        runtime.up(&other).await.unwrap();
        core.set_machine_state("c", "connecting");
        cfg.nodes.remove("b");
        runtime.up(&cfg).await.unwrap();
        assert_eq!(core.terminal(&first[0].terminal).state, "live");
        assert!(!live(&core.terminal(&first[1].terminal)));
        for terminal in core.terminals.lock().unwrap().values() {
            if terminal.labels.get(&format!("{LABEL_PREFIX}project")) == Some(&"other".to_string())
                && !live(terminal)
            {
                panic!("other project was stopped");
            }
        }
    }

    #[test]
    fn uuid_and_layout_are_stable() {
        assert_eq!(
            stable_uuid("herdr-compose"),
            "ff29bf86-fa93-40a8-8126-bef701486f31"
        );
        assert_eq!(
            stable_uuid("demo\0a"),
            "714d7547-602d-4813-8786-01331d38906a"
        );
        let record = Record {
            project: "demo".to_string(),
            node: "a".to_string(),
            slot: 1,
            ..Record::default()
        };
        let view = registry_layout(&record);
        assert_eq!(view.space_id, "ff29bf86-fa93-40a8-8126-bef701486f31");
        assert_eq!(view.tab_id, "714d7547-602d-4813-8786-01331d38906a");
        assert_eq!(view.title, "01 a");
        assert_eq!(registry_key("demo", "a"), "demo\0a");
    }

    #[test]
    fn launch_hash_matches_go() {
        let env = Some(BTreeMap::from([
            ("B".to_string(), "2".to_string()),
            ("A".to_string(), "1".to_string()),
        ]));
        assert_eq!(
            launch_hash(&["/a".to_string()], &env, "id-a", ""),
            "a4266d55015498f2fcac5a80013f79c0717b018409e093aa229ffa7e2d9e5a45"
        );
        assert_eq!(
            launch_hash(&["/a".to_string()], &None, "id-a", ""),
            "dec1c1b568c5889b65b6b593c5719efff0554c2eb689a0b562553bec66b98b9e"
        );
        assert_eq!(
            hash_string("a<b>&c"),
            "e888ef29c42647a91aee9cb5c89124239ba2ef89861f19b741d90c0fbc2ff182"
        );
    }

    #[test]
    fn registry_document_shape() {
        let registry = Registry {
            version: 1,
            next_slot: 2,
            instances: BTreeMap::from([(
                "demo\0a".to_string(),
                Record {
                    project: "demo".to_string(),
                    node: "a".to_string(),
                    slot: 1,
                    machine: "id-a".to_string(),
                    target: "u@a".to_string(),
                    service: "a/t1".to_string(),
                    ..Record::default()
                },
            )]),
        };
        let value = serde_json::to_value(&registry).unwrap();
        assert_eq!(
            value,
            json!({
                "version": 1,
                "next_slot": 2,
                "instances": {
                    "demo\u{0000}a": {
                        "project": "demo",
                        "node": "a",
                        "slot": 1,
                        "machine": "id-a",
                        "target": "u@a",
                        "hash": "",
                        "service": "a/t1",
                        "viewer": "",
                        "ports": null
                    }
                }
            })
        );
    }
}
