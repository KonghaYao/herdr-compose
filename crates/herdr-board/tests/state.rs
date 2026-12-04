mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Barrier};

use herdr_board::board::Secret;
use herdr_board::state::*;
use tempfile::TempDir;

#[test]
fn atomic_roundtrip_private_permissions_and_token_only_in_state() {
    let dir = TempDir::new().unwrap();
    let scope = common::scope();
    let path = scope.state_path(dir.path());
    let store = StateStore::open(&path).unwrap();
    assert!(!path.exists());
    assert!(store.load(&scope, "owner+test-agent").unwrap().is_none());
    assert!(!path.parent().unwrap().exists());
    let token = common::token();
    store
        .with_lock(&scope, "owner+test-agent", |state| {
            state.attempts.insert(
                "a1".into(),
                AttemptRecord {
                    attempt: "a1".into(),
                    task: "task".into(),
                    channel: "team".into(),
                    board_epoch: 3,
                    token: Secret::new(token.clone()).unwrap(),
                    actor: "owner+test-agent".into(),
                    principal: "owner".into(),
                    created_at: "2026-01-01T00:00:00Z".into(),
                    lease_until: "2026-01-01T00:15:00Z".into(),
                    progress_deadline: "2026-01-01T00:05:00Z".into(),
                    hard_deadline: "2026-01-01T01:00:00Z".into(),
                    status: AttemptStatus::Active,
                    frozen_reason: None,
                    last_progress_at: None,
                    result_digest: None,
                    manifest_id: None,
                },
            );
            state.last_seq = 17;
            state.append_audit(AuditRecord {
                evidence: token.clone(),
                ..AuditRecord::default()
            });
            Ok(((), true))
        })
        .unwrap();
    let reloaded = store.load(&scope, "owner+test-agent").unwrap().unwrap();
    assert_eq!(reloaded.last_seq, 17);
    assert_eq!(reloaded.attempts["a1"].board_epoch, 3);
    assert_eq!(reloaded.audit[0].evidence, "[redacted]");
    assert!(
        fs::read_to_string(&path).unwrap().contains(&token),
        "claim proof not persisted"
    );
    for file in [&path, &path.with_extension("lock")] {
        assert_eq!(
            fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    for directory in [
        path.parent().unwrap(),
        path.parent().unwrap().parent().unwrap(),
    ] {
        assert_eq!(
            fs::metadata(directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 2);
}

#[test]
fn failed_closure_and_clean_closure_never_commit() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("agent.json");
    let scope = common::scope();
    let store = StateStore::open(&path).unwrap();
    store
        .with_lock(&scope, "actor", |state| {
            state.last_seq = 7;
            Ok(((), false))
        })
        .unwrap();
    assert!(!path.exists());
    store
        .with_lock(&scope, "actor", |state| {
            state.last_seq = 1;
            Ok(((), true))
        })
        .unwrap();
    let before = fs::read(&path).unwrap();
    let result: anyhow::Result<()> = store.with_lock(&scope, "actor", |state| {
        state.last_seq = 99;
        anyhow::bail!("abort")
    });
    assert!(result.is_err());
    assert!(
        before == fs::read(&path).unwrap(),
        "failed transaction modified state"
    );
}

#[test]
fn flock_serializes_independent_stores_across_threads() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("agent.json");
    let barrier = Arc::new(Barrier::new(3));
    let mut threads = Vec::new();
    for _ in 0..2 {
        let path = path.clone();
        let barrier = barrier.clone();
        threads.push(std::thread::spawn(move || {
            let store = StateStore::open(path).unwrap();
            barrier.wait();
            for _ in 0..20 {
                store
                    .with_lock(&common::scope(), "actor", |state| {
                        let before = state.last_seq;
                        std::thread::yield_now();
                        state.last_seq = before + 1;
                        Ok(((), true))
                    })
                    .unwrap();
            }
        }));
    }
    barrier.wait();
    for thread in threads {
        thread.join().unwrap();
    }
    let store = StateStore::open(path).unwrap();
    assert_eq!(
        store
            .load(&common::scope(), "actor")
            .unwrap()
            .unwrap()
            .last_seq,
        40
    );
}

#[test]
fn scope_identity_and_schema_mismatch_are_actionable() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("agent.json");
    let store = StateStore::open(&path).unwrap();
    let scope = common::scope();
    store
        .with_lock(&scope, "actor", |_| Ok(((), true)))
        .unwrap();
    let mut changed = scope.clone();
    changed.allowed_owners.push("other".into());
    for (scope, actor) in [(&changed, "actor"), (&scope, "different")] {
        let error = store.load(scope, actor).err().unwrap().to_string();
        assert!(
            error.contains("scope_changed")
                && error.contains("next --reset")
                && error.contains("same scope")
                && error.contains("remove")
                && !error.contains("next --reset (Phase 2)")
        );
    }
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    value["schema_version"] = serde_json::json!(2);
    fs::write(&path, value.to_string()).unwrap();
    assert!(store
        .load(&scope, "actor")
        .err()
        .unwrap()
        .to_string()
        .contains("migrate"));
}

#[test]
fn corrupt_json_does_not_leak_file_contents() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("agent.json");
    let token = common::token();
    fs::write(&path, format!("{{{token}")).unwrap();
    let store = StateStore::open(path).unwrap();
    let error = store
        .load(&common::scope(), "actor")
        .err()
        .unwrap()
        .to_string();
    assert!(
        !error.contains(&token),
        "state error leaked private content"
    );
    assert!(error.contains("corrupt state JSON"));
}

#[test]
fn audit_is_bounded_and_utf8_truncation_is_safe() {
    let mut state = State::new(common::scope(), "actor".into()).unwrap();
    for index in 0..2005 {
        state.append_audit(AuditRecord {
            command: "检查".repeat(300),
            target: index.to_string(),
            ..AuditRecord::default()
        });
    }
    assert_eq!(state.audit.len(), 2000);
    assert_eq!(state.audit[0].target, "5");
    assert!(state.audit.iter().all(|record| record.command.len() <= 512));
}

#[test]
fn cursor_compare_and_swap_rejects_late_writers() {
    let dir = TempDir::new().unwrap();
    let store = StateStore::open(dir.path().join("agent.json")).unwrap();
    let scope = common::scope();
    let epoch = scope.team_epoch().unwrap();
    store
        .compare_and_swap_cursor(&scope, "actor", None, &epoch, |state| {
            state.progress = Some(Progress {
                cursor: Some("cursor-one".into()),
                baseline: None,
                task_scan: TaskScan::default(),
                initialised: false,
                last_observed_at: None,
            });
            Ok(())
        })
        .unwrap();
    assert!(store
        .compare_and_swap_cursor(&scope, "actor", None, &epoch, |_| Ok(()))
        .is_err());
    assert!(store
        .compare_and_swap_cursor(&scope, "actor", Some("cursor-one"), "wrong", |_| Ok(()))
        .is_err());
    assert!(store
        .compare_and_swap_cursor(&scope, "actor", Some("cursor-one"), &epoch, |_| Ok(()))
        .is_ok());
}

#[test]
fn reset_preserves_attempts_terminals_and_ownership_records() {
    let dir = TempDir::new().unwrap();
    let scope = common::scope();
    let path = scope.state_path(dir.path());
    let store = StateStore::open(&path).unwrap();
    store
        .with_lock(&scope, "actor", |state| {
            state.progress = Some(Progress {
                cursor: Some("cursor".into()),
                baseline: None,
                task_scan: TaskScan::default(),
                initialised: true,
                last_observed_at: None,
            });
            state.watermarks.insert("w".into(), 9);
            state.items.insert(
                "n1".into(),
                ItemRecord {
                    id: "n1".into(),
                    seq: 1,
                    kind: ItemKind::Message,
                    target: "message".into(),
                    revision: Some(1),
                    summary: String::new(),
                    observed_at: String::new(),
                    returned_at: None,
                },
            );
            state.attempts.insert(
                "a1".into(),
                AttemptRecord {
                    attempt: "a1".into(),
                    task: "task".into(),
                    channel: "team".into(),
                    board_epoch: 3,
                    token: Secret::new(common::token()).unwrap(),
                    actor: "actor".into(),
                    principal: "owner".into(),
                    created_at: String::new(),
                    lease_until: "2099-01-01T00:00:00Z".into(),
                    progress_deadline: "2099-01-01T00:00:00Z".into(),
                    hard_deadline: "2099-01-01T00:00:00Z".into(),
                    status: AttemptStatus::Active,
                    frozen_reason: None,
                    last_progress_at: None,
                    result_digest: None,
                    manifest_id: None,
                },
            );
            state.managed_terminals.insert(
                "scout".into(),
                ManagedTerminal {
                    agent: "scout".into(),
                    machine: "local".into(),
                    instance: "t1:1".into(),
                    address: "t1".into(),
                    name: "name".into(),
                    started_at: String::new(),
                    team_epoch: state.team_epoch.clone(),
                    status: "running".into(),
                },
            );
            state
                .operations
                .insert("op".into(), serde_json::json!("value"));
            state.acks.insert(
                "message:r1".into(),
                AckRecord {
                    revision: 1,
                    at: String::new(),
                    by: "actor".into(),
                    receipt: None,
                },
            );
            Ok(((), true))
        })
        .unwrap();
    store.reset_scope(&scope, "actor").unwrap();
    let state = store.load(&scope, "actor").unwrap().unwrap();
    assert!(state.progress.is_none());
    assert!(state.watermarks.is_empty());
    assert!(state.items.is_empty());
    assert!(state.attempts.contains_key("a1"));
    assert!(state.managed_terminals.contains_key("scout"));
    assert!(state.operations.contains_key("op"));
    assert!(state.acks.contains_key("message:r1"));
    assert!(state.gaps.iter().any(|gap| gap.contains("reset")));
}

#[test]
fn full_state_shape_and_revision_ack_survive_reload() {
    let mut state = State::new(common::scope(), "actor".into()).unwrap();
    state.acks.insert(
        "message:r1".into(),
        AckRecord {
            revision: 1,
            at: "2026-01-01T00:00:00Z".into(),
            by: "actor".into(),
            receipt: None,
        },
    );
    let value = serde_json::to_value(state).unwrap();
    for key in [
        "progress",
        "watermarks",
        "last_seq",
        "messages",
        "items",
        "acks",
        "tasks",
        "pending",
        "attempts",
        "handoffs",
        "waits",
        "acceptances",
        "managed_terminals",
        "stopped_epoch",
        "audit",
    ] {
        assert!(value.get(key).is_some(), "state field missing: {key}");
    }
    let restored: State = serde_json::from_value(value).unwrap();
    assert_eq!(restored.acks["message:r1"].revision, 1);
}
