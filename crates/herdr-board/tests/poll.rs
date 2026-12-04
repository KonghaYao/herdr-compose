mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::{Reply, Server};
use herdr_board::board::{BoardClient, Message};
use herdr_board::config::{Identity, Manifest};
use herdr_board::inbox;
use herdr_board::poll::{self, Poller};
use herdr_board::state::{AckRecord, State, StateStore};
use serde_json::{json, Value};
use tempfile::TempDir;

fn identity(server: &Server, dir: &TempDir) -> (Identity, BoardClient) {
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
fn actor_message(id: &str, text: &str, version: i64, revision: i64) -> Message {
    let mut value = common::message(id);
    value["text"] = json!(text);
    value["version"] = json!(version);
    value["revision"] = json!(revision);
    value["by"]["actor"] = json!("other+worker");
    value["by"]["principal"] = json!("other");
    serde_json::from_value(value).unwrap()
}
fn task(id: &str) -> Value {
    let mut value = common::message(id);
    value["task"] =
        json!({"state":"ready","owner":"owner","by":"owner+test-agent","epoch":1,"needs":[]});
    value
}
fn empty_board(index: usize, request: common::Request, url: &str) -> Reply {
    if index == 0 {
        return Reply::json(200, common::discovery(url));
    }
    if index == 1 {
        return Reply::json(200, common::me("owner"));
    }
    if request.path.contains("/events?") {
        return Reply::json(200, json!({"events":[],"cursor":"head"}));
    }
    if request.path.contains("/messages?") {
        return Reply::json(200, json!({"messages":[],"cursor":null}));
    }
    if request.path.contains("/tasks?") {
        return Reply::json(200, json!({"tasks":[],"cursor":null}));
    }
    panic!("unexpected fake Board path");
}

#[test]
fn baseline_empty_history_checks_independent_tasks_and_events() {
    let server = Server::start(7, empty_board);
    let dir = TempDir::new().unwrap();
    let (identity, client) = identity(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let result = poller.next(None, Duration::ZERO, None, false).unwrap();
    assert_eq!(result["reason"], "empty");
    assert_eq!(result["coverage"]["status"], "complete");
    assert_eq!(result["coverage"]["history"], "complete");
    let state = poller.snapshot().unwrap();
    assert!(state.progress.unwrap().initialised);
    assert!(state.waits.is_empty());
    assert_eq!(state.last_seq, 0);
    server.finish();
}

#[test]
fn mention_routing_version_guards_acks_tombstones_and_own_suppression() {
    let server = Server::start(2, |index, _, url| {
        if index == 0 {
            Reply::json(200, common::discovery(url))
        } else {
            Reply::json(200, common::me("owner"))
        }
    });
    let dir = TempDir::new().unwrap();
    let (identity, _) = identity(&server, &dir);
    let mut state = State::new(identity.scope.clone(), identity.me.actor.clone()).unwrap();
    for (index, text) in [
        "@[owner+test-agent] hello",
        "@tester hello",
        "@test-agent hello",
    ]
    .iter()
    .enumerate()
    {
        poll::merge(
            &mut state,
            &identity,
            &actor_message(&format!("m{index}"), text, 2, 1),
        )
        .unwrap();
    }
    assert_eq!(poll::current_items(&state, None, 0, true).len(), 3);
    let first = actor_message("m0", "@[owner+test-agent] changed", 3, 2);
    poll::merge(&mut state, &identity, &first).unwrap();
    state.acks.insert(
        poll::ack_key("m0", 1),
        AckRecord {
            revision: 1,
            at: poll::now(),
            by: identity.me.actor.clone(),
            receipt: None,
        },
    );
    assert!(poll::current_items(&state, None, 0, true)
        .iter()
        .any(|i| i.target == "m0" && i.revision == Some(2)));
    let before = state.last_seq;
    poll::merge(
        &mut state,
        &identity,
        &actor_message("m0", "late old message", 2, 1),
    )
    .unwrap();
    assert_eq!(state.messages["m0"].revision, 2);
    let mut label = first.clone();
    label.version = 4;
    label.labels.insert("label".into(), "value".into());
    poll::merge(&mut state, &identity, &label).unwrap();
    assert_eq!(before, state.last_seq);
    let mut deleted = label.clone();
    deleted.deleted = true;
    deleted.version = 5;
    poll::merge(&mut state, &identity, &deleted).unwrap();
    let mut revival = first;
    revival.version = 6;
    poll::merge(&mut state, &identity, &revival).unwrap();
    assert!(state.messages["m0"].deleted && state.messages["m0"].text.is_empty());
    assert!(!poll::current_items(&state, None, 0, true)
        .iter()
        .any(|i| i.target == "m0"));
    let mut own = actor_message("own", "@test-agent hello", 2, 1);
    own.by.actor = identity.me.actor.clone();
    poll::merge(&mut state, &identity, &own).unwrap();
    assert!(!state.messages["own"].visible);
    assert_eq!(state.last_seq, before);
    server.finish();
}

#[test]
fn direct_reply_pending_context_and_label_routing() {
    let server = Server::start(2, |index, _, url| {
        if index == 0 {
            Reply::json(200, common::discovery(url))
        } else {
            Reply::json(200, common::me("owner"))
        }
    });
    let dir = TempDir::new().unwrap();
    let (identity, _) = identity(&server, &dir);
    let mut state = State::new(identity.scope.clone(), identity.me.actor.clone()).unwrap();
    let mut reply = actor_message("reply", "response", 2, 1);
    reply.re = Some("own".into());
    reply.reply_to = Some("own".into());
    poll::merge(&mut state, &identity, &reply).unwrap();
    assert_eq!(state.pending.len(), 1);
    let mut own = actor_message("own", "question", 2, 1);
    own.by.actor = identity.me.actor.clone();
    poll::merge(&mut state, &identity, &own).unwrap();
    poll::reroute(&mut state, &identity).unwrap();
    assert!(state.pending.is_empty());
    assert!(state.messages["reply"].visible);
    let mut labeled = actor_message("labeled", "no textual mention", 2, 1);
    labeled
        .labels
        .insert("herdr.to".into(), identity.agent.clone());
    poll::merge(&mut state, &identity, &labeled).unwrap();
    assert_eq!(poll::current_items(&state, None, 0, true).len(), 2);
    let not_ours = actor_message("unrelated", "x@testerSuffix @test-agent-other", 2, 1);
    poll::merge(&mut state, &identity, &not_ours).unwrap();
    assert!(!state.messages["unrelated"].visible);
    server.finish();
}

#[test]
fn empty_events_still_discovers_ready_task() {
    let server = Server::start(7, |index, request, url| {
        if request.path.contains("/tasks?") && request.path.contains("state=ready") {
            return Reply::json(
                200,
                json!({"tasks":[{"message":task("ready"),"replies":0,"last":null}],"cursor":null}),
            );
        }
        empty_board(index, request, url)
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = identity(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let result = poller.next(None, Duration::ZERO, None, false).unwrap();
    assert_eq!(result["reason"], "items");
    assert!(result["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["kind"] == "task" && i["target"] == "ready"));
    server.finish();
}

#[test]
fn shared_event_cursors_and_empty_advancing_pages_do_not_skip_messages() {
    let server = Server::start(9, |index, request, url| match index {
        6 => {
            let a = actor_message("a", "@test-agent first", 2, 1);
            let b = actor_message("b", "@test-agent second", 2, 1);
            Reply::json(
                200,
                json!({"events":[{"cursor":"same","type":"message","payload":{},"message":a},{"cursor":"same","type":"message","payload":{},"message":b}],"cursor":"page1"}),
            )
        }
        7 => {
            assert!(request.path.contains("after=page1"));
            Reply::json(200, json!({"events":[],"cursor":"page2"}))
        }
        8 => {
            assert!(request.path.contains("after=page2"));
            Reply::json(200, json!({"events":[],"cursor":"page2"}))
        }
        _ => empty_board(index, request, url),
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = identity(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let result = poller.next(None, Duration::ZERO, None, false).unwrap();
    assert_eq!(result["items"].as_array().unwrap().len(), 2);
    assert_eq!(result["coverage"]["status"], "complete");
    assert_eq!(
        poller
            .snapshot()
            .unwrap()
            .progress
            .unwrap()
            .cursor
            .as_deref(),
        Some("page2")
    );
    server.finish();
}

#[test]
fn source_failure_is_never_empty_and_since_is_bound_to_thread_scope() {
    let server = Server::start(7, |index, request, url| {
        if index == 5 {
            return Reply::json(
                503,
                json!({"error":{"code":"unavailable","message":"offline"}}),
            );
        }
        empty_board(index, request, url)
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = identity(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let result = poller.next(None, Duration::ZERO, None, false).unwrap();
    assert_eq!(result["reason"], "partial");
    assert_eq!(result["coverage"]["sources"]["tasks"], "unavailable");
    let state = poller.snapshot().unwrap();
    let filter = poll::watermark_key(&identity, None);
    assert_eq!(
        poll::validate_since(&state, &filter, Some("w0")).unwrap(),
        0
    );
    assert!(poll::validate_since(
        &state,
        &poll::watermark_key(&identity, Some("other")),
        Some("w0")
    )
    .is_err());
    assert!(poll::validate_since(&state, &filter, Some("w999")).is_err());
    assert!(poll::validate_since(&state, &filter, Some("bad")).is_err());
    server.finish();
}

#[test]
fn baseline_resume_markers_survive_partial_scan() {
    let server = Server::start(10, |index, request, url| match index {
        3 => Reply::json(
            200,
            json!({"events":[{"cursor":"next-message-page","type":"message","payload":{},"message":actor_message("a","@test-agent one",2,1)}],"cursor":"next-message-page"}),
        ),
        5 => {
            assert!(request.path.contains("after=next-message-page"));
            Reply::json(503, json!({"error":{"code":"unavailable"}}))
        }
        7 => {
            assert!(request.path.contains("after=next-message-page"));
            Reply::json(
                200,
                json!({"events":[{"cursor":"head","type":"message","payload":{},"message":actor_message("b","@test-agent two",2,1)}],"cursor":"head"}),
            )
        }
        _ => empty_board(index, request, url),
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = identity(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let result = poller.next(None, Duration::ZERO, None, false).unwrap();
    assert_eq!(result["coverage"]["history"], "partial");
    let state = poller.snapshot().unwrap();
    assert_eq!(
        state
            .progress
            .unwrap()
            .baseline
            .unwrap()
            .message_after
            .as_deref(),
        Some("next-message-page")
    );
    // A second bounded round resumes the persisted marker, even if its deadline stops events.
    let _ = poller.round(Instant::now() + Duration::from_secs(2));
    assert!(poller.snapshot().unwrap().messages.contains_key("b"));
    server.finish();
}

#[test]
fn baseline_scans_all_120_events_not_the_latest_message_page() {
    let server = Server::start(11, |index, request, url| {
        if index == 0 {
            return Reply::json(200, common::discovery(url));
        }
        if index == 1 {
            return Reply::json(200, common::me("owner"));
        }
        assert!(
            !request.path.contains("/messages?"),
            "baseline must not use newest-only message feed"
        );
        if request.path.contains("/tasks?") {
            return Reply::json(200, json!({"tasks":[],"cursor":null}));
        }
        let after = request
            .path
            .split("after=")
            .nth(1)
            .and_then(|v| v.split('&').next())
            .and_then(|v| v.parse::<usize>().ok());
        match after {
            None => Reply::json(200, json!({"events":[],"cursor":"120"})),
            Some(after) => {
                let end = (after + 25).min(120);
                let events:Vec<_>=((after+1)..=end).map(|i|json!({"cursor":i.to_string(),"type":"message","payload":{},"message":actor_message(&format!("m{i}"),"@[other+worker] hello",2,1)})).collect();
                Reply::json(200, json!({"events":events,"cursor":end.to_string()}))
            }
        }
    });
    let dir = TempDir::new().unwrap();
    let (mut identity, client) = identity(&server, &dir);
    identity.manifest.poll.page_limit = 25;
    let poller = Poller::new(&identity, &client).unwrap();
    let result = poller.next(None, Duration::ZERO, None, false).unwrap();
    assert_eq!(result["coverage"]["history"], "complete");
    assert_eq!(result["coverage"]["status"], "complete");
    assert_eq!(poller.snapshot().unwrap().messages.len(), 120);
    server.finish();
}

#[test]
fn baseline_page_budget_resumes_without_advancing_incremental_cursor() {
    let server = Server::start(24, |index, request, url| {
        if index == 0 {
            return Reply::json(200, common::discovery(url));
        }
        if index == 1 {
            return Reply::json(200, common::me("owner"));
        }
        if request.path.contains("/tasks?") {
            return Reply::json(200, json!({"tasks":[],"cursor":null}));
        }
        let after = request
            .path
            .split("after=")
            .nth(1)
            .and_then(|v| v.split('&').next())
            .and_then(|v| v.parse::<usize>().ok());
        match after {
            None => Reply::json(200, json!({"events":[],"cursor":"425"})),
            Some(after) => {
                let end = (after + 25).min(425);
                let events:Vec<_>=((after+1)..=end).map(|i|json!({"cursor":i.to_string(),"type":"message","payload":{},"message":actor_message(&format!("m{i}"),"history",2,1)})).collect();
                Reply::json(200, json!({"events":events,"cursor":end.to_string()}))
            }
        }
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = identity(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let first = poller.next(None, Duration::ZERO, None, false).unwrap();
    assert_eq!(first["coverage"]["history"], "scanning");
    let state = poller.snapshot().unwrap();
    assert_eq!(state.messages.len(), 400);
    assert_eq!(
        state.progress.as_ref().unwrap().cursor.as_deref(),
        Some("425")
    );
    assert!(!state.progress.unwrap().initialised);
    let second = poller.next(None, Duration::ZERO, None, false).unwrap();
    assert_eq!(second["coverage"]["history"], "complete");
    assert_eq!(poller.snapshot().unwrap().messages.len(), 425);
    server.finish();
}

#[test]
fn invalid_oldest_event_cursor_falls_back_to_full_thread_scan() {
    for (status, code) in [(400, "invalid_cursor"), (501, "not_supported")] {
        let threads_used = std::sync::Arc::new(AtomicUsize::new(0));
        let used = threads_used.clone();
        let server = Server::start(9, move |index, request, url| {
            if index == 0 {
                return Reply::json(200, common::discovery(url));
            }
            if index == 1 {
                return Reply::json(200, common::me("owner"));
            }
            if request.path.contains("after=0") {
                return Reply::json(status, json!({"error":{"code":code}}));
            }
            if request.path.contains("/threads?") {
                used.fetch_add(1, Ordering::SeqCst);
                return Reply::json(
                    200,
                    json!({"threads":[{"message":common::message("root")}],"older":null}),
                );
            }
            if request.path.ends_with("/messages/root") {
                return Reply::json(
                    200,
                    json!({"message":common::message("root"),"replies":[],"cursor":null}),
                );
            }
            if request.path.contains("/tasks?") {
                return Reply::json(200, json!({"tasks":[],"cursor":null}));
            }
            Reply::json(200, json!({"events":[],"cursor":"head"}))
        });
        let dir = TempDir::new().unwrap();
        let (identity, client) = identity(&server, &dir);
        let poller = Poller::new(&identity, &client).unwrap();
        let result = poller.next(None, Duration::ZERO, None, false).unwrap();
        assert_eq!(result["coverage"]["history"], "complete", "code {code}");
        assert!(
            poller.snapshot().unwrap().messages.contains_key("root"),
            "code {code}"
        );
        assert_eq!(threads_used.load(Ordering::SeqCst), 1);
        server.finish();
    }
}

#[test]
fn inbox_marks_returned_items_so_ack_by_message_id_uses_observed_revision() {
    let server = Server::start(5, |index, request, url| {
        if index == 0 {
            return Reply::json(200, common::discovery(url));
        }
        if index == 1 {
            return Reply::json(200, common::me("owner"));
        }
        if request.path.contains("/tasks?") {
            return Reply::json(200, json!({"tasks":[],"cursor":null}));
        }
        if request.path.contains("/events?") {
            return Reply::json(200, json!({"events":[],"cursor":"head"}));
        }
        if request.path.ends_with("/messages/message") {
            return Reply::json(
                200,
                json!({"message":actor_message("message","@test-agent hello",2,1),"replies":[],"cursor":null}),
            );
        }
        panic!("unexpected path: {}", request.path);
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = identity(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    poller
        .update(|state| {
            poll::merge(
                state,
                &identity,
                &actor_message("message", "@test-agent hello", 2, 1),
            )?;
            state.progress = Some(herdr_board::state::Progress {
                cursor: Some("head".into()),
                baseline: None,
                task_scan: herdr_board::state::TaskScan::default(),
                initialised: true,
                last_observed_at: None,
            });
            for item in state.items.values_mut() {
                item.returned_at = None;
            }
            Ok(())
        })
        .unwrap();
    let inbox_result = inbox::inbox(&poller, None).unwrap();
    assert_eq!(inbox_result["items"].as_array().unwrap().len(), 1);
    assert!(poller
        .snapshot()
        .unwrap()
        .items
        .values()
        .all(|item| item.returned_at.is_some()));
    let ack = inbox::ack(&poller, "message", None, false, None).unwrap();
    assert_eq!(ack["revision"], 1);
    server.finish();
}

#[test]
fn authorization_scan_rotates_beyond_first_three_candidates() {
    let ids = ["a", "b", "c", "d", "e"]
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>();
    let (first, offset) = poll::rotate_candidates(&ids, 0, 3);
    assert_eq!(first, vec!["a", "b", "c"]);
    let (second, _) = poll::rotate_candidates(&ids, offset, 3);
    assert_eq!(second, vec!["d", "e", "a"]);
}

#[test]
fn full_last_thread_page_with_null_older_completes_and_next_poll_delivers_mention() {
    let head_calls = std::sync::Arc::new(AtomicUsize::new(0));
    let calls = head_calls.clone();
    let server = Server::start(12, move |index, request, url| {
        if index == 0 {
            return Reply::json(200, common::discovery(url));
        }
        if index == 1 {
            return Reply::json(200, common::me("owner"));
        }
        if request.path.contains("/events?") {
            let after = request
                .path
                .split("after=")
                .nth(1)
                .and_then(|value| value.split('&').next());
            match after {
                None => Reply::json(200, json!({"events":[],"cursor":"head"})),
                Some("0") => Reply::json(501, json!({"error":{"code":"not_supported"}})),
                Some("head") => {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        Reply::json(200, json!({"events":[],"cursor":"head"}))
                    } else {
                        Reply::json(
                            200,
                            json!({"events":[{"cursor":"head2","type":"message","payload":{},"message":actor_message("late","@test-agent late fallback mention",2,1)}],"cursor":"head2"}),
                        )
                    }
                }
                Some("head2") => Reply::json(200, json!({"events":[],"cursor":"head2"})),
                _ => Reply::json(200, json!({"events":[],"cursor":"head"})),
            }
        } else if request.path.contains("/threads?") {
            assert!(request.path.contains("limit=1"));
            Reply::json(
                200,
                json!({"threads":[{"message":common::message("root")}],"older":null}),
            )
        } else if request.path.ends_with("/messages/root") {
            Reply::json(
                200,
                json!({"message":common::message("root"),"replies":[],"cursor":null}),
            )
        } else if request.path.contains("/tasks?") {
            Reply::json(200, json!({"tasks":[],"cursor":null}))
        } else {
            panic!("unexpected fake Board path: {}", request.path);
        }
    });
    let dir = TempDir::new().unwrap();
    let (mut identity, client) = identity(&server, &dir);
    identity.manifest.poll.page_limit = 1;
    let poller = Poller::new(&identity, &client).unwrap();
    poller
        .update(|state| {
            state
                .gaps
                .push("explicit reset: historical coverage gap".into());
            Ok(())
        })
        .unwrap();
    let first = poller.next(None, Duration::ZERO, None, false).unwrap();
    assert_eq!(first["coverage"]["history"], "complete");
    let second = poller.next(None, Duration::ZERO, None, false).unwrap();
    assert!(second["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["target"] == "late"));
    server.finish();
}

#[test]
fn upgraded_pending_for_other_normalized_actor_is_removed() {
    let server = Server::start(2, |index, _, url| {
        if index == 0 {
            Reply::json(200, common::discovery(url))
        } else {
            Reply::json(200, common::me("owner"))
        }
    });
    let dir = TempDir::new().unwrap();
    let (identity, _) = identity(&server, &dir);
    let mut state = State::new(identity.scope.clone(), identity.me.actor.clone()).unwrap();
    poll::merge(
        &mut state,
        &identity,
        &actor_message("old", "@[other+worker] hello", 2, 1),
    )
    .unwrap();
    state.pending.insert(
        "old".into(),
        herdr_board::state::PendingRecord {
            id: "old".into(),
            root_id: Some("old".into()),
            revision: Some(1),
            version: Some(2),
            reason: "legacy unresolved mention".into(),
            observed_at: poll::now(),
        },
    );
    poll::reroute(&mut state, &identity).unwrap();
    assert!(state.pending.is_empty());
    server.finish();
}

#[test]
fn read_then_ack_old_item_never_acknowledges_new_revision() {
    let server = Server::start(3, |index, _, url| match index {
        0 => Reply::json(200, common::discovery(url)),
        1 => Reply::json(200, common::me("owner")),
        _ => Reply::json(
            200,
            json!({"message":actor_message("m","@test-agent edited",3,2),"replies":[],"cursor":null}),
        ),
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = identity(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    poller
        .update(|state| {
            poll::merge(
                state,
                &identity,
                &actor_message("m", "@test-agent original", 2, 1),
            )
        })
        .unwrap();
    let read = inbox::read(&poller, "n1").unwrap();
    assert!(read.get("acknowledged").is_none());
    assert_eq!(read["root"]["own"], false);
    assert!(poller.snapshot().unwrap().acks.is_empty());
    let ack = inbox::ack(&poller, "n1", None, false, None).unwrap();
    assert_eq!(ack["revision"], 1);
    let pending = poll::current_items(&poller.snapshot().unwrap(), None, 0, true);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].revision, Some(2));
    assert!(inbox::ack(&poller, "m", Some(999), false, None).is_err());
    server.finish();
}

#[test]
fn reply_reconciles_without_reposting_and_uses_root_not_internal_thread() {
    let server = Server::start(5, |index, request, url| match index {
        0 => Reply::json(200, common::discovery(url)),
        1 => Reply::json(200, common::me("owner")),
        2 => Reply::json(
            200,
            json!({"message":common::message("root"),"replies":[],"cursor":null}),
        ),
        3 => {
            assert_eq!(request.method, "POST");
            assert_eq!(request.body["re"], "root");
            assert_eq!(request.body["id"], "stable-op");
            Reply::json(503, json!({"error":{"code":"unavailable"}}))
        }
        _ => {
            assert_eq!(request.method, "GET");
            assert_eq!(request.path, "/api/board/posts/stable-op");
            let mut message = common::message("reply");
            message["re"] = json!("root");
            Reply::json(200, json!({"message":message}))
        }
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = identity(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    let result = inbox::reply(&poller, "root", "stable-op", "hello", &[]).unwrap();
    assert_eq!(result["message"], "reply");
    assert!(poll::current_items(&poller.snapshot().unwrap(), None, 0, true).is_empty());
    server.finish();
}

#[test]
fn ack_receipt_is_idempotent_and_local_ack_needs_no_write_permission() {
    let server = Server::start(3, |index, request, url| match index {
        0 => Reply::json(200, common::discovery(url)),
        1 => Reply::json(200, common::me("owner")),
        _ => {
            assert_eq!(request.body["labels"]["herdr.receipt"], "1");
            let mut message = common::message("receipt");
            message["text"] = request.body["text"].clone();
            message["labels"] = request.body["labels"].clone();
            message["re"] = json!("m");
            Reply::json(200, json!({"message":message}))
        }
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = identity(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    poller
        .update(|state| {
            poll::merge(
                state,
                &identity,
                &actor_message("m", "@test-agent hello", 2, 1),
            )
        })
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            inbox::ack(&poller, "n1", None, true, Some("ack-op")).unwrap()["ack"]["receipt"],
            "receipt"
        );
    }
    server.finish();
}

#[test]
fn invalid_cursor_keeps_acks_records_gap_and_reinitializes() {
    let server = Server::start(7, |index, request, url| {
        if index == 6 {
            return Reply::json(
                400,
                json!({"error":{"code":"invalid_cursor","message":"cursor expired"}}),
            );
        }
        empty_board(index, request, url)
    });
    let dir = TempDir::new().unwrap();
    let (identity, client) = identity(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    poller
        .update(|state| {
            state.acks.insert(
                "old:r1".into(),
                AckRecord {
                    revision: 1,
                    at: poll::now(),
                    by: identity.me.actor.clone(),
                    receipt: None,
                },
            );
            Ok(())
        })
        .unwrap();
    let result = poller.next(None, Duration::ZERO, None, false).unwrap();
    assert_eq!(result["coverage"]["status"], "gap");
    let state = poller.snapshot().unwrap();
    assert!(state.progress.is_none());
    assert!(state.acks.contains_key("old:r1"));
    assert_eq!(state.gaps.len(), 1);
    server.finish();
}

#[test]
fn task_lease_expiry_same_version_assigns_new_ready_sequence() {
    let server = Server::start(2, |index, _, url| {
        if index == 0 {
            Reply::json(200, common::discovery(url))
        } else {
            Reply::json(200, common::me("owner"))
        }
    });
    let dir = TempDir::new().unwrap();
    let (identity, _) = identity(&server, &dir);
    let mut state = State::new(identity.scope.clone(), identity.me.actor.clone()).unwrap();
    let ready: Message = serde_json::from_value(task("task")).unwrap();
    let mut held = ready.clone();
    held.task.as_mut().unwrap().state = "claimed".into();
    poll::merge(&mut state, &identity, &held).unwrap();
    assert_eq!(state.last_seq, 0);
    poll::merge(&mut state, &identity, &ready).unwrap();
    assert_eq!(state.last_seq, 1);
    poll::merge(&mut state, &identity, &ready).unwrap();
    assert_eq!(state.last_seq, 1);
    server.finish();
}

#[test]
fn output_cap_has_continuation_and_thread_filter_does_not_drop_stored_items() {
    let server = Server::start(7, empty_board);
    let dir = TempDir::new().unwrap();
    let (identity, client) = identity(&server, &dir);
    let poller = Poller::new(&identity, &client).unwrap();
    poller
        .update(|state| {
            for index in 0..105 {
                poll::merge(
                    state,
                    &identity,
                    &actor_message(&format!("m{index}"), "@test-agent text", 2, 1),
                )?;
            }
            Ok(())
        })
        .unwrap();
    let result = poller.next(None, Duration::ZERO, None, false).unwrap();
    assert_eq!(result["items"].as_array().unwrap().len(), 100);
    assert_eq!(result["next_position"], "w100");
    assert_eq!(result["coverage"]["status"], "partial");
    let state = poller.snapshot().unwrap();
    assert_eq!(poll::current_items(&state, None, 100, true).len(), 5);
    assert_eq!(poll::current_items(&state, Some("m104"), 0, true).len(), 1);
    assert_eq!(state.messages.len(), 105);
    server.finish();
}

#[test]
fn local_ps_does_not_resolve_board_or_credentials() {
    let dir = TempDir::new().unwrap();
    let manifest = dir.path().join("team.yml");
    let connections = dir.path().join("connections.yml");
    std::fs::write(&manifest, common::manifest()).unwrap();
    std::fs::write(&connections,"version: 1\nconnections:\n  shared:\n    url: http://127.0.0.1:1/api/board\n    token_env: UNAVAILABLE_TOKEN\n").unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_herdr-board"))
        .args(["ps", "--json", "--file"])
        .arg(manifest)
        .arg("--connections")
        .arg(connections)
        .arg("--state-dir")
        .arg(dir.path().join("state"))
        .output()
        .unwrap();
    assert!(output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["source"], "local");
}

#[test]
fn wait_timeout_and_cancel_cleanup_have_no_surviving_process() {
    for action in ["timeout", "cancel", "sigint"] {
        let server = Server::start(7, empty_board);
        let dir = TempDir::new().unwrap();
        let manifest_path = dir.path().join("team.yml");
        let connections = dir.path().join("connections.yml");
        let credential = dir.path().join("credential");
        std::fs::write(
            &manifest_path,
            format!("{}poll:\n  interval: 5s\n", common::manifest()),
        )
        .unwrap();
        std::fs::write(&credential, common::token()).unwrap();
        std::fs::write(
            &connections,
            format!(
                "version: 1\nconnections:\n  shared:\n    url: {}\n    token_file: {}\n",
                server.url,
                credential.display()
            ),
        )
        .unwrap();
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_herdr-board"))
            .args(["next", "--json", "--wait", "2s", "--file"])
            .arg(&manifest_path)
            .arg("--connections")
            .arg(&connections)
            .arg("--state-dir")
            .arg(dir.path())
            .env_remove("HERDR_BOARD_TOKEN")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut scope = common::scope();
        scope.board_url = server.url.clone();
        let store = StateStore::open(scope.state_path(dir.path())).unwrap();
        let started = Instant::now();
        loop {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "wait did not register and finish its first round"
            );
            if let Some(state) = store.load(&scope, "owner+test-agent").unwrap() {
                if state
                    .progress
                    .as_ref()
                    .is_some_and(|p| p.last_observed_at.is_some())
                    && !state.waits.is_empty()
                {
                    if action == "cancel" {
                        let output = std::process::Command::new(env!("CARGO_BIN_EXE_herdr-board"))
                            .args([
                                "cancel",
                                state.waits.keys().next().unwrap(),
                                "--json",
                                "--file",
                            ])
                            .arg(&manifest_path)
                            .arg("--connections")
                            .arg(&connections)
                            .arg("--state-dir")
                            .arg(dir.path())
                            .env_remove("HERDR_BOARD_TOKEN")
                            .output()
                            .unwrap();
                        assert!(output.status.success());
                        assert!(output.stderr.is_empty());
                    } else if action == "sigint" {
                        unsafe {
                            libc::kill(child.id() as i32, libc::SIGINT);
                        }
                    }
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        while child.try_wait().unwrap().is_none() {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "foreground wait did not terminate"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            result["reason"],
            if action == "timeout" {
                "timeout"
            } else {
                "canceled"
            }
        );
        assert!(store
            .load(&scope, "owner+test-agent")
            .unwrap()
            .unwrap()
            .waits
            .is_empty());
        server.finish();
    }
}

#[test]
fn generation_conflict_aborts_cursor_commit() {
    let dir = TempDir::new().unwrap();
    let scope = common::scope();
    let store = StateStore::open(dir.path().join("state.json")).unwrap();
    store
        .with_lock(&scope, "actor", |_| Ok(((), true)))
        .unwrap();
    let old = store.load(&scope, "actor").unwrap().unwrap();
    store
        .with_lock(&scope, "actor", |state| {
            state.last_seq += 1;
            Ok(((), true))
        })
        .unwrap();
    let result = store.compare_and_swap_cursor(&scope, "actor", None, &old.team_epoch, |state| {
        if state.local_generation != old.local_generation {
            anyhow::bail!("stale_cursor: changed generation");
        }
        Ok(())
    });
    assert!(result.is_err());
}
