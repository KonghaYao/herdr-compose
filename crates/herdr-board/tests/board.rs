mod common;

use std::collections::BTreeMap;

use common::{Reply, Server};
use herdr_board::board::*;
use serde_json::{json, Value};

#[test]
fn discovery_is_unauthenticated_and_profile_headers_are_exact() {
    let credential = common::token();
    let expected = credential.clone();
    let server = Server::start(2, move |index, request, url| {
        assert_eq!(request.method, "GET");
        assert_eq!(
            request.headers.get("accept").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(
            request.headers.get("user-agent").map(String::as_str),
            Some(concat!("herdr-board/", env!("CARGO_PKG_VERSION")))
        );
        if index == 0 {
            assert_eq!(request.path, "/api/board/");
            assert!(!request.headers.contains_key("authorization"));
            Reply::json(200, common::discovery(url))
        } else {
            assert_eq!(request.path, "/api/board/me");
            assert!(
                request
                    .headers
                    .get("authorization")
                    .is_some_and(|v| v == &format!("Bearer {expected}")),
                "authorization missing or wrong"
            );
            assert_eq!(
                request.headers.get("x-board-profile").map(String::as_str),
                Some("test-agent")
            );
            assert_eq!(
                request.headers.get("x-board-can").map(String::as_str),
                Some("team/=read,post,label")
            );
            assert!(!request.headers.contains_key("x-board-actor"));
            Reply::json(200, common::me("owner"))
        }
    });
    let client = BoardClient::new(
        &common::connection(&server.url),
        "test-agent",
        Secret::new(credential).unwrap(),
    )
    .unwrap();
    assert_eq!(client.discover().unwrap().version, "0.60.0");
    assert_eq!(client.me().unwrap().actor, "owner+test-agent");
    server.finish();
}

#[test]
fn discovery_requires_both_url_and_audience_matching_after_trailing_slashes() {
    let server = Server::start(3, |index, _, url| {
        let mut value = common::discovery(url);
        if index == 0 {
            value["url"] = json!(format!("{url}/"));
            value["audience"] = json!(format!("{url}///"));
        }
        if index == 1 {
            value["url"] = json!(format!("{url}-other"));
        }
        if index == 2 {
            value["audience"] = json!(format!("{url}-other"));
        }
        Reply::json(200, value)
    });
    let client = common::client(&server.url);
    assert!(client.discover().is_ok());
    assert_eq!(client.discover().unwrap_err().code, "wrong_board");
    assert_eq!(client.discover().unwrap_err().code, "wrong_board");
    server.finish();
}

#[test]
fn errors_map_status_and_never_echo_server_secret_text() {
    let secret = common::token();
    let echo = secret.clone();
    let statuses = [400, 401, 403, 404, 409, 422, 429, 500, 501, 503];
    let server = Server::start(statuses.len(), move |index, _, _| {
        let mut reply = Reply::json(
            statuses[index],
            json!({"error":{"code":"test_failure","message":echo,"hint":echo}}),
        );
        reply.headers.push(("Retry-After".into(), "7".into()));
        reply
    });
    let client = BoardClient::new(
        &common::connection(&server.url),
        "test-agent",
        Secret::new(secret.clone()).unwrap(),
    )
    .unwrap();
    for status in statuses {
        let error = client.me().unwrap_err();
        assert_eq!(error.status, Some(status));
        let expected = match status {
            401 => "unauthorized",
            403 => "forbidden",
            429 => "rate_limited",
            501 => "test_failure",
            500..=599 => "unavailable",
            _ => "test_failure",
        };
        assert_eq!(error.code, expected);
        if status == 403 {
            assert_eq!(error.detail.as_deref(), Some("test_failure"));
        }
        if status == 429 {
            assert_eq!(error.retry_after, Some(7));
        }
        assert!(
            !serde_json::to_string(&error).unwrap().contains(&secret),
            "server diagnostic leaked private data"
        );
    }
    server.finish();
}

#[test]
fn redirect_is_refused_without_following_location() {
    let server = Server::start(1, |_, _, url| {
        let mut reply = Reply::json(302, json!({}));
        reply
            .headers
            .push(("Location".into(), format!("{url}/unexpected")));
        reply
    });
    let error = common::client(&server.url).me().unwrap_err();
    assert_eq!(error.code, "wrong_board");
    assert_eq!(error.status, Some(302));
    server.finish();
}

#[test]
fn oversized_and_malformed_responses_are_unavailable() {
    let server = Server::start(2, |index, _, _| Reply {
        status: 200,
        headers: vec![],
        body: if index == 0 {
            vec![b' '; MAX_BODY as usize + 1]
        } else {
            b"{invalid".to_vec()
        },
    });
    let client = common::client(&server.url);
    for _ in 0..2 {
        assert_eq!(client.me().unwrap_err().code, "unavailable");
    }
    server.finish();
}

#[test]
fn paths_queries_and_message_identity_use_board_contract() {
    let server = Server::start(4, |index, request, _| {
        assert_eq!(request.method, "GET");
        match index {
            0 => {
                assert_eq!(
                    request.path,
                    "/api/board/messages?channel=team%2Fsub&after=a%2B%20b&limit=500"
                );
                Reply::json(
                    200,
                    json!({"messages":[common::message("42")],"cursor":"c1"}),
                )
            }
            1 => {
                assert_eq!(request.path, "/api/board/messages/a%2Fb%3F%23");
                Reply::json(
                    200,
                    json!({"message":common::message("42"),"replies":[],"cursor":null,"schedules":[]}),
                )
            }
            2 => {
                assert_eq!(
                    request.path,
                    "/api/board/events?channel=team&after=c%2F2&wait=0"
                );
                Reply::json(200, json!({"events":[],"cursor":"c3"}))
            }
            _ => {
                assert_eq!(
                    request.path,
                    "/api/board/tasks?channel=team&state=ready&limit=100"
                );
                Reply::json(200, json!({"tasks":[],"cursor":null}))
            }
        }
    });
    let client = common::client(&server.url);
    let page = client.messages("team/sub", Some("a+ b"), 500).unwrap();
    let root = &page.messages[0];
    assert_eq!(root.root_id(), "42");
    assert_eq!(root.by.actor, "owner+test-agent");
    assert_eq!(root.by.principal, "owner");
    assert_eq!(
        root.author.as_ref().unwrap().handle.as_deref(),
        Some("tester")
    );
    assert_eq!(client.message("a/b?#").unwrap().message.root_id(), "42");
    assert_eq!(
        client
            .events("team", Some("c/2"))
            .unwrap()
            .cursor
            .as_deref(),
        Some("c3")
    );
    assert!(client
        .tasks("team", "ready", None, 100)
        .unwrap()
        .tasks
        .is_empty());
    let mut reply = root.clone();
    reply.re = Some("root-id".into());
    assert_eq!(reply.root_id(), "root-id");
    server.finish();
}

#[test]
fn unknown_post_result_reconciles_once_without_double_posting() {
    let server = Server::start(2, |index, request, _| {
        if index == 0 {
            assert_eq!(request.method, "POST");
            assert_eq!(request.path, "/api/board/messages");
            assert_eq!(request.body["id"], "stable/key");
            assert_eq!(request.body["re"], "root");
            assert_eq!(request.body["text"], "hello");
            Reply::json(503, json!({"error":{"code":"unavailable"}}))
        } else {
            assert_eq!(request.method, "GET");
            assert_eq!(request.path, "/api/board/posts/stable%2Fkey");
            Reply::json(200, json!({"message":common::message("42")}))
        }
    });
    let response = common::client(&server.url)
        .post(&PostRequest {
            channel: None,
            re: Some("root".into()),
            text: "hello".into(),
            labels: BTreeMap::new(),
            id: "stable/key".into(),
            no_sync: None,
        })
        .unwrap();
    assert_eq!(response.message.id, "42");
    server.finish();
}

#[test]
fn batch_unknown_result_reconciles_and_absent_posts_are_not_retried() {
    let server = Server::start(4, |index, request, _| match index {
        0 => {
            assert_eq!(request.path, "/api/board/tasks/batch");
            assert_eq!(request.body["id"], "op1");
            Reply::json(500, json!({}))
        }
        1 => {
            assert_eq!(request.method, "GET");
            assert_eq!(request.path, "/api/board/tasks/batch/op1");
            Reply::json(200, json!({"tasks":[common::message("task")]}))
        }
        2 => {
            assert_eq!(request.path, "/api/board/messages");
            Reply::json(500, json!({}))
        }
        _ => {
            assert_eq!(request.method, "GET");
            assert_eq!(request.path, "/api/board/posts/op2");
            Reply::json(404, json!({"error":{"code":"post_not_found"}}))
        }
    });
    let client = common::client(&server.url);
    assert_eq!(
        client
            .batch(&BatchRequest {
                channel: "team".into(),
                tasks: vec![],
                id: "op1".into()
            })
            .unwrap()
            .tasks
            .len(),
        1
    );
    let error = client
        .post(&PostRequest {
            channel: Some("team".into()),
            re: None,
            text: "hello".into(),
            labels: BTreeMap::new(),
            id: "op2".into(),
            no_sync: None,
        })
        .unwrap_err();
    assert_eq!(error.code, "unavailable");
    server.finish();
}

#[test]
fn claim_and_held_operations_send_original_epoch_and_private_proof() {
    let proof = common::token();
    let expected = proof.clone();
    let operations = ["claim", "renew", "release", "complete", "fail", "block"];
    let server = Server::start(operations.len(), move |index, request, _| {
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.path,
            format!("/api/board/tasks/task%2Fid/{}", operations[index])
        );
        if index == 0 {
            assert_eq!(request.body["lease"], 90);
            Reply::json(
                200,
                json!({"task":common::message("task/id"),"claim":{"epoch":7,"token":expected,"until":"2026-01-01T00:01:30Z"}}),
            )
        } else {
            assert_eq!(request.body["epoch"], 7);
            assert!(
                request.body["token"].as_str() == Some(expected.as_str()),
                "wrong private proof"
            );
            if index == 1 {
                assert_eq!(request.body["lease"], 120);
            }
            if index == 3 {
                assert_eq!(request.body["result"], "result-ref");
            }
            if index >= 4 {
                assert_eq!(request.body["reason"], "reason");
            }
            Reply::json(
                200,
                json!({"task":common::message("task/id"),"until":"2026-01-01T00:02:00Z"}),
            )
        }
    });
    let client = common::client(&server.url);
    let claim = client.claim("task/id", Some(90)).unwrap();
    assert_eq!(claim.claim.epoch, 7);
    let token = claim.claim.token().unwrap();
    assert!(client.renew("task/id", 7, &token, Some(120)).is_ok());
    assert!(client.release("task/id", 7, &token).is_ok());
    assert!(client
        .complete("task/id", 7, &token, Some("result-ref"))
        .is_ok());
    assert!(client.fail("task/id", 7, &token, "reason").is_ok());
    assert!(client
        .block("task/id", 7, &token, "reason", Some("external"))
        .is_ok());
    server.finish();
}

#[test]
fn task_create_edit_delete_and_reconciliation_are_typed() {
    let server = Server::start(4, |index, request, _| match index {
        0 => {
            assert_eq!(request.path, "/api/board/tasks");
            assert_eq!(request.body["id"], "task-op");
            assert_eq!(request.body["for"], "owner+test-agent");
            Reply::json(500, json!({}))
        }
        1 => {
            assert_eq!(request.path, "/api/board/posts/task-op");
            Reply::json(200, json!({"message":common::message("task")}))
        }
        2 => {
            assert_eq!(request.path, "/api/board/messages/task/edit");
            assert_eq!(request.body, json!({"text":"new text","revision":1}));
            Reply::json(200, json!({"ok":true}))
        }
        _ => {
            assert_eq!(request.path, "/api/board/messages/task/delete");
            assert_eq!(request.body["revision"], 2);
            Reply::json(200, json!({"ok":true}))
        }
    });
    let client = common::client(&server.url);
    let task = client
        .create_task(&TaskRequest {
            channel: Some("team".into()),
            re: None,
            text: "task".into(),
            labels: BTreeMap::new(),
            needs: vec!["parent".into()],
            for_: Some("owner+test-agent".into()),
            id: "task-op".into(),
        })
        .unwrap();
    assert_eq!(task.task.id, "task");
    assert!(client.edit("task", "new text", Some(1)).is_ok());
    assert!(client.delete("task", Some(2)).is_ok());
    server.finish();
}

#[test]
fn optional_post_fields_are_omitted_and_edit_accepts_ok_shape() {
    let server = Server::start(6, |index, request, _| {
        let fields = request.body.as_object().unwrap();
        assert!(fields.values().all(|value| !value.is_null()));
        let expected = match index {
            0 => "revision",
            1 | 2 => "lease",
            3 => "result",
            4 => "kind",
            _ => "revision",
        };
        assert!(!fields.contains_key(expected));
        if index == 0 || index == 5 {
            Reply::json(200, json!({"ok":true}))
        } else if index == 1 {
            Reply::json(
                200,
                json!({"task":common::message("task"),"claim":{"epoch":7,"token":common::token(),"until":"2026-01-01T00:02:00Z"}}),
            )
        } else {
            Reply::json(200, json!({"task":common::message("task")}))
        }
    });
    let client = common::client(&server.url);
    let proof = Secret::new(common::token()).unwrap();
    assert_eq!(client.edit("task", "edit", None).unwrap()["ok"], true);
    assert!(client.claim("task", None).is_ok());
    assert!(client.renew("task", 7, &proof, None).is_ok());
    assert!(client.complete("task", 7, &proof, None).is_ok());
    assert!(client.block("task", 7, &proof, "reason", None).is_ok());
    assert!(client.delete("task", None).is_ok());
    server.finish();
}

#[test]
fn board_diagnostics_are_bounded_sanitized_and_keep_useful_hint() {
    let token = common::token();
    let echoed = token.clone();
    let server = Server::start(1, move |_, _, _| {
        Reply::json(
            422,
            json!({"error":{"code":"invalid_revision","message":format!("{echoed}\n{}","details".repeat(100)),"hint":format!("verify revision\t{echoed}")}}),
        )
    });
    let client = BoardClient::new(
        &common::connection(&server.url),
        "test-agent",
        Secret::new(token.clone()).unwrap(),
    )
    .unwrap();
    let error = client.me().unwrap_err();
    assert_eq!(error.code, "invalid_revision");
    assert!(error.message.chars().count() <= 300);
    assert!(!error.message.chars().any(char::is_control));
    assert_eq!(error.hint.as_deref(), Some("verify revision[redacted]"));
    assert!(
        !serde_json::to_string(&error).unwrap().contains(&token),
        "Board diagnostics leaked token"
    );
    server.finish();
}

#[test]
fn idempotency_key_is_required_before_network_io() {
    let client = common::client("http://127.0.0.1:1/api/board");
    let error = client
        .post(&PostRequest {
            channel: None,
            re: None,
            text: "hello".into(),
            labels: BTreeMap::new(),
            id: String::new(),
            no_sync: None,
        })
        .unwrap_err();
    assert_eq!(error.code, "invalid_operation");
    assert_eq!(encode("a/é +"), "a%2F%C3%A9%20%2B");
    let _: Value = json!({});
}
