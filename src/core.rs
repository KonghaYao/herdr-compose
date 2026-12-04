use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::time::{sleep, timeout};

use crate::types::{Core, Labels, Machine, RunSpec, Terminal};

const CALL_TIMEOUT: Duration = Duration::from_secs(120);
const STDERR_LIMIT: usize = 32 * 1024;

/// Preserves Core's structured error so an unreachable machine cannot
/// accidentally be interpreted as an absent terminal.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RpcError {
    #[serde(default)]
    pub code: i64,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub data: RpcErrorData,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RpcErrorData {
    #[serde(default)]
    pub kind: String,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Core RPC {} ({}): {}",
            self.data.kind, self.code, self.message
        )
    }
}

impl std::error::Error for RpcError {}

/// Reports only the explicit not_found result. A disconnected remote machine is
/// not evidence that its service has stopped.
pub fn is_missing_terminal(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<RpcError>()
        .is_some_and(|error| error.data.kind == "not_found")
}

/// Reports a concurrent document write, which requires re-reading it.
pub fn is_conflict(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<RpcError>()
        .is_some_and(|error| error.data.kind == "conflict")
}

fn is_rpc_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<RpcError>().is_some()
}

/// Finds an explicit override, a bundled sibling, then the system hc.
pub fn resolve_hc() -> Result<String> {
    if let Some(value) = env::var_os("HERDR_COMPOSE_HC") {
        if !value.is_empty() {
            let found = look_path(Path::new(&value)).ok_or_else(|| {
                anyhow!(
                    "HERDR_COMPOSE_HC: exec: {:?}: executable file not found in $PATH",
                    value
                )
            })?;
            return Ok(absolute_string(&found));
        }
    }

    let name = "hc";
    if let Ok(executable) = env::current_exe() {
        let resolved = fs::canonicalize(&executable).unwrap_or(executable);
        if let Some(parent) = resolved.parent() {
            let bundled = parent.join(name);
            if let Some(found) = look_path(&bundled) {
                return Ok(absolute_string(&found));
            }
        }
    }
    let found = look_path(Path::new(name)).ok_or_else(|| {
        anyhow!("hc not found; install Herdr Core or set HERDR_COMPOSE_HC: exec: \"hc\": executable file not found in $PATH")
    })?;
    Ok(absolute_string(&found))
}

fn absolute_string(path: &Path) -> String {
    std::path::absolute(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn look_path(name: &Path) -> Option<PathBuf> {
    if name.components().count() > 1 {
        return is_executable(name).then(|| name.to_path_buf());
    }
    let path = env::var_os("PATH")?;
    for directory in env::split_paths(&path) {
        let candidate = directory.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        fs::metadata(path)
            .map(|metadata| metadata.is_file())
            .unwrap_or(false)
    }
}

#[derive(Clone)]
pub struct HcCore {
    path: String,
}

impl HcCore {
    pub fn new(path: impl Into<String>) -> Self {
        Self { path: path.into() }
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        match timeout(CALL_TIMEOUT, self.exchange(method, params)).await {
            Ok(result) => result,
            Err(_) => bail!("context deadline exceeded"),
        }
    }

    async fn exchange(&self, method: &str, params: Value) -> Result<Value> {
        let mut command = Command::new(&self.path);
        command
            .arg("connect")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .map_err(|error| anyhow!("start hc connect: {error}"))?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let stderr_text = Arc::new(Mutex::new(String::new()));
        let stderr_task = tokio::spawn(read_stderr(stderr, Arc::clone(&stderr_text)));
        let mut reader = BufReader::new(stdout);

        let result = async {
            send(&mut stdin, 1, "hello", json!({"generation": 1})).await?;
            let hello = receive(&mut reader, 1, "hello").await?;
            let generation = hello.get("generation").and_then(Value::as_i64).unwrap_or(0);
            if generation != 1 {
                bail!("unsupported Core protocol generation {generation} (need 1)");
            }
            send(&mut stdin, 2, "rpc.discover", json!({})).await?;
            receive(&mut reader, 2, "rpc.discover").await?;
            send(&mut stdin, 3, method, params).await?;
            receive(&mut reader, 3, method).await
        }
        .await;

        let _ = child.start_kill();
        let _ = child.wait().await;
        drop(stdin);
        let _ = stderr_task.await;
        let stderr = stderr_text
            .lock()
            .map(|text| text.clone())
            .unwrap_or_default();

        result.map_err(|error| {
            if stderr.is_empty() || is_rpc_error(&error) {
                error
            } else {
                anyhow!("{error} ({stderr})")
            }
        })
    }

    async fn wait_for_registration(&self, name: &str) -> Result<Machine> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("wait for registered machine {name}: context deadline exceeded");
            }
            let machines = match timeout(remaining, self.machines()).await {
                Ok(result) => result?,
                Err(_) => {
                    bail!("wait for registered machine {name}: context deadline exceeded")
                }
            };
            for machine in machines {
                if machine.name == name {
                    match machine.state.as_str() {
                        "connected" => return Ok(machine),
                        "needs_login" | "unreachable" => {
                            bail!("registered machine {name} is {}", machine.state)
                        }
                        _ => {}
                    }
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("wait for registered machine {name}: context deadline exceeded");
            }
            sleep(remaining.min(Duration::from_millis(100))).await;
        }
    }
}

async fn send(stdin: &mut ChildStdin, id: u64, method: &str, params: Value) -> Result<()> {
    let request = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    let mut bytes = serde_json::to_vec(&request)?;
    bytes.push(b'\n');
    stdin.write_all(&bytes).await?;
    stdin.flush().await?;
    Ok(())
}

async fn receive(
    reader: &mut BufReader<ChildStdout>,
    expected_id: u64,
    method: &str,
) -> Result<Value> {
    loop {
        let mut line = Vec::new();
        let read = reader
            .read_until(b'\n', &mut line)
            .await
            .map_err(|error| anyhow!("{method} reply: {error}"))?;
        if read == 0 {
            bail!("{method} reply: EOF");
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let response: Value =
            serde_json::from_slice(&line).map_err(|error| anyhow!("{method} reply: {error}"))?;
        let Some(object) = response.as_object() else {
            bail!("{method}: invalid JSON-RPC response");
        };
        match object.get("id") {
            None | Some(Value::Null) => continue,
            Some(Value::Number(id)) if id.as_u64() == Some(expected_id) => {}
            _ => bail!("{method}: invalid JSON-RPC response"),
        }
        if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            bail!("{method}: invalid JSON-RPC response");
        }
        if let Some(error) = object.get("error") {
            if !error.is_null() {
                let error: RpcError = serde_json::from_value(error.clone())
                    .map_err(|_| anyhow!("{method}: invalid JSON-RPC response"))?;
                return Err(error.into());
            }
        }
        return object
            .get("result")
            .cloned()
            .ok_or_else(|| anyhow!("{method}: missing result"));
    }
}

async fn read_stderr(mut stderr: ChildStderr, output: Arc<Mutex<String>>) {
    let mut buffer = [0u8; 4096];
    loop {
        match stderr.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                if let Ok(mut text) = output.lock() {
                    if text.len() < STDERR_LIMIT {
                        let take = (STDERR_LIMIT - text.len()).min(read);
                        text.push_str(&String::from_utf8_lossy(&buffer[..take]));
                    }
                }
            }
        }
    }
}

#[async_trait]
impl Core for HcCore {
    async fn machines(&self) -> Result<Vec<Machine>> {
        let result = self.call("machine.list", json!({})).await?;
        match result.get("machines") {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(value) => Ok(serde_json::from_value(value.clone())?),
        }
    }

    async fn register(&self, name: &str, target: &str) -> Result<Machine> {
        // Verify the protocol before invoking upstream's install/bootstrap workflow.
        self.machines().await?;
        let mut command = Command::new(&self.path);
        command
            .args([
                "--json",
                "machine",
                "add",
                target,
                "--name",
                name,
                "--install",
            ])
            .kill_on_drop(true);
        let output = command
            .output()
            .await
            .map_err(|error| anyhow!("register {name}: {error}"))?;
        if !output.status.success() {
            let stdout = truncate(&output.stdout);
            let stderr = truncate(&output.stderr);
            bail!(
                "register {name}: {}: {} {}",
                output.status,
                String::from_utf8_lossy(stdout),
                String::from_utf8_lossy(stderr)
            );
        }
        self.wait_for_registration(name).await
    }

    async fn run(&self, spec: RunSpec) -> Result<Terminal> {
        let mut params = json!({
            "argv": spec.argv,
            "wait": false,
            "no_parent": true,
            "keep": false,
        });
        let object = params.as_object_mut().expect("object");
        if !spec.on.is_empty() {
            object.insert("on".to_string(), Value::String(spec.on));
        }
        if let Some(env) = spec.env {
            object.insert("env".to_string(), serde_json::to_value(env)?);
        }
        if let Some(labels) = spec.labels {
            object.insert("labels".to_string(), serde_json::to_value(labels)?);
        }
        if !spec.cwd.is_empty() {
            object.insert("cwd".to_string(), Value::String(spec.cwd));
        }
        if !spec.name.is_empty() {
            object.insert("name".to_string(), Value::String(spec.name));
        }
        let result = self.call("terminal.run", params).await?;
        Ok(serde_json::from_value(result)?)
    }

    async fn terminals(&self, labels: Option<&Labels>) -> Result<Vec<Terminal>> {
        let mut params = json!({"all": false});
        if let Some(labels) = labels {
            params
                .as_object_mut()
                .expect("object")
                .insert("labels".to_string(), serde_json::to_value(labels)?);
        }
        let result = self.call("terminal.list", params).await?;
        match result.get("terminals") {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(value) => Ok(serde_json::from_value(value.clone())?),
        }
    }

    async fn get(&self, address: &str) -> Result<Terminal> {
        let result = self
            .call("terminal.get", json!({"terminal": address}))
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    async fn kill(&self, address: &str) -> Result<()> {
        self.call("terminal.kill", json!({"terminal": address}))
            .await
            .map(|_| ())
    }

    async fn doc_get(&self, name: &str) -> Result<(u64, Option<Value>)> {
        let result = self.call("doc.get", json!({"name": name})).await?;
        let version = result.get("version").and_then(Value::as_u64).unwrap_or(0);
        let value = match result.get("value") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.clone()),
        };
        Ok((version, value))
    }

    async fn doc_set(&self, name: &str, version: u64, value: Value) -> Result<()> {
        self.call(
            "doc.set",
            json!({"name": name, "version": version, "value": value}),
        )
        .await
        .map(|_| ())
    }

    async fn exec(&self, on: &str, argv: &[String]) -> Result<Vec<u8>> {
        let mut params = json!({"argv": argv});
        if !on.is_empty() {
            params
                .as_object_mut()
                .expect("object")
                .insert("on".to_string(), Value::String(on.to_string()));
        }
        let result = self.call("machine.exec", params).await?;
        let code = result.get("code").and_then(Value::as_i64);
        let signal = result.get("signal").and_then(Value::as_i64);
        let stdout = result
            .get("stdout")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let stderr = result
            .get("stderr")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let timed_out = result
            .get("timed_out")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let truncated = result
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let stdout = BASE64
            .decode(stdout)
            .map_err(|error| anyhow!("decode machine.exec stdout: {error}"))?;
        let stderr = BASE64
            .decode(stderr)
            .map_err(|error| anyhow!("decode machine.exec stderr: {error}"))?;
        if timed_out || truncated || signal.is_some() || code != Some(0) {
            let reason = if timed_out {
                "timed out".to_string()
            } else if truncated {
                "output truncated".to_string()
            } else if let Some(signal) = signal {
                format!("signal {signal}")
            } else if let Some(code) = code {
                format!("exit {code}")
            } else {
                "no exit code".to_string()
            };
            bail!(
                "machine.exec {reason}: {}",
                String::from_utf8_lossy(&stderr).trim()
            );
        }
        Ok(stdout)
    }

    async fn write(&self, on: &str, path: &str, data: &[u8]) -> Result<()> {
        if data.len() > 8 * 1024 * 1024 {
            bail!("file.write exceeds Core's 8 MiB limit");
        }
        let mut params = json!({"path": path, "data": BASE64.encode(data)});
        if !on.is_empty() {
            params
                .as_object_mut()
                .expect("object")
                .insert("on".to_string(), Value::String(on.to_string()));
        }
        self.call("file.write", params).await.map(|_| ())
    }
}

fn truncate(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.len().min(STDERR_LIMIT)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    fn install_fixture(dir: &TempDir, script: &str) -> String {
        let path = dir.path().join("hc");
        let temporary = dir.path().join("hc.tmp");
        let mut file = fs::File::create(&temporary).unwrap();
        file.write_all(script.as_bytes()).unwrap();
        file.sync_all().unwrap();
        file.set_permissions(fs::Permissions::from_mode(0o700))
            .unwrap();
        drop(file);
        // Publish the complete executable atomically: exec never observes a
        // file that is still open for writing.
        fs::rename(&temporary, &path).unwrap();
        path.to_string_lossy().into_owned()
    }

    const FIXTURE: &str = r#"#!/bin/sh
log="@LOG@"
state="@STATE@"
mode="@MODE@"
if [ "$1" = "--json" ] && [ "$2" = "machine" ] && [ "$3" = "add" ]; then
  printf 'machine add %s\n' "$4" >> "$log"
  printf 0 > "$state"
  printf '{"id":"machine-a","name":"node-a","target":"node-a","state":"connected"}\n'
  exit 0
fi
if [ "$1" != "connect" ]; then exit 2; fi
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$log"
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  case "$method" in
    hello) printf '{"jsonrpc":"2.0","method":"notice","params":{}}\n'; printf '{"jsonrpc":"2.0","id":%s,"result":{"generation":1}}\n' "$id" ;;
    rpc.discover) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
    machine.list)
      if [ -f "$state" ]; then
        if [ "$(cat "$state")" = "0" ]; then st=connecting; printf 1 > "$state"; else st=connected; fi
        printf '{"jsonrpc":"2.0","id":%s,"result":{"machines":[{"id":"machine-a","name":"node-a","target":"node-a","state":"%s"}]}}\n' "$id" "$st"
      else
        printf '{"jsonrpc":"2.0","id":%s,"result":{"machines":[]}}\n' "$id"
      fi ;;
    terminal.run) printf '{"jsonrpc":"2.0","id":%s,"result":{"address":"a/t1","state":"live","labels":{},"argv":["/opt/app","one two"]}}\n' "$id" ;;
    terminal.list) printf '{"jsonrpc":"2.0","id":%s,"result":{"terminals":[{"address":"a/t1","state":"live","labels":{"role":"service"}}]}}\n' "$id" ;;
    terminal.get)
      if [ "$mode" = "missing" ]; then
        printf 'stderr noise\n' >&2
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"not_found","data":{"kind":"not_found"}}}\n' "$id"
      elif [ "$mode" = "unavailable" ]; then
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"unavailable","data":{"kind":"unavailable"}}}\n' "$id"
      elif [ "$mode" = "blocked" ]; then
        sleep 2
        printf '{"jsonrpc":"2.0","id":%s,"result":{"address":"a/t1","state":"finished"}}\n' "$id"
      else
        printf '{"jsonrpc":"2.0","id":%s,"result":{"address":"a/t1","state":"finished"}}\n' "$id"
      fi ;;
    terminal.kill) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
    doc.get) printf '{"jsonrpc":"2.0","id":%s,"result":{"version":3,"value":{"slot":8}}}\n' "$id" ;;
    doc.set) printf '{"jsonrpc":"2.0","id":%s,"result":{"version":4}}\n' "$id" ;;
    machine.exec)
      if [ "$mode" = "exit" ]; then code=7; else code=0; fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"code":%s,"stdout":"b2s=","stderr":"","timed_out":false,"truncated":false}}\n' "$id" "$code" ;;
    file.write) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
    *) printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"unsupported","data":{"kind":"unsupported"}}}\n' "$id" ;;
  esac
done
"#;

    fn fixture(dir: &TempDir, mode: &str) -> (HcCore, PathBuf, PathBuf) {
        let log = dir.path().join("log");
        let state = dir.path().join("state");
        let script = FIXTURE
            .replace("@LOG@", log.to_str().unwrap())
            .replace("@STATE@", state.to_str().unwrap())
            .replace("@MODE@", mode);
        let path = install_fixture(dir, &script);
        (HcCore::new(path), log, state)
    }

    fn logged_methods(log: &Path) -> Vec<Value> {
        fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    #[tokio::test]
    async fn core_run_and_documents() {
        let dir = TempDir::new().unwrap();
        let (core, log, _) = fixture(&dir, "normal");
        let terminal = core
            .run(RunSpec {
                on: "a".to_string(),
                argv: vec!["/opt/app".to_string(), "one two".to_string()],
                labels: Some(BTreeMap::from([(
                    "role".to_string(),
                    "service".to_string(),
                )])),
                ..RunSpec::default()
            })
            .await
            .unwrap();
        assert_eq!(terminal.address, "a/t1");
        assert_eq!(terminal.argv[1], "one two");

        let (version, value) = core.doc_get("herdr-compose").await.unwrap();
        assert_eq!(version, 3);
        assert_eq!(value.unwrap()["slot"], 8);
        core.doc_set("herdr-compose", version, json!({"slot": 8}))
            .await
            .unwrap();

        let output = core.exec("a", &["uname".to_string()]).await.unwrap();
        assert_eq!(output, b"ok");
        let terminal = core.get("a/t1").await.unwrap();
        assert_eq!(terminal.state, "finished");
        core.kill("a/t1").await.unwrap();

        let terminals = core
            .terminals(Some(&Labels::from([(
                "role".to_string(),
                "service".to_string(),
            )])))
            .await
            .unwrap();
        assert_eq!(terminals.len(), 1);

        let machines = core.machines().await.unwrap();
        assert!(machines.is_empty());

        core.write("a", "/tmp/x", b"abc").await.unwrap();

        let calls = logged_methods(&log);
        let request = |method: &str| {
            calls
                .iter()
                .find(|call| call["method"] == method)
                .unwrap_or_else(|| panic!("missing {method}"))
        };
        assert_eq!(
            request("terminal.run")["params"],
            json!({
                "argv": ["/opt/app", "one two"],
                "wait": false,
                "no_parent": true,
                "keep": false,
                "on": "a",
                "labels": {"role": "service"},
            })
        );
        assert_eq!(
            request("terminal.list")["params"],
            json!({"all": false, "labels": {"role": "service"}})
        );
        assert_eq!(
            request("doc.set")["params"],
            json!({"name": "herdr-compose", "version": 3, "value": {"slot": 8}})
        );
        assert_eq!(
            request("machine.exec")["params"],
            json!({"argv": ["uname"], "on": "a"})
        );
        assert_eq!(
            request("file.write")["params"],
            json!({"path": "/tmp/x", "data": "YWJj", "on": "a"})
        );
    }

    #[tokio::test]
    async fn core_error_classification() {
        let dir = TempDir::new().unwrap();
        let (core, _, _) = fixture(&dir, "missing");
        let error = core.get("a/t1").await.unwrap_err();
        assert!(is_missing_terminal(&error));

        let dir = TempDir::new().unwrap();
        let (core, _, _) = fixture(&dir, "unavailable");
        let error = core.get("a/t1").await.unwrap_err();
        assert!(!is_missing_terminal(&error));

        let dir = TempDir::new().unwrap();
        let (core, _, _) = fixture(&dir, "exit");
        let error = core.exec("a", &["false".to_string()]).await.unwrap_err();
        assert_eq!(error.to_string(), "machine.exec exit 7: ");
    }

    #[tokio::test]
    async fn core_cancellation_stops_waiting() {
        let dir = TempDir::new().unwrap();
        let (core, _, _) = fixture(&dir, "blocked");
        let start = Instant::now();
        let result = timeout(Duration::from_millis(100), core.get("a/t1")).await;
        assert!(result.is_err());
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn register_waits_for_connected_line() {
        let dir = TempDir::new().unwrap();
        let (core, log, _) = fixture(&dir, "normal");
        let start = Instant::now();
        let machine = core.register("node-a", "node-a").await.unwrap();
        assert_eq!(machine.state, "connected");
        assert_eq!(machine.id, "machine-a");
        assert!(start.elapsed() >= Duration::from_millis(100));
        let log = fs::read_to_string(log).unwrap();
        assert!(log.contains("machine add node-a"));
    }

    #[test]
    fn resolves_explicit_override_only() {
        let dir = TempDir::new().unwrap();
        let path = install_fixture(&dir, "#!/bin/sh\n");
        env::set_var("HERDR_COMPOSE_HC", &path);
        assert_eq!(resolve_hc().unwrap(), path);
        env::set_var("HERDR_COMPOSE_HC", format!("{path}-missing"));
        assert!(resolve_hc().is_err());
        env::remove_var("HERDR_COMPOSE_HC");
    }
}
