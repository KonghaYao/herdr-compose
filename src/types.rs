use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub type Labels = BTreeMap<String, String>;

#[derive(Clone, Debug, Default)]
pub struct Config {
    pub name: String,
    pub dir: String,
    pub nodes: BTreeMap<String, Node>,
    pub artifacts: BTreeMap<String, Artifact>,
}

#[derive(Clone, Debug, Default)]
pub struct Node {
    pub ssh: String,
    pub command: Vec<String>,
    pub env: Option<BTreeMap<String, String>>,
    pub ports: Option<Vec<Port>>,
}

impl Node {
    pub fn has_workload(&self) -> bool {
        !self.command.is_empty() || self.ports.as_ref().is_some_and(|p| !p.is_empty())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Artifact {
    pub file: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Port {
    #[serde(default)]
    pub local: i32,
    #[serde(default)]
    pub remote: i32,
}

impl Port {
    pub fn new(local: i32, remote: i32) -> Self {
        Self { local, remote }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Machine {
    pub id: String,
    pub name: String,
    pub target: String,
    pub state: String,
    pub via: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Terminal {
    pub address: String,
    pub state: String,
    pub labels: Labels,
    pub argv: Vec<String>,
    pub pid: i64,
}

#[derive(Clone, Debug, Default)]
pub struct RunSpec {
    pub on: String,
    pub argv: Vec<String>,
    pub env: Option<BTreeMap<String, String>>,
    pub labels: Option<BTreeMap<String, String>>,
    pub cwd: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Forward {
    pub node: String,
    pub host: String,
    pub local: i32,
    pub remote: i32,
}

/// Machine-local Herdr layout IDs and the requested visible tab name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct View {
    #[serde(rename = "SpaceID")]
    pub space_id: String,
    #[serde(rename = "TabID")]
    pub tab_id: String,
    #[serde(rename = "Title")]
    pub title: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Instance {
    pub slot: i64,
    pub node: String,
    pub terminal: String,
    pub state: String,
    pub ports: Option<Vec<Port>>,
}

#[async_trait]
pub trait Core: Send + Sync {
    async fn machines(&self) -> Result<Vec<Machine>>;
    /// Registers a Herdr machine by name and SSH destination.
    async fn register(&self, name: &str, target: &str) -> Result<Machine>;
    async fn run(&self, spec: RunSpec) -> Result<Terminal>;
    /// Returns live terminals matching every supplied label.
    async fn terminals(&self, labels: Option<&Labels>) -> Result<Vec<Terminal>>;
    async fn get(&self, address: &str) -> Result<Terminal>;
    async fn kill(&self, address: &str) -> Result<()>;
    async fn doc_get(&self, name: &str) -> Result<(u64, Option<Value>)>;
    async fn doc_set(&self, name: &str, version: u64, value: Value) -> Result<()>;
    /// Runs argv on `on` and returns decoded stdout on success.
    async fn exec(&self, on: &str, argv: &[String]) -> Result<Vec<u8>>;
    /// Writes the complete contents of a remote file.
    async fn write(&self, on: &str, path: &str, data: &[u8]) -> Result<()>;
}

#[async_trait]
pub trait PrepareSsh: Send + Sync {
    async fn prepare(&self, alias: &str, target: &str) -> Result<String>;
}

#[async_trait]
pub trait StageArtifact: Send + Sync {
    async fn stage(
        &self,
        core: &dyn Core,
        cfg: &Config,
        node: &Node,
        machine: &str,
    ) -> Result<(Vec<String>, String)>;
}

#[async_trait]
pub trait PublishForwards: Send + Sync {
    async fn publish(&self, project: &str, desired: &[Forward]) -> Result<()>;
}

#[async_trait]
pub trait UpdateTitles: Send + Sync {
    async fn update(&self, views: &[View]) -> Result<()>;
}

#[derive(Clone)]
pub struct Runtime {
    pub core: Arc<dyn Core>,
    pub hc_path: String,
    pub prepare_ssh: Option<Arc<dyn PrepareSsh>>,
    pub stage: Option<Arc<dyn StageArtifact>>,
    pub publish: Option<Arc<dyn PublishForwards>>,
    pub titles: Option<Arc<dyn UpdateTitles>>,
}

/// Kept as explicit no-ops for tests and callers that do not manage a project.
pub struct NoopPublisher;

#[async_trait]
impl PublishForwards for NoopPublisher {
    async fn publish(&self, _project: &str, _desired: &[Forward]) -> Result<()> {
        Ok(())
    }
}

pub struct NoopTitles;

#[async_trait]
impl UpdateTitles for NoopTitles {
    async fn update(&self, _views: &[View]) -> Result<()> {
        Ok(())
    }
}
