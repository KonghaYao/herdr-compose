mod common;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use common::{Reply, Server};
use herdr_board::board::BoardClient;
use herdr_board::config::{Identity, Manifest};
use herdr_board::core::{Core, Terminal};
use herdr_board::handoff;
use herdr_board::poll::Poller;
use serde_json::{json, Value};
use tempfile::TempDir;

fn setup(server: &Server, dir: &TempDir) -> (Identity, BoardClient) {
    let manifest = Manifest::parse(common::manifest()).unwrap();
    let (agent, config) = manifest.select_agent(None).unwrap();
    let client = common::client(&server.url);
    let identity = Identity::resolve(
        dir.path().join("team.yml"),
        manifest,
        agent,
        config,
        &client,
        dir.path(),
    )
    .unwrap();
    (identity, client)
}
fn task(id: &str, state: &str) -> Value {
    let mut message = common::message(id);
    message["task"] = json!({"state":state,"owner":"owner","by":"owner+test-agent","epoch":7,"needs":[],"result":json!({"by":"executor+worker"}).to_string()});
    message
}
fn body() -> Value {
    json!({"version":1,"kind":"manifest","task":"task","supersedes":null,"branches":[],"review":null,"evidence":[],"notes":"fixed evidence"})
}
fn manifest(body: &Value) -> Value {
    let mut message = common::message("manifest");
    message["re"] = json!("task");
    message["labels"] = json!({"herdr.manifest":"1"});
    message["text"] = json!(body.to_string());
    message
}
fn response(message: Value, replies: Vec<Value>) -> Reply {
    Reply::json(
        200,
        json!({"message":message,"replies":replies,"cursor":null}),
    )
}
fn identity_response(index: usize, url: &str) -> Option<Reply> {
    match index {
        0 => Some(Reply::json(200, common::discovery(url))),
        1 => Some(Reply::json(200, common::me("owner"))),
        _ => None,
    }
}

#[test]
fn thread_all_pages_past_default_page_and_does_not_treat_cursor_as_incomplete() {
    let server = Server::start(2, |index, request, _| {
        if index == 0 {
            return response(
                common::message("root"),
                (71..121)
                    .map(|i| common::message(&format!("r{i}")))
                    .collect(),
            );
        }
        assert_eq!(
            request.path,
            "/api/board/messages/root?after=root&limit=500"
        );
        response(
            common::message("root"),
            (0..121)
                .map(|i| common::message(&format!("r{i}")))
                .collect(),
        )
    });
    let thread = common::client(&server.url).thread_all("root").unwrap();
    assert_eq!(thread.replies.len(), 121);
    assert!(thread.replies.iter().any(|m| m.id == "r0"));
    assert!(thread.replies.iter().any(|m| m.id == "r120"));
    server.finish();
}

#[test]
fn manifest_digest_is_canonical_and_ignores_existing_digest() {
    let mut one = body();
    let digest = handoff::manifest_digest(&one).unwrap();
    one["digest"] = json!("ignored");
    assert_eq!(digest, handoff::manifest_digest(&one).unwrap());
    one["notes"] = json!("new evidence");
    assert_ne!(digest, handoff::manifest_digest(&one).unwrap());
}

#[test]
fn accept_fixed_manifest_then_idempotent_retry_without_second_post() {
    let mut fixed = body();
    let digest = handoff::manifest_digest(&fixed).unwrap();
    fixed["digest"] = json!(digest);
    let expected = fixed.clone();
    let saved = std::sync::Arc::new(std::sync::Mutex::new(Value::Null));
    let receipt = saved.clone();
    let server = Server::start(7, move |index, request, url| {
        if let Some(reply) = identity_response(index, url) {
            return reply;
        }
        if request.method == "POST" {
            assert_eq!(request.body["labels"]["herdr.acceptance"], "1");
            let mut message = common::message("receipt");
            message["re"] = json!("task");
            message["text"] = request.body["text"].clone();
            message["labels"] = request.body["labels"].clone();
            *receipt.lock().unwrap() = message.clone();
            return Reply::json(200, json!({"message":message}));
        }
        if request.path.ends_with("/manifest") {
            return response(manifest(&expected), vec![]);
        }
        let mut replies = vec![manifest(&expected)];
        if !receipt.lock().unwrap().is_null() {
            replies.push(receipt.lock().unwrap().clone());
        }
        response(task("task", "completed"), replies)
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    poller
        .update(|state| {
            state
                .gaps
                .push("explicit reset on an unrelated thread".into());
            Ok(())
        })
        .unwrap();
    let first = handoff::accept(&poller, "task", "manifest", &digest, None).unwrap();
    assert_eq!(first["duplicate"], false);
    let second = handoff::accept(&poller, "task", "manifest", &digest, None).unwrap();
    assert_eq!(second["duplicate"], true);
    assert_eq!(second["receipt"], "receipt");
    server.finish();
}

#[test]
fn acceptance_rejects_digest_author_and_incomplete_branch() {
    for failure in ["digest", "author", "branch"] {
        let mut fixed = body();
        if failure == "branch" {
            fixed["branches"] =
                json!([{"id":"child","required":true,"exemption":null,"replaces":null}]);
        }
        let digest = handoff::manifest_digest(&fixed).unwrap();
        fixed["digest"] = json!(digest);
        let expected = fixed.clone();
        let server = Server::start(
            if failure == "branch" { 5 } else { 4 },
            move |index, request, url| {
                if let Some(reply) = identity_response(index, url) {
                    return reply;
                }
                if request.path.ends_with("/child") {
                    return response(task("child", "canceled"), vec![]);
                }
                let mut message = manifest(&expected);
                if failure == "author" {
                    message["by"]["actor"] = json!("other+critic");
                }
                if request.path.ends_with("/manifest") {
                    response(message, vec![])
                } else {
                    response(task("task", "completed"), vec![message])
                }
            },
        );
        let dir = TempDir::new().unwrap();
        let (identity, client) = setup(&server, &dir);
        let poller = Poller::new(&identity, &client).unwrap();
        assert!(handoff::accept(
            &poller,
            "task",
            "manifest",
            if failure == "digest" {
                "wrong"
            } else {
                &digest
            },
            None
        )
        .is_err());
        server.finish();
    }
}

#[test]
fn independent_review_requires_different_completion_principal() {
    for case in ["executor", "reviewer", "fallback"] {
        let mut fixed = body();
        fixed["review"] = json!({"task":"review"});
        let digest = handoff::manifest_digest(&fixed).unwrap();
        fixed["digest"] = json!(digest);
        let expected = fixed.clone();
        let server = Server::start(
            if case == "executor" { 9 } else { 10 },
            move |index, request, url| {
                if let Some(reply) = identity_response(index, url) {
                    return reply;
                }
                if request.path.contains("/events?") {
                    let after = request
                        .path
                        .split("after=")
                        .nth(1)
                        .and_then(|value| value.split('&').next())
                        .unwrap_or_default();
                    let re = request
                        .path
                        .split("re=")
                        .nth(1)
                        .and_then(|value| value.split('&').next())
                        .unwrap_or_default();
                    if after == "0" {
                        return Reply::json(400, json!({"error":{"code":"invalid_cursor"}}));
                    }
                    if after != re {
                        return Reply::json(200, json!({"events":[],"cursor":after}));
                    }
                    let (actor, payload) = if re == "task" {
                        (
                            json!({"id":"executor","kind":"principal","handle":"executor","name":"Executor","verified":true}),
                            json!({}),
                        )
                    } else if case == "fallback" {
                        (json!({}), json!({"by":{"principal":"reviewer"}}))
                    } else {
                        (
                            json!({"id":case,"kind":"principal","handle":"reviewer-handle","name":"Reviewer","avatar":null,"via":"cli","verified":true}),
                            json!({}),
                        )
                    };
                    let cursor = format!("next-{re}");
                    return Reply::json(
                        200,
                        json!({"events":[{"cursor":cursor,"type":"task.completed","payload":payload,"actor":actor}],"cursor":cursor}),
                    );
                }
                if request.path.ends_with("/review") {
                    let mut review = task("review", "completed");
                    review["task"]["result"] = json!("{\"verdict\":\"approve\"}");
                    return response(review, vec![]);
                }
                if request.method == "POST" {
                    let mut message = common::message("receipt");
                    message["re"] = json!("task");
                    message["text"] = request.body["text"].clone();
                    message["labels"] = request.body["labels"].clone();
                    return Reply::json(200, json!({"message":message}));
                }
                if request.path.ends_with("/manifest") {
                    return response(manifest(&expected), vec![]);
                }
                let mut root = task("task", "completed");
                root["labels"] = json!({"herdr.run":"run"});
                let mut reg = common::message("reg");
                reg["labels"] = json!({"herdr.registration":"1"});
                reg["text"]=json!(json!({"root":"task","by":"owner+test-agent","acceptor":"owner+test-agent","independent_review":"required"}).to_string());
                response(root, vec![manifest(&expected), reg])
            },
        );
        let dir = TempDir::new().unwrap();
        let (identity, client) = setup(&server, &dir);
        let poller = Poller::new(&identity, &client).unwrap();
        let result = handoff::accept(&poller, "task", "manifest", &digest, None);
        assert_eq!(result.is_ok(), case != "executor");
        server.finish();
    }
}

#[test]
fn forged_result_by_cannot_satisfy_independent_review() {
    let mut fixed = body();
    fixed["review"] = json!({"task":"review"});
    let digest = handoff::manifest_digest(&fixed).unwrap();
    fixed["digest"] = json!(digest);
    let expected = fixed.clone();
    let server = Server::start(9, move |index, request, url| {
        if let Some(reply) = identity_response(index, url) {
            return reply;
        }
        if request.path.contains("/events?") {
            let after = request
                .path
                .split("after=")
                .nth(1)
                .and_then(|value| value.split('&').next())
                .unwrap_or_default();
            let re = request
                .path
                .split("re=")
                .nth(1)
                .and_then(|value| value.split('&').next())
                .unwrap_or_default();
            if after == "0" {
                return Reply::json(400, json!({"error":{"code":"invalid_cursor"}}));
            }
            if after != re {
                return Reply::json(200, json!({"events":[],"cursor":after}));
            }
            let cursor = format!("next-{re}");
            return Reply::json(
                200,
                json!({"events":[{"cursor":cursor,"type":"task.completed","payload":{},"actor":{"id":"reviewer","kind":"principal","handle":"reviewer","name":"Reviewer","verified":true}}],"cursor":cursor}),
            );
        }
        if request.path.ends_with("/review") {
            let mut review = task("review", "completed");
            review["task"]["result"] = json!("{\"verdict\":\"approve\"}");
            return response(review, vec![]);
        }
        if request.path.ends_with("/manifest") {
            return response(manifest(&expected), vec![]);
        }
        let mut root = task("task", "completed");
        root["labels"] = json!({"herdr.run":"run"});
        root["task"]["result"] = json!(
            json!({"by":"executor+worker","manifest":"adoption","digest":"fixed-plan"}).to_string()
        );
        let mut reg = common::message("reg");
        reg["labels"] = json!({"herdr.registration":"1"});
        reg["text"]=json!(json!({"root":"task","by":"owner+test-agent","acceptor":"owner+test-agent","independent_review":"required"}).to_string());
        response(root, vec![manifest(&expected), reg])
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let error = handoff::accept(&poller, "task", "manifest", &digest, None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("independent_review_required"), "{error}");
    server.finish();
}

#[test]
fn multiple_run_registrations_with_different_acceptors_are_a_coordination_conflict() {
    let server = Server::start(3, |index, _, url| {
        if let Some(reply) = identity_response(index, url) {
            return reply;
        }
        let mut root = task("root", "completed");
        root["labels"] = json!({"herdr.run":"run"});
        let mut first = common::message("reg1");
        first["by"]["actor"] = json!("owner+one");
        first["by"]["principal"] = json!("owner");
        first["labels"] = json!({"herdr.registration":"1"});
        first["text"] = json!(
            json!({"root":"root","entry":"entry","by":"owner+one","acceptor":"owner+one","independent_review":"required"})
                .to_string()
        );
        let mut second = common::message("reg2");
        second["by"]["actor"] = json!("owner+two");
        second["by"]["principal"] = json!("owner");
        second["labels"] = json!({"herdr.registration":"1"});
        second["text"] = json!(
            json!({"root":"root","entry":"entry","by":"owner+two","acceptor":"owner+two","independent_review":""})
                .to_string()
        );
        response(root, vec![first, second])
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let error = handoff::accept(&poller, "root", "manifest", "digest", None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("coordination_conflict"), "{error}");
    server.finish();
}

#[test]
fn review_verdict_for_a_different_digest_is_refused() {
    let mut fixed = body();
    fixed["review"] = json!({"task":"review"});
    let digest = handoff::manifest_digest(&fixed).unwrap();
    fixed["digest"] = json!(digest);
    let expected = fixed.clone();
    let server = Server::start(5, move |index, request, url| {
        if let Some(reply) = identity_response(index, url) {
            return reply;
        }
        if request.path.contains("/events?") {
            let after = request
                .path
                .split("after=")
                .nth(1)
                .and_then(|value| value.split('&').next())
                .unwrap_or_default();
            let re = request
                .path
                .split("re=")
                .nth(1)
                .and_then(|value| value.split('&').next())
                .unwrap_or_default();
            if after == "0" {
                return Reply::json(400, json!({"error":{"code":"invalid_cursor"}}));
            }
            if after != re {
                return Reply::json(200, json!({"events":[],"cursor":after}));
            }
            let actor = if re == "task" { "executor" } else { "reviewer" };
            let cursor = format!("next-{re}");
            return Reply::json(
                200,
                json!({"events":[{"cursor":cursor,"type":"task.completed","payload":{},"actor":{"id":actor,"kind":"principal","handle":actor,"name":"Actor","verified":true}}],"cursor":cursor}),
            );
        }
        if request.path.ends_with("/review") {
            let mut review = task("review", "completed");
            review["task"]["result"] =
                json!(json!({"verdict":"approve","digest":"different"}).to_string());
            return response(review, vec![]);
        }
        if request.path.ends_with("/manifest") {
            return response(manifest(&expected), vec![]);
        }
        let mut root = task("task", "completed");
        root["labels"] = json!({"herdr.run":"run"});
        let mut reg = common::message("reg");
        reg["labels"] = json!({"herdr.registration":"1"});
        reg["text"]=json!(json!({"root":"task","by":"owner+test-agent","acceptor":"owner+test-agent","independent_review":"required"}).to_string());
        response(root, vec![manifest(&expected), reg])
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let error = handoff::accept(&poller, "task", "manifest", &digest, None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("bound to a different"), "{error}");
    server.finish();
}

#[test]
fn receipt_from_another_actor_blocks_unsuperseded_acceptance() {
    let mut fixed_b = body();
    let digest_b = handoff::manifest_digest(&fixed_b).unwrap();
    fixed_b["digest"] = json!(digest_b);
    let expected_b = fixed_b.clone();
    let mut fixed_a = body();
    fixed_a["notes"] = json!("earlier evidence");
    let digest_a = handoff::manifest_digest(&fixed_a).unwrap();
    fixed_a["digest"] = json!(digest_a);
    let server = Server::start(4, move |index, request, url| {
        if let Some(reply) = identity_response(index, url) {
            return reply;
        }
        if request.path.ends_with("/manifest-b") {
            return response(manifest(&expected_b), vec![]);
        }
        let mut manifest_a = manifest(&fixed_a);
        manifest_a["id"] = json!("manifest-a");
        let mut receipt = common::message("receipt-a");
        receipt["by"]["actor"] = json!("owner+other");
        receipt["by"]["principal"] = json!("owner");
        receipt["labels"] = json!({"herdr.acceptance":"1"});
        receipt["text"] = json!(
            json!({"manifest":"manifest-a","manifest_revision":1,"digest":digest_a}).to_string()
        );
        response(task("task", "completed"), vec![manifest_a, receipt])
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let error = handoff::accept(&poller, "task", "manifest-b", &digest_b, None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("acceptance_conflict"), "{error}");
    server.finish();
}

#[test]
fn publish_manifest_reports_not_current_when_a_newer_authorized_manifest_exists() {
    let server = Server::start(6, move |index, request, url| {
        if let Some(reply) = identity_response(index, url) {
            return reply;
        }
        match index {
            2 => {
                let mut newer = common::message("newer-manifest");
                newer["labels"] = json!({"herdr.manifest":"1"});
                newer["text"] = json!("{}");
                newer["createdAt"] = json!("2026-01-03T00:00:00Z");
                response(task("task", "completed"), vec![newer])
            }
            3 | 4 => Reply::json(404, json!({"error":{"code":"post_not_found"}})),
            _ => {
                assert_eq!(request.method, "POST");
                let mut message = common::message("manifest-op");
                message["re"] = json!("task");
                message["text"] = request.body["text"].clone();
                message["labels"] = request.body["labels"].clone();
                message["createdAt"] = json!("2026-01-02T00:00:00Z");
                Reply::json(200, json!({"message":message}))
            }
        }
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let path = dir.path().join("manifest.json");
    std::fs::write(&path, body().to_string()).unwrap();
    let result =
        handoff::publish_manifest(&poller, "task", &path, None, Some("manifest-op")).unwrap();
    assert_eq!(result["current"], false);
    server.finish();
}

#[test]
fn commands_refuse_threads_outside_configured_channel() {
    for command in ["read", "reply", "show", "manifest", "accept"] {
        let server = Server::start(3, |index, _, url| {
            if let Some(reply) = identity_response(index, url) {
                return reply;
            }
            let mut message = common::message("other-thread");
            message["channel"] = json!("other-channel");
            response(message, vec![])
        });
        let dir = TempDir::new().unwrap();
        let (identity, client) = setup(&server, &dir);
        let poller = Poller::new(&identity, &client).unwrap();
        let result: anyhow::Result<Value> = match command {
            "read" => herdr_board::inbox::read(&poller, "other-thread"),
            "reply" => herdr_board::inbox::reply(&poller, "other-thread", "op", "text", &[]),
            "show" => handoff::show(&poller, "other-thread"),
            "manifest" => {
                let path = dir.path().join("manifest.json");
                std::fs::write(&path, body().to_string()).unwrap();
                handoff::publish_manifest(&poller, "other-thread", &path, None, None)
            }
            _ => handoff::accept(&poller, "other-thread", "manifest", "digest", None),
        };
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("forbidden: target thread is outside the configured channel"),
            "{command}: {error}"
        );
        server.finish();
    }
}

fn fake_core(dir: &TempDir, unsafe_parent: bool) -> (Core, Terminal) {
    fake_core_with(dir, unsafe_parent, "live")
}

fn fake_core_with(dir: &TempDir, unsafe_parent: bool, run_state: &str) -> (Core, Terminal) {
    let path = dir.path().join("hc");
    let fixture = dir.path().join("terminal.json");
    let old_fixture = dir.path().join("old-terminal.json");
    let new_fixture = dir.path().join("new-terminal.json");
    let log = dir.path().join("calls");
    let terminal = Terminal {
        address: "terminal-address".into(),
        created_ms: 12345,
        name: Some("test".into()),
        argv: vec!["/opt/tools/client".into()],
        parent: unsafe_parent.then(|| "parent".into()),
        notify: false,
        template: None,
        die_with_parent: false,
        labels: BTreeMap::from([("herdr.module".into(), "board".into())]),
        state: "live".into(),
        exit_code: None,
    };
    let finished = Terminal {
        address: "old-terminal".into(),
        created_ms: 42,
        name: Some("old".into()),
        argv: vec!["/opt/tools/client".into()],
        parent: None,
        notify: false,
        template: None,
        die_with_parent: false,
        labels: BTreeMap::from([("herdr.module".into(), "board".into())]),
        state: "finished".into(),
        exit_code: Some(1),
    };
    std::fs::write(&fixture, serde_json::to_vec(&terminal).unwrap()).unwrap();
    std::fs::write(&old_fixture, serde_json::to_vec(&finished).unwrap()).unwrap();
    let parent = if unsafe_parent { "\"parent\"" } else { "null" };
    let script = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> '{log}'
case "$1" in
 --version) printf 'hc 0.1.23\n';;
 run)
   if [ "$2" = "--help" ]; then
     printf '%s\n' '--no-parent --no-notify --cwd --on --name --label'
   else
     labels=''
     prev=''
     for arg in "$@"; do
       if [ "$prev" = "--label" ]; then
         key=${{arg%%=*}}
         value=${{arg#*=}}
         if [ -n "$labels" ]; then labels="$labels,"; fi
         labels="$labels\"$key\":\"$value\""
       fi
       prev="$arg"
     done
     printf '{{"address":"terminal-address","created_ms":999,"name":"test","argv":["/opt/tools/client"],"parent":{parent},"notify":false,"template":null,"die_with_parent":false,"labels":{{%s}},"state":"{run_state}"}}' "$labels" > '{new}'
     printf '{{"address":"terminal-address"}}'
   fi;;
 get)
   if [ "$3" = "old-terminal" ]; then cat '{old}'
   elif [ -f '{new}' ]; then cat '{new}'
   else cat '{base}'; fi;;
 kill)
   if [ -f '{new}' ]; then cat '{new}'; else cat '{base}'; fi;;
 machine) printf '{{"machines":[]}}';;
 *) exit 2;;
esac
"#,
        log = log.display(),
        parent = parent,
        run_state = run_state,
        new = new_fixture.display(),
        old = old_fixture.display(),
        base = fixture.display()
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    (Core::at(path).unwrap(), terminal)
}

#[test]
fn restricted_core_exact_start_and_ownership_kill_gate() {
    let dir = TempDir::new().unwrap();
    let (core, terminal) = fake_core(&dir, false);
    let config = herdr_board::config::AgentConfig {
        machine: None,
        profile: "test-agent".into(),
        command: Some(vec!["/opt/tools/client".into()]),
        cwd: Some("/tmp/work".into()),
        accepts: vec![],
    };
    assert!(core.start(&config, None, "test", &terminal.labels).is_ok());
    let log = std::fs::read_to_string(dir.path().join("calls")).unwrap();
    assert!(log.contains("run --json --bg --no-parent --no-notify --cwd /tmp/work --name test --label herdr.module=board -- /opt/tools/client"));
    let owned = herdr_board::state::ManagedTerminal {
        agent: "scout".into(),
        machine: "local".into(),
        instance: "different".into(),
        address: terminal.address,
        name: "test".into(),
        started_at: String::new(),
        team_epoch: String::new(),
        status: "running".into(),
    };
    assert!(core.kill_owned(&owned, &terminal.labels).is_err());
    assert!(!std::fs::read_to_string(dir.path().join("calls"))
        .unwrap()
        .lines()
        .any(|line| line.starts_with("kill")));
}

#[test]
fn unsafe_parent_is_cleaned_up_and_lost_start_is_not_retried() {
    let dir = TempDir::new().unwrap();
    let (core, terminal) = fake_core(&dir, true);
    let config = herdr_board::config::AgentConfig {
        machine: None,
        profile: "test-agent".into(),
        command: Some(vec!["/opt/tools/client".into()]),
        cwd: None,
        accepts: vec![],
    };
    assert!(core.start(&config, None, "test", &terminal.labels).is_err());
    let log = std::fs::read_to_string(dir.path().join("calls")).unwrap();
    assert!(log
        .lines()
        .any(|line| line == "kill --json terminal-address"));
}

#[test]
fn repeated_up_reuses_owned_instance_and_unknown_start_intent_blocks_duplicates() {
    let server = Server::start(2, |index, _, url| identity_response(index, url).unwrap());
    let dir = TempDir::new().unwrap();
    let (mut identity, client) = setup(&server, &dir);
    identity.manifest.agents.get_mut("scout").unwrap().command =
        Some(vec!["/opt/tools/client".into()]);
    let poller = Poller::new(&identity, &client).unwrap();
    let (core, mut terminal) = fake_core(&dir, false);
    terminal.name = Some("hb-team-scout-stable".into());
    terminal.labels = BTreeMap::from([
        ("herdr.module".into(), "board".into()),
        ("herdr.team".into(), "team".into()),
        ("herdr.epoch".into(), identity.scope.team_epoch().unwrap()),
        ("herdr.agent".into(), "scout".into()),
        ("herdr.instance".into(), "stable".into()),
    ]);
    std::fs::write(
        dir.path().join("terminal.json"),
        serde_json::to_vec(&terminal).unwrap(),
    )
    .unwrap();
    poller
        .update(|state| {
            state.operations.insert(
                format!("terminal-labels/{}", terminal.instance()),
                serde_json::to_value(&terminal.labels).unwrap(),
            );
            state.managed_terminals.insert(
                "scout".into(),
                herdr_board::state::ManagedTerminal {
                    agent: "scout".into(),
                    machine: "local".into(),
                    instance: terminal.instance(),
                    address: terminal.address.clone(),
                    name: terminal.name.clone().unwrap_or_default(),
                    started_at: String::new(),
                    team_epoch: state.team_epoch.clone(),
                    status: "running".into(),
                },
            );
            Ok(())
        })
        .unwrap();
    let result = herdr_board::core::up_with_core(&poller, false, Some(core)).unwrap();
    assert_eq!(result["actions"][0]["status"], "reattached");
    let log = std::fs::read_to_string(dir.path().join("calls")).unwrap();
    assert!(!log.lines().any(|line| line.starts_with("run --json")));
    poller
        .update(|state| {
            state.managed_terminals.clear();
            state
                .operations
                .insert("terminal-start/scout".into(), json!({"status":"unknown"}));
            Ok(())
        })
        .unwrap();
    let core = Core::at(dir.path().join("hc")).unwrap();
    assert!(herdr_board::core::up_with_core(&poller, false, Some(core)).is_err());
    server.finish();
}

#[test]
fn normal_run_root_uses_entry_executor_and_verifies_child_adoption() {
    for mode in ["approved", "same_principal", "missing_adoption"] {
        let mut fixed = body();
        fixed["task"] = json!("root");
        fixed["branches"] =
            json!([{"id":"review","required":true,"exemption":null,"replaces":null}]);
        fixed["review"] = json!({"task":"review"});
        let digest = handoff::manifest_digest(&fixed).unwrap();
        fixed["digest"] = json!(digest);
        let expected = fixed.clone();
        let count = match mode {
            "approved" => 13,
            "same_principal" => 12,
            _ => 7,
        };
        let server = Server::start(count, move |index, request, url| {
            if let Some(reply) = identity_response(index, url) {
                return reply;
            }
            if request.path.contains("/events?") {
                let after = request
                    .path
                    .split("after=")
                    .nth(1)
                    .and_then(|value| value.split('&').next())
                    .unwrap_or_default();
                let re = request
                    .path
                    .split("re=")
                    .nth(1)
                    .and_then(|value| value.split('&').next())
                    .unwrap_or_default();
                if after == "0" {
                    return Reply::json(400, json!({"error":{"code":"invalid_cursor"}}));
                }
                if after != re {
                    return Reply::json(200, json!({"events":[],"cursor":after}));
                }
                let actor = if re == "entry" || mode == "same_principal" {
                    "executor"
                } else {
                    "reviewer"
                };
                let cursor = format!("next-{re}");
                return Reply::json(
                    200,
                    json!({"events":[{"cursor":cursor,"type":"task.completed","payload":{},"actor":{"id":actor,"kind":"principal","handle":"reviewer","name":"Reviewer","verified":true}}],"cursor":cursor}),
                );
            }
            if request.method == "POST" {
                let mut receipt = common::message("receipt");
                receipt["re"] = json!("root");
                receipt["text"] = request.body["text"].clone();
                receipt["labels"] = request.body["labels"].clone();
                return Reply::json(200, json!({"message":receipt}));
            }
            if request.path.ends_with("/entry") {
                let mut entry = task("entry", "completed");
                entry["task"]["result"] = json!(
                    json!({"by":"owner+test-agent","manifest":"adoption","digest":"fixed-plan"})
                        .to_string()
                );
                let mut adoption = common::message("adoption");
                adoption["re"] = json!("entry");
                adoption["text"] = json!(
                    json!({"parent_epoch":7,"digest":"fixed-plan","branches":{"review":"review"}})
                        .to_string()
                );
                return response(
                    entry,
                    if mode == "missing_adoption" {
                        vec![]
                    } else {
                        vec![adoption]
                    },
                );
            }
            if request.path.ends_with("/review") {
                let mut review = task("review", "completed");
                review["labels"] = json!({"herdr.parent":"entry"});
                review["task"]["result"] = json!("{\"verdict\":\"approve\"}");
                return response(review, vec![]);
            }
            let mut m = manifest(&expected);
            m["re"] = json!("root");
            if request.path.ends_with("/manifest") {
                return response(m, vec![]);
            }
            let mut root = common::message("root");
            root["labels"] = json!({"herdr.run":"run","herdr.root":"1"});
            let mut reg = common::message("reg");
            reg["labels"] = json!({"herdr.registration":"1"});
            reg["text"]=json!(json!({"root":"root","entry":"entry","by":"owner+test-agent","acceptor":"owner+test-agent","independent_review":"required"}).to_string());
            response(root, vec![m, reg])
        });
        let dir = TempDir::new().unwrap();
        let (identity, client) = setup(&server, &dir);
        let poller = Poller::new(&identity, &client).unwrap();
        let result = handoff::accept(&poller, "root", "manifest", &digest, None);
        assert_eq!(
            result.is_ok(),
            mode == "approved",
            "{mode}: {:?}",
            result.err()
        );
        server.finish();
    }
}

#[test]
fn edited_manifest_and_conflicting_acceptance_are_refused_and_show_is_read_only() {
    let mut fixed = body();
    let digest = handoff::manifest_digest(&fixed).unwrap();
    fixed["digest"] = json!(digest);
    let expected = fixed.clone();
    let server = Server::start(5, move |index, request, url| {
        if let Some(reply) = identity_response(index, url) {
            return reply;
        }
        let mut edited = manifest(&expected);
        edited["revision"] = json!(2);
        let mut receipt = common::message("receipt");
        receipt["labels"] = json!({"herdr.acceptance":"1"});
        receipt["text"]=json!(json!({"manifest":"manifest","digest":expected["digest"],"manifest_revision":1,"task_version":1,"task_state":null,"branch_snapshots":{},"observed_at":"2025-01-01T00:00:00Z"}).to_string());
        if request.path.ends_with("/manifest") {
            response(edited, vec![])
        } else {
            response(task("task", "completed"), vec![edited, receipt])
        }
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    assert!(handoff::accept(&poller, "task", "manifest", &digest, None).is_err());
    let shown = handoff::show(&poller, "task").unwrap();
    assert_eq!(shown["stale"], true);
    assert!(!identity.state_path.exists());
    server.finish();
}

#[test]
fn publish_manifest_uses_body_digest_and_idempotency_key() {
    let server = Server::start(6, |index, request, url| {
        if let Some(reply) = identity_response(index, url) {
            return reply;
        }
        if index == 2 {
            return response(task("task", "completed"), vec![]);
        }
        if request.method == "GET" {
            return Reply::json(404, json!({"error":{"code":"post_not_found"}}));
        }
        assert_eq!(request.body["id"], "manifest-op");
        let mut message = common::message("manifest");
        message["re"] = json!("task");
        message["labels"] = request.body["labels"].clone();
        message["text"] = request.body["text"].clone();
        Reply::json(200, json!({"message":message}))
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let path = dir.path().join("manifest.json");
    std::fs::write(&path, body().to_string()).unwrap();
    let result =
        handoff::publish_manifest(&poller, "task", &path, None, Some("manifest-op")).unwrap();
    assert_eq!(result["digest"], handoff::manifest_digest(&body()).unwrap());
    server.finish();
}

#[test]
fn machine_list_uses_real_wrapper_and_rejects_bare_array() {
    let dir = TempDir::new().unwrap();
    let (core, _) = fake_core(&dir, false);
    assert!(core.machines().unwrap().is_empty());
    let path = dir.path().join("hc");
    let script = std::fs::read_to_string(&path)
        .unwrap()
        .replace("printf '{\"machines\":[]}'", "printf '[]'");
    std::fs::write(&path, script).unwrap();
    assert!(core.machines().is_err());
}

#[test]
#[ignore = "requires explicit HERDR_BOARD_LIVE_HC and an absolute harmless probe executable"]
fn live_hc_single_absolute_probe() {
    let path = std::env::var_os("HERDR_BOARD_LIVE_HC")
        .map(std::path::PathBuf::from)
        .expect("set explicit live hc path");
    let probe = std::env::var_os("HERDR_BOARD_LIVE_PROBE")
        .map(std::path::PathBuf::from)
        .expect("set harmless probe executable path");
    assert!(probe.is_absolute());
    let core = Core::at(path).unwrap();
    let labels = BTreeMap::from([
        ("herdr.module".into(), "board-live-probe".into()),
        (
            "herdr.probe".into(),
            format!("{:016x}", rand::random::<u64>()),
        ),
    ]);
    let config = herdr_board::config::AgentConfig {
        machine: None,
        profile: "live-probe".into(),
        command: Some(vec![probe.to_string_lossy().into_owned()]),
        cwd: None,
        accepts: vec![],
    };
    let terminal = core.start(&config, None, "hb-live-probe", &labels).unwrap();
    let owned = herdr_board::state::ManagedTerminal {
        agent: "probe".into(),
        machine: "local".into(),
        instance: terminal.instance(),
        address: terminal.address,
        name: "hb-live-probe".into(),
        started_at: String::new(),
        team_epoch: String::new(),
        status: "running".into(),
    };
    core.kill_owned(&owned, &labels).unwrap();
}

#[test]
fn unknown_release_reports_released_or_unknown_without_touching_new_epoch() {
    let server = Server::start(5, |index, request, url| {
        if let Some(reply) = identity_response(index, url) {
            return reply;
        }
        if request.path.ends_with("/release") {
            return Reply::json(503, json!({"error":{"code":"unavailable"}}));
        }
        let mut message = task("task", if index == 2 { "claimed" } else { "ready" });
        message["task"]["claim"] = if index == 2 {
            json!({"actor":"owner+test-agent","until":"2099-01-01T00:00:00Z"})
        } else {
            Value::Null
        };
        response(message, vec![])
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    poller
        .update(|state| {
            state.attempts.insert(
                "a1".into(),
                herdr_board::state::AttemptRecord {
                    attempt: "a1".into(),
                    task: "task".into(),
                    channel: "team".into(),
                    board_epoch: 7,
                    token: herdr_board::board::Secret::new(common::token()).unwrap(),
                    actor: "owner+test-agent".into(),
                    principal: "owner".into(),
                    created_at: String::new(),
                    lease_until: "2099-01-01T00:00:00Z".into(),
                    progress_deadline: "2099-01-01T00:00:00Z".into(),
                    hard_deadline: "2099-01-01T00:00:00Z".into(),
                    status: herdr_board::state::AttemptStatus::Active,
                    frozen_reason: None,
                    last_progress_at: None,
                    result_digest: None,
                    manifest_id: None,
                },
            );
            Ok(())
        })
        .unwrap();
    let result = herdr_board::tasks::settle(&poller, "task", "a1", "release", None).unwrap();
    assert_eq!(result["status"], "released_or_unknown");
    assert!(matches!(
        poller.snapshot().unwrap().attempts["a1"].status,
        herdr_board::state::AttemptStatus::Released
    ));
    server.finish();
}

#[test]
fn poll_authorizes_cached_entry_and_returns_task_without_manual_claim() {
    let mut entry = task("entry", "ready");
    entry["labels"] = json!({"herdr.entry":"1","herdr.run":"run","herdr.reg":"root"});
    let expected = entry.clone();
    let server = Server::start(6, move |index, request, url| {
        if let Some(reply) = identity_response(index, url) {
            return reply;
        }
        if request.path.contains("/tasks?") {
            return Reply::json(
                200,
                json!({"tasks":[{"message":expected,"replies":0,"last":null}],"cursor":null}),
            );
        }
        if request.path.contains("/events?") {
            return Reply::json(200, json!({"events":[],"cursor":"head"}));
        }
        if request.path.ends_with("/entry") {
            return response(expected.clone(), vec![]);
        }
        let mut registration = common::message("registration");
        registration["labels"] = json!({"herdr.registration":"1"});
        registration["text"]=json!(json!({"root":"root","entry":"entry","op":"run","by":"owner+test-agent","acceptor":"owner+test-agent"}).to_string());
        response(common::message("root"), vec![registration])
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    poller
        .update(|state| {
            state.progress = Some(herdr_board::state::Progress {
                cursor: Some("head".into()),
                baseline: None,
                task_scan: herdr_board::state::TaskScan::default(),
                initialised: true,
                last_observed_at: None,
            });
            herdr_board::poll::merge(state, &identity, &serde_json::from_value(entry).unwrap())
        })
        .unwrap();
    let result = poller
        .next(None, std::time::Duration::ZERO, None, false)
        .unwrap();
    assert!(result["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["target"] == "entry" && item["kind"] == "task"));
    server.finish();
}

#[test]
fn superseding_acceptance_keeps_historical_receipt_and_latest_is_current() {
    let mut a = body();
    let a_digest = handoff::manifest_digest(&a).unwrap();
    a["digest"] = json!(a_digest);
    let mut b = body();
    b["supersedes"] = json!("manifest-a");
    b["notes"] = json!("new evidence");
    let b_digest = handoff::manifest_digest(&b).unwrap();
    b["digest"] = json!(b_digest);
    let stage = std::sync::Arc::new(std::sync::Mutex::new(false));
    let current = stage.clone();
    let receipts = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let stored = receipts.clone();
    let server = Server::start(12, move |index, request, url| {
        if let Some(reply) = identity_response(index, url) {
            return reply;
        }
        let make = |id: &str, body: &Value, time: &str| {
            let mut m = manifest(body);
            m["id"] = json!(id);
            m["createdAt"] = json!(time);
            m
        };
        let a = make("manifest-a", &a, "2026-01-01T00:00:00Z");
        let b = make("manifest-b", &b, "2026-01-02T00:00:00Z");
        if request.method == "POST" {
            let mut receipt =
                common::message(&format!("receipt-{}", stored.lock().unwrap().len() + 1));
            receipt["re"] = json!("task");
            receipt["text"] = request.body["text"].clone();
            receipt["labels"] = request.body["labels"].clone();
            stored.lock().unwrap().push(receipt.clone());
            return Reply::json(200, json!({"message":receipt}));
        }
        if request.path.ends_with("/manifest-a") {
            return response(a, vec![]);
        }
        if request.path.ends_with("/manifest-b") {
            return response(b, vec![]);
        }
        let mut replies = vec![a];
        if *current.lock().unwrap() {
            replies.push(b);
        }
        replies.extend(stored.lock().unwrap().clone());
        response(task("task", "completed"), replies)
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    assert!(handoff::accept(&poller, "task", "manifest-a", &a_digest, None).is_ok());
    *stage.lock().unwrap() = true;
    let shown = handoff::show(&poller, "task").unwrap();
    assert_eq!(shown["stale"], true);
    assert!(handoff::accept(&poller, "task", "manifest-b", &b_digest, None).is_ok());
    let shown = handoff::show(&poller, "task").unwrap();
    assert_eq!(shown["stale"], false);
    assert_eq!(shown["conflicts"], false);
    assert_eq!(shown["latest_acceptance"]["manifest"], "manifest-b");
    assert_eq!(shown["acceptances"].as_array().unwrap().len(), 2);
    assert!(handoff::accept(&poller, "task", "manifest-a", &a_digest, None).is_err());
    assert_eq!(receipts.lock().unwrap().len(), 2);
    server.finish();
}

#[test]
fn finished_start_is_an_error_and_never_recorded_running() {
    let server = Server::start(2, |index, _, url| identity_response(index, url).unwrap());
    let dir = TempDir::new().unwrap();
    let (mut identity, client) = setup(&server, &dir);
    identity.manifest.agents.get_mut("scout").unwrap().command = Some(vec!["/bin/sleep".into()]);
    let poller = Poller::new(&identity, &client).unwrap();
    let (core, _) = fake_core_with(&dir, false, "finished");
    let error = herdr_board::core::up_with_core(&poller, false, Some(core)).unwrap_err();
    assert!(
        error.to_string().contains("unsafe_terminal"),
        "unexpected error: {error}"
    );
    let state = poller.snapshot().unwrap();
    assert!(state.managed_terminals.is_empty());
    assert!(!state.operations.contains_key("terminal-start/scout"));
    assert!(state
        .audit
        .iter()
        .any(|record| record.outcome.contains("not live")));
    server.finish();
}

#[test]
fn finished_managed_record_is_removed_and_new_instance_started() {
    let server = Server::start(2, |index, _, url| identity_response(index, url).unwrap());
    let dir = TempDir::new().unwrap();
    let (mut identity, client) = setup(&server, &dir);
    identity.manifest.agents.get_mut("scout").unwrap().command =
        Some(vec!["/opt/tools/client".into()]);
    let poller = Poller::new(&identity, &client).unwrap();
    poller
        .update(|state| {
            state.managed_terminals.insert(
                "scout".into(),
                herdr_board::state::ManagedTerminal {
                    agent: "scout".into(),
                    machine: "local".into(),
                    instance: "old-terminal:42".into(),
                    address: "old-terminal".into(),
                    name: "old".into(),
                    started_at: String::new(),
                    team_epoch: state.team_epoch.clone(),
                    status: "running".into(),
                },
            );
            state.operations.insert(
                "terminal-labels/old-terminal:42".into(),
                json!({"herdr.module":"board"}),
            );
            Ok(())
        })
        .unwrap();
    let (core, _) = fake_core(&dir, false);
    let first = herdr_board::core::up_with_core(&poller, false, Some(core)).unwrap();
    assert_eq!(first["actions"][0]["status"], "replaced_stale");
    assert_eq!(first["actions"][1]["status"], "running");
    let state = poller.snapshot().unwrap();
    let terminal = &state.managed_terminals["scout"];
    assert_eq!(terminal.instance, "terminal-address:999");
    assert!(terminal.name.len() <= 32);
    assert!(state
        .operations
        .contains_key("terminal-labels/old-terminal:42"));
    let (core, _) = fake_core(&dir, false);
    let second = herdr_board::core::up_with_core(&poller, false, Some(core)).unwrap();
    assert_eq!(second["actions"][0]["status"], "reattached");
    server.finish();
}

#[test]
fn down_finished_record_removes_it_without_kill() {
    let server = Server::start(2, |index, _, url| identity_response(index, url).unwrap());
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    poller
        .update(|state| {
            state.managed_terminals.insert(
                "scout".into(),
                herdr_board::state::ManagedTerminal {
                    agent: "scout".into(),
                    machine: "local".into(),
                    instance: "old-terminal:42".into(),
                    address: "old-terminal".into(),
                    name: "old".into(),
                    started_at: String::new(),
                    team_epoch: state.team_epoch.clone(),
                    status: "running".into(),
                },
            );
            Ok(())
        })
        .unwrap();
    let (core, _) = fake_core(&dir, false);
    let result = herdr_board::core::down_with_core(&poller, Some(core)).unwrap();
    assert_eq!(result["terminals"][0]["status"], "finished");
    assert!(poller.snapshot().unwrap().managed_terminals.is_empty());
    let log = std::fs::read_to_string(dir.path().join("calls")).unwrap();
    assert!(!log.lines().any(|line| line.starts_with("kill")));
    server.finish();
}

#[test]
fn ps_marks_finished_terminal_stale_and_never_infers_presence() {
    let dir = TempDir::new().unwrap();
    let (core, _) = fake_core(&dir, false);
    let manifest = dir.path().join("team.yml");
    let connections = dir.path().join("connections.yml");
    let state_dir = dir.path().join("state");
    let url = "https://board.example.com/api/board";
    std::fs::write(&manifest, common::manifest()).unwrap();
    std::fs::write(
        &connections,
        format!(
            "version: 1\nconnections:\n  shared:\n    url: {url}\n    token_env: MISSING_TOKEN\n"
        ),
    )
    .unwrap();
    let mut scope = common::scope();
    scope.board_url = url.into();
    let store = herdr_board::state::StateStore::open(scope.state_path(&state_dir)).unwrap();
    store
        .with_lock(&scope, "owner+test-agent", |state| {
            state.managed_terminals.insert(
                "scout".into(),
                herdr_board::state::ManagedTerminal {
                    agent: "scout".into(),
                    machine: "local".into(),
                    instance: "old-terminal:42".into(),
                    address: "old-terminal".into(),
                    name: "old".into(),
                    started_at: String::new(),
                    team_epoch: scope.team_epoch()?,
                    status: "running".into(),
                },
            );
            Ok(((), true))
        })
        .unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_herdr-board"))
        .args(["ps", "--json", "--file"])
        .arg(&manifest)
        .arg("--connections")
        .arg(&connections)
        .arg("--state-dir")
        .arg(&state_dir)
        .env("HERDR_BOARD_HC", &core.path)
        .env_remove("HERDR_BOARD_TOKEN")
        .output()
        .unwrap();
    assert!(output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["terminals"][0]["status"], "finished");
    assert_eq!(value["terminals"][0]["hc_state"], "finished");
    assert_eq!(value["terminals"][0]["exit_code"], 1);
    assert_eq!(value["terminals"][0]["freshness"], "stale");
    assert_eq!(value["terminals"][0]["model_presence"], "unknown");
}

#[test]
fn ps_prefers_board_ready_tasks_and_falls_back_to_cache_on_failure() {
    for (
        name,
        mode,
        cached_ready,
        expected_count,
        expected_ids,
        expected_source,
        expected_freshness,
    ) in [
        (
            "board_empty",
            0,
            true,
            0,
            Vec::<&str>::new(),
            "board",
            "fresh",
        ),
        (
            "board_tasks",
            1,
            false,
            1,
            vec!["board-ready"],
            "board",
            "fresh",
        ),
        (
            "board_down",
            2,
            true,
            1,
            vec!["cached-ready"],
            "cache",
            "stale",
        ),
    ] {
        let board_task = task("board-ready", "ready");
        let server = Server::start(1, move |_, request, _| {
            assert!(request.path.contains("/tasks?"));
            assert!(request.path.contains("channel=team"));
            assert!(request.path.contains("state=ready"));
            assert!(request.path.contains("limit=21"));
            match mode {
                0 => Reply::json(200, json!({"tasks":[],"cursor":"head"})),
                1 => Reply::json(
                    200,
                    json!({"tasks":[{"message":board_task,"replies":0,"last":null}],"cursor":"head"}),
                ),
                _ => Reply::json(503, json!({"error":{"code":"unavailable"}})),
            }
        });
        let dir = TempDir::new().unwrap();
        let manifest = dir.path().join("team.yml");
        let connections = dir.path().join("connections.yml");
        let state_dir = dir.path().join("state");
        let url = server.url.clone();
        std::fs::write(&manifest, common::manifest()).unwrap();
        std::fs::write(
            &connections,
            format!("version: 1\nconnections:\n  shared:\n    url: {url}\n    token_env: PS_TEST_TOKEN\n"),
        )
        .unwrap();
        let mut scope = common::scope();
        scope.board_url = url;
        let store = herdr_board::state::StateStore::open(scope.state_path(&state_dir)).unwrap();
        store
            .with_lock(&scope, "owner+test-agent", |state| {
                if cached_ready {
                    state.tasks.insert(
                        "cached-ready".into(),
                        herdr_board::state::TaskRecord {
                            id: "cached-ready".into(),
                            channel: "team".into(),
                            state: "ready".into(),
                            owner: "owner".into(),
                            by_actor: "owner+test-agent".into(),
                            for_actor: None,
                            epoch: 7,
                            needs: vec![],
                            result: None,
                            reason: None,
                            updated_at: String::new(),
                            last_seq: 0,
                            eligible: true,
                            eligibility_reason: "eligible".into(),
                            adopted: None,
                        },
                    );
                }
                Ok(((), true))
            })
            .unwrap();
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_herdr-board"))
            .args(["ps", "--json", "--file"])
            .arg(&manifest)
            .arg("--connections")
            .arg(&connections)
            .arg("--state-dir")
            .arg(&state_dir)
            .env("PS_TEST_TOKEN", "test-token")
            .env_remove("HERDR_BOARD_TOKEN")
            .env("HERDR_BOARD_HC", "/nonexistent/herdr-board-test-hc")
            .output()
            .unwrap();
        assert!(output.status.success(), "{name}: {output:?}");
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["ready_tasks"], expected_count, "{name}");
        assert_eq!(value["ready_task_ids"], json!(expected_ids), "{name}");
        assert_eq!(value["task_source"], expected_source, "{name}");
        assert_eq!(value["tasks_freshness"], expected_freshness, "{name}");
        assert_eq!(value["ready_truncated"], false, "{name}");
        server.finish();
    }
}

#[test]
fn ack_accepts_message_item_and_refuses_task_item() {
    let server = Server::start(2, |index, _, url| identity_response(index, url).unwrap());
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    poller
        .update(|state| {
            let mut message: herdr_board::board::Message =
                serde_json::from_value(common::message("message")).unwrap();
            message.by.actor = "other+worker".into();
            message.text = "@test-agent hello".into();
            herdr_board::poll::merge(state, &identity, &message)?;
            let task: herdr_board::board::Message =
                serde_json::from_value(task("task", "ready")).unwrap();
            herdr_board::poll::merge(state, &identity, &task)?;
            for item in state.items.values_mut() {
                item.returned_at = Some(herdr_board::poll::now());
            }
            Ok(())
        })
        .unwrap();
    let state = poller.snapshot().unwrap();
    let message_item = state
        .items
        .values()
        .find(|item| matches!(item.kind, herdr_board::state::ItemKind::Message))
        .unwrap()
        .id
        .clone();
    let task_item = state
        .items
        .values()
        .find(|item| matches!(item.kind, herdr_board::state::ItemKind::Task))
        .unwrap()
        .id
        .clone();
    assert!(herdr_board::inbox::ack(&poller, &message_item, None, false, None).is_ok());
    let error = herdr_board::inbox::ack(&poller, &task_item, None, false, None).unwrap_err();
    assert!(error.to_string().contains("task_refused"));
    assert!(error.to_string().contains("not a message"));
    server.finish();
}

#[test]
fn authorization_is_version_bound_and_revalidated_after_parent_change() {
    let valid = std::sync::Arc::new(std::sync::Mutex::new(true));
    let mode = valid.clone();
    let child = {
        let mut value = task("child", "ready");
        value["labels"] = json!({"herdr.parent":"parent","herdr.plan":"plan"});
        value
    };
    let expected_child = child.clone();
    let server = Server::start(10, move |index, request, url| {
        if let Some(reply) = identity_response(index, url) {
            return reply;
        }
        if request.path.ends_with("/child") {
            return response(expected_child.clone(), vec![]);
        }
        let mut parent = task("parent", "completed");
        parent["task"]["result"] = if *mode.lock().unwrap() {
            json!(
                json!({"manifest":"manifest-a","digest":"digest","by":"owner+test-agent"})
                    .to_string()
            )
        } else {
            json!(json!({"by":"owner+test-agent"}).to_string())
        };
        let mut adoption = common::message("manifest-a");
        adoption["re"] = json!("parent");
        adoption["text"] = json!(json!({"parent":"parent","parent_epoch":7,"plan":"plan","digest":"digest","branches":{"a":"child"}}).to_string());
        response(
            parent,
            if *mode.lock().unwrap() {
                vec![adoption]
            } else {
                vec![]
            },
        )
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let message: herdr_board::board::Message = serde_json::from_value(child).unwrap();
    herdr_board::tasks::authorize(&poller, &message).unwrap();
    let state = poller.snapshot().unwrap();
    assert_eq!(state.tasks["child"].eligibility_reason, "eligible");
    assert!(state.authorizations["child"].contains("manifest-a"));
    assert_eq!(
        herdr_board::poll::current_items(&state, None, 0, false).len(),
        1
    );
    *valid.lock().unwrap() = false;
    poller
        .refresh_authorization(Instant::now() + Duration::from_secs(5))
        .unwrap();
    let state = poller.snapshot().unwrap();
    assert_eq!(state.tasks["child"].eligibility_reason, "pending_adoption");
    assert!(!state.authorizations.contains_key("child"));
    assert!(herdr_board::poll::current_items(&state, None, 0, false).is_empty());
    *valid.lock().unwrap() = true;
    poller
        .refresh_authorization(Instant::now() + Duration::from_secs(5))
        .unwrap();
    let state = poller.snapshot().unwrap();
    assert_eq!(state.tasks["child"].eligibility_reason, "eligible");
    assert!(state.authorizations["child"].contains("manifest-a"));
    server.finish();
}

#[test]
fn read_returns_clean_board_message_with_own_flag_for_task_root() {
    let server = Server::start(3, |index, _, url| {
        if let Some(reply) = identity_response(index, url) {
            return reply;
        }
        response(task("task", "ready"), vec![])
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let read = herdr_board::inbox::read(&poller, "task").unwrap();
    assert_eq!(read["root"]["id"], "task");
    assert_eq!(read["root"]["own"], true);
    assert_eq!(read["root"]["task"]["state"], "ready");
    assert_eq!(read["root"]["acked"], false);
    for field in [
        "visible",
        "route_reason",
        "first_seq",
        "last_seq",
        "by_actor",
        "author_handle",
    ] {
        assert!(
            read["root"].get(field).is_none(),
            "internal field leaked: {field}"
        );
    }
    assert!(read.get("acknowledged").is_none());
    server.finish();
}

#[test]
fn ps_omits_remaining_time_for_settled_attempts_and_does_not_count_them_held() {
    let dir = TempDir::new().unwrap();
    let manifest = dir.path().join("team.yml");
    let connections = dir.path().join("connections.yml");
    let state_dir = dir.path().join("state");
    let url = "https://board.example.com/api/board";
    std::fs::write(&manifest, common::manifest()).unwrap();
    std::fs::write(
        &connections,
        format!(
            "version: 1\nconnections:\n  shared:\n    url: {url}\n    token_env: MISSING_TOKEN\n"
        ),
    )
    .unwrap();
    let mut scope = common::scope();
    scope.board_url = url.into();
    let store = herdr_board::state::StateStore::open(scope.state_path(&state_dir)).unwrap();
    store
        .with_lock(&scope, "owner+test-agent", |state| {
            for (attempt, task, status) in [
                (
                    "a-done",
                    "task-done",
                    herdr_board::state::AttemptStatus::Completed,
                ),
                (
                    "a-active",
                    "task-active",
                    herdr_board::state::AttemptStatus::Active,
                ),
            ] {
                state.tasks.insert(
                    task.into(),
                    herdr_board::state::TaskRecord {
                        id: task.into(),
                        channel: "team".into(),
                        state: "claimed".into(),
                        owner: "owner".into(),
                        by_actor: "owner+test-agent".into(),
                        for_actor: None,
                        epoch: 7,
                        needs: vec![],
                        result: None,
                        reason: None,
                        updated_at: String::new(),
                        last_seq: 0,
                        eligible: false,
                        eligibility_reason: String::new(),
                        adopted: None,
                    },
                );
                state.attempts.insert(
                    attempt.into(),
                    herdr_board::state::AttemptRecord {
                        attempt: attempt.into(),
                        task: task.into(),
                        channel: "team".into(),
                        board_epoch: 7,
                        token: herdr_board::board::Secret::new(common::token()).unwrap(),
                        actor: "owner+test-agent".into(),
                        principal: "owner".into(),
                        created_at: String::new(),
                        lease_until: "2099-01-01T00:00:00Z".into(),
                        progress_deadline: "2099-01-01T00:00:00Z".into(),
                        hard_deadline: "2099-01-01T00:00:00Z".into(),
                        status,
                        frozen_reason: None,
                        last_progress_at: None,
                        result_digest: None,
                        manifest_id: None,
                    },
                );
            }
            for index in 0..21 {
                let id = format!("ready-{index:02}");
                state.tasks.insert(
                    id.clone(),
                    herdr_board::state::TaskRecord {
                        id,
                        channel: "team".into(),
                        state: "ready".into(),
                        owner: "owner".into(),
                        by_actor: "owner+test-agent".into(),
                        for_actor: None,
                        epoch: 7,
                        needs: vec![],
                        result: None,
                        reason: None,
                        updated_at: String::new(),
                        last_seq: 0,
                        eligible: true,
                        eligibility_reason: "eligible".into(),
                        adopted: None,
                    },
                );
            }
            Ok(((), true))
        })
        .unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_herdr-board"))
        .args(["ps", "--json", "--file"])
        .arg(&manifest)
        .arg("--connections")
        .arg(&connections)
        .arg("--state-dir")
        .arg(&state_dir)
        .env("HERDR_BOARD_HC", "/nonexistent/herdr-board-test-hc")
        .env_remove("HERDR_BOARD_TOKEN")
        .output()
        .unwrap();
    assert!(output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    let attempts = value["attempts"].as_array().unwrap();
    let done = attempts
        .iter()
        .find(|attempt| attempt["attempt"] == "a-done")
        .unwrap();
    let active = attempts
        .iter()
        .find(|attempt| attempt["attempt"] == "a-active")
        .unwrap();
    assert!(done.get("lease_remaining").is_none());
    assert!(done.get("progress_remaining").is_none());
    assert!(active.get("lease_remaining").is_some());
    assert!(active.get("progress_remaining").is_some());
    assert_eq!(value["held_tasks"], 1);
    assert_eq!(value["held_task_ids"], json!(["task-active"]));
    assert_eq!(value["held_truncated"], false);
    assert_eq!(value["ready_tasks"], 21);
    assert_eq!(value["ready_task_ids"].as_array().unwrap().len(), 20);
    assert_eq!(value["ready_truncated"], true);
    assert!(value["ready_task_ids"]
        .as_array()
        .unwrap()
        .contains(&json!("ready-00")));
    assert_eq!(value["task_source"], "cache");
    assert_eq!(value["tasks_freshness"], "stale");
}

#[test]
fn local_ack_works_offline_from_cached_state_without_receipt() {
    let dir = TempDir::new().unwrap();
    let manifest = dir.path().join("team.yml");
    let connections = dir.path().join("connections.yml");
    let state_dir = dir.path().join("state");
    let url = "http://127.0.0.1:1/api/board";
    std::fs::write(&manifest, common::manifest()).unwrap();
    std::fs::write(
        &connections,
        format!(
            "version: 1\nconnections:\n  shared:\n    url: {url}\n    token_env: MISSING_TOKEN\n"
        ),
    )
    .unwrap();
    let mut scope = common::scope();
    scope.board_url = url.into();
    let store = herdr_board::state::StateStore::open(scope.state_path(&state_dir)).unwrap();
    store
        .with_lock(&scope, "owner+test-agent", |state| {
            state.messages.insert(
                "message".into(),
                herdr_board::state::MessageRecord {
                    id: "message".into(),
                    root_id: "message".into(),
                    channel: "team".into(),
                    text: "observed".into(),
                    by_actor: "other+worker".into(),
                    by_principal: "other".into(),
                    profile: None,
                    author_handle: Some("other".into()),
                    revision: 1,
                    version: 2,
                    created_at: "2026-01-01T00:00:00Z".into(),
                    edited_at: None,
                    deleted: false,
                    labels: BTreeMap::new(),
                    re: None,
                    reply_to: None,
                    visible: true,
                    route_reason: "directed".into(),
                    first_seq: 1,
                    last_seq: 1,
                    routed_to_us: true,
                },
            );
            state.items.insert(
                "n1".into(),
                herdr_board::state::ItemRecord {
                    id: "n1".into(),
                    seq: 1,
                    kind: herdr_board::state::ItemKind::Message,
                    target: "message".into(),
                    revision: Some(1),
                    summary: "observed".into(),
                    observed_at: "2026-01-01T00:00:00Z".into(),
                    returned_at: Some("2026-01-01T00:00:00Z".into()),
                },
            );
            Ok(((), true))
        })
        .unwrap();
    let args = |receipt: bool| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_herdr-board"));
        command
            .args(["ack", "n1", "--json", "--file"])
            .arg(&manifest)
            .arg("--connections")
            .arg(&connections)
            .arg("--state-dir")
            .arg(&state_dir);
        if receipt {
            command.arg("--receipt");
        }
        command.output().unwrap()
    };
    let output = args(false);
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["local"], true);
    assert_eq!(value["revision"], 1);
    let reloaded = store.load(&scope, "owner+test-agent").unwrap().unwrap();
    assert_eq!(reloaded.acks["message:r1"].revision, 1);
    let output = args(true);
    assert!(!output.status.success());
    assert!(output.stderr.is_empty());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["ok"], false);
}

#[test]
fn down_works_from_cache_when_board_is_unreachable() {
    let dir = TempDir::new().unwrap();
    let (core, _) = fake_core(&dir, false);
    let manifest = dir.path().join("team.yml");
    let connections = dir.path().join("connections.yml");
    let state_dir = dir.path().join("state");
    let url = "http://127.0.0.1:1/api/board";
    std::fs::write(&manifest, common::manifest()).unwrap();
    std::fs::write(
        &connections,
        format!(
            "version: 1\nconnections:\n  shared:\n    url: {url}\n    token_env: MISSING_TOKEN\n"
        ),
    )
    .unwrap();
    let mut scope = common::scope();
    scope.board_url = url.into();
    let store = herdr_board::state::StateStore::open(scope.state_path(&state_dir)).unwrap();
    store
        .with_lock(&scope, "owner+test-agent", |state| {
            state.managed_terminals.insert(
                "scout".into(),
                herdr_board::state::ManagedTerminal {
                    agent: "scout".into(),
                    machine: "local".into(),
                    instance: "old-terminal:42".into(),
                    address: "old-terminal".into(),
                    name: "old".into(),
                    started_at: String::new(),
                    team_epoch: state.team_epoch.clone(),
                    status: "running".into(),
                },
            );
            state.operations.insert(
                "terminal-labels/old-terminal:42".into(),
                json!({"herdr.module":"board"}),
            );
            state.attempts.insert(
                "a1".into(),
                herdr_board::state::AttemptRecord {
                    attempt: "a1".into(),
                    task: "task".into(),
                    channel: "team".into(),
                    board_epoch: 7,
                    token: herdr_board::board::Secret::new(common::token()).unwrap(),
                    actor: "owner+test-agent".into(),
                    principal: "owner".into(),
                    created_at: String::new(),
                    lease_until: "2099-01-01T00:00:00Z".into(),
                    progress_deadline: "2099-01-01T00:00:00Z".into(),
                    hard_deadline: "2099-01-01T00:00:00Z".into(),
                    status: herdr_board::state::AttemptStatus::Active,
                    frozen_reason: None,
                    last_progress_at: None,
                    result_digest: None,
                    manifest_id: None,
                },
            );
            Ok(((), true))
        })
        .unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_herdr-board"))
        .args(["down", "--json", "--file"])
        .arg(&manifest)
        .arg("--connections")
        .arg(&connections)
        .arg("--state-dir")
        .arg(&state_dir)
        .env("HERDR_BOARD_HC", &core.path)
        .env_remove("HERDR_BOARD_TOKEN")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["source"], "cache");
    assert_eq!(value["terminals"][0]["status"], "finished");
    let state = store.load(&scope, "owner+test-agent").unwrap().unwrap();
    assert!(state.stopped_epoch.is_some());
    assert!(state.managed_terminals.is_empty());
    assert!(matches!(
        state.attempts["a1"].status,
        herdr_board::state::AttemptStatus::Unknown
    ));
}

#[test]
fn down_stops_generation_and_external_up_clears_it() {
    let server = Server::start(2, |index, _, url| identity_response(index, url).unwrap());
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    herdr_board::core::down(&poller).unwrap();
    assert!(herdr_board::tasks::claim(&poller, "task", None)
        .unwrap_err()
        .to_string()
        .contains("stopped"));
    herdr_board::core::up(&poller, false).unwrap();
    assert!(poller.snapshot().unwrap().stopped_epoch.is_none());
    server.finish();
}
