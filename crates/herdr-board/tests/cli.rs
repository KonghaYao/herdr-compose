mod common;

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use clap::Parser;
use common::{Reply, Server};
use herdr_board::cli::{self, Cli, GUIDE};
use serde_json::{json, Value};
use tempfile::TempDir;

struct Fixture {
    _dir: TempDir,
    args: Vec<OsString>,
    token: String,
    state_dir: std::path::PathBuf,
}
impl Fixture {
    fn new(url: &str, manifest: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let manifest_path = dir.path().join("team.yml");
        let connections = dir.path().join("connections.yml");
        let credential_file = dir.path().join("credential");
        let state_dir = dir.path().join("state");
        let token = common::token();
        fs::write(&credential_file, json!({"token":token}).to_string()).unwrap();
        fs::write(&manifest_path, manifest).unwrap();
        fs::write(&connections, format!("version: 1\nconnections:\n  shared:\n    url: {url}\n    token_file: {}\n    timeout: 500ms\n", credential_file.display())).unwrap();
        let args = vec![
            OsString::from("herdr-board"),
            "--file".into(),
            manifest_path.into_os_string(),
            "--agent".into(),
            "scout".into(),
            "--connections".into(),
            connections.into_os_string(),
            "--state-dir".into(),
            state_dir.clone().into_os_string(),
        ];
        Self {
            _dir: dir,
            args,
            token,
            state_dir,
        }
    }
    fn run(&self, command: &str, after: bool) -> (u8, Value) {
        let mut args = self.args.clone();
        if after {
            args.insert(1, command.into());
        } else {
            args.push(command.into());
        }
        args.push("--json".into());
        let output = Command::new(env!("CARGO_BIN_EXE_herdr-board"))
            .args(&args[1..])
            .env_remove("HERDR_BOARD_TOKEN")
            .env("HERDR_BOARD_HC", "/nonexistent/herdr-board-test-hc")
            .output()
            .unwrap();
        let exit = output.status.code().unwrap() as u8;
        let stdout = output.stdout;
        let stderr = output.stderr;
        assert!(stderr.is_empty(), "JSON errors must not write stderr");
        let output = String::from_utf8(stdout).unwrap();
        assert!(
            !output.contains(&self.token),
            "CLI output leaked credential"
        );
        assert_eq!(output.lines().count(), 1);
        (exit, serde_json::from_str(&output).unwrap())
    }
}

#[test]
fn whoami_honors_global_flags_before_and_after_and_does_not_create_state() {
    let server = Server::start(4, |index, request, url| {
        if index % 2 == 0 {
            Reply::json(200, common::discovery(url))
        } else {
            assert_eq!(
                request.headers.get("x-board-profile").map(String::as_str),
                Some("test-agent")
            );
            Reply::json(200, common::me("owner"))
        }
    });
    let fixture = Fixture::new(&server.url, common::manifest());
    for after in [false, true] {
        let (exit, value) = fixture.run("whoami", after);
        assert_eq!(exit, 0);
        assert_eq!(value["actor"], "owner+test-agent");
        assert_eq!(value["team"], "team");
        assert_eq!(value["agent"], "scout");
        assert_eq!(value["read_only"], false);
        assert_eq!(value["permissions"]["label"], true);
        assert!(value["manifest"].as_str().unwrap().starts_with('/'));
        assert!(value["state"]
            .as_str()
            .unwrap()
            .starts_with(fixture.state_dir.to_str().unwrap()));
        assert_eq!(value["hc"]["checked"], true);
    }
    assert!(!fixture.state_dir.exists());
    server.finish();
}

#[test]
fn empty_or_unlisted_owner_is_read_only_even_for_own_work_and_doctor_fails() {
    for owners in ["[]", "[another]"] {
        let server = Server::start(5, |index, request, url| {
            if request.path.contains("/tasks?") {
                return Reply::json(200, json!({"tasks":[],"cursor":null}));
            }
            if index % 2 == 0 {
                Reply::json(200, common::discovery(url))
            } else {
                Reply::json(200, common::me("owner"))
            }
        });
        let fixture = Fixture::new(&server.url, &common::manifest().replace("[owner]", owners));
        let (exit, value) = fixture.run("whoami", false);
        assert_eq!(exit, 0);
        assert_eq!(value["read_only"], true);
        assert_eq!(value["can_write"], false);
        let (exit, value) = fixture.run("doctor", true);
        assert_eq!(exit, 1);
        assert_eq!(value["ok"], false);
        assert!(value["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "allowed_owner" && c["status"] == "fail"));
        server.finish();
    }
}

#[test]
fn doctor_success_reports_user_managed_local_service_and_minimal_hc_checks() {
    let server = Server::start(3, |index, request, url| {
        if request.path.contains("/tasks?") {
            return Reply::json(200, json!({"tasks":[],"cursor":null}));
        }
        if index == 0 {
            Reply::json(200, common::discovery(url))
        } else {
            Reply::json(200, common::me("owner"))
        }
    });
    let fixture = Fixture::new(
        &server.url,
        &common::manifest().replace("external", "local"),
    );
    let (exit, value) = fixture.run("doctor", false);
    assert_eq!(exit, 0);
    assert_eq!(value["ok"], true);
    assert!(value["observed_at"].as_str().is_some());
    let checks = value["checks"].as_array().unwrap();
    assert!(checks
        .iter()
        .any(|c| c["name"] == "board_service"
            && c["detail"].as_str().unwrap().contains("user-managed")));
    assert!(checks
        .iter()
        .any(|c| c["name"] == "hc" && c["status"] == "warn"));
    assert!(checks
        .iter()
        .any(|c| c["name"] == "state_writable" && c["status"] == "ok"));
    assert!(
        files_under(&fixture.state_dir).is_empty(),
        "doctor probe must not leave state, cursor or lock files"
    );
    server.finish();
}

fn files_under(path: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                files.extend(files_under(&path));
            } else {
                files.push(path);
            }
        }
    }
    files
}

#[test]
fn doctor_reports_state_probe_failure_for_read_only_directory() {
    let server = Server::start(3, |index, request, url| {
        if request.path.contains("/tasks?") {
            return Reply::json(200, json!({"tasks":[],"cursor":null}));
        }
        if index == 0 {
            Reply::json(200, common::discovery(url))
        } else {
            Reply::json(200, common::me("owner"))
        }
    });
    let fixture = Fixture::new(&server.url, common::manifest());
    let root = fixture._dir.path().to_owned();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).unwrap();
    let (exit, value) = fixture.run("doctor", false);
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(exit, 1);
    assert_eq!(value["ok"], false);
    assert!(value["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|check| { check["name"] == "state_writable" && check["status"] == "fail" }));
    assert!(!value.to_string().contains(&fixture.token));
    server.finish();
}

#[test]
fn doctor_unreachable_is_a_single_json_failure() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/api/board", listener.local_addr().unwrap());
    let fixture = Fixture::new(&url, common::manifest());
    let (exit, value) = fixture.run("doctor", false);
    assert_eq!(exit, 1);
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["code"], "unavailable");
    assert!(value["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["status"] == "fail"));
    drop(listener);
}

#[test]
fn profile_actor_and_stored_scope_mismatch_exit_two() {
    for mode in ["profile", "actor", "scope"] {
        let server = Server::start(2, move |index, _, url| {
            if index == 0 {
                return Reply::json(200, common::discovery(url));
            }
            let mut me = common::me("owner");
            if mode == "profile" {
                me["profile"] = json!("other-profile");
            }
            if mode == "actor" {
                me["actor"] = json!("other+test-agent");
            }
            Reply::json(200, me)
        });
        let fixture = Fixture::new(&server.url, common::manifest());
        if mode == "scope" {
            let mut scope = common::scope();
            scope.board_url = server.url.clone();
            let path = scope.state_path(&fixture.state_dir);
            scope.channel = "other".into();
            let store = herdr_board::state::StateStore::open(path).unwrap();
            store
                .with_lock(&scope, "owner+test-agent", |_| Ok(((), true)))
                .unwrap();
        }
        let (exit, value) = fixture.run("whoami", false);
        assert_eq!(exit, 2);
        assert_eq!(
            value["error"]["code"],
            match mode {
                "profile" => "profile_mismatch",
                "actor" => "identity_mismatch",
                _ => "scope_changed",
            }
        );
        server.finish();
    }
}

#[test]
fn guide_version_and_skeleton_do_not_need_configuration() {
    for (args, expected_exit) in [
        (vec!["herdr-board", "guide"], 0),
        (vec!["herdr-board", "version", "--json"], 0),
        (vec!["herdr-board", "up", "--json"], 2),
        (vec!["herdr-board", "claim", "--json"], 2),
        (vec!["herdr-board", "--help", "--json"], 0),
        (vec!["herdr-board", "-V", "--json"], 0),
    ] {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let exit = cli::run_from(args.iter().map(OsString::from), &mut stdout, &mut stderr);
        assert_eq!(exit, expected_exit);
        assert!(stderr.is_empty());
        let output = String::from_utf8(stdout).unwrap();
        if args.contains(&"guide") {
            assert_eq!(output.trim_end(), GUIDE);
        } else {
            let _: Value = serde_json::from_str(&output).unwrap();
        }
    }
}

#[test]
fn every_declared_command_parses_and_text_allows_hyphens() {
    let cases = [
        vec!["up", "--dry-run"],
        vec!["down"],
        vec!["ps"],
        vec!["show", "n1"],
        vec![
            "run",
            "--kind",
            "investigate",
            "--op",
            "op1",
            "--acceptor",
            "actor",
            "--goal",
            "goal",
            "--independent-review",
            "text",
        ],
        vec![
            "next", "--thread", "id", "--wait", "500ms", "--since", "w1", "--reset",
        ],
        vec!["inbox", "--limit", "10"],
        vec!["read", "n1"],
        vec!["ack", "n1", "--revision", "1", "--receipt", "--op", "op"],
        vec![
            "reply",
            "42",
            "--op",
            "op",
            "--label",
            "key=value",
            "hello",
            "--hyphen",
        ],
        vec!["claim", "42", "--lease", "900"],
        vec!["progress", "42", "--attempt", "a1", "hello", "--hyphen"],
        vec![
            "delegate",
            "42",
            "--attempt",
            "a1",
            "--op",
            "op",
            "--plan",
            "plan.json",
        ],
        vec!["finish", "42", "--attempt", "a1", "--result", "result.json"],
        vec!["block", "42", "--attempt", "a1", "reason"],
        vec!["release", "42", "--attempt", "a1"],
        vec!["fail", "42", "--attempt", "a1", "reason"],
        vec!["cancel", "wait-id"],
        vec![
            "accept",
            "42",
            "--manifest",
            "msg",
            "--digest",
            "sha",
            "--op",
            "op",
        ],
        vec![
            "manifest",
            "42",
            "--body",
            "manifest.json",
            "--supersedes",
            "msg",
            "--op",
            "op",
        ],
    ];
    for case in cases {
        let args = std::iter::once("herdr-board")
            .chain(case)
            .collect::<Vec<_>>();
        assert!(
            Cli::try_parse_from(args).is_ok(),
            "declared CLI command did not parse"
        );
    }
}

#[test]
fn human_errors_go_to_stderr_without_echoing_invalid_arguments() {
    let secret = common::token();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let exit = cli::run_from(
        ["herdr-board", "--unknown", &secret]
            .into_iter()
            .map(OsString::from),
        &mut stdout,
        &mut stderr,
    );
    assert_eq!(exit, 2);
    assert!(stdout.is_empty());
    assert!(
        !String::from_utf8(stderr).unwrap().contains(&secret),
        "usage error leaked argument"
    );
}

#[test]
fn binary_resolves_environment_flags_and_explicit_overrides() {
    let server = Server::start(4, |index, _, url| {
        if index % 2 == 0 {
            Reply::json(200, common::discovery(url))
        } else {
            Reply::json(200, common::me("owner"))
        }
    });
    let fixture = Fixture::new(&server.url, common::manifest());
    for explicit in [false, true] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_herdr-board"));
        command.env("HERDR_BOARD_HC", "/nonexistent/herdr-board-test-hc");
        command.env_remove("HERDR_BOARD_TOKEN");
        if explicit {
            command
                .args(&fixture.args[1..])
                .env("HERDR_BOARD_FILE", "/invalid/environment/path")
                .env("HERDR_BOARD_AGENT", "wrong");
        } else {
            command
                .env("HERDR_BOARD_FILE", &fixture.args[2])
                .env("HERDR_BOARD_AGENT", "scout")
                .env("HERDR_BOARD_CONNECTIONS", &fixture.args[6])
                .env("HERDR_BOARD_STATE_DIR", &fixture.state_dir);
        }
        let output = command.args(["whoami", "--json"]).output().unwrap();
        assert_eq!(output.status.code(), Some(0));
        assert!(output.stderr.is_empty());
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains(&fixture.token),
            "binary output leaked credential"
        );
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["agent"], "scout");
    }
    server.finish();
}

#[test]
fn refusal_and_identity_errors_keep_specific_codes_and_exit_classes() {
    for code in [
        "read_only",
        "forbidden",
        "unauthorized",
        "task_refused",
        "pending_adoption",
    ] {
        let error = herdr_board::cli::CliError::from_error(anyhow::anyhow!("{code}: refused"));
        assert_eq!(error.exit, 1);
        assert_eq!(error.error["code"], code);
    }
    for code in [
        "profile_mismatch",
        "identity_mismatch",
        "scope_changed",
        "schema_changed",
        "wrong_board",
    ] {
        let error = herdr_board::cli::CliError::from_error(anyhow::anyhow!("{code}: changed"));
        assert_eq!(error.exit, 2);
        assert_eq!(error.error["code"], code);
    }
}

#[test]
fn server_echoed_credentials_are_filtered_from_whoami() {
    let token = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let echoed = token.clone();
    let server = Server::start(2, move |index, _, url| {
        if index == 0 {
            return Reply::json(200, common::discovery(url));
        }
        let mut me = common::me("owner");
        me["handle"] = json!(*echoed.lock().unwrap());
        Reply::json(200, me)
    });
    let fixture = Fixture::new(&server.url, common::manifest());
    *token.lock().unwrap() = fixture.token.clone();
    let (exit, value) = fixture.run("whoami", false);
    assert_eq!(exit, 0);
    assert_eq!(value["handle"], "[redacted]");
    server.finish();
}
