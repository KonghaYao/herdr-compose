mod common;

use std::collections::BTreeMap;

use common::{Reply, Server};
use herdr_board::board::{BoardClient, Message, Secret};
use herdr_board::config::{Identity, Manifest};
use herdr_board::handoff;
use herdr_board::poll::Poller;
use herdr_board::state::{AttemptRecord, AttemptStatus, HandoffRecord, State};
use herdr_board::tasks;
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
fn task(id: &str, state: &str, epoch: u64) -> Value {
    let mut message = common::message(id);
    message["task"] = json!({"state":state,"owner":"owner","by":"owner+test-agent","epoch":epoch,"needs":[],"claim":if state == "claimed" {json!({"actor":"owner+test-agent","until":"2099-01-01T00:00:00Z"})} else {Value::Null}});
    message
}
fn thread(message: Value) -> Reply {
    Reply::json(200, json!({"message":message,"replies":[],"cursor":null}))
}
fn identity_reply(index: usize, url: &str) -> Option<Reply> {
    match index {
        0 => Some(Reply::json(200, common::discovery(url))),
        1 => Some(Reply::json(200, common::me("owner"))),
        _ => None,
    }
}
fn seed(poller: &Poller<'_>, status: AttemptStatus) {
    poller
        .update(|state| {
            state.attempts.insert(
                "a1".into(),
                AttemptRecord {
                    attempt: "a1".into(),
                    task: "task".into(),
                    channel: "team".into(),
                    board_epoch: 7,
                    token: Secret::new(common::token()).unwrap(),
                    actor: "owner+test-agent".into(),
                    principal: "owner".into(),
                    created_at: "2026-01-01T00:00:00Z".into(),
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
            Ok(())
        })
        .unwrap();
}

#[test]
fn claim_persists_private_attempt_and_second_claim_is_refused() {
    let proof = common::token();
    let echoed = proof.clone();
    let server = Server::start(5, move |index, request, url| {
        if let Some(reply) = identity_reply(index, url) {
            return reply;
        }
        if request.path.ends_with("/claim") {
            assert_eq!(request.body["lease"], 90);
            Reply::json(
                200,
                json!({"task":task("task","claimed",7),"claim":{"epoch":7,"token":echoed,"until":"2099-01-01T00:00:00Z"}}),
            )
        } else {
            thread(task("task", "ready", 6))
        }
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let result = tasks::claim(&poller, "task", Some(90)).unwrap();
    assert!(
        !result.to_string().contains(&proof),
        "claim output leaked private proof"
    );
    let reference = result["attempt"].as_str().unwrap();
    let state = poller.snapshot().unwrap();
    assert_eq!(state.attempts[reference].board_epoch, 7);
    assert!(matches!(
        state.attempts[reference].status,
        AttemptStatus::Active
    ));
    assert_eq!(state.tasks["task"].state, "claimed");
    assert!(!state.tasks["task"].eligible);
    assert!(tasks::claim(&poller, "task", None).is_err());
    server.finish();
}

#[test]
fn lost_claim_response_keeps_unknown_intent_and_never_retries_claim() {
    let server = Server::start(5, |index, request, url| {
        if let Some(reply) = identity_reply(index, url) {
            return reply;
        }
        if request.path.ends_with("/claim") {
            Reply::json(
                503,
                json!({"error":{"code":"unavailable","message":"lost"}}),
            )
        } else {
            thread(task("task", "ready", 6))
        }
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    assert!(tasks::claim(&poller, "task", None).is_err());
    assert!(poller
        .snapshot()
        .unwrap()
        .operations
        .values()
        .any(|op| op["status"] == "unknown"));
    assert!(tasks::claim(&poller, "task", None).is_err());
    server.finish();
}

#[test]
fn lease_progress_and_hard_deadlines_freeze_without_network_and_release_after_freeze() {
    let server = Server::start(4, |index, request, url| {
        if let Some(reply) = identity_reply(index, url) {
            return reply;
        }
        if request.path.ends_with("/release") {
            assert_eq!(request.body["epoch"], 7);
            Reply::json(200, json!({"task":task("task","ready",7)}))
        } else {
            thread(task("task", "claimed", 7))
        }
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    for field in ["lease", "progress", "hard"] {
        seed(&poller, AttemptStatus::Active);
        poller
            .update(|state| {
                let record = state.attempts.get_mut("a1").unwrap();
                match field {
                    "lease" => record.lease_until = "2000-01-01T00:00:00Z".into(),
                    "progress" => record.progress_deadline = "2000-01-01T00:00:00Z".into(),
                    _ => record.hard_deadline = "2000-01-01T00:00:00Z".into(),
                };
                Ok(())
            })
            .unwrap();
        assert!(tasks::attempt(&poller, "task", "a1", false).is_err());
        assert!(matches!(
            poller.snapshot().unwrap().attempts["a1"].status,
            AttemptStatus::Frozen
        ));
    }
    let result = tasks::settle(&poller, "task", "a1", "release", None).unwrap();
    assert_eq!(result["status"], "ready");
    assert!(matches!(
        poller.snapshot().unwrap().attempts["a1"].status,
        AttemptStatus::Released
    ));
    server.finish();
}

#[test]
fn stale_attempt_never_mutates_newer_epoch() {
    let server = Server::start(3, |index, _, url| {
        identity_reply(index, url).unwrap_or_else(|| thread(task("task", "claimed", 8)))
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    seed(&poller, AttemptStatus::Active);
    let result = tasks::settle(&poller, "task", "a1", "release", None).unwrap();
    assert_eq!(result["status"], "released_or_unknown");
    assert_eq!(result["observed_state"], "claimed");
    assert!(matches!(
        poller.snapshot().unwrap().attempts["a1"].status,
        AttemptStatus::Frozen
    ));
    server.finish();
}

#[test]
fn finish_reconciles_same_epoch_and_result_without_second_completion() {
    let result = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let saved = result.clone();
    let server = Server::start(7, move |index, request, url| {
        if let Some(reply) = identity_reply(index, url) {
            return reply;
        }
        if request.path.ends_with("/complete") {
            assert_eq!(request.body["epoch"], 7);
            *saved.lock().unwrap() = request.body["result"].as_str().unwrap().into();
            Reply::json(503, json!({"error":{"code":"unavailable"}}))
        } else if index >= 5 {
            let mut message = task("task", "completed", 7);
            message["task"]["result"] = json!(*saved.lock().unwrap());
            thread(message)
        } else {
            thread(task("task", "claimed", 7))
        }
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    seed(&poller, AttemptStatus::Active);
    let path = dir.path().join("result.json");
    std::fs::write(&path, json!({"evidence":"artifact"}).to_string()).unwrap();
    let result = tasks::finish(&poller, "task", "a1", &path).unwrap();
    assert_eq!(result["status"], "completed");
    assert_eq!(poller.snapshot().unwrap().tasks["task"].state, "completed");
    assert!(!poller.snapshot().unwrap().tasks["task"].eligible);
    let retried = tasks::finish(&poller, "task", "a1", &path).unwrap();
    assert_eq!(retried, result);
    assert!(matches!(
        poller.snapshot().unwrap().attempts["a1"].status,
        AttemptStatus::Completed
    ));
    server.finish();
}

#[test]
fn finish_rejects_large_result_and_missing_adopted_branches() {
    let server = Server::start(4, |index, _, url| {
        identity_reply(index, url).unwrap_or_else(|| thread(task("task", "claimed", 7)))
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    seed(&poller, AttemptStatus::Active);
    let path = dir.path().join("result.json");
    std::fs::write(&path, json!({"evidence":"x".repeat(1100)}).to_string()).unwrap();
    assert!(tasks::finish(&poller, "task", "a1", &path).is_err());
    std::fs::write(&path, "{}").unwrap();
    poller
        .update(|state| {
            state.handoffs.insert(
                "op".into(),
                HandoffRecord {
                    op: "op".into(),
                    parent: "task".into(),
                    parent_epoch: 7,
                    plan_digest: "digest".into(),
                    chunk_ids: vec![],
                    entries: BTreeMap::new(),
                    status: "creating".into(),
                    created_at: "2026-01-01T00:00:00Z".into(),
                },
            );
            Ok(())
        })
        .unwrap();
    assert!(tasks::finish(&poller, "task", "a1", &path).is_err());
    server.finish();
}

#[test]
fn plan_validation_rejects_cycles_self_unknown_and_reserved_labels() {
    for value in [
        json!([{"key":"a","text":"a","needs":["b"]},{"key":"b","text":"b","needs":["a"]}]),
        json!([{"key":"a","text":"a","needs":["a"]}]),
        json!([{"key":"a","text":"a","needs":["missing"]}]),
        json!([{"key":"a","text":"a","labels":{"board.task":"ready"}}]),
        json!([{"key":"a","text":"a"},{"key":"a","text":"duplicate"}]),
    ] {
        assert!(handoff::parse_plan(value, "parent").is_err());
    }
    let plan = handoff::parse_plan(
        json!({"tasks":[{"key":"b","text":"b","needs":["a"]},{"key":"a","text":"a"}]}),
        "parent",
    )
    .unwrap();
    assert_eq!(plan[0].key.as_deref(), Some("a"));
}

#[test]
fn normalized_other_mentions_and_directed_tasks_do_not_duplicate_message_items() {
    let server = Server::start(2, |index, _, url| identity_reply(index, url).unwrap());
    let dir = TempDir::new().unwrap();
    let (identity, _) = setup(&server, &dir);
    let mut state = State::new(identity.scope.clone(), identity.me.actor.clone()).unwrap();
    let mut value = common::message("mention");
    value["text"] = json!("@[other+worker] please check");
    value["by"]["actor"] = json!("third+observer");
    herdr_board::poll::merge(
        &mut state,
        &identity,
        &serde_json::from_value(value).unwrap(),
    )
    .unwrap();
    assert!(state.pending.is_empty());
    let mut value = task("directed", "ready", 1);
    value["by"]["actor"] = json!("other+worker");
    value["task"]["for"] = json!(identity.me.actor);
    value["task"]["needs"] = json!(["unknown-completed-dependency"]);
    let message: Message = serde_json::from_value(value).unwrap();
    herdr_board::poll::merge(&mut state, &identity, &message).unwrap();
    let items = herdr_board::poll::current_items(&state, None, 0, false);
    assert_eq!(items.len(), 1);
    assert!(matches!(items[0].kind, herdr_board::state::ItemKind::Task));
    server.finish();
}

#[test]
fn delegate_chunks_dependencies_and_reconciles_lost_batch_without_duplicate() {
    let stored = std::sync::Arc::new(std::sync::Mutex::new(Value::Null));
    let saved = stored.clone();
    let server = Server::start(6, move |index, request, url| {
        if let Some(reply) = identity_reply(index, url) {
            return reply;
        }
        if index == 4 {
            assert_eq!(request.method, "GET");
            assert!(request.path.contains("/tasks/batch/"));
            return Reply::json(200, saved.lock().unwrap().clone());
        }
        if index == 2 {
            let mut parent = task("task", "claimed", 7);
            parent["labels"] = json!({"herdr.reg":"root","herdr.run":"run"});
            return thread(parent);
        }
        let entries = request.body["tasks"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0]["needs"]
            .as_array()
            .unwrap()
            .contains(&json!("task")));
        assert_eq!(entries[0]["labels"]["herdr.reg"], "root");
        assert_eq!(entries[0]["labels"]["herdr.run"], "run");
        let key = entries[0]["key"].as_str().unwrap();
        let id = format!("child-{key}");
        if index == 5 {
            assert!(entries[0]["needs"]
                .as_array()
                .unwrap()
                .contains(&json!("child-a")));
        }
        let mut message = task(&id, "waiting", 1);
        message["text"] = entries[0]["text"].clone();
        message["labels"] = entries[0]["labels"].clone();
        message["task"]["needs"] = entries[0]["needs"].clone();
        let response = json!({"tasks":[message]});
        if index == 3 {
            *saved.lock().unwrap() = response;
            Reply::json(503, json!({"error":{"code":"unavailable"}}))
        } else {
            Reply::json(200, response)
        }
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    seed(&poller, AttemptStatus::Active);
    let path = dir.path().join("plan.json");
    std::fs::write(
        &path,
        json!([{"key":"a","text":"first"},{"key":"b","text":"second","needs":["a"]}]).to_string(),
    )
    .unwrap();
    let result = handoff::delegate(&poller, "task", "a1", "split", &path).unwrap();
    assert_eq!(result["chunk_count"], 2);
    assert_eq!(result["entries"]["b"], "child-b");
    assert_eq!(
        poller.snapshot().unwrap().handoffs["split"].status,
        "created"
    );
    server.finish();
}

#[test]
fn replacement_authorization_reads_branches_and_legacy_replacements() {
    for (label, body, allowed) in [
        (
            "branches",
            json!({"branches":[{"id":"child","required":true,"replaces":"old"}]}),
            true,
        ),
        ("legacy", json!({"replacements":{"old":"child"}}), true),
        (
            "superseded",
            json!({"branches":[{"id":"replacement","required":true,"replaces":"child"}]}),
            false,
        ),
        (
            "wrong",
            json!({"branches":[{"id":"other","required":true,"replaces":"old"}]}),
            false,
        ),
    ] {
        let server = Server::start(3, move |index, _, url| {
            if let Some(reply) = identity_reply(index, url) {
                return reply;
            }
            let mut manifest = common::message("manifest");
            manifest["labels"] = json!({"herdr.manifest":"1"});
            manifest["text"] = json!(body.to_string());
            Reply::json(
                200,
                json!({"message":common::message("root"),"replies":[manifest],"cursor":null}),
            )
        });
        let dir = TempDir::new().unwrap();
        let (identity, client) = setup(&server, &dir);
        let poller = Poller::new(&identity, &client).unwrap();
        let mut child = task("child", "ready", 1);
        child["labels"] = json!({
            "herdr.reg":"root",
            "herdr.run":"run",
            "herdr.replaces":"old"
        });
        let child: Message = serde_json::from_value(child).unwrap();
        let result = tasks::authorize(&poller, &child);
        assert_eq!(result.is_ok(), allowed, "replacement case failed: {label}");
        if !allowed {
            let message = result.unwrap_err().to_string();
            assert!(
                message.contains("superseded") || message.contains("pending_adoption"),
                "{label}: {message}"
            );
        }
        server.finish();
    }
}

#[test]
fn managed_branch_without_replaces_is_superseded_from_goal_root_manifest() {
    let server = Server::start(3, |index, _, url| {
        if let Some(reply) = identity_reply(index, url) {
            return reply;
        }
        let mut manifest = common::message("manifest");
        manifest["labels"] = json!({"herdr.manifest":"1"});
        manifest["text"] = json!(
            json!({"branches":[{"id":"replacement","required":true,"replaces":"child"}]})
                .to_string()
        );
        Reply::json(
            200,
            json!({"message":common::message("root"),"replies":[manifest],"cursor":null}),
        )
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let mut child = task("child", "ready", 1);
    child["labels"] = json!({
        "herdr.reg":"root",
        "herdr.run":"run",
        "herdr.plan":"plan"
    });
    let child: Message = serde_json::from_value(child).unwrap();
    let error = tasks::authorize(&poller, &child).unwrap_err().to_string();
    assert!(error.contains("superseded"), "{error}");
    server.finish();
}

#[test]
fn settled_attempts_refuse_work_without_changing_status() {
    let server = Server::start(2, |index, _, url| identity_reply(index, url).unwrap());
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    seed(&poller, AttemptStatus::Completed);
    let plan = dir.path().join("plan.json");
    std::fs::write(&plan, "[]").unwrap();
    let errors = [
        tasks::progress(&poller, "task", "a1", "text", None).unwrap_err(),
        tasks::settle(&poller, "task", "a1", "fail", Some("reason")).unwrap_err(),
        tasks::settle(&poller, "task", "a1", "block", Some("reason")).unwrap_err(),
        handoff::delegate(&poller, "task", "a1", "split", &plan).unwrap_err(),
    ];
    for error in errors {
        assert!(
            error.to_string().contains("attempt already settled"),
            "{error}"
        );
    }
    assert!(matches!(
        poller.snapshot().unwrap().attempts["a1"].status,
        AttemptStatus::Completed
    ));
    poller
        .update(|state| {
            let record = state.attempts.get_mut("a1").unwrap();
            record.status = AttemptStatus::Frozen;
            record.frozen_reason = Some("original freeze".into());
            Ok(())
        })
        .unwrap();
    let error = tasks::progress(&poller, "task", "a1", "text", None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("frozen"), "{error}");
    let state = poller.snapshot().unwrap();
    assert!(matches!(state.attempts["a1"].status, AttemptStatus::Frozen));
    assert_eq!(
        state.attempts["a1"].frozen_reason.as_deref(),
        Some("original freeze")
    );
    server.finish();
}

#[test]
fn adopt_consolidates_multiple_delegate_plans_into_one_manifest() {
    let captured = std::sync::Arc::new(std::sync::Mutex::new(Value::Null));
    let saved = captured.clone();
    let server = Server::start(5, move |index, request, url| {
        if let Some(reply) = identity_reply(index, url) {
            return reply;
        }
        if index == 2 || index == 3 {
            let (id, plan, digest) = if index == 2 {
                ("child1", "op1", "d1")
            } else {
                ("child2", "op2", "d2")
            };
            let mut message = task(id, "waiting", 1);
            message["labels"] = json!({"herdr.plan":plan,"herdr.digest":digest});
            message["task"]["needs"] = json!(["task"]);
            return thread(message);
        }
        let body: Value = serde_json::from_str(request.body["text"].as_str().unwrap()).unwrap();
        let digest = handoff::manifest_digest(&body).unwrap();
        assert_eq!(body["digest"], digest);
        *saved.lock().unwrap() = body.clone();
        let mut message = common::message("handoff");
        message["re"] = json!("task");
        message["text"] = request.body["text"].clone();
        message["labels"] = request.body["labels"].clone();
        Reply::json(200, json!({"message":message}))
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    seed(&poller, AttemptStatus::Active);
    poller
        .update(|state| {
            for (op, digest, key, child) in
                [("op1", "d1", "a", "child1"), ("op2", "d2", "b", "child2")]
            {
                state.handoffs.insert(
                    op.into(),
                    HandoffRecord {
                        op: op.into(),
                        parent: "task".into(),
                        parent_epoch: 7,
                        plan_digest: digest.into(),
                        chunk_ids: vec![format!("{op}/chunk")],
                        entries: BTreeMap::from([(key.into(), child.into())]),
                        status: "created".into(),
                        created_at: "2026-01-01T00:00:00Z".into(),
                    },
                );
            }
            Ok(())
        })
        .unwrap();
    let record = poller.snapshot().unwrap().attempts["a1"].clone();
    let mut result = json!({});
    handoff::adopt(&poller, &record, &mut result).unwrap();
    assert_eq!(result["plans"], json!(["op1", "op2"]));
    assert_eq!(result["manifest"], "handoff");
    let body = captured.lock().unwrap().clone();
    assert_eq!(body["kind"], "handoff");
    assert_eq!(body["parent"], "task");
    assert_eq!(body["plans"]["op1"]["branches"]["a"], "child1");
    assert_eq!(body["plans"]["op2"]["branches"]["b"], "child2");
    assert_eq!(body["branches"]["a"], "child1");
    assert_eq!(body["branches"]["b"], "child2");
    server.finish();
}

#[test]
fn consolidated_adoption_authorizes_only_the_matching_plan_digest_and_branch() {
    let parent_result =
        json!({"manifest":"manifest","digest":"overall","by":"owner+test-agent"}).to_string();
    let manifest_body = json!({
        "version":1,
        "kind":"handoff",
        "parent":"parent",
        "parent_epoch":7,
        "plans":{
            "op1":{"digest":"d1","branches":{"a":"child1"}},
            "op2":{"digest":"d2","branches":{"b":"child2"}}
        },
        "branches":{"a":"child1","b":"child2"},
        "by":"owner+test-agent",
        "digest":"overall"
    });
    let server = Server::start(8, move |index, request, url| {
        if let Some(reply) = identity_reply(index, url) {
            return reply;
        }
        if request.path.ends_with("/parent") {
            let mut parent = task("parent", "completed", 7);
            parent["task"]["result"] = json!(parent_result);
            let mut manifest = common::message("manifest");
            manifest["re"] = json!("parent");
            manifest["text"] = json!(manifest_body.to_string());
            return Reply::json(
                200,
                json!({"message":parent,"replies":[manifest],"cursor":null}),
            );
        }
        let id = request.path.split('/').next_back().unwrap();
        thread(task(id, "ready", 1))
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    for (id, plan, digest) in [("child1", "op1", "d1"), ("child2", "op2", "d2")] {
        let mut child = task(id, "ready", 1);
        child["labels"] = json!({
            "herdr.parent":"parent",
            "herdr.plan":plan,
            "herdr.digest":digest
        });
        tasks::authorize(&poller, &serde_json::from_value(child).unwrap()).unwrap();
        assert_eq!(
            poller.snapshot().unwrap().tasks[id]
                .adopted
                .as_ref()
                .unwrap()
                .digest,
            digest
        );
    }
    let mut crossing = task("crossing", "ready", 1);
    crossing["labels"] = json!({
        "herdr.parent":"parent",
        "herdr.plan":"op2",
        "herdr.digest":"d1"
    });
    let error = tasks::authorize(&poller, &serde_json::from_value(crossing).unwrap())
        .unwrap_err()
        .to_string();
    assert!(error.contains("pending_adoption"), "{error}");
    server.finish();
}

#[test]
fn finish_recovers_active_attempt_when_board_already_completed_same_result() {
    let content = json!({"evidence":"artifact","attempt":"a1","by":"owner+test-agent"}).to_string();
    let board_content = content.clone();
    let server = Server::start(3, move |index, _, url| {
        if let Some(reply) = identity_reply(index, url) {
            return reply;
        }
        let mut message = task("task", "completed", 7);
        message["task"]["result"] = json!(board_content);
        thread(message)
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    seed(&poller, AttemptStatus::Active);
    poller
        .update(|state| {
            state.operations.insert(
                "a1/complete".into(),
                json!({"operation":"complete","epoch":7,"content":content}),
            );
            Ok(())
        })
        .unwrap();
    let path = dir.path().join("result.json");
    std::fs::write(&path, json!({"evidence":"artifact"}).to_string()).unwrap();
    let result = tasks::finish(&poller, "task", "a1", &path).unwrap();
    assert_eq!(result["status"], "completed");
    assert!(matches!(
        poller.snapshot().unwrap().attempts["a1"].status,
        AttemptStatus::Completed
    ));
    server.finish();
}

#[test]
fn release_uncertain_retries_when_still_held_and_reports_when_not_held() {
    let server = Server::start(6, |index, request, url| {
        if let Some(reply) = identity_reply(index, url) {
            return reply;
        }
        if index == 5 {
            assert_eq!(request.path, "/api/board/tasks/task/release");
            return Reply::json(200, json!({"task":task("task","ready",7)}));
        }
        if index == 3 {
            assert_eq!(request.path, "/api/board/tasks/task/release");
            return Reply::json(503, json!({"error":{"code":"unavailable"}}));
        }
        thread(task("task", "claimed", 7))
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    seed(&poller, AttemptStatus::Active);
    let result = tasks::settle(&poller, "task", "a1", "release", None).unwrap();
    assert_eq!(result["status"], "ready");
    assert!(matches!(
        poller.snapshot().unwrap().attempts["a1"].status,
        AttemptStatus::Released
    ));
    server.finish();
}

#[test]
fn release_when_not_held_returns_released_or_unknown_before_writing() {
    let server = Server::start(3, |index, request, url| {
        if let Some(reply) = identity_reply(index, url) {
            return reply;
        }
        assert_eq!(request.method, "GET");
        thread(task("task", "ready", 7))
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    seed(&poller, AttemptStatus::Active);
    let result = tasks::settle(&poller, "task", "a1", "release", None).unwrap();
    assert_eq!(result["status"], "released_or_unknown");
    assert_eq!(result["observed_state"], "ready");
    assert!(matches!(
        poller.snapshot().unwrap().attempts["a1"].status,
        AttemptStatus::Released
    ));
    server.finish();
}

#[test]
fn fail_and_block_response_mismatch_is_refused() {
    for operation in ["fail", "block"] {
        let server = Server::start(4, move |index, _request, url| {
            if let Some(reply) = identity_reply(index, url) {
                return reply;
            }
            if index == 2 {
                return thread(task("task", "claimed", 7));
            }
            let mut message = task(
                "task",
                if operation == "fail" {
                    "failed"
                } else {
                    "blocked"
                },
                7,
            );
            message["task"]["reason"] = json!("different reason");
            Reply::json(200, json!({"task":message}))
        });
        let dir = TempDir::new().unwrap();
        let (identity, client) = setup(&server, &dir);
        let poller = Poller::new(&identity, &client).unwrap();
        seed(&poller, AttemptStatus::Active);
        let error = tasks::settle(&poller, "task", "a1", operation, Some("reason"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("operation_conflict"), "{operation}: {error}");
        server.finish();
    }
}

#[test]
fn forged_registration_with_ineffective_acceptor_is_refused() {
    let server = Server::start(3, |index, _, url| {
        if let Some(reply) = identity_reply(index, url) {
            return reply;
        }
        let root = common::message("root");
        let mut reg = common::message("reg");
        reg["labels"] = json!({"herdr.registration":"1"});
        reg["text"] = json!(
            json!({"root":"root","entry":"entry","op":"run","by":"owner+test-agent","acceptor":"stranger+worker"})
                .to_string()
        );
        Reply::json(200, json!({"message":root,"replies":[reg],"cursor":null}))
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let mut entry = task("entry", "ready", 1);
    entry["labels"] = json!({"herdr.entry":"1","herdr.run":"run","herdr.reg":"root"});
    let error = tasks::authorize(&poller, &serde_json::from_value(entry).unwrap())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("registration is missing or unauthorized"),
        "{error}"
    );
    server.finish();
}

#[test]
fn batch_too_large_splits_deterministically_and_keeps_parent_dependencies() {
    let server = Server::start(6, |index, request, url| {
        if let Some(reply) = identity_reply(index, url) {
            return reply;
        }
        if index == 2 {
            return thread(task("task", "claimed", 7));
        }
        if index == 3 {
            assert_eq!(request.body["tasks"].as_array().unwrap().len(), 2);
            return Reply::json(422, json!({"error":{"code":"batch_too_large"}}));
        }
        let entries = request.body["tasks"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry["needs"], json!(["task"]));
        let mut message = task(&format!("child-{index}"), "waiting", 1);
        message["text"] = entry["text"].clone();
        message["labels"] = entry["labels"].clone();
        message["task"]["needs"] = entry["needs"].clone();
        Reply::json(200, json!({"tasks":[message]}))
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    seed(&poller, AttemptStatus::Active);
    let path = dir.path().join("plan.json");
    std::fs::write(
        &path,
        json!([{"key":"a","text":"first"},{"key":"b","text":"second"}]).to_string(),
    )
    .unwrap();
    let result = handoff::delegate(&poller, "task", "a1", "split", &path).unwrap();
    assert_eq!(result["entries"].as_object().unwrap().len(), 2);
    server.finish();
}

#[test]
fn run_registers_root_entry_and_stable_registration_and_rejects_conflict() {
    let server = Server::start(8, |index, request, url| {
        if let Some(reply) = identity_reply(index, url) {
            return reply;
        }
        if request.method == "GET" {
            return Reply::json(404, json!({"error":{"code":"post_not_found"}}));
        }
        let is_task = request.path.ends_with("/tasks");
        let id = if is_task {
            "entry"
        } else if request.body.get("re").is_some() {
            "registration"
        } else {
            "root"
        };
        let mut message = if is_task {
            task(id, "ready", 1)
        } else {
            common::message(id)
        };
        message["text"] = request.body["text"].clone();
        message["labels"] = request.body["labels"].clone();
        message["re"] = request.body["re"].clone();
        if id == "registration" {
            let body: Value = serde_json::from_str(message["text"].as_str().unwrap()).unwrap();
            assert_eq!(body["root"], "root");
            assert_eq!(body["entry"], "entry");
            assert_eq!(body["by"], "owner+test-agent");
        }
        Reply::json(
            200,
            if is_task {
                json!({"task":message})
            } else {
                json!({"message":message})
            },
        )
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let result = handoff::run(
        &poller,
        "investigate",
        "goal-op",
        "owner+critic",
        Some("Investigate startup"),
        "",
    )
    .unwrap();
    assert_eq!(result["root"], "root");
    assert_eq!(result["entry"], "entry");
    assert_eq!(
        result["observation"],
        "registered; no poll observed from this state yet"
    );
    assert!(result["note"]
        .as_str()
        .unwrap()
        .contains("root is the goal thread"));
    assert!(result["note"].as_str().unwrap().contains("entry"));
    assert!(handoff::run(
        &poller,
        "implement",
        "goal-op",
        "owner+critic",
        Some("Different"),
        ""
    )
    .is_err());
    server.finish();
}

#[test]
fn completed_parent_manifest_authorizes_child_and_registration_authorizes_entry() {
    let mut child = task("child", "ready", 1);
    child["labels"] = json!({"herdr.parent":"parent","herdr.plan":"plan","herdr.digest":"digest"});
    let child_message = child.clone();
    let server = Server::start(5, move |index, _, url| {
        if let Some(reply) = identity_reply(index, url) {
            return reply;
        }
        if index == 2 {
            return Reply::json(
                200,
                json!({"message":child_message,"replies":[],"cursor":null}),
            );
        }
        if index == 3 {
            let mut root = task("parent", "completed", 7);
            root["task"]["result"] = json!(
                json!({"manifest":"manifest","digest":"digest","by":"owner+test-agent"})
                    .to_string()
            );
            let mut manifest = common::message("manifest");
            manifest["re"] = json!("parent");
            manifest["labels"] = json!({"herdr.handoff":"1"});
            manifest["text"] = json!(json!({"parent":"parent","parent_epoch":7,"plan":"plan","digest":"digest","branches":{"a":"child"}}).to_string());
            Reply::json(
                200,
                json!({"message":root,"replies":[manifest],"cursor":null}),
            )
        } else {
            let root = common::message("root");
            let mut reg = common::message("reg");
            reg["labels"] = json!({"herdr.registration":"1"});
            reg["text"] = json!(
                json!({"root":"root","entry":"entry","op":"run","by":"owner+test-agent","acceptor":"owner+test-agent"})
                    .to_string()
            );
            Reply::json(200, json!({"message":root,"replies":[reg],"cursor":null}))
        }
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    tasks::authorize(&poller, &serde_json::from_value(child).unwrap()).unwrap();
    assert_eq!(
        poller.snapshot().unwrap().tasks["child"]
            .adopted
            .as_ref()
            .unwrap()
            .manifest,
        "manifest"
    );
    let mut entry = task("entry", "ready", 1);
    entry["labels"] = json!({"herdr.entry":"1","herdr.run":"run","herdr.reg":"root"});
    tasks::authorize(&poller, &serde_json::from_value(entry).unwrap()).unwrap();
    server.finish();
}

#[test]
fn replacement_requires_latest_authorized_mapping() {
    for valid in [false, true] {
        let server = Server::start(3, move |index, _, url| {
            if let Some(reply) = identity_reply(index, url) {
                return reply;
            }
            let mut manifest = common::message("manifest");
            manifest["labels"] = json!({"herdr.manifest":"1"});
            manifest["text"] =
                json!(json!({"replacements":{"old":if valid {"new"} else {"other"}}}).to_string());
            Reply::json(
                200,
                json!({"message":common::message("root"),"replies":[manifest],"cursor":null}),
            )
        });
        let dir = TempDir::new().unwrap();
        let (identity, client) = setup(&server, &dir);
        let poller = Poller::new(&identity, &client).unwrap();
        let mut value = task("new", "ready", 1);
        value["re"] = json!("root");
        value["labels"] = json!({"herdr.replaces":"old"});
        assert_eq!(
            tasks::authorize(&poller, &serde_json::from_value(value).unwrap()).is_ok(),
            valid
        );
        server.finish();
    }
}

#[test]
fn progress_renews_original_claim_and_fail_block_use_original_epoch() {
    for action in ["progress", "fail", "block"] {
        let count = if action == "progress" { 5 } else { 4 };
        let server = Server::start(count, move |index, request, url| {
            if let Some(reply) = identity_reply(index, url) {
                return reply;
            }
            if index == 2 {
                return thread(task("task", "claimed", 7));
            }
            if request.path.ends_with("/messages") {
                assert_eq!(request.body["id"], "progress-op");
                let mut message = common::message("progress");
                message["re"] = json!("task");
                message["text"] = request.body["text"].clone();
                return Reply::json(200, json!({"message":message}));
            }
            assert_eq!(request.body["epoch"], 7);
            let state = match action {
                "progress" => "claimed",
                "fail" => "failed",
                _ => "blocked",
            };
            let mut message = task("task", state, 7);
            message["task"]["reason"] = request.body["reason"].clone();
            Reply::json(200, json!({"task":message,"until":"2099-01-01T00:00:00Z"}))
        });
        let dir = TempDir::new().unwrap();
        let (identity, client) = setup(&server, &dir);
        let poller = Poller::new(&identity, &client).unwrap();
        seed(&poller, AttemptStatus::Active);
        let result = if action == "progress" {
            tasks::progress(
                &poller,
                "task",
                "a1",
                "Evidence collected",
                Some("progress-op"),
            )
        } else {
            tasks::settle(&poller, "task", "a1", action, Some("reason"))
        };
        assert!(result.is_ok());
        let state = poller.snapshot().unwrap();
        assert!(!state.audit.is_empty());
        if action == "progress" {
            assert!(state.attempts["a1"].last_progress_at.is_some());
        }
        server.finish();
    }
}

#[test]
fn finish_posts_fixed_handoff_manifest_before_completion() {
    let server = Server::start(7, |index, request, url| {
        if let Some(reply) = identity_reply(index, url) {
            return reply;
        }
        if index == 2 || index == 5 {
            return thread(task("task", "claimed", 7));
        }
        if index == 3 {
            let mut child = task("child", "waiting", 1);
            child["task"]["needs"] = json!(["task"]);
            child["labels"] = json!({"herdr.plan":"split","herdr.digest":"digest"});
            return thread(child);
        }
        if index == 4 {
            assert_eq!(request.body["id"], "split/a1/handoff");
            assert_eq!(request.body["labels"]["herdr.handoff"], "1");
            let mut message = common::message("manifest");
            message["re"] = json!("task");
            message["text"] = request.body["text"].clone();
            message["labels"] = request.body["labels"].clone();
            return Reply::json(200, json!({"message":message}));
        }
        let result: Value = serde_json::from_str(request.body["result"].as_str().unwrap()).unwrap();
        assert_eq!(result["manifest"], "manifest");
        assert_eq!(result["digest"], "digest");
        let mut message = task("task", "completed", 7);
        message["task"]["result"] = request.body["result"].clone();
        Reply::json(200, json!({"task":message}))
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    seed(&poller, AttemptStatus::Active);
    poller
        .update(|state| {
            state.handoffs.insert(
                "split".into(),
                HandoffRecord {
                    op: "split".into(),
                    parent: "task".into(),
                    parent_epoch: 7,
                    plan_digest: "digest".into(),
                    chunk_ids: vec!["chunk".into()],
                    entries: BTreeMap::from([("a".into(), "child".into())]),
                    status: "created".into(),
                    created_at: "2026-01-01T00:00:00Z".into(),
                },
            );
            Ok(())
        })
        .unwrap();
    let path = dir.path().join("result.json");
    std::fs::write(&path, "{}").unwrap();
    assert!(tasks::finish(&poller, "task", "a1", &path).is_ok());
    assert_eq!(
        poller.snapshot().unwrap().attempts["a1"]
            .manifest_id
            .as_deref(),
        Some("manifest")
    );
    server.finish();
}

#[test]
fn watermark_never_regresses_and_message_ack_defaults_to_last_returned_revision() {
    let server = Server::start(9, |index, request, url| {
        if let Some(reply) = identity_reply(index, url) {
            return reply;
        }
        if request.path.contains("/events?") {
            Reply::json(200, json!({"events":[],"cursor":"head"}))
        } else if request.path.contains("/messages?") {
            Reply::json(200, json!({"messages":[],"cursor":null}))
        } else {
            Reply::json(200, json!({"tasks":[],"cursor":null}))
        }
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let mut message: Message = serde_json::from_value(common::message("m")).unwrap();
    message.by.actor = "other+worker".into();
    message.text = "@test-agent one".into();
    poller
        .update(|state| herdr_board::poll::merge(state, &identity, &message))
        .unwrap();
    let first = poller
        .next(None, std::time::Duration::ZERO, None, false)
        .unwrap();
    assert_eq!(first["next_position"], "w1");
    message.version += 1;
    message.revision += 1;
    message.text = "@test-agent edit".into();
    poller
        .update(|state| herdr_board::poll::merge(state, &identity, &message))
        .unwrap();
    let ack = herdr_board::inbox::ack(&poller, "m", None, false, None).unwrap();
    assert_eq!(ack["revision"], 1);
    herdr_board::inbox::ack(&poller, "n2", None, false, None).unwrap();
    let second = poller
        .next(None, std::time::Duration::ZERO, Some("w1"), false)
        .unwrap();
    assert_eq!(second["next_position"], "w1");
    server.finish();
}

#[test]
fn nonduplicate_409_reply_error_is_not_reconciled() {
    let server = Server::start(4, |index, request, url| {
        if let Some(reply) = identity_reply(index, url) {
            return reply;
        }
        if index == 2 {
            return thread(common::message("root"));
        }
        assert_eq!(request.method, "POST");
        Reply::json(
            409,
            json!({"error":{"code":"newer_message","message":"read the new revision"}}),
        )
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let error = herdr_board::inbox::reply(&poller, "root", "op", "hello", &[]).unwrap_err();
    assert!(error.to_string().starts_with("newer_message:"));
    server.finish();
}

#[test]
fn entry_requires_registration_and_child_requires_parent_adoption() {
    let server = Server::start(4, |index, _, url| {
        if let Some(reply) = identity_reply(index, url) {
            return reply;
        }
        thread(task(if index == 2 { "root" } else { "parent" }, "ready", 1))
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = setup(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let mut value = task("entry", "ready", 1);
    value["labels"] = json!({"herdr.entry":"1","herdr.run":"run","herdr.reg":"root"});
    assert!(tasks::authorize(&poller, &serde_json::from_value(value).unwrap()).is_err());
    let mut value = task("child", "ready", 1);
    value["labels"] = json!({"herdr.parent":"parent","herdr.plan":"op"});
    assert!(tasks::authorize(&poller, &serde_json::from_value(value).unwrap()).is_err());
    server.finish();
}
