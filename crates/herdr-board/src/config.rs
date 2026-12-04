use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

use crate::board::{BoardClient, Discovery, Me, Secret};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DurationValue(pub Duration);

impl<'de> Deserialize<'de> for DurationValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let input = String::deserialize(deserializer)?;
        parse_duration(&input)
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

pub fn parse_duration(input: &str) -> Result<Duration> {
    let (digits, multiplier) = if let Some(v) = input.strip_suffix("ms") {
        (v, 1)
    } else if let Some(v) = input.strip_suffix('s') {
        (v, 1000)
    } else if let Some(v) = input.strip_suffix('m') {
        (v, 60_000)
    } else if let Some(v) = input.strip_suffix('h') {
        (v, 3_600_000)
    } else {
        bail!("invalid duration; use <integer><ms|s|m|h>");
    };
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
        bail!("invalid duration; use <integer><ms|s|m|h>");
    }
    let millis = digits
        .parse::<u64>()
        .ok()
        .and_then(|v| v.checked_mul(multiplier))
        .ok_or_else(|| anyhow!("duration is too large"))?;
    Ok(Duration::from_millis(millis))
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub version: u32,
    pub name: String,
    pub board: BoardConfig,
    #[serde(default)]
    pub poll: PollConfig,
    pub agents: BTreeMap<String, AgentConfig>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BoardMode {
    Local,
    External,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoardConfig {
    pub mode: BoardMode,
    pub connection: String,
    pub channel: String,
    #[serde(default)]
    pub allowed_owners: Vec<String>,
    #[serde(default)]
    pub acceptors: Vec<String>,
    #[serde(default = "lease_seconds")]
    pub lease_seconds: u64,
    #[serde(default = "progress_seconds")]
    pub progress_seconds: u64,
    #[serde(default = "hard_seconds")]
    pub hard_seconds: u64,
}
fn lease_seconds() -> u64 {
    900
}
fn progress_seconds() -> u64 {
    300
}
fn hard_seconds() -> u64 {
    3600
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PollConfig {
    pub interval: DurationValue,
    pub default_wait: DurationValue,
    pub max_wait: DurationValue,
    pub page_limit: u16,
}
impl Default for PollConfig {
    fn default() -> Self {
        Self {
            interval: DurationValue(Duration::from_secs(2)),
            default_wait: DurationValue(Duration::ZERO),
            max_wait: DurationValue(Duration::from_secs(30)),
            page_limit: 100,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    pub machine: Option<String>,
    pub profile: String,
    pub command: Option<Vec<String>>,
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub accepts: Vec<String>,
}

fn safe_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && (value.as_bytes()[0].is_ascii_lowercase() || value.as_bytes()[0].is_ascii_digit())
        && value
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
}

fn unique_ids(values: &[String]) -> bool {
    values.len() <= 64
        && values
            .iter()
            .all(|v| !v.is_empty() && !v.contains('+') && !v.chars().any(char::is_whitespace))
        && values.iter().collect::<BTreeSet<_>>().len() == values.len()
}

impl Manifest {
    pub fn parse(input: &str) -> Result<Self> {
        let manifest: Self = serde_yaml::from_str(input)
            .map_err(|_| anyhow!("invalid manifest YAML or unknown field"))?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let input = fs::read_to_string(path).map_err(|_| anyhow!("cannot read manifest file"))?;
        Self::parse(&input)
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != 1 {
            bail!("unsupported manifest version; expected 1");
        }
        if !safe_name(&self.name) {
            bail!("invalid team name");
        }
        let channel = &self.board.channel;
        if channel.len() > 2048
            || !channel.split('/').all(|segment| {
                !segment.is_empty()
                    && (segment.as_bytes()[0].is_ascii_lowercase()
                        || segment.as_bytes()[0].is_ascii_digit())
                    && segment
                        .bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c))
            })
        {
            bail!("invalid Board channel");
        }
        if self.board.connection.is_empty() {
            bail!("connection is required");
        }
        if !unique_ids(&self.board.allowed_owners)
            || !unique_ids(&self.board.acceptors)
            || !self
                .board
                .acceptors
                .iter()
                .all(|a| self.board.allowed_owners.contains(a))
        {
            bail!("owners must be unique principal IDs; acceptors must be a subset");
        }
        if !(30..=3600).contains(&self.board.lease_seconds)
            || !(60..=86400).contains(&self.board.hard_seconds)
            || !(30..=self.board.hard_seconds).contains(&self.board.progress_seconds)
        {
            bail!("invalid lease, progress or hard deadline");
        }
        if self.poll.interval.0.is_zero()
            || self.poll.max_wait.0.is_zero()
            || self.poll.max_wait.0 > Duration::from_secs(30)
            || self.poll.default_wait.0 > self.poll.max_wait.0
            || !(1..=500).contains(&self.poll.page_limit)
        {
            bail!("invalid poll interval, wait or page limit");
        }
        if self.agents.is_empty() {
            bail!("at least one agent is required");
        }
        for (name, agent) in &self.agents {
            if !safe_name(name) {
                bail!("invalid agent name");
            }
            let profile = agent.profile.as_bytes();
            if !(2..=32).contains(&profile.len())
                || !profile[0].is_ascii_alphabetic()
                || !profile[1..]
                    .iter()
                    .all(|c| c.is_ascii_alphanumeric() || *c == b'-')
            {
                bail!("invalid Board profile");
            }
            if agent.command.as_ref().is_some_and(|c| {
                c.len() != 1
                    || !Path::new(&c[0]).is_absolute()
                    || c[0].chars().any(char::is_whitespace)
            }) {
                bail!(
                    "command must contain exactly one absolute executable path without arguments"
                );
            }
            if agent.cwd.as_ref().is_some_and(|p| !p.is_absolute()) {
                bail!("cwd must be absolute");
            }
            if agent.accepts.iter().any(|v| {
                v.is_empty()
                    || !v.bytes().all(|c| {
                        c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c)
                    })
            }) {
                bail!("invalid accepts kind");
            }
        }
        Ok(())
    }

    pub fn select_agent(&self, selected: Option<&str>) -> Result<(String, AgentConfig)> {
        let name = match selected {
            Some(v) => v.to_owned(),
            None if self.agents.len() == 1 => self
                .agents
                .keys()
                .next()
                .cloned()
                .ok_or_else(|| anyhow!("no agent configured"))?,
            None => bail!(
                "select --agent; available agents: {}",
                self.agents.keys().cloned().collect::<Vec<_>>().join(", ")
            ),
        };
        let agent = self
            .agents
            .get(&name)
            .ok_or_else(|| anyhow!("unknown agent; use a configured agent name"))?;
        Ok((name, agent.clone()))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Connections {
    pub version: u32,
    pub connections: BTreeMap<String, Connection>,
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    pub url: String,
    pub token_env: Option<String>,
    pub token_file: Option<PathBuf>,
    pub can: Option<String>,
    #[serde(default = "default_timeout")]
    pub timeout: DurationValue,
    #[serde(default)]
    pub allow_insecure: bool,
}
fn default_timeout() -> DurationValue {
    DurationValue(Duration::from_secs(10))
}

impl Connections {
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).map_err(|_| anyhow!("cannot read connections file"))?;
        let value: Self = serde_yaml::from_str(&text)
            .map_err(|_| anyhow!("invalid connections YAML or unknown field"))?;
        if value.version != 1 {
            bail!("unsupported connections version");
        }
        for connection in value.connections.values() {
            connection.validate()?;
        }
        Ok(value)
    }
    pub fn get(&self, name: &str) -> Result<&Connection> {
        self.connections.get(name).ok_or_else(|| {
            anyhow!("unknown connection; configure the manifest connection alias locally")
        })
    }
}
impl Connection {
    pub fn validate(&self) -> Result<()> {
        if self.token_env.is_some() == self.token_file.is_some() {
            bail!("configure exactly one of token_env or token_file");
        }
        if self.token_env.as_ref().is_some_and(|v| {
            v.is_empty()
                || !v.bytes().enumerate().all(|(i, c)| {
                    c == b'_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit())
                })
        }) {
            bail!("invalid token environment variable name");
        }
        if self.token_file.as_ref().is_some_and(|p| !p.is_absolute()) {
            bail!("token_file must be absolute");
        }
        if self.timeout.0.is_zero() {
            bail!("connection timeout must be positive");
        }
        let uri: ureq::http::Uri = self.url.parse().map_err(|_| anyhow!("invalid Board URL"))?;
        let scheme = uri
            .scheme_str()
            .ok_or_else(|| anyhow!("Board URL requires http or https"))?;
        let host = uri
            .host()
            .ok_or_else(|| anyhow!("Board URL requires a host"))?;
        if uri.authority().is_some_and(|a| a.as_str().contains('@'))
            || self.url.contains(['?', '#'])
        {
            bail!("Board URL cannot contain credentials, query or fragment");
        }
        let local = matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1");
        if scheme != "https" && !(scheme == "http" && (local || self.allow_insecure)) {
            bail!("insecure Board URL; require HTTPS or explicit allow_insecure");
        }
        Ok(())
    }
    pub fn token(&self) -> Result<Secret> {
        self.token_from_env(|name| std::env::var(name).ok())
    }

    pub fn token_from_env(&self, lookup: impl Fn(&str) -> Option<String>) -> Result<Secret> {
        self.validate()?;
        if let Some(value) = self
            .token_env
            .as_ref()
            .and_then(|name| lookup(name))
            .filter(|v| !v.trim().is_empty())
        {
            return Secret::new(value.trim().to_owned()).map_err(Into::into);
        }
        if let Some(value) = lookup("HERDR_BOARD_TOKEN") {
            if !value.trim().is_empty() {
                return Secret::new(value.trim().to_owned()).map_err(Into::into);
            }
        }
        if let Some(path) = &self.token_file {
            let raw = fs::read_to_string(path).map_err(|_| anyhow!("cannot read token file"))?;
            let trimmed = raw.trim();
            let token = if trimmed.starts_with('{') {
                let object: serde_json::Value =
                    serde_json::from_str(trimmed).map_err(|_| anyhow!("invalid token JSON"))?;
                object
                    .get("token")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("token JSON requires a token string"))?
                    .trim()
                    .to_owned()
            } else {
                trimmed.to_owned()
            };
            return Secret::new(token).map_err(Into::into);
        }
        bail!("token unavailable; set the configured environment variable or HERDR_BOARD_TOKEN");
    }
}

pub fn absolute(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_owned())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}
pub fn default_connections() -> Result<PathBuf> {
    config_home("XDG_CONFIG_HOME", ".config").map(|p| p.join("herdr-board/connections.yml"))
}
pub fn default_state_dir() -> Result<PathBuf> {
    config_home("XDG_STATE_HOME", ".local/state").map(|p| p.join("herdr-board"))
}
fn config_home(variable: &str, fallback: &str) -> Result<PathBuf> {
    if let Some(path) = std::env::var_os(variable).filter(|v| !v.is_empty()) {
        return absolute(Path::new(&path));
    }
    std::env::var_os("HOME")
        .map(|p| PathBuf::from(p).join(fallback))
        .ok_or_else(|| anyhow!("HOME is unavailable; specify paths explicitly"))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Scope {
    pub board_url: String,
    pub team: String,
    pub channel: String,
    pub allowed_owners: Vec<String>,
    pub acceptors: Vec<String>,
    pub generation: u64,
    #[serde(default)]
    pub accepts: Vec<String>,
    pub agent: String,
    pub profile: String,
    pub principal: String,
}
impl Scope {
    pub fn signature(&self) -> Result<String> {
        let mut canonical = self.clone();
        canonical.board_url = canonical.board_url.trim_end_matches('/').to_owned();
        canonical.allowed_owners.sort();
        canonical.acceptors.sort();
        canonical.accepts.sort();
        let value = serde_json::to_value(canonical)?;
        Ok(hex::encode(Sha256::digest(serde_json::to_vec(&value)?)))
    }
    pub fn team_epoch(&self) -> Result<String> {
        Ok(self.signature()?[..16].to_owned())
    }
    pub fn state_path(&self, dir: &Path) -> PathBuf {
        let digest = hex::encode(Sha256::digest(
            self.board_url.trim_end_matches('/').as_bytes(),
        ));
        dir.join(&self.team)
            .join(&digest[..12])
            .join(format!("{}.json", self.agent))
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Permissions {
    pub read: bool,
    pub post: bool,
    pub label: bool,
    pub manage: bool,
}
impl Permissions {
    pub fn resolve(can: &BTreeMap<String, Vec<String>>, channel: &str) -> Self {
        let values = can
            .get(channel)
            .or_else(|| {
                can.iter()
                    .filter(|(key, _)| key.ends_with('/') && channel.starts_with(key.as_str()))
                    .max_by_key(|(key, _)| key.len())
                    .map(|(_, v)| v)
            })
            .or_else(|| can.get("*"));
        let has = |permission: &str| values.is_some_and(|v| v.iter().any(|p| p == permission));
        Self {
            read: has("read"),
            post: has("post"),
            label: has("label"),
            manage: has("manage"),
        }
    }
}

pub struct Identity {
    pub manifest_path: PathBuf,
    pub manifest: Manifest,
    pub agent: String,
    pub agent_config: AgentConfig,
    pub discovery: Discovery,
    pub me: Me,
    pub scope: Scope,
    pub permissions: Permissions,
    pub read_only: bool,
    pub state_path: PathBuf,
}
impl Identity {
    pub fn ensure_channel(&self, channel: &str) -> Result<()> {
        if channel != self.scope.channel {
            bail!("forbidden: target thread is outside the configured channel");
        }
        Ok(())
    }

    pub fn effective_acceptors(&self) -> &[String] {
        if self.scope.acceptors.is_empty() {
            &self.scope.allowed_owners
        } else {
            &self.scope.acceptors
        }
    }

    pub fn require_write(&self, required: &[&str]) -> Result<()> {
        // Capability flags are control-plane checks; individual writes still require permissions.
        if self.read_only || !self.scope.allowed_owners.contains(&self.me.principal) {
            bail!("read_only: all collaboration writes, including own tasks, are refused; configure allowed_owners and Board permissions");
        }
        for permission in required {
            let granted = match *permission {
                "post" => self.permissions.post,
                "label" => self.permissions.label,
                "manage" => self.permissions.manage,
                _ => false,
            };
            if !granted {
                bail!("forbidden: required Board permission is unavailable");
            }
        }
        Ok(())
    }

    pub fn resolve(
        manifest_path: PathBuf,
        manifest: Manifest,
        agent: String,
        agent_config: AgentConfig,
        client: &BoardClient,
        state_dir: &Path,
    ) -> Result<Self> {
        let discovery = client.discover()?;
        let mut me = client.me()?;
        if me.profile.as_deref() != Some(&agent_config.profile) {
            bail!("profile_mismatch: Board returned a different profile");
        }
        if me.principal.is_empty() {
            me.principal = me.actor.split('+').next().unwrap_or_default().to_owned();
        }
        if me.principal.is_empty()
            || me.actor.is_empty()
            || (me.actor.contains('+')
                && me.actor != format!("{}+{}", me.principal, agent_config.profile))
        {
            bail!("identity_mismatch: Board actor and principal disagree");
        }
        let scope = Scope {
            board_url: discovery.url.trim_end_matches('/').to_owned(),
            team: manifest.name.clone(),
            channel: manifest.board.channel.clone(),
            allowed_owners: manifest.board.allowed_owners.clone(),
            acceptors: manifest.board.acceptors.clone(),
            generation: 1,
            accepts: agent_config.accepts.clone(),
            agent: agent.clone(),
            profile: agent_config.profile.clone(),
            principal: me.principal.clone(),
        };
        let permissions = Permissions::resolve(&me.can, &scope.channel);
        let read_only = !scope.allowed_owners.contains(&me.principal)
            || !(permissions.post || permissions.label);
        let state_path = scope.state_path(state_dir);
        Ok(Self {
            manifest_path,
            manifest,
            agent,
            agent_config,
            discovery,
            me,
            scope,
            permissions,
            read_only,
            state_path,
        })
    }
}
