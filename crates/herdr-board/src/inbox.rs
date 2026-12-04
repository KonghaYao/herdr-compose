use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

use crate::board::PostRequest;
use crate::config::Scope;
use crate::poll::{ack_key, current_items, item_output, now, Poller};
use crate::state::{AckRecord, AuditRecord, State, StateStore};

pub fn resolve_ref(state: &State, reference: &str) -> Result<(String, Option<i64>)> {
    if let Some(item) = state.items.get(reference) {
        return Ok((item.target.clone(), item.revision));
    }
    if reference.starts_with('n')
        && reference[1..].bytes().all(|b| b.is_ascii_digit())
        && !state.messages.contains_key(reference)
    {
        bail!("unknown local item reference; run inbox or next first");
    }
    Ok((reference.into(), None))
}

pub fn inbox(poller: &Poller<'_>, limit: Option<u16>) -> Result<Value> {
    let limit = limit.unwrap_or(100);
    if !(1..=100).contains(&limit) {
        bail!("inbox limit must be 1..=100");
    }
    let deadline = Instant::now() + Duration::from_secs(4);
    poller.client.set_deadline(Some(deadline));
    let result = (|| {
        let mut coverage = poller.round(deadline)?;
        let state = poller.snapshot()?;
        let mut roots: Vec<_> = current_items(&state, None, 0, true)
            .iter()
            .filter_map(|item| state.messages.get(&item.target).map(|m| m.root_id.clone()))
            .collect();
        roots.sort();
        roots.dedup();
        if roots.len() > 5 {
            coverage["status"] = json!("partial");
        }
        for root in roots.into_iter().take(5) {
            if Instant::now() >= deadline {
                coverage["status"] = json!("partial");
                break;
            }
            match poller.client.thread_all(&root) {
                Ok(thread) => poller.store_thread(&thread)?,
                Err(_) => {
                    coverage["status"] = json!("partial");
                }
            }
        }
        let state = poller.snapshot()?;
        let pending = current_items(&state, None, 0, true);
        let mut items = Vec::new();
        let mut bytes = 0;
        for item in pending.iter().take(usize::from(limit)) {
            let value = item_output(&state, item);
            let size = serde_json::to_vec(&value)?.len();
            if bytes + size > 256 * 1024 {
                break;
            }
            bytes += size;
            items.push(value);
        }
        if items.len() < pending.len() {
            coverage["status"] = json!("partial");
        }
        let position = items.last().and_then(|v| v["seq"].as_u64()).unwrap_or(0);
        let filter = crate::poll::watermark_key(poller.identity, None);
        poller.update(|state| {
            state
                .watermarks
                .insert(format!("{filter}:w{position}"), position);
            for value in &items {
                if let Some(id) = value["id"].as_str() {
                    if let Some(item) = state.items.get_mut(id) {
                        item.returned_at = Some(now());
                    }
                }
            }
            Ok(())
        })?;
        Ok(
            json!({"ok":true,"items":items,"next_position":format!("w{position}"),"coverage":coverage,"reason":if pending.is_empty() {if coverage["status"] == "complete" {"empty"} else {"partial"}} else {"items"}}),
        )
    })();
    poller.client.set_deadline(None);
    result
}

pub fn read(poller: &Poller<'_>, reference: &str) -> Result<Value> {
    let (id, _) = resolve_ref(&poller.snapshot()?, reference)?;
    let thread = poller.client.thread_all(&id)?;
    poller.identity.ensure_channel(&thread.message.channel)?;
    poller.store_thread(&thread)?;
    poller.update(|state| {
        for message in std::iter::once(&thread.message).chain(&thread.replies) {
            if let Ok(revision) = u64::try_from(message.revision) {
                state
                    .watermarks
                    .insert(format!("observed:{}", message.id), revision);
            }
        }
        for item in state.items.values_mut() {
            if state.messages.get(&item.target).is_some_and(|message| {
                message.root_id == thread.message.root_id()
                    && item.revision == Some(message.revision)
            }) {
                item.returned_at = Some(now());
            }
        }
        Ok(())
    })?;
    let state = poller.snapshot()?;
    let output = |message: &crate::board::Message| {
        let stored = state.messages.get(&message.id);
        let deleted = stored.map_or(message.deleted, |record| record.deleted);
        json!({
            "id": message.id,
            "text": if deleted {String::new()} else {message.text.clone()},
            "labels": message.labels,
            "by": message.by,
            "author": message.author,
            "createdAt": message.created_at,
            "revision": message.revision,
            "version": message.version,
            "deleted": deleted,
            "task": message.task,
            "acked": state.acks.contains_key(&ack_key(&message.id,message.revision)),
            "own": message.by.actor == poller.identity.me.actor
        })
    };
    let replies: Vec<_> = thread.replies.iter().map(output).collect();
    let value = json!({"ok":true,"root_id":thread.message.root_id(),"root":output(&thread.message),"replies":replies,"cursor":thread.cursor});
    if serde_json::to_vec(&value)?.len() > 256 * 1024 {
        bail!("unavailable: thread exceeds output limit; use narrower message queries");
    }
    Ok(value)
}

fn apply_ack(
    state: &mut State,
    reference: &str,
    revision: Option<i64>,
) -> Result<(String, i64, String)> {
    if let Some(item) = state.items.get(reference) {
        if !matches!(item.kind, crate::state::ItemKind::Message) {
            bail!("task_refused: item is not a message; tasks are claimed, finished or blocked, not acknowledged");
        }
    }
    let (id, item_revision) = resolve_ref(state, reference)?;
    let current = state
        .messages
        .get(&id)
        .ok_or_else(|| anyhow!("message was not observed; read it before acknowledging"))?;
    let returned_revision = state
        .items
        .values()
        .filter(|item| item.target == id && item.returned_at.is_some())
        .max_by_key(|item| item.seq)
        .and_then(|item| item.revision);
    let revision = revision
        .or(item_revision)
        .or(returned_revision)
        .or_else(|| {
            state
                .watermarks
                .get(&format!("observed:{id}"))
                .and_then(|revision| i64::try_from(*revision).ok())
        })
        .ok_or_else(|| {
            anyhow!("no observed item revision; read/next first or pass --revision explicitly")
        })?;
    let observed = current.revision == revision
        || state
            .items
            .values()
            .any(|item| item.target == id && item.revision == Some(revision));
    if !observed {
        bail!("revision was not observed; read the exact revision first");
    }
    let key = ack_key(&id, revision);
    state.acks.entry(key.clone()).or_insert(AckRecord {
        revision,
        at: now(),
        by: state.actor.clone(),
        receipt: None,
    });
    state.append_audit(AuditRecord {
        command: "ack".into(),
        target: id.clone(),
        outcome: format!("local ack revision {revision}"),
        at: now(),
        ..AuditRecord::default()
    });
    Ok((id, revision, key))
}

pub fn ack_cached(
    store: &StateStore,
    scope: &Scope,
    actor: &str,
    reference: &str,
    revision: Option<i64>,
) -> Result<Value> {
    let (id, revision, ack) = store.with_lock(scope, actor, |state| {
        let (id, revision, key) = apply_ack(state, reference, revision)?;
        let ack = state
            .acks
            .get(&key)
            .cloned()
            .ok_or_else(|| anyhow!("ack persistence missing"))?;
        Ok(((id, revision, ack), true))
    })?;
    Ok(json!({"ok":true,"message":id,"revision":revision,"ack":ack,"local":true}))
}

pub fn ack(
    poller: &Poller<'_>,
    reference: &str,
    revision: Option<i64>,
    receipt: bool,
    op: Option<&str>,
) -> Result<Value> {
    let (id, revision, key) = poller.update(|state| apply_ack(state, reference, revision))?;
    if receipt
        && poller
            .snapshot()?
            .acks
            .get(&key)
            .is_some_and(|ack| ack.receipt.is_none())
    {
        poller.identity.require_write(&["post"])?;
        let root = poller
            .snapshot()?
            .messages
            .get(&id)
            .map(|message| message.root_id.clone())
            .ok_or_else(|| anyhow!("message was not observed"))?;
        let fallback = format!(
            "ack/{}/{id}/{revision}",
            poller.identity.scope.team_epoch()?
        );
        let op = op.unwrap_or(&fallback);
        let text = format!(
            "local ack: message {id}, revision {revision}, actor {}",
            poller.identity.me.actor
        );
        let message = post_checked(
            poller,
            &root,
            op,
            &text,
            BTreeMap::from([("herdr.receipt".into(), "1".into())]),
        )?;
        poller.update(|state| {
            if let Some(ack) = state.acks.get_mut(&key) {
                ack.receipt = Some(message.id.clone());
            }
            Ok(())
        })?;
    }
    let state = poller.snapshot()?;
    Ok(json!({"ok":true,"message":id,"revision":revision,"ack":state.acks.get(&key),"local":true}))
}

pub fn reply(
    poller: &Poller<'_>,
    reference: &str,
    op: &str,
    text: &str,
    labels: &[String],
) -> Result<Value> {
    poller.identity.require_write(&["post"])?;
    let (id, _) = resolve_ref(&poller.snapshot()?, reference)?;
    let thread = poller.client.thread_all(&id)?;
    poller.identity.ensure_channel(&thread.message.channel)?;
    poller.store_thread(&thread)?;
    let root = thread.message.root_id();
    let mut parsed = BTreeMap::new();
    for label in labels {
        let (key, value) = label
            .split_once('=')
            .ok_or_else(|| anyhow!("labels must use k=v"))?;
        if key.is_empty() || key.starts_with("board.") {
            bail!("invalid or reserved label");
        }
        parsed.insert(key.into(), value.into());
    }
    let message = post_checked(poller, root, op, text, parsed)?;
    poller.update(|state| {
        crate::poll::merge(state, poller.identity, &message)?;
        state.append_audit(AuditRecord {
            command: "reply".into(),
            target: message.id.clone(),
            thread: root.into(),
            op: op.into(),
            outcome: "confirmed".into(),
            at: now(),
            ..AuditRecord::default()
        });
        Ok(())
    })?;
    Ok(json!({"ok":true,"message":message.id,"root_id":root,"revision":message.revision,"op":op}))
}
pub(crate) fn post_checked(
    poller: &Poller<'_>,
    root: &str,
    op: &str,
    text: &str,
    labels: BTreeMap<String, String>,
) -> Result<crate::board::Message> {
    let request = PostRequest {
        channel: None,
        re: Some(root.into()),
        text: text.into(),
        labels: labels.clone(),
        id: op.into(),
        no_sync: None,
    };
    let response = match poller.client.post(&request) {
        Ok(response) => response,
        Err(error) if error.code == "duplicate_id" || error.uncertain() => {
            poller.client.post_by_id(op)?
        }
        Err(error) => return Err(error.into()),
    };
    let message = response.message;
    if message.by.actor != poller.identity.me.actor
        || message.channel != poller.identity.scope.channel
        || message.root_id() != root
        || message.text != text
        || !labels.iter().all(|(k, v)| message.labels.get(k) == Some(v))
    {
        bail!("operation_conflict: idempotency receipt differs from the original reply; do not retry with a new key");
    }
    Ok(message)
}
