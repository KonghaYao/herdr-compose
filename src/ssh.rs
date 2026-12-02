use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fs::{self, DirBuilder};
use std::io::Write as _;
use std::net::IpAddr;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use regex::Regex;
use tempfile::{NamedTempFile, TempPath};
use tokio::process::Command;

use crate::tunnel::look_path_in;
use crate::types::PrepareSsh;

fn ssh_name() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9_.-]*$").expect("valid regex"))
}

pub fn validate_ssh_target(target: &str) -> Result<()> {
    parse_ssh_target(target).map(|_| ())
}

/// Parses and validates an SSH destination, returning its URL port if present.
pub(crate) fn parse_ssh_target(target: &str) -> Result<i32> {
    if target.is_empty()
        || target
            .chars()
            .any(|c| matches!(c, '\r' | '\n' | '\t' | ' '))
        || target.starts_with('-')
    {
        bail!("invalid SSH target {target:?}");
    }
    let mut user = String::new();
    let mut host = target.to_string();
    let mut port = 0i32;

    if let Some(rest) = target.strip_prefix("ssh://") {
        if rest.contains('?') || rest.contains('#') {
            bail!("invalid SSH URL");
        }
        let (authority, path) = match rest.find('/') {
            Some(index) => (&rest[..index], &rest[index..]),
            None => (rest, ""),
        };
        if !path.is_empty() {
            bail!("invalid SSH URL");
        }

        let (userinfo, hostport) = match authority.rfind('@') {
            Some(index) => (Some(&authority[..index]), &authority[index + 1..]),
            None => (None, authority),
        };
        if let Some(userinfo) = userinfo {
            if userinfo.contains(':') {
                bail!("passwords are not accepted in SSH URLs");
            }
            user = userinfo.to_string();
            if user.is_empty() {
                bail!("empty SSH user");
            }
        }
        if hostport.is_empty() {
            bail!("invalid SSH URL");
        }
        if hostport.ends_with(':') {
            bail!("empty SSH port");
        }
        if let Some(rest) = hostport.strip_prefix('[') {
            let Some(end) = rest.find(']') else {
                bail!("invalid IPv6 brackets");
            };
            host = rest[..end].to_string();
            let after = &rest[end + 1..];
            if !after.is_empty() {
                let Some(port_text) = after.strip_prefix(':') else {
                    bail!("invalid SSH URL");
                };
                port = parse_ssh_port(port_text)?;
            }
        } else if let Some(index) = hostport.rfind(':') {
            host = hostport[..index].to_string();
            port = parse_ssh_port(&hostport[index + 1..])?;
        } else {
            host = hostport.to_string();
        }
    } else if let Some(index) = target.rfind('@') {
        user = target[..index].to_string();
        host = target[index + 1..].to_string();
        if user.is_empty() {
            bail!("empty SSH user");
        }
    }

    if host.starts_with('[') || host.ends_with(']') {
        let (Some(inner), true) = (host.strip_prefix('['), host.ends_with(']')) else {
            bail!("invalid IPv6 brackets");
        };
        let inner = &inner[..inner.len() - 1];
        if inner.parse::<IpAddr>().is_err() {
            bail!("invalid IPv6 address");
        }
        host = inner.to_string();
    }
    if !user.is_empty() && !ssh_name().is_match(&user) {
        bail!("invalid SSH user");
    }
    let is_ip = host.parse::<IpAddr>().is_ok();
    if host.is_empty() || (!is_ip && !ssh_name().is_match(&host)) {
        bail!("invalid SSH host");
    }
    Ok(port)
}

fn parse_ssh_port(text: &str) -> Result<i32> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        bail!("invalid SSH port");
    }
    match text.parse::<u16>() {
        Ok(port) if port >= 1 => Ok(i32::from(port)),
        _ => bail!("invalid SSH port"),
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SshEnv {
    pub home: PathBuf,
    pub path: Option<OsString>,
    pub dev_null: PathBuf,
}

impl SshEnv {
    pub(crate) fn from_process() -> Result<Self> {
        let home = env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .context("HOME is not set")?;
        Ok(Self {
            home: PathBuf::from(home),
            path: env::var_os("PATH"),
            dev_null: PathBuf::from("/dev/null"),
        })
    }

    #[cfg(test)]
    pub(crate) fn new(home: PathBuf, path: OsString) -> Self {
        Self {
            home,
            path: Some(path),
            dev_null: PathBuf::from("/dev/null"),
        }
    }

    fn ssh(&self) -> Result<PathBuf> {
        look_path_in(self.path.as_deref(), "ssh")
            .ok_or_else(|| anyhow!("exec: \"ssh\": executable file not found in $PATH"))
    }

    fn keygen(&self) -> Result<PathBuf> {
        look_path_in(self.path.as_deref(), "ssh-keygen")
            .ok_or_else(|| anyhow!("exec: \"ssh-keygen\": executable file not found in $PATH"))
    }

    fn command(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command.env("HOME", &self.home);
        if let Some(path) = &self.path {
            command.env("PATH", path);
        }
        command
    }
}

pub(crate) async fn ssh_effective_with(
    env: &SshEnv,
    target: &str,
    extra: &[String],
) -> Result<BTreeMap<String, String>> {
    let ssh = env
        .ssh()
        .map_err(|error| anyhow!("resolve SSH target {target}: {error}"))?;
    let mut args: Vec<String> = vec!["-G".to_string()];
    args.extend(extra.iter().cloned());
    args.push("--".to_string());
    args.push(target.to_string());
    let output = env
        .command(&ssh)
        .args(&args)
        .output()
        .await
        .map_err(|error| anyhow!("resolve SSH target {target}: {error}"))?;
    if !output.status.success() {
        bail!("resolve SSH target {target}: {}", output.status);
    }
    let mut values = BTreeMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() > 1 {
            values
                .entry(fields[0].to_string())
                .or_insert_with(|| fields[1..].join(" "));
        }
    }
    Ok(values)
}

pub(crate) fn same_ssh(left: &BTreeMap<String, String>, right: &BTreeMap<String, String>) -> bool {
    left.get("hostname")
        .zip(right.get("hostname"))
        .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
        && left.get("user") == right.get("user")
        && left.get("port") == right.get("port")
}

pub async fn ssh_target_equivalent(a: &str, b: &str) -> Result<bool> {
    validate_ssh_target(a)?;
    validate_ssh_target(b)?;
    let env = SshEnv::from_process()?;
    let left = ssh_effective_with(&env, a, &[]).await?;
    let right = ssh_effective_with(&env, b, &[]).await?;
    Ok(same_ssh(&left, &right))
}

fn public_args(key: &str) -> Vec<String> {
    [
        "-o",
        "BatchMode=yes",
        "-o",
        "PreferredAuthentications=publickey",
        "-o",
        "PasswordAuthentication=no",
        "-o",
        "KbdInteractiveAuthentication=no",
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=none",
        "-o",
        "IdentitiesOnly=yes",
        "-i",
        key,
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

fn shell_ssh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn authorized_keys_install_script(key_type: &str, key_blob: &str, public_key: &str) -> String {
    format!(
        r#"umask 077; mkdir -p "$HOME/.ssh" && touch "$HOME/.ssh/authorized_keys" && chmod 700 "$HOME/.ssh" && chmod 600 "$HOME/.ssh/authorized_keys" && if ! awk -v t={} -v b={} 'function tokens(s,a, i,c,q,esc,n,w) {{ n=0; w=""; q=0; esc=0; for(i=1;i<=length(s);i++){{ c=substr(s,i,1); if(esc){{w=w c;esc=0;continue}} if(c=="\\"){{w=w c;esc=1;continue}} if(c=="\""){{q=!q;w=w c;continue}} if(c ~ /[ \t]/ && !q){{if(w!=""){{a[++n]=w;w=""}}}}else{{w=w c}} }} if(w!="")a[++n]=w; return n }} {{n=tokens($0,a);for(i=1;i<n;i++)if(a[i]==t && a[i+1]==b)found=1}} END {{exit !found}}' "$HOME/.ssh/authorized_keys"; then printf '\n%s\n' {} >> "$HOME/.ssh/authorized_keys"; fi"#,
        shell_ssh_quote(key_type),
        shell_ssh_quote(key_blob),
        shell_ssh_quote(public_key),
    )
}

async fn ssh_run(env: &SshEnv, args: &[String]) -> Result<()> {
    let ssh = env.ssh()?;
    let status = env
        .command(&ssh)
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .await?;
    if !status.success() {
        bail!("{status}");
    }
    Ok(())
}

async fn ssh_keygen_run(env: &SshEnv, args: &[String]) -> Result<()> {
    let keygen = env.keygen()?;
    let status = env
        .command(&keygen)
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .await?;
    if !status.success() {
        bail!("{status}");
    }
    Ok(())
}

pub async fn setup_ssh(target: &str, alias: &str, key: &str, port: i32) -> Result<()> {
    let env = SshEnv::from_process()?;
    setup_ssh_with(&env, target, alias, key, port).await
}

pub(crate) async fn setup_ssh_with(
    env: &SshEnv,
    target: &str,
    alias: &str,
    key: &str,
    port: i32,
) -> Result<()> {
    let url_port = parse_ssh_target(target)?;
    if !(0..=65535).contains(&port) {
        bail!("invalid SSH port");
    }
    let port = if port == 0 { url_port } else { port };
    let mut opts = Vec::new();
    if port != 0 {
        opts.push("-p".to_string());
        opts.push(port.to_string());
    }

    let effective = ssh_effective_with(env, target, &opts).await?;
    let mut alias = alias.to_string();
    if alias.is_empty() {
        alias = effective.get("user").cloned().unwrap_or_default();
    }
    if !ssh_name().is_match(&alias) {
        bail!("invalid SSH alias {alias:?}");
    }

    let existing = ssh_effective_with(env, &alias, &[]).await?;
    let dev_null = env.dev_null.to_string_lossy().into_owned();
    let baseline = ssh_effective_with(env, &alias, &["-F".to_string(), dev_null]).await?;
    let mut configured_alias = !same_ssh(&existing, &baseline);
    if !configured_alias && !same_ssh(&existing, &effective) {
        configured_alias = ssh_explicit_alias_with(env, &alias).await?;
    }
    if configured_alias && !same_ssh(&existing, &effective) {
        bail!("SSH alias {alias} already points to another destination; choose a new alias");
    }

    let dir = env.home.join(".ssh");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .with_context(|| format!("create SSH directory {}", dir.display()))?;
    let config = dir.join("config");
    let old = match fs::read(&config) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error).with_context(|| format!("read {}", config.display())),
    };
    let old_text =
        String::from_utf8(old.clone()).map_err(|_| anyhow!("SSH config is not valid UTF-8"))?;

    let key_name = if key.is_empty() {
        format!("id_ed25519_{alias}")
    } else {
        key.to_string()
    };
    let mut key_path = match key_name.strip_prefix("~/") {
        Some(rest) => env.home.join(rest),
        None => PathBuf::from(&key_name),
    };
    if !key_path.is_absolute() {
        key_path = dir.join(key_path);
    }
    let key_path = key_path.to_string_lossy().into_owned();
    if key_path.contains(['\r', '\n', '"', '%']) {
        bail!("unsupported key path");
    }
    match fs::metadata(&key_path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            ssh_keygen_run(
                env,
                &[
                    "-t".to_string(),
                    "ed25519".to_string(),
                    "-f".to_string(),
                    key_path.clone(),
                    "-N".to_string(),
                    String::new(),
                    "-C".to_string(),
                    alias.clone(),
                ],
            )
            .await?;
        }
        Err(error) => return Err(error).with_context(|| format!("inspect SSH key {key_path}")),
    }

    let verify_file = selected_ssh_config(&dir, &effective, &key_path).await?;
    let verify_path = verify_file.to_string_lossy().into_owned();
    let mut direct = public_args(&key_path);
    direct.push("-F".to_string());
    direct.push(verify_path.clone());
    direct.extend(opts.iter().cloned());
    direct.push("--".to_string());
    direct.push(target.to_string());
    direct.push("true".to_string());
    if ssh_run(env, &direct).await.is_err() {
        let keygen = env.keygen()?;
        let child = env
            .command(&keygen)
            .args(["-y", "-f", &key_path])
            .stdin(Stdio::inherit())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|error| anyhow!("read selected public key: {error}"))?;
        let output = child
            .wait_with_output()
            .await
            .map_err(|error| anyhow!("read selected public key: {error}"))?;
        if !output.status.success() {
            bail!("read selected public key: {}", output.status);
        }
        let public = String::from_utf8_lossy(&output.stdout);
        let fields: Vec<&str> = public.split_whitespace().collect();
        if fields.len() < 2 {
            bail!("invalid public key");
        }
        let pubkey = format!("{} {}", fields[0], fields[1]);
        let install = authorized_keys_install_script(fields[0], fields[1], &pubkey);
        let mut install_args = vec![
            "-o".to_string(),
            "ControlMaster=no".to_string(),
            "-o".to_string(),
            "ControlPath=none".to_string(),
            "-i".to_string(),
            key_path.clone(),
        ];
        install_args.extend(opts.iter().cloned());
        install_args.push("--".to_string());
        install_args.push(target.to_string());
        install_args.push(install);
        ssh_run(env, &install_args)
            .await
            .map_err(|error| anyhow!("install SSH public key: {error}"))?;
        ssh_run(env, &direct)
            .await
            .map_err(|error| anyhow!("selected public key authentication failed: {error}"))?;
    }

    let begin = format!("# herdr-compose begin {alias}\n");
    let end = format!("# herdr-compose end {alias}\n");
    let rest = strip_ssh_block(&old_text, &begin, &end)?;
    let hostname = effective.get("hostname").cloned().unwrap_or_default();
    let user = effective.get("user").cloned().unwrap_or_default();
    let effective_port = effective.get("port").cloned().unwrap_or_default();
    let block = format!(
        "{begin}Host {alias}\n    HostName {hostname}\n    User {user}\n    Port {effective_port}\n    IdentityFile \"{key_path}\"\n    IdentitiesOnly yes\nHost *\n{end}"
    );
    let next = format!("{block}{rest}");

    let mut temp = NamedTempFile::new_in(&dir)
        .with_context(|| format!("create SSH config in {}", dir.display()))?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    temp.write_all(next.as_bytes())?;
    temp.flush()?;
    let temp_path = temp.path().to_string_lossy().into_owned();
    let check = ssh_effective_with(env, &alias, &["-F".to_string(), temp_path.clone()]).await?;
    if !same_ssh(&check, &effective) {
        bail!("candidate SSH alias resolves to a different destination");
    }
    let mut test = public_args(&key_path);
    test.push("-F".to_string());
    test.push(temp_path.clone());
    test.push("--".to_string());
    test.push(alias.clone());
    test.push("true".to_string());
    ssh_run(env, &test)
        .await
        .map_err(|error| anyhow!("verify SSH alias: {error}"))?;

    let current = match fs::read(&config) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error).with_context(|| format!("read {}", config.display())),
    };
    if current != old {
        bail!("SSH config changed during setup; retry");
    }
    temp.persist(&config)
        .map_err(|error| anyhow!("write {}: {}", config.display(), error.error))?;

    let mut final_args = public_args(&key_path);
    final_args.push("--".to_string());
    final_args.push(alias.clone());
    final_args.push("true".to_string());
    if let Err(error) = ssh_run(env, &final_args).await {
        let now = fs::read(&config).unwrap_or_default();
        if now == next.as_bytes() {
            let _ = atomic_ssh_config(&config, &old).await;
        }
        bail!("verify committed SSH alias: {error}");
    }
    Ok(())
}

pub(crate) async fn prepare_node_ssh_with(
    env: &SshEnv,
    alias: &str,
    target: &str,
) -> Result<String> {
    let target = if target.is_empty() { alias } else { target };
    validate_ssh_target(target)?;
    let args = [
        "-o",
        "BatchMode=yes",
        "-o",
        "PreferredAuthentications=publickey",
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=none",
        "--",
        target,
        "true",
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<Vec<_>>();
    if ssh_run(env, &args).await.is_ok() {
        return Ok(target.to_string());
    }
    setup_ssh_with(env, target, alias, "", 0).await?;
    Ok(alias.to_string())
}

pub async fn prepare_node_ssh(alias: &str, target: &str) -> Result<String> {
    let env = SshEnv::from_process()?;
    prepare_node_ssh_with(&env, alias, target).await
}

pub struct NodeSsh;

#[async_trait]
impl PrepareSsh for NodeSsh {
    async fn prepare(&self, alias: &str, target: &str) -> Result<String> {
        prepare_node_ssh(alias, target).await
    }
}

async fn ssh_explicit_alias_with(env: &SshEnv, alias: &str) -> Result<bool> {
    let ssh = env.ssh()?;
    let output = env
        .command(&ssh)
        .args(["-G", "-v", "--", alias])
        .output()
        .await
        .map_err(|error| anyhow!("inspect SSH alias: {error}"))?;
    if !output.status.success() {
        bail!("inspect SSH alias: {}", output.status);
    }
    let mut combined = output.stdout;
    combined.extend_from_slice(&output.stderr);
    let needle = format!("Applying options for {alias}");
    Ok(String::from_utf8_lossy(&combined)
        .lines()
        .any(|line| line.trim().ends_with(&needle)))
}

pub(crate) async fn selected_ssh_config(
    dir: &Path,
    effective: &BTreeMap<String, String>,
    key: &str,
) -> Result<TempPath> {
    let mut temp = NamedTempFile::new_in(dir)
        .with_context(|| format!("create SSH key check in {}", dir.display()))?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    for (name, value) in effective {
        if matches!(name.as_str(), "host" | "identityfile" | "certificatefile") {
            continue;
        }
        writeln!(temp, "{name} {value}")?;
    }
    writeln!(temp, "IdentityFile \"{key}\"")?;
    temp.flush()?;
    Ok(temp.into_temp_path())
}

pub(crate) fn strip_ssh_block(source: &str, begin: &str, end: &str) -> Result<String> {
    let Some(start) = source.find(begin) else {
        return Ok(source.to_string());
    };
    let Some(offset) = source[start + begin.len()..].find(end) else {
        bail!("incomplete managed SSH configuration");
    };
    let tail = start + begin.len() + offset + end.len();
    Ok(format!("{}{}", &source[..start], &source[tail..]))
}

pub(crate) async fn atomic_ssh_config(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut temp = NamedTempFile::new_in(parent)
        .with_context(|| format!("create SSH rollback in {}", parent.display()))?;
    temp.write_all(data)?;
    temp.flush()?;
    temp.persist(path)
        .map_err(|error| anyhow!("write {}: {}", path.display(), error.error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use tempfile::TempDir;

    #[test]
    fn accepts_common_targets() {
        for target in [
            "alice@host",
            "box-a",
            "ssh://alice@[::1]:2222",
            "alice@2001:db8::1",
            "user@[127.0.0.1]",
            "ssh://user@host:2222",
        ] {
            validate_ssh_target(target).unwrap_or_else(|e| panic!("{target}: {e}"));
        }
    }

    #[test]
    fn rejects_invalid_targets() {
        for target in [
            "",
            "-oProxyCommand=bad",
            "user@host\nHost evil",
            "ssh://user:password@host",
            "ssh://a@host:0",
            "ssh://a@host/path",
            "@host",
            "ssh://@host",
            "user:password@host",
            "user@host:22",
            "user@host:",
            "ssh://user@host:",
            "user@*.example",
            "../host",
            "user@host/path",
            "user@host;echo",
            "user@host\u{0}",
            "user@host\u{1b}",
            "-user@host",
            "user@[host]",
            "user@[::1",
            "user@::1]",
            "ssh://user%0Aevil@host",
            "user name@host",
            "ssh://user@host?query",
            "user@",
            "bad user@host",
        ] {
            assert!(
                validate_ssh_target(target).is_err(),
                "expected rejection: {target:?}"
            );
        }
    }

    #[test]
    fn strip_managed_block() {
        let source =
            "# herdr-compose begin a\nHost a\nHost *\n# herdr-compose end a\nInclude custom/*\n";
        let stripped = strip_ssh_block(
            source,
            "# herdr-compose begin a\n",
            "# herdr-compose end a\n",
        )
        .unwrap();
        assert_eq!(stripped, "Include custom/*\n");
        assert_eq!(
            strip_ssh_block(
                "Include x\n",
                "# herdr-compose begin a\n",
                "# herdr-compose end a\n"
            )
            .unwrap(),
            "Include x\n"
        );
        assert!(strip_ssh_block(
            "before\n# herdr-compose begin a\n",
            "# herdr-compose begin a\n",
            "# herdr-compose end a\n"
        )
        .is_err());
    }

    struct Fixture {
        _root: TempDir,
        ssh_dir: PathBuf,
        real_ssh: PathBuf,
        env: SshEnv,
    }

    fn shell_quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }

    fn ssh_fixture() -> Option<Fixture> {
        let process_path = env::var_os("PATH")?;
        let real_ssh = look_path_in(Some(&process_path), "ssh")?;
        look_path_in(Some(&process_path), "ssh-keygen")?;
        let root = TempDir::new().ok()?;
        let home = root.path().join("home");
        let ssh_dir = home.join(".ssh");
        fs::create_dir_all(&ssh_dir).ok()?;
        fs::set_permissions(&ssh_dir, fs::Permissions::from_mode(0o700)).ok()?;
        fs::write(ssh_dir.join("config"), []).ok()?;
        let bin = root.path().join("bin");
        fs::create_dir(&bin).ok()?;
        let config = ssh_dir.join("config");
        let script = format!(
            "#!/bin/sh\nfor arg do\n  if [ \"$arg\" = '-G' ]; then\n    has_f=0\n    for a do [ \"$a\" = '-F' ] && has_f=1; done\n    if [ \"$has_f\" = 0 ]; then set -- -F {} \"$@\"; fi\n    exec {} \"$@\"\n  fi\ndone\nexit 0\n",
            shell_quote(&config.to_string_lossy()),
            shell_quote(&real_ssh.to_string_lossy())
        );
        let wrapper = bin.join("ssh");
        fs::write(&wrapper, script).ok()?;
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).ok()?;
        let mut paths = vec![bin];
        paths.extend(env::split_paths(&process_path));
        let path = env::join_paths(paths).ok()?;
        Some(Fixture {
            ssh_dir,
            real_ssh,
            env: SshEnv::new(home, path),
            _root: root,
        })
    }

    async fn keygen(env: &SshEnv, args: &[&str]) -> Result<()> {
        let keygen = env.keygen()?;
        let status = env
            .command(&keygen)
            .args(args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .await?;
        if !status.success() {
            bail!("{status}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn setup_alias_idempotence_and_conflicts() {
        let Some(fixture) = ssh_fixture() else {
            return;
        };
        let key = fixture.ssh_dir.join("fixture-key");
        keygen(
            &fixture.env,
            &[
                "-q",
                "-t",
                "ed25519",
                "-N",
                "",
                "-f",
                &key.to_string_lossy(),
            ],
        )
        .await
        .unwrap();
        let config = fixture.ssh_dir.join("config");
        let included = fixture.ssh_dir.join("included");
        fs::write(&config, format!("Include {}\n", included.display())).unwrap();
        fs::write(&included, "Host retained\n HostName retained.example\n").unwrap();
        setup_ssh_with(
            &fixture.env,
            "alice@fixture.invalid",
            "fixture",
            &key.to_string_lossy(),
            2222,
        )
        .await
        .unwrap();
        let first = fs::read(&config).unwrap();
        let ca = fixture.ssh_dir.join("fixture-ca");
        keygen(
            &fixture.env,
            &["-q", "-t", "ed25519", "-N", "", "-f", &ca.to_string_lossy()],
        )
        .await
        .unwrap();
        keygen(
            &fixture.env,
            &[
                "-q",
                "-s",
                &ca.to_string_lossy(),
                "-I",
                "fixture",
                "-n",
                "alice",
                &format!("{}.pub", key.display()),
            ],
        )
        .await
        .unwrap();
        setup_ssh_with(
            &fixture.env,
            "alice@fixture.invalid",
            "fixture",
            &key.to_string_lossy(),
            2222,
        )
        .await
        .unwrap();
        let second = fs::read(&config).unwrap();
        assert_eq!(first, second, "SSH config changed on repeat");
        let expected = format!(
            "# herdr-compose begin fixture\nHost fixture\n    HostName fixture.invalid\n    User alice\n    Port 2222\n    IdentityFile \"{}\"\n    IdentitiesOnly yes\nHost *\n# herdr-compose end fixture\nInclude {}\n",
            key.display(),
            included.display()
        );
        assert_eq!(String::from_utf8_lossy(&second), expected);

        fs::write(
            &included,
            "Host owned-alias\n IdentityFile /tmp/existing-user-key\n",
        )
        .unwrap();
        assert!(setup_ssh_with(
            &fixture.env,
            "alice@fixture.invalid",
            "owned-alias",
            &key.to_string_lossy(),
            2222,
        )
        .await
        .is_err());
        assert!(setup_ssh_with(
            &fixture.env,
            "bob@other.invalid",
            "fixture",
            &key.to_string_lossy(),
            2222,
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn selected_config_excludes_unrelated_identities() {
        let Some(fixture) = ssh_fixture() else {
            return;
        };
        let effective = ssh_effective_with(
            &fixture.env,
            "alice@fixture.invalid",
            &["-F".to_string(), "/dev/null".to_string()],
        )
        .await
        .unwrap();
        let mut effective = effective;
        effective.insert(
            "identityfile".to_string(),
            "/unrelated/private-key".to_string(),
        );
        effective.insert("certificatefile".to_string(), "/unrelated/cert".to_string());
        let selected = selected_ssh_config(
            &fixture.ssh_dir,
            &effective,
            &fixture.ssh_dir.join("selected").to_string_lossy(),
        )
        .await
        .unwrap();
        let selected_path = selected.to_string_lossy().into_owned();
        let got = ssh_effective_with(
            &fixture.env,
            "fixture.invalid",
            &["-F".to_string(), selected_path],
        )
        .await
        .unwrap();
        assert!(!got
            .get("identityfile")
            .cloned()
            .unwrap_or_default()
            .contains("unrelated"));
    }

    #[tokio::test]
    async fn setup_installs_key_when_direct_authentication_fails() {
        let Some(fixture) = ssh_fixture() else {
            return;
        };
        let key = fixture.ssh_dir.join("install-key");
        keygen(
            &fixture.env,
            &[
                "-q",
                "-t",
                "ed25519",
                "-N",
                "",
                "-f",
                &key.to_string_lossy(),
            ],
        )
        .await
        .unwrap();
        let marker = fixture._root.path().join("installed");
        let config = fixture.ssh_dir.join("config");
        let wrapper = fixture._root.path().join("bin/ssh");
        let script = format!(
            "#!/bin/sh\nfor arg do\n  if [ \"$arg\" = '-G' ]; then\n    has_f=0\n    for a do [ \"$a\" = '-F' ] && has_f=1; done\n    if [ \"$has_f\" = 0 ]; then set -- -F {} \"$@\"; fi\n    exec {} \"$@\"\n  fi\ndone\ncase \"$*\" in *authorized_keys*) touch {}; exit 0;; esac\nif [ -f {} ]; then exit 0; fi\nexit 1\n",
            shell_quote(&config.to_string_lossy()),
            shell_quote(&fixture.real_ssh.to_string_lossy()),
            shell_quote(&marker.to_string_lossy()),
            shell_quote(&marker.to_string_lossy()),
        );
        fs::write(&wrapper, script).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();

        setup_ssh_with(
            &fixture.env,
            "alice@fixture.invalid",
            "fixture-install",
            &key.to_string_lossy(),
            2222,
        )
        .await
        .unwrap();
        assert!(marker.exists());
        let config_text = fs::read_to_string(&config).unwrap();
        assert!(config_text.contains("Host fixture-install"));
    }

    #[test]
    fn authorized_keys_script_deduplicates() {
        let dir = TempDir::new().unwrap();
        let script = authorized_keys_install_script(
            "ssh-ed25519",
            "AAAATESTKEY",
            "ssh-ed25519 AAAATESTKEY fixture",
        );
        for _ in 0..2 {
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg(&script)
                .env("HOME", dir.path())
                .status()
                .unwrap();
            assert!(status.success());
        }
        let path = dir.path().join(".ssh/authorized_keys");
        let contents = fs::read_to_string(&path).unwrap();
        assert_eq!(contents.matches("AAAATESTKEY").count(), 1, "{contents}");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let other = authorized_keys_install_script(
            "ssh-ed25519",
            "AAAAOTHERKEY",
            "ssh-ed25519 AAAAOTHERKEY fixture",
        );
        assert!(std::process::Command::new("sh")
            .arg("-c")
            .arg(other)
            .env("HOME", dir.path())
            .status()
            .unwrap()
            .success());
        let contents = fs::read_to_string(&path).unwrap();
        assert_eq!(contents.matches("AAAATESTKEY").count(), 1);
        assert_eq!(contents.matches("AAAAOTHERKEY").count(), 1);
    }

    #[tokio::test]
    async fn prepare_node_uses_existing_target() {
        let Some(fixture) = ssh_fixture() else {
            return;
        };
        let prepared = prepare_node_ssh_with(&fixture.env, "fixture", "alice@fixture.invalid")
            .await
            .unwrap();
        assert_eq!(prepared, "alice@fixture.invalid");
    }
}
