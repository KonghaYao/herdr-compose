mod common;

use std::collections::BTreeMap;
use std::fs;

use herdr_board::config::{parse_duration, Connections, Manifest, Permissions};
use tempfile::TempDir;

#[test]
fn valid_manifest_defaults_and_agent_selection() {
    let config = Manifest::parse(common::manifest()).unwrap();
    assert_eq!(config.poll.default_wait.0, std::time::Duration::ZERO);
    assert_eq!(config.poll.page_limit, 100);
    assert_eq!(config.select_agent(None).unwrap().0, "scout");
    assert!(config.select_agent(Some("unknown")).is_err());
    let mut multiple = config.clone();
    multiple
        .agents
        .insert("builder".into(), config.agents["scout"].clone());
    assert!(multiple.select_agent(None).is_err());
}

#[test]
fn unknown_fields_are_rejected_at_every_level() {
    for input in [
        format!("{}delivery: true\n", common::manifest()),
        common::manifest().replace("  mode: external", "  mode: external\n  delivery: true"),
        common::manifest().replace(
            "    profile: test-agent",
            "    profile: test-agent\n    prompt: secret",
        ),
        format!("{}poll:\n  notify: true\n", common::manifest()),
    ] {
        assert!(Manifest::parse(&input).is_err());
    }
    let dir = TempDir::new().unwrap();
    for input in [
        "version: 1\nextra: true\nconnections: {}\n",
        "version: 1\nconnections:\n  shared:\n    url: https://example.com\n    token_env: TEST\n    extra: true\n",
    ] {
        let path = dir.path().join("connections.yml");
        fs::write(&path, input).unwrap();
        assert!(Connections::load(&path).is_err());
    }
}

#[test]
fn durations_are_strict_and_bounded() {
    for value in ["0s", "500ms", "2s", "5m", "1h"] {
        assert!(parse_duration(value).is_ok());
    }
    for value in [
        "-1s",
        " 2s",
        "2 s",
        "1.5s",
        "+2s",
        "2",
        "ms",
        "18446744073709551615h",
    ] {
        assert!(parse_duration(value).is_err());
    }
    for poll in [
        "interval: 0s",
        "max_wait: 31s",
        "max_wait: 0s",
        "default_wait: 31s",
        "page_limit: 0",
        "page_limit: 501",
    ] {
        assert!(Manifest::parse(&format!("{}poll:\n  {}\n", common::manifest(), poll)).is_err());
    }
    for setting in [
        "lease_seconds: 29",
        "lease_seconds: 3601",
        "hard_seconds: 59",
        "hard_seconds: 86401",
        "progress_seconds: 29",
        "progress_seconds: 3601",
    ] {
        assert!(Manifest::parse(&common::manifest().replace(
            "  mode: external",
            &format!("  mode: external\n  {setting}")
        ))
        .is_err());
    }
}

#[test]
fn commands_cwd_profiles_and_names_are_validated() {
    for command in [
        "[claude]",
        "[/bin/sh, -c, echo]",
        "[]",
        "['/bin/echo hello']",
    ] {
        let input = common::manifest().replace(
            "    profile: test-agent",
            &format!("    profile: test-agent\n    command: {command}"),
        );
        assert!(Manifest::parse(&input).is_err());
    }
    assert!(Manifest::parse(&common::manifest().replace(
        "    profile: test-agent",
        "    profile: test-agent\n    command: [/opt/bin/claude]\n    cwd: /tmp/work"
    ))
    .is_ok());
    assert!(Manifest::parse(&common::manifest().replace(
        "    profile: test-agent",
        "    profile: test-agent\n    cwd: ./work"
    ))
    .is_err());
    for profile in [
        "a",
        "1agent",
        "agent_name",
        "agent+name",
        "abcdefghijklmnopqrstuvwxyzABCDEFG",
    ] {
        assert!(Manifest::parse(&common::manifest().replace("test-agent", profile)).is_err());
    }
    for channel in ["Upper", "a//b", "/a", "a/", "a.b"] {
        assert!(Manifest::parse(
            &common::manifest().replace("channel: team", &format!("channel: {channel}"))
        )
        .is_err());
    }
    for name in ["../team", "Team", "team/name"] {
        assert!(Manifest::parse(
            &common::manifest().replace("name: team", &format!("name: {name}"))
        )
        .is_err());
    }
}

#[test]
fn owners_and_acceptors_are_strict() {
    for owners in ["[owner, owner]", "[owner+profile]", "['']"] {
        assert!(Manifest::parse(&common::manifest().replace("[owner]", owners)).is_err());
    }
    let input = common::manifest().replace(
        "  allowed_owners: [owner]",
        "  allowed_owners: [owner]\n  acceptors: [other]",
    );
    assert!(Manifest::parse(&input).is_err());
    assert!(Manifest::parse(&common::manifest().replace("[owner]", "[]")).is_ok());
}

#[test]
fn connections_sources_urls_and_unknown_alias() {
    let mut connection = common::connection("https://example.com/api/board/");
    assert!(connection.validate().is_ok());
    connection.token_file = Some("/tmp/token".into());
    assert!(connection.validate().is_err());
    connection.token_env = None;
    assert!(connection.validate().is_ok());
    connection.token_file = None;
    assert!(connection.validate().is_err());
    for url in [
        "http://example.com",
        "file:///tmp/board",
        "https://user:password@example.com",
        "https://example.com?a=1",
        "https://example.com/#fragment",
    ] {
        assert!(common::connection(url).validate().is_err());
    }
    for url in [
        "http://127.0.0.1:1234/api/board",
        "http://localhost",
        "http://[::1]:1234",
    ] {
        assert!(common::connection(url).validate().is_ok());
    }
    let mut remote = common::connection("http://example.com");
    remote.allow_insecure = true;
    assert!(remote.validate().is_ok());
    let connections = Connections {
        version: 1,
        connections: BTreeMap::new(),
    };
    assert!(connections.get("missing").is_err());
}

#[test]
fn raw_and_json_token_files_are_private_inputs() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("credential");
    let token = common::token();
    let mut connection = common::connection("https://example.com");
    connection.token_env = None;
    connection.token_file = Some(path.clone());
    for bytes in [
        format!(" {token}\n"),
        serde_json::json!({"token":token}).to_string(),
    ] {
        fs::write(&path, bytes).unwrap();
        assert!(connection.token_from_env(|_| None).is_ok());
    }
    for bytes in ["", "{broken", "{\"token\":12}", "{}"] {
        fs::write(&path, bytes).unwrap();
        assert!(connection.token_from_env(|_| None).is_err());
    }
}

#[test]
fn token_source_precedence_is_deterministic_without_process_env_changes() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("credential");
    let file_token = common::token();
    let configured = common::token();
    let fallback = common::token();
    fs::write(&path, &file_token).unwrap();
    let mut connection = common::connection("https://example.com");
    connection.token_file = Some(path.clone());
    connection.token_env = None;
    assert!(connection
        .token_from_env(|name| (name == "HERDR_BOARD_TOKEN").then(|| fallback.clone()))
        .is_ok());
    fs::remove_file(&path).unwrap();
    assert!(connection
        .token_from_env(|name| (name == "HERDR_BOARD_TOKEN").then(|| fallback.clone()))
        .is_ok());
    assert!(connection.token_from_env(|_| None).is_err());
    connection.token_file = None;
    connection.token_env = Some("CONFIGURED_TOKEN".into());
    assert!(connection
        .token_from_env(|name| match name {
            "CONFIGURED_TOKEN" => Some(configured.clone()),
            "HERDR_BOARD_TOKEN" => Some("invalid\ntoken".into()),
            _ => None,
        })
        .is_ok());
    assert!(connection
        .token_from_env(|name| (name == "HERDR_BOARD_TOKEN").then(|| fallback.clone()))
        .is_ok());
}

#[test]
fn identity_write_guard_refuses_unlisted_principals_and_missing_permissions() {
    use common::{Reply, Server};
    use herdr_board::config::Identity;
    for (owners, permissions, allowed) in [
        ("[]", vec!["read", "post", "label"], false),
        ("[other]", vec!["read", "post", "label"], false),
        ("[owner]", vec!["read"], false),
        ("[owner]", vec!["read", "post"], false),
        ("[owner]", vec!["read", "post", "label"], true),
    ] {
        let server = Server::start(2, move |index, _, url| {
            if index == 0 {
                return Reply::json(200, common::discovery(url));
            }
            let mut me = common::me("owner");
            me["can"]["team"] = serde_json::json!(permissions);
            Reply::json(200, me)
        });
        let manifest = Manifest::parse(&common::manifest().replace("[owner]", owners)).unwrap();
        let (agent, config) = manifest.select_agent(None).unwrap();
        let dir = TempDir::new().unwrap();
        let identity = Identity::resolve(
            dir.path().join("team.yml"),
            manifest,
            agent,
            config,
            &common::client(&server.url),
            dir.path(),
        )
        .unwrap();
        assert_eq!(identity.require_write(&["post", "label"]).is_ok(), allowed);
        server.finish();
    }
}

#[test]
fn scope_signature_is_canonical_and_changes_with_routing() {
    let mut scope = common::scope();
    scope.allowed_owners.push("second".into());
    scope.acceptors.push("owner".into());
    let signature = scope.signature().unwrap();
    scope.allowed_owners.reverse();
    scope.board_url.push('/');
    assert_eq!(signature, scope.signature().unwrap());
    assert_eq!(scope.team_epoch().unwrap().len(), 16);
    scope.channel = "other".into();
    assert_ne!(signature, scope.signature().unwrap());
}

#[test]
fn permissions_use_exact_then_longest_subtree_then_wildcard() {
    let can = BTreeMap::from([
        ("*".into(), vec!["read".into()]),
        ("team/".into(), vec!["post".into()]),
        ("team/sub/".into(), vec!["label".into()]),
        ("team/sub/exact".into(), vec!["manage".into()]),
    ]);
    assert!(Permissions::resolve(&can, "other").read);
    assert!(Permissions::resolve(&can, "team/task").post);
    assert!(Permissions::resolve(&can, "team/sub/task").label);
    let exact = Permissions::resolve(&can, "team/sub/exact");
    assert!(exact.manage && !exact.post && !exact.label && !exact.read);
}
