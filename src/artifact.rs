use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::path::PathBuf;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use tar::Archive;
use tempfile::{Builder, NamedTempFile};

use crate::config::clean_path;
use crate::types::{Config, Core, Node, StageArtifact};

const CHUNK_SIZE: usize = 1 << 20;

pub(crate) fn safe_member(name: &str) -> bool {
    if name.is_empty() || name.starts_with('/') || name.contains('\\') {
        return false;
    }
    let cleaned = clean_path(name);
    cleaned != ".." && !cleaned.starts_with("../")
}

struct Member {
    name: String,
    file: NamedTempFile,
    hash: String,
    size: u64,
    mode: u64,
}

pub async fn stage_artifact(
    core: &dyn Core,
    cfg: &Config,
    node: &Node,
    machine: &str,
) -> Result<(Vec<String>, String)> {
    let mut argv = node.command.clone();
    if argv.is_empty() || argv[0].starts_with('/') {
        return Ok((argv, String::new()));
    }
    if !safe_member(&argv[0]) {
        bail!("unsafe executable");
    }

    let uname = core
        .exec(machine, &["uname".to_string(), "-sm".to_string()])
        .await?;
    let uname = String::from_utf8_lossy(&uname);
    let fields: Vec<&str> = uname.split_whitespace().collect();
    if fields.len() != 2 {
        bail!("invalid platform");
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
        .ok_or_else(|| anyhow!("artifact platform unavailable"))?;
    let mut artifact_file = PathBuf::from(&artifact.file);
    if !artifact_file.is_absolute() {
        artifact_file = PathBuf::from(&cfg.dir).join(artifact_file);
    }
    let data = fs::read(&artifact_file)
        .with_context(|| format!("read artifact {}", artifact_file.display()))?;
    let digest = hex::encode(Sha256::digest(&data));
    if !digest.eq_ignore_ascii_case(&artifact.sha256) {
        bail!("artifact SHA256 mismatch");
    }

    let (spool, members, executable) = {
        let reader: Box<dyn Read> = if data.len() > 2 && data[0] == 0x1f && data[1] == 0x8b {
            Box::new(GzDecoder::new(Cursor::new(data)))
        } else {
            Box::new(Cursor::new(data))
        };
        let spool = Builder::new()
            .prefix("herdr-compose-artifact-")
            .tempdir()
            .context("create artifact spool")?;
        let mut members = Vec::new();
        let mut seen = BTreeSet::new();
        let mut executable = false;
        let mut archive = Archive::new(reader);
        for entry in archive.entries()? {
            let mut entry = entry?;
            let raw_name = entry
                .path()?
                .to_str()
                .ok_or_else(|| anyhow!("unsafe member"))?
                .to_string();
            if !safe_member(&raw_name) {
                bail!("unsafe member");
            }
            let name = clean_path(&raw_name);
            if name == ".complete" || name.starts_with(".complete/") || !seen.insert(name.clone()) {
                bail!("reserved or duplicate archive path {name:?}");
            }
            let entry_type = entry.header().entry_type();
            if entry_type.is_dir() {
                continue;
            }
            if !entry_type.is_file() {
                bail!("archive links and special files unsupported");
            }
            let mode = u64::from(entry.header().mode()?);
            let mut local = NamedTempFile::new_in(spool.path())?;
            let mut hasher = Sha256::new();
            let mut size = 0u64;
            let mut buffer = [0u8; 64 * 1024];
            loop {
                let read = entry.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                local.write_all(&buffer[..read])?;
                hasher.update(&buffer[..read]);
                size += read as u64;
            }
            local.flush()?;
            if name == clean_path(&argv[0]) && mode & 0o111 != 0 {
                executable = true;
            }
            members.push(Member {
                name,
                file: local,
                hash: hex::encode(hasher.finalize()),
                size,
                mode,
            });
        }
        (spool, members, executable)
    };
    let _spool = spool;
    if !executable {
        bail!("artifact executable missing or not executable: {}", argv[0]);
    }

    let home = core
        .exec(
            machine,
            &[
                "sh".to_string(),
                "-c".to_string(),
                "printf '%s' \"$HOME\"".to_string(),
            ],
        )
        .await?;
    let home = String::from_utf8_lossy(&home);
    if !home.starts_with('/') || home.contains(['\n', '\r']) {
        bail!("invalid remote HOME");
    }
    let base = clean_path(&format!("{home}/.herdr-compose/artifacts/{digest}"));
    let reuse = core
        .exec(
            machine,
            &[
                "sh".to_string(),
                "-c".to_string(),
                "test -f \"$1/.complete\" && test -x \"$1/$2\"".to_string(),
                "herdr-compose".to_string(),
                base.clone(),
                argv[0].clone(),
            ],
        )
        .await;
    if reuse.is_ok() {
        argv[0] = format!("./{}", argv[0]);
        return Ok((argv, base));
    }

    let parent = posix_dir(&base);
    core.exec(machine, &["mkdir".to_string(), "-p".to_string(), parent])
        .await?;
    let temp = core
        .exec(
            machine,
            &[
                "mktemp".to_string(),
                "-d".to_string(),
                format!("{base}.tmp-XXXXXXXXXX"),
            ],
        )
        .await?;
    let stage = String::from_utf8_lossy(&temp).trim().to_string();
    if !stage.starts_with(&format!("{base}.tmp-")) || stage.contains(['\n', '\r']) {
        bail!("invalid staging directory");
    }

    let result = upload_stage(core, machine, &stage, &base, &members).await;
    let _ = core
        .exec(machine, &["rm".to_string(), "-rf".to_string(), stage])
        .await;
    result?;
    argv[0] = format!("./{}", argv[0]);
    Ok((argv, base))
}

async fn upload_stage(
    core: &dyn Core,
    machine: &str,
    stage: &str,
    base: &str,
    members: &[Member],
) -> Result<()> {
    for member in members {
        let path = format!("{stage}/content/{}", member.name);
        core.exec(
            machine,
            &["mkdir".to_string(), "-p".to_string(), posix_dir(&path)],
        )
        .await?;
        let mut local = File::open(member.file.path())?;
        let mut chunks = Vec::new();
        let mut uploaded = 0u64;
        loop {
            let mut buffer = vec![0u8; CHUNK_SIZE];
            let read = local.read(&mut buffer)?;
            let chunk = format!("{stage}/chunk-{}", chunks.len());
            core.write(machine, &chunk, &buffer[..read]).await?;
            chunks.push(chunk);
            uploaded += read as u64;
            if read == 0 || uploaded >= member.size {
                break;
            }
        }
        if uploaded != member.size {
            bail!("artifact member changed while staging");
        }
        let script = "set -eu; dest=$1; hash=$2; mode=$3; shift 3; cat \"$@\" > \"$dest\"; actual=$( (sha256sum \"$dest\" 2>/dev/null || shasum -a 256 \"$dest\") | cut -d ' ' -f 1); [ \"$actual\" = \"$hash\" ]; chmod \"$mode\" \"$dest\"";
        let mut args = vec![
            "sh".to_string(),
            "-c".to_string(),
            script.to_string(),
            "herdr-compose".to_string(),
            path,
            member.hash.clone(),
            format!("{:o}", member.mode & 0o777),
        ];
        args.extend(chunks);
        core.exec(machine, &args).await?;
    }
    core.exec(
        machine,
        &[
            "sh".to_string(),
            "-c".to_string(),
            "set -eu; mkdir -p \"$(dirname \"$2\")\"; touch \"$1/content/.complete\"; if [ ! -d \"$2\" ]; then mv \"$1/content\" \"$2\"; fi".to_string(),
            "herdr-compose".to_string(),
            stage.to_string(),
            base.to_string(),
        ],
    )
    .await?;
    Ok(())
}

fn posix_dir(path: &str) -> String {
    match path.rfind('/') {
        Some(0) => "/".to_string(),
        Some(index) => path[..index].to_string(),
        None => ".".to_string(),
    }
}

pub struct ArtifactStager;

#[async_trait]
impl StageArtifact for ArtifactStager {
    async fn stage(
        &self,
        core: &dyn Core,
        cfg: &Config,
        node: &Node,
        machine: &str,
    ) -> Result<(Vec<String>, String)> {
        stage_artifact(core, cfg, node, machine).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Artifact, Core, Labels, Machine, RunSpec, Terminal};
    use std::collections::BTreeMap;
    use std::io::Write;
    use std::path::Path;
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;

    #[tokio::test]
    async fn preinstalled_artifact_needs_no_core() {
        struct PanicCore;
        #[async_trait]
        impl Core for PanicCore {
            async fn machines(&self) -> Result<Vec<Machine>> {
                panic!("unused")
            }
            async fn register(&self, _name: &str, _target: &str) -> Result<Machine> {
                panic!("unused")
            }
            async fn run(&self, _spec: RunSpec) -> Result<Terminal> {
                panic!("unused")
            }
            async fn terminals(&self, _labels: Option<&Labels>) -> Result<Vec<Terminal>> {
                panic!("unused")
            }
            async fn get(&self, _address: &str) -> Result<Terminal> {
                panic!("unused")
            }
            async fn kill(&self, _address: &str) -> Result<()> {
                panic!("unused")
            }
            async fn doc_get(&self, _name: &str) -> Result<(u64, Option<serde_json::Value>)> {
                panic!("unused")
            }
            async fn doc_set(
                &self,
                _name: &str,
                _version: u64,
                _value: serde_json::Value,
            ) -> Result<()> {
                panic!("unused")
            }
            async fn exec(&self, _on: &str, _argv: &[String]) -> Result<Vec<u8>> {
                panic!("unused")
            }
            async fn write(&self, _on: &str, _path: &str, _data: &[u8]) -> Result<()> {
                panic!("unused")
            }
        }
        let node = Node {
            command: vec!["/opt/service".to_string(), "--flag".to_string()],
            ..Node::default()
        };
        let (argv, cwd) = stage_artifact(&PanicCore, &Config::default(), &node, "node")
            .await
            .unwrap();
        assert_eq!(argv, node.command);
        assert_eq!(cwd, "");
    }

    #[test]
    fn safe_member_rules() {
        for path in ["/etc/passwd", "../x", "a/../../x", "a\\b", ""] {
            assert!(!safe_member(path), "accepted {path:?}");
        }
        assert!(safe_member("bin/service"));
        assert!(safe_member("bin/../bin/service"));
    }

    struct StagingCore {
        home: PathBuf,
        writes: AtomicUsize,
    }

    impl StagingCore {
        fn new(home: &Path) -> Self {
            Self {
                home: home.to_path_buf(),
                writes: AtomicUsize::new(0),
            }
        }

        fn writes(&self) -> usize {
            self.writes.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl Core for StagingCore {
        async fn exec(&self, _on: &str, argv: &[String]) -> Result<Vec<u8>> {
            let output = tokio::process::Command::new(&argv[0])
                .args(&argv[1..])
                .env("HOME", &self.home)
                .output()
                .await?;
            if !output.status.success() {
                bail!(
                    "{}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            Ok(output.stdout)
        }

        async fn write(&self, _on: &str, path: &str, data: &[u8]) -> Result<()> {
            if data.len() > CHUNK_SIZE {
                bail!("oversized chunk");
            }
            self.writes.fetch_add(1, Ordering::SeqCst);
            fs::write(path, data)?;
            Ok(())
        }

        async fn machines(&self) -> Result<Vec<Machine>> {
            bail!("unused")
        }
        async fn register(&self, _name: &str, _target: &str) -> Result<Machine> {
            bail!("unused")
        }
        async fn run(&self, _spec: RunSpec) -> Result<Terminal> {
            bail!("unused")
        }
        async fn terminals(&self, _labels: Option<&Labels>) -> Result<Vec<Terminal>> {
            bail!("unused")
        }
        async fn get(&self, _address: &str) -> Result<Terminal> {
            bail!("unused")
        }
        async fn kill(&self, _address: &str) -> Result<()> {
            bail!("unused")
        }
        async fn doc_get(&self, _name: &str) -> Result<(u64, Option<serde_json::Value>)> {
            bail!("unused")
        }
        async fn doc_set(
            &self,
            _name: &str,
            _version: u64,
            _value: serde_json::Value,
        ) -> Result<()> {
            bail!("unused")
        }
    }

    fn tar_entry_with_type(
        name: &str,
        mode: u32,
        body: &[u8],
        entry_type: u8,
        archive: &mut Vec<u8>,
    ) {
        let mut header = [0u8; 512];
        let name_bytes = name.as_bytes();
        header[..name_bytes.len()].copy_from_slice(name_bytes);
        header[100..108].copy_from_slice(format!("{mode:07o}\0").as_bytes());
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        header[124..136].copy_from_slice(format!("{:011o}\0", body.len()).as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].copy_from_slice(b"        ");
        header[156] = entry_type;
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let checksum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
        header[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());
        archive.extend_from_slice(&header);
        if entry_type == b'0' {
            archive.extend_from_slice(body);
            let padding = (512 - body.len() % 512) % 512;
            archive.extend(std::iter::repeat_n(0u8, padding));
        }
    }

    fn tar_entry(name: &str, mode: u32, body: &[u8], archive: &mut Vec<u8>) {
        tar_entry_with_type(name, mode, body, b'0', archive);
    }

    fn make_tar(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let mut archive = Vec::new();
        for (name, mode, body) in entries {
            tar_entry(name, *mode, body, &mut archive);
        }
        archive.extend(std::iter::repeat_n(0u8, 1024));
        archive
    }

    fn make_symlink_tar(name: &str) -> Vec<u8> {
        let mut archive = Vec::new();
        tar_entry_with_type(name, 0o777, b"", b'2', &mut archive);
        archive.extend(std::iter::repeat_n(0u8, 1024));
        archive
    }

    fn platform() -> String {
        let output = Command::new("uname").arg("-sm").output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        let fields: Vec<&str> = text.split_whitespace().collect();
        let arch = match fields[1] {
            "x86_64" => "amd64",
            "aarch64" | "arm64" => "arm64",
            _ => "",
        };
        format!("{}-{arch}", fields[0].to_lowercase())
    }

    fn artifact_config(dir: &Path, data: &[u8]) -> Config {
        let artifact = Artifact {
            file: "a.tar".to_string(),
            sha256: hex::encode(Sha256::digest(data)),
        };
        Config {
            dir: dir.to_string_lossy().into_owned(),
            artifacts: BTreeMap::from([(platform(), artifact)]),
            ..Config::default()
        }
    }

    #[tokio::test]
    async fn stages_executable_and_reuses_complete_directory() {
        let dir = TempDir::new().unwrap();
        let body = b"#!/bin/sh\nprintf staged\n";
        let archive = make_tar(&[("bin/service", 0o755, body)]);
        fs::write(dir.path().join("a.tar"), &archive).unwrap();
        let core = StagingCore::new(dir.path());
        let cfg = artifact_config(dir.path(), &archive);
        let node = Node {
            command: vec!["bin/service".to_string()],
            ..Node::default()
        };
        let (argv, cwd) = stage_artifact(&core, &cfg, &node, "local").await.unwrap();
        assert_eq!(argv[0], "./bin/service");
        let output = Command::new(&argv[0]).current_dir(&cwd).output().unwrap();
        assert_eq!(output.stdout, b"staged");

        let writes = core.writes();
        let (_, reused_cwd) = stage_artifact(&core, &cfg, &node, "local").await.unwrap();
        assert_eq!(core.writes(), writes);
        assert_eq!(reused_cwd, cwd);

        let mut bad = cfg.clone();
        bad.artifacts.get_mut(&platform()).unwrap().sha256 = "0".repeat(64);
        assert!(stage_artifact(&core, &bad, &node, "local").await.is_err());
    }

    #[tokio::test]
    async fn stages_gzip_archive() {
        let dir = TempDir::new().unwrap();
        let body = b"#!/bin/sh\nprintf gzip\n";
        let tar = make_tar(&[("service", 0o755, body)]);
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&tar).unwrap();
        let archive = encoder.finish().unwrap();
        fs::write(dir.path().join("a.tar"), &archive).unwrap();
        let core = StagingCore::new(dir.path());
        let cfg = artifact_config(dir.path(), &archive);
        let node = Node {
            command: vec!["service".to_string()],
            ..Node::default()
        };
        let (argv, cwd) = stage_artifact(&core, &cfg, &node, "local").await.unwrap();
        let output = Command::new(&argv[0]).current_dir(&cwd).output().unwrap();
        assert_eq!(output.stdout, b"gzip");
    }

    #[tokio::test]
    async fn rejects_invalid_archives_before_upload() {
        let cases = [
            ("unsafe", vec![("../service", 0o755, b"x".as_slice())]),
            ("reserved", vec![(".complete", 0o755, b"x".as_slice())]),
            (
                "duplicate",
                vec![
                    ("service", 0o755, b"x".as_slice()),
                    ("service", 0o755, b"y".as_slice()),
                ],
            ),
            ("not-executable", vec![("service", 0o644, b"x".as_slice())]),
        ];
        for (label, entries) in cases {
            let dir = TempDir::new().unwrap();
            let archive = make_tar(&entries);
            fs::write(dir.path().join("a.tar"), &archive).unwrap();
            let core = StagingCore::new(dir.path());
            let cfg = artifact_config(dir.path(), &archive);
            let node = Node {
                command: vec!["service".to_string()],
                ..Node::default()
            };
            assert!(
                stage_artifact(&core, &cfg, &node, "local").await.is_err(),
                "accepted {label}"
            );
            assert_eq!(core.writes(), 0, "invalid archive uploaded: {label}");
        }
    }

    #[tokio::test]
    async fn rejects_links_and_special_files() {
        let dir = TempDir::new().unwrap();
        let archive = make_symlink_tar("service");
        fs::write(dir.path().join("a.tar"), &archive).unwrap();
        let core = StagingCore::new(dir.path());
        let cfg = artifact_config(dir.path(), &archive);
        let node = Node {
            command: vec!["service".to_string()],
            ..Node::default()
        };
        let error = stage_artifact(&core, &cfg, &node, "local")
            .await
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("archive links and special files unsupported"));
        assert_eq!(core.writes(), 0);
    }

    #[test]
    fn posix_directory_names() {
        assert_eq!(posix_dir("/a/b"), "/a");
        assert_eq!(posix_dir("/a"), "/");
        assert_eq!(posix_dir("/"), "/");
        assert_eq!(posix_dir("a"), ".");
    }

    #[test]
    fn tar_builder_fixture_is_readable() {
        let archive = make_tar(&[("bin/service", 0o755, b"data")]);
        assert_eq!(archive.len(), 512 + 512 + 1024);
        let mut parsed = Archive::new(Cursor::new(archive));
        let mut entries = parsed.entries().unwrap();
        let entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap().to_str().unwrap(), "bin/service");
        assert_eq!(entry.header().mode().unwrap(), 0o755);
    }
}
