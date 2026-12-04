use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::marker::PhantomData;
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{anyhow, bail, Result};
use regex::Regex;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};

use crate::ssh::validate_ssh_target;
use crate::types::{Artifact, Config, Node, Port};

fn machine_name() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9._-]{0,31}$").expect("valid regex"))
}

fn machine_terminal_id() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^t[1-9][0123456789bcdfghjkmnpqrstvwxyz]*$").expect("valid regex")
    })
}

fn env_name() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").expect("valid regex"))
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// YAML scalars coerce to strings the same way yaml.v3 does when unmarshalling
/// into Go string fields.
#[derive(Clone, Debug)]
struct ScalarString(String);

impl<'de> Deserialize<'de> for ScalarString {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = serde_yaml::Value::deserialize(deserializer)?;
        match value {
            serde_yaml::Value::Null => Ok(Self(String::new())),
            serde_yaml::Value::Bool(value) => Ok(Self(value.to_string())),
            serde_yaml::Value::Number(value) => Ok(Self(value.to_string())),
            serde_yaml::Value::String(value) => Ok(Self(value)),
            _ => Err(de::Error::custom("expected a scalar value")),
        }
    }
}

/// A mapping that rejects duplicate scalar keys, matching yaml.v3's mapping
/// key validation.
#[derive(Debug)]
struct UniqueMap<V>(BTreeMap<String, V>);

impl<'de, V> Deserialize<'de> for UniqueMap<V>
where
    V: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct UniqueMapVisitor<V>(PhantomData<V>);

        impl<'de, V> Visitor<'de> for UniqueMapVisitor<V>
        where
            V: Deserialize<'de>,
        {
            type Value = UniqueMap<V>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a mapping")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut values = BTreeMap::new();
                while let Some(key) = map.next_key::<ScalarString>()? {
                    if values.contains_key(&key.0) {
                        return Err(de::Error::custom(format!(
                            "mapping key {:?} already defined",
                            key.0
                        )));
                    }
                    let value = map.next_value::<V>()?;
                    values.insert(key.0, value);
                }
                Ok(UniqueMap(values))
            }
        }

        deserializer.deserialize_map(UniqueMapVisitor(PhantomData))
    }
}

#[derive(Debug, Default)]
struct RawConfig {
    version: i64,
    name: Option<ScalarString>,
    nodes: Option<UniqueMap<Option<RawNode>>>,
    artifacts: Option<UniqueMap<Option<RawArtifact>>>,
}

impl<'de> Deserialize<'de> for RawConfig {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RawConfigVisitor;

        impl<'de> Visitor<'de> for RawConfigVisitor {
            type Value = RawConfig;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a mapping")
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(RawConfig::default())
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut config = RawConfig::default();
                let mut seen = HashSet::new();
                while let Some(key) = map.next_key::<ScalarString>()? {
                    if !seen.insert(key.0.clone()) {
                        return Err(de::Error::custom(format!(
                            "mapping key {:?} already defined",
                            key.0
                        )));
                    }
                    match key.0.as_str() {
                        "version" => config.version = map.next_value::<Option<i64>>()?.unwrap_or(0),
                        "name" => config.name = map.next_value::<Option<ScalarString>>()?,
                        "nodes" => {
                            config.nodes = map.next_value::<Option<UniqueMap<Option<RawNode>>>>()?
                        }
                        "artifacts" => {
                            config.artifacts =
                                map.next_value::<Option<UniqueMap<Option<RawArtifact>>>>()?
                        }
                        other => {
                            return Err(de::Error::custom(format!("unknown field `{other}`")));
                        }
                    }
                }
                Ok(config)
            }
        }

        deserializer.deserialize_any(RawConfigVisitor)
    }
}

#[derive(Debug, Default)]
struct RawNode {
    ssh: Option<ScalarString>,
    command: Option<Vec<ScalarString>>,
    env: Option<UniqueMap<ScalarString>>,
    ports: Option<Vec<ScalarString>>,
}

impl<'de> Deserialize<'de> for RawNode {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RawNodeVisitor;

        impl<'de> Visitor<'de> for RawNodeVisitor {
            type Value = RawNode;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a mapping")
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(RawNode::default())
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut node = RawNode::default();
                let mut seen = HashSet::new();
                while let Some(key) = map.next_key::<ScalarString>()? {
                    if !seen.insert(key.0.clone()) {
                        return Err(de::Error::custom(format!(
                            "mapping key {:?} already defined",
                            key.0
                        )));
                    }
                    match key.0.as_str() {
                        "ssh" => node.ssh = map.next_value::<Option<ScalarString>>()?,
                        "command" => {
                            node.command = map.next_value::<Option<Vec<ScalarString>>>()?
                        }
                        "env" => node.env = map.next_value::<Option<UniqueMap<ScalarString>>>()?,
                        "ports" => node.ports = map.next_value::<Option<Vec<ScalarString>>>()?,
                        other => {
                            return Err(de::Error::custom(format!("unknown field `{other}`")));
                        }
                    }
                }
                Ok(node)
            }
        }

        deserializer.deserialize_any(RawNodeVisitor)
    }
}

#[derive(Debug, Default)]
struct RawArtifact {
    file: Option<ScalarString>,
    sha256: Option<ScalarString>,
}

impl<'de> Deserialize<'de> for RawArtifact {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RawArtifactVisitor;

        impl<'de> Visitor<'de> for RawArtifactVisitor {
            type Value = RawArtifact;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a mapping")
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(RawArtifact::default())
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut artifact = RawArtifact::default();
                let mut seen = HashSet::new();
                while let Some(key) = map.next_key::<ScalarString>()? {
                    if !seen.insert(key.0.clone()) {
                        return Err(de::Error::custom(format!(
                            "mapping key {:?} already defined",
                            key.0
                        )));
                    }
                    match key.0.as_str() {
                        "file" => artifact.file = map.next_value::<Option<ScalarString>>()?,
                        "sha256" => artifact.sha256 = map.next_value::<Option<ScalarString>>()?,
                        other => {
                            return Err(de::Error::custom(format!("unknown field `{other}`")));
                        }
                    }
                }
                Ok(artifact)
            }
        }

        deserializer.deserialize_any(RawArtifactVisitor)
    }
}

/// Validates the whole project before any SSH connection or Core mutation.
pub fn read_config(file: &Path) -> Result<Config> {
    let display = file.display();
    let mut handle = File::open(file).map_err(|e| anyhow!("open {display}: {e}"))?;
    let mut text = String::new();
    handle
        .read_to_string(&mut text)
        .map_err(|e| anyhow!("{display}: {e}"))?;
    if text.trim().is_empty() {
        bail!("{display}: EOF");
    }

    let mut documents = serde_yaml::Deserializer::from_str(&text);
    let Some(first) = documents.next() else {
        bail!("{display}: EOF");
    };
    let raw = RawConfig::deserialize(first).map_err(|e| anyhow!("{display}: {e}"))?;
    if documents.next().is_some() {
        bail!("{display}: expected one YAML document");
    }

    if raw.version != 1 {
        bail!("{display}: set version: 1");
    }
    let Some(raw_nodes) = raw.nodes else {
        bail!("{display}: nodes must be a mapping of machine names");
    };
    let name = raw.name.map(|value| value.0).unwrap_or_default();
    if name.trim() != name || name.chars().any(|c| matches!(c, '\0' | '\r' | '\n' | '\t')) {
        bail!("{display}: invalid project name");
    }

    let absolute =
        std::path::absolute(file).map_err(|e| anyhow!("resolve {}: {e}", file.display()))?;
    let dir = absolute
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| Path::new("/").to_path_buf());

    let mut artifacts = BTreeMap::new();
    if let Some(raw_artifacts) = raw.artifacts {
        for (platform, artifact) in raw_artifacts.0 {
            let artifact = artifact.unwrap_or_default();
            let artifact = Artifact {
                file: artifact.file.map(|value| value.0).unwrap_or_default(),
                sha256: artifact.sha256.map(|value| value.0).unwrap_or_default(),
            };
            if platform.trim().is_empty()
                || artifact.file.trim().is_empty()
                || !is_sha256(&artifact.sha256)
            {
                bail!("artifacts.{platform}: give the file and its 64-character SHA-256");
            }
            artifacts.insert(platform, artifact);
        }
    }

    let artifact_count = artifacts.len();
    let mut raw_nodes: BTreeMap<String, RawNode> = raw_nodes
        .0
        .into_iter()
        .map(|(name, node)| (name, node.unwrap_or_default()))
        .collect();
    let mut names: Vec<String> = raw_nodes.keys().cloned().collect();
    names.sort();
    let mut nodes = BTreeMap::new();
    let mut used_ports: BTreeMap<u16, String> = BTreeMap::new();
    for node_name in names {
        let raw_node = raw_nodes.remove(&node_name).expect("collected key");
        if !machine_name().is_match(&node_name) || machine_terminal_id().is_match(&node_name) {
            bail!(
                "nodes.{node_name}: use a Herdr machine name of 1–32 lowercase letters, digits, dots, hyphens or underscores, distinct from a terminal ID"
            );
        }
        let ssh = raw_node.ssh.map(|value| value.0).unwrap_or_default();
        if !ssh.is_empty() {
            validate_ssh_target(&ssh).map_err(|e| anyhow!("nodes.{node_name}.ssh: {e}"))?;
        }

        let command = raw_node
            .command
            .as_ref()
            .map(|values| {
                values
                    .iter()
                    .map(|value| value.0.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if raw_node.command.is_some() && (command.is_empty() || command[0].trim().is_empty()) {
            bail!("nodes.{node_name}.command: expected a nonempty executable and its arguments");
        }
        for argument in &command {
            if argument.contains('\0') {
                bail!("nodes.{node_name}.command: argument contains NUL");
            }
        }
        if let Some(executable) = command.first() {
            if !executable.starts_with('/') {
                let entry = clean_path(executable);
                if artifact_count == 0 || entry == "." || entry == ".." || entry.starts_with("../")
                {
                    bail!(
                        "nodes.{node_name}.command: use an absolute remote path or an executable inside a declared artifact"
                    );
                }
            }
        }

        let env = raw_node.env.map(|entries| {
            entries
                .0
                .into_iter()
                .map(|(key, value)| (key, value.0))
                .collect::<BTreeMap<_, _>>()
        });
        if let Some(env) = &env {
            for (key, value) in env {
                if !env_name().is_match(key) || value.contains('\0') {
                    bail!("nodes.{node_name}.env: invalid environment entry {key:?}");
                }
            }
        }

        let ports = match raw_node.ports {
            Some(specs) => {
                let mut parsed = Vec::with_capacity(specs.len());
                for spec in specs {
                    let Some((left, right)) = spec.0.split_once(':') else {
                        bail!(
                            "nodes.{node_name}.ports: expected a local:remote TCP port pair, got {:?}",
                            spec.0
                        );
                    };
                    let (Some(local), Some(remote)) = (parse_port(left), parse_port(right)) else {
                        bail!(
                            "nodes.{node_name}.ports: expected a local:remote TCP port pair, got {:?}",
                            spec.0
                        );
                    };
                    if local == 0 || remote == 0 {
                        bail!(
                            "nodes.{node_name}.ports: expected a local:remote TCP port pair, got {:?}",
                            spec.0
                        );
                    }
                    if let Some(previous) = used_ports.get(&local) {
                        bail!("local port {local} requested twice ({previous}, {node_name})");
                    }
                    used_ports.insert(local, node_name.clone());
                    parsed.push(Port::new(local as i32, remote as i32));
                }
                Some(parsed)
            }
            None => None,
        };
        let has_ports = ports.as_ref().is_some_and(|ports| !ports.is_empty());
        if (!command.is_empty() || has_ports) && name.is_empty() {
            bail!("set a project name when declaring commands or ports");
        }
        nodes.insert(
            node_name,
            Node {
                ssh,
                command,
                env,
                ports,
            },
        );
    }

    Ok(Config {
        name,
        dir: dir.to_string_lossy().into_owned(),
        nodes,
        artifacts,
    })
}

fn parse_port(text: &str) -> Option<u16> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<u16>().ok()
}

/// Go's path.Clean semantics for the remote POSIX path.
pub(crate) fn clean_path(path: &str) -> String {
    let rooted = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if let Some(last) = parts.last() {
                    if *last != ".." {
                        parts.pop();
                    } else if !rooted {
                        parts.push("..");
                    }
                } else if !rooted {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if rooted {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    fn write_manifest(dir: &TempDir, body: &str) -> std::path::PathBuf {
        let path = dir.path().join("herdr-compose.yml");
        let mut file = File::create(&path).unwrap();
        file.write_all(body.as_bytes()).unwrap();
        path
    }

    #[test]
    fn reads_demo_manifest() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let cfg = read_config(&root.join("demo/herdr-compose.yml")).unwrap();
        assert_eq!(cfg.name, "herdr-compose-demo");
        assert_eq!(cfg.nodes.len(), 1);
        let node = &cfg.nodes["pclab2"];
        assert_eq!(node.command.len(), 3);
        let ports = node.ports.as_ref().unwrap();
        assert_eq!(ports[0].local, 18081);
        assert_eq!(ports[0].remote, 19081);
        assert_eq!(cfg.dir, root.join("demo").to_string_lossy());
    }

    #[test]
    fn reads_peri_sandbox_sample() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        for relative in ["herdr-compose.yml", "demo/peri-sandbox/herdr-compose.yml"] {
            let cfg = read_config(&root.join(relative)).unwrap();
            assert_eq!(cfg.name, "peri-sandbox", "{relative}");
            assert_eq!(cfg.nodes.len(), 2, "{relative}");
            let a = &cfg.nodes["box-a"];
            assert_eq!(
                a.command,
                vec![
                    "/opt/peri/bin/peri-sandbox".to_string(),
                    "serve".to_string()
                ]
            );
            let env = a.env.as_ref().expect("box-a env");
            assert_eq!(env["PERI_SANDBOX_NODE_ID"], "box-a");
            assert_eq!(env["PERI_SWARM_BUN_TOKEN"], "replace-worker-a-token");
            assert_eq!(
                env["PERI_SWARM_SANDBOXES_ROOT"],
                "/var/lib/peri/sandboxes-box-a"
            );
            let ports = a.ports.as_ref().unwrap();
            assert_eq!(ports[0].local, 18081);
            assert_eq!(ports[0].remote, 8081);
            let b = &cfg.nodes["box-b"];
            assert_eq!(b.ports.as_ref().unwrap()[0].local, 18082);
            assert_eq!(b.ports.as_ref().unwrap()[0].remote, 8081);
            assert_eq!(
                b.env.as_ref().unwrap()["PERI_SANDBOX_NODE_ID"],
                "box-b"
            );
        }
    }

    #[test]
    fn rejects_invalid_manifests() {
        let cases = [
            (
                "reserved terminal address",
                "version: 1\nnodes: {t7: {}}\n",
            ),
            (
                "top-level command",
                "version: 1\ncommand: [/bin/server]\nnodes: {}\n",
            ),
            (
                "missing project",
                "version: 1\nnodes: {box-a: {ports: ['1001:80']}}\n",
            ),
            (
                "repeated local port",
                "version: 1\nname: demo\nnodes: {a: {ports: ['1001:80']}, b: {ports: ['1001:81']}}\n",
            ),
            (
                "invalid remote port",
                "version: 1\nname: demo\nnodes: {a: {ports: ['1001:65536']}}\n",
            ),
            (
                "two documents",
                "version: 1\nnodes: {}\n---\nversion: 1\nnodes: {}\n",
            ),
            ("repeated node", "version: 1\nnodes: {a: {}, a: {}}\n"),
            ("empty command", "version: 1\nname: x\nnodes: {a: {command: []}}\n"),
            (
                "relative unbundled executable",
                "version: 1\nname: demo\nnodes: {a: {command: [bin/server]}}\n",
            ),
            (
                "invalid credential",
                "version: 1\nnodes: {a: {ssh: 'ssh://user:password@example.invalid'}}\n",
            ),
            (
                "unknown nested field",
                "version: 1\nnodes: {a: {bogus: 1}}\n",
            ),
            (
                "unknown artifact field",
                "version: 1\nartifacts: {linux-amd64: {file: x, sha256: x, extra: 1}}\nnodes: {}\n",
            ),
            ("invalid version", "version: 2\nnodes: {}\n"),
            ("missing nodes", "version: 1\nname: demo\n"),
            (
                "invalid environment",
                "version: 1\nname: demo\nnodes: {a: {command: [/bin/x], env: {'bad-name': x}}}\n",
            ),
            (
                "invalid artifact digest",
                "version: 1\nartifacts: {linux-amd64: {file: x, sha256: abc}}\nnodes: {}\n",
            ),
            (
                "unsafe relative executable",
                "version: 1\nname: demo\nartifacts: {linux-amd64: {file: x, sha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef}}\nnodes: {a: {command: ['../server']}}\n",
            ),
            (
                "invalid project name",
                "version: 1\nname: ' demo '\nnodes: {}\n",
            ),
            (
                "duplicate nested field",
                "version: 1\nnodes: {a: {ssh: host, ssh: host}}\n",
            ),
            (
                "null artifact entry",
                "version: 1\nartifacts: {linux-amd64: null}\nnodes: {}\n",
            ),
        ];
        let dir = TempDir::new().unwrap();
        for (name, body) in cases {
            let path = write_manifest(&dir, body);
            assert!(
                read_config(&path).is_err(),
                "expected invalid manifest: {name}"
            );
        }
    }

    #[test]
    fn accepts_null_node_value() {
        let dir = TempDir::new().unwrap();
        let path = write_manifest(&dir, "version: 1\nnodes: {a: null}\n");
        let cfg = read_config(&path).unwrap();
        assert_eq!(cfg.nodes.len(), 1);
        assert!(cfg.nodes["a"].command.is_empty());
    }

    #[test]
    fn machine_only_yaml() {
        let dir = TempDir::new().unwrap();
        let path = write_manifest(
            &dir,
            "version: 1\nnodes:\n  box-a:\n    ssh: kk@example.invalid\n  box-b: {}\n",
        );
        let cfg = read_config(&path).unwrap();
        assert_eq!(cfg.name, "");
        assert_eq!(cfg.nodes.len(), 2);
        assert_eq!(cfg.nodes["box-a"].ssh, "kk@example.invalid");
        assert!(cfg
            .dir
            .ends_with(dir.path().file_name().unwrap().to_string_lossy().as_ref()));
    }

    #[test]
    fn scalar_values_coerce_to_strings() {
        let dir = TempDir::new().unwrap();
        let path = write_manifest(
            &dir,
            "version: 1\nname: 123\nartifacts: {linux-amd64: {file: bin/x, sha256: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa}}\nnodes: {a: {command: [123], env: {A: 1, B: true, C: null}}}\n",
        );
        let cfg = read_config(&path).unwrap();
        assert_eq!(cfg.name, "123");
        assert_eq!(cfg.nodes["a"].command, vec!["123".to_string()]);
        let env = cfg.nodes["a"].env.as_ref().unwrap();
        assert_eq!(env["A"], "1");
        assert_eq!(env["B"], "true");
        assert_eq!(env["C"], "");
    }

    #[test]
    fn relative_command_requires_artifact() {
        let dir = TempDir::new().unwrap();
        let digest = "a".repeat(64);
        let path = write_manifest(
            &dir,
            &format!(
                "version: 1\nname: demo\nartifacts: {{linux-amd64: {{file: bin/x, sha256: {digest}}}}}\nnodes: {{a: {{command: [bin/server]}}}}\n"
            ),
        );
        let cfg = read_config(&path).unwrap();
        assert_eq!(cfg.nodes["a"].command, vec!["bin/server".to_string()]);
    }

    #[test]
    fn go_path_clean_cases() {
        assert_eq!(clean_path("bin/server"), "bin/server");
        assert_eq!(clean_path("./bin//server"), "bin/server");
        assert_eq!(clean_path("a/../b"), "b");
        assert_eq!(clean_path("../server"), "../server");
        assert_eq!(clean_path(".."), "..");
        assert_eq!(clean_path("."), ".");
        assert_eq!(clean_path("/"), "/");
    }
}
