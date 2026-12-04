use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use crate::board::Message;
use crate::config::Identity;
use crate::poll::{now, Poller};
use crate::state::*;

pub fn authorization_valid(state: &State, message: &Message) -> bool {
    state
        .authorizations
        .get(&message.id)
        .and_then(|value| value.split('|').next())
        .and_then(|version| version.parse::<i64>().ok())
        == Some(message.version)
}
fn authorization_record(message: &Message, adoption: &Option<Adoption>) -> String {
    format!(
        "{}|{}|{}|{}",
        message.version,
        adoption
            .as_ref()
            .map(|value| value.manifest.as_str())
            .unwrap_or_default(),
        adoption
            .as_ref()
            .map(|value| value.digest.as_str())
            .unwrap_or_default(),
        now()
    )
}

pub fn eligible(state: &State, identity: &Identity, message: &Message) -> (bool, String) {
    let Some(task) = &message.task else {
        return (false, "not a task".into());
    };
    if let Some(task) = state.tasks.get(&message.id) {
        if task.state == "ready"
            && state.attempts.values().any(|a| {
                a.task == message.id
                    && matches!(a.status, AttemptStatus::Active | AttemptStatus::Unknown)
            })
        {
            return (false, "local attempt still active or unknown".into());
        }
    }
    let reason = if task.state != "ready" || message.deleted {
        "not ready"
    } else if message.channel != identity.scope.channel {
        "outside channel"
    } else if identity.require_write(&["label"]).is_err() {
        "read-only"
    } else if !identity.scope.allowed_owners.contains(&task.owner) {
        "owner not allowed"
    } else if task
        .for_
        .as_ref()
        .is_some_and(|actor| actor != &identity.me.actor)
    {
        "assigned elsewhere"
    } else if !identity.scope.accepts.is_empty()
        && !message
            .labels
            .get("herdr.kind")
            .is_some_and(|kind| identity.scope.accepts.contains(kind))
    {
        "kind not accepted"
    } else if task.needs.iter().any(|id| {
        state
            .tasks
            .get(id)
            .is_some_and(|task| task.state != "completed")
    }) {
        "known dependency incomplete"
    } else if [
        "herdr.parent",
        "herdr.plan",
        "herdr.replaces",
        "herdr.entry",
    ]
    .iter()
    .any(|key| message.labels.contains_key(*key))
        && !authorization_valid(state, message)
    {
        "pending_adoption"
    } else {
        "eligible"
    };
    (reason == "eligible", reason.into())
}

pub fn reevaluate(state: &mut State, identity: &Identity) -> Result<()> {
    let records: Vec<_> = state.tasks.values().cloned().collect();
    for record in records {
        let Some(message) = state.messages.get(&record.id) else {
            continue;
        };
        let mut value = json!({"id":message.id,"channel":message.channel,"text":message.text,"by":{"actor":message.by_actor,"principal":message.by_principal},"createdAt":message.created_at,"version":message.version,"revision":message.revision,"labels":message.labels,"deleted":message.deleted,
            "task":{"state":record.state,"owner":record.owner,"by":record.by_actor,"for":record.for_actor,"epoch":record.epoch,"needs":record.needs}});
        value["re"] = json!(message.re);
        let message: Message = serde_json::from_value(value)?;
        let (eligible, reason) = eligible(state, identity, &message);
        let seq = if eligible && !record.eligible {
            state.last_seq = state
                .last_seq
                .checked_add(1)
                .ok_or_else(|| anyhow!("local sequence exhausted"))?;
            let seq = state.last_seq;
            let id = format!("n{seq}");
            state.items.insert(
                id.clone(),
                ItemRecord {
                    id,
                    seq,
                    kind: ItemKind::Task,
                    target: record.id.clone(),
                    revision: Some(message.revision),
                    summary: message.text.chars().take(500).collect(),
                    observed_at: now(),
                    returned_at: None,
                },
            );
            seq
        } else {
            record.last_seq
        };
        if let Some(task) = state.tasks.get_mut(&record.id) {
            task.eligible = eligible;
            task.eligibility_reason = reason;
            task.last_seq = seq;
        }
    }
    Ok(())
}

fn thread_messages(thread: &crate::board::Thread) -> impl Iterator<Item = &Message> {
    std::iter::once(&thread.message).chain(&thread.replies)
}
pub fn authorize(poller: &Poller<'_>, message: &Message) -> Result<()> {
    poller.identity.require_write(&["label"])?;
    let mut state = poller.snapshot()?;
    if state.attempts.values().any(|a| {
        a.task == message.id && matches!(a.status, AttemptStatus::Active | AttemptStatus::Unknown)
    }) {
        bail!("task_refused: an active or uncertain local attempt already exists");
    }
    let root = message
        .labels
        .get("herdr.reg")
        .or_else(|| message.labels.get("herdr.parent"))
        .map(String::as_str)
        .unwrap_or(message.root_id());
    let needs_registration = message.labels.contains_key("herdr.entry");
    let needs_replacement = message.labels.contains_key("herdr.replaces");
    let managed_branch =
        message.labels.contains_key("herdr.plan") || message.labels.contains_key("herdr.reg");
    if needs_registration || needs_replacement || managed_branch || message.re.is_some() {
        let thread = poller.client.thread_all(root)?;
        let valid = thread_messages(&thread).any(|entry| {
            if !entry.labels.contains_key("herdr.registration")
                || !poller
                    .identity
                    .scope
                    .allowed_owners
                    .contains(&entry.by.principal)
            {
                return false;
            }
            serde_json::from_str::<Value>(&entry.text)
                .ok()
                .is_some_and(|body| {
                    body["root"] == root
                        && body["entry"] == message.id
                        && message
                            .labels
                            .get("herdr.run")
                            .is_some_and(|run| body["op"] == *run)
                        && body["by"] == entry.by.actor
                        && body["acceptor"].as_str().is_some_and(|acceptor| {
                            poller
                                .identity
                                .effective_acceptors()
                                .iter()
                                .any(|principal| {
                                    principal == acceptor.split('+').next().unwrap_or_default()
                                })
                        })
                })
        });
        if needs_registration && !valid {
            bail!("pending_adoption: entry registration is missing or unauthorized");
        }
        replacement(poller, message, &thread)?;
    }
    let mut adoption = None;
    if let Some(parent_id) = message.labels.get("herdr.parent") {
        let thread = poller.client.thread_all(parent_id)?;
        let parent = &thread.message;
        let task = parent
            .task
            .as_ref()
            .ok_or_else(|| anyhow!("pending_adoption: parent is not a task"))?;
        if task.state != "completed" {
            bail!("pending_adoption: parent has not completed");
        }
        let result: Value = serde_json::from_str(task.result.as_deref().unwrap_or(""))
            .map_err(|_| anyhow!("pending_adoption: parent result is not an adoption manifest"))?;
        let plan = message
            .labels
            .get("herdr.plan")
            .ok_or_else(|| anyhow!("pending_adoption: child has no plan"))?;
        let selected = result
            .get("handoffs")
            .and_then(Value::as_array)
            .and_then(|entries| entries.iter().find(|entry| entry["plan"] == *plan))
            .unwrap_or(&result);
        let manifest_id = selected["manifest"]
            .as_str()
            .ok_or_else(|| anyhow!("pending_adoption: parent has no manifest reference"))?;
        let manifest = thread_messages(&thread)
            .find(|m| m.id == manifest_id)
            .ok_or_else(|| anyhow!("pending_adoption: manifest not found in parent thread"))?;
        let body: Value = serde_json::from_str(&manifest.text)
            .map_err(|_| anyhow!("pending_adoption: invalid parent manifest"))?;
        let (plan_digest, branches) = crate::handoff::adoption_plan(&body, plan)?;
        let overall_digest = body["digest"]
            .as_str()
            .ok_or_else(|| anyhow!("pending_adoption: manifest digest is missing"))?;
        let epoch_matches = body["parent_epoch"].as_u64() == Some(task.epoch)
            && message
                .labels
                .get("herdr.parent_epoch")
                .is_none_or(|epoch| epoch.parse::<u64>().ok() == Some(task.epoch));
        let names_child = branches.values().any(|id| id == &message.id);
        let parent_matches = if body.get("plans").is_some() {
            body["parent"] == *parent_id
        } else {
            body["parent"].is_null() || body["parent"] == *parent_id
        };
        let selected_matches = if body.get("plans").is_some() {
            selected["digest"] == json!(overall_digest)
        } else {
            selected["digest"] == json!(plan_digest)
        };
        let author = manifest.by.principal == task.owner && result["by"] == manifest.by.actor;
        if !parent_matches
            || !epoch_matches
            || !names_child
            || !author
            || !selected_matches
            || body["parent_epoch"].as_u64() != Some(task.epoch)
            || message
                .labels
                .get("herdr.digest")
                .is_some_and(|d| *d != plan_digest)
        {
            bail!("pending_adoption: parent epoch, author, digest or child set does not match");
        }
        adoption = Some(Adoption {
            plan: plan.clone(),
            digest: plan_digest,
            manifest: manifest_id.into(),
        });
    }
    let authorization = authorization_record(message, &adoption);
    state
        .authorizations
        .insert(message.id.clone(), authorization.clone());
    let (ok, reason) = eligible(&state, poller.identity, message);
    if !ok {
        bail!("not_eligible: {reason}");
    }
    poller.update(|state| {
        state
            .authorizations
            .insert(message.id.clone(), authorization);
        crate::poll::merge(state, poller.identity, message)?;
        if let Some(task) = state.tasks.get_mut(&message.id) {
            task.adopted = adoption;
        }
        Ok(())
    })
}
fn replacement(
    poller: &Poller<'_>,
    message: &Message,
    thread: &crate::board::Thread,
) -> Result<()> {
    let latest = thread_messages(thread)
        .filter(|m| {
            m.labels.contains_key("herdr.manifest")
                && poller
                    .identity
                    .effective_acceptors()
                    .contains(&m.by.principal)
        })
        .max_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    if let Some(manifest) = latest {
        let body: Value = serde_json::from_str(&manifest.text)
            .map_err(|_| anyhow!("pending_adoption: invalid replacement manifest"))?;
        let mut mappings = BTreeMap::new();
        if let Some(entries) = body["replacements"].as_object() {
            for (old, new) in entries {
                if let Some(new) = new.as_str() {
                    mappings.insert(old.clone(), new.to_owned());
                }
            }
        }
        for branch in body["branches"].as_array().into_iter().flatten() {
            if let (Some(old), Some(new)) = (branch["replaces"].as_str(), branch["id"].as_str()) {
                mappings.insert(old.to_owned(), new.to_owned());
            }
        }
        if mappings.contains_key(&message.id) {
            bail!("superseded: task was replaced by the authorized manifest");
        }
        if let Some(old) = message.labels.get("herdr.replaces") {
            if mappings.get(old).map(String::as_str) != Some(message.id.as_str()) {
                bail!("pending_adoption: replacement is not authorized");
            }
            return Ok(());
        }
    }
    if message.labels.contains_key("herdr.replaces") {
        bail!("pending_adoption: authorized replacement manifest is missing");
    }
    Ok(())
}

pub fn claim(poller: &Poller<'_>, id: &str, lease: Option<u64>) -> Result<Value> {
    poller.identity.require_write(&["label"])?;
    if poller.snapshot()?.stopped_epoch.as_deref() == Some(&poller.identity.scope.team_epoch()?) {
        bail!("task_refused: team generation is stopped; run up before claiming");
    }
    let lease = lease.unwrap_or(poller.identity.manifest.board.lease_seconds);
    if !(30..=3600).contains(&lease) {
        bail!("lease must be 30..=3600 seconds");
    }
    let thread = poller.client.message(id)?;
    let message = &thread.message;
    if message.id != id {
        bail!("not_eligible: claim requires the task root ID");
    }
    authorize(poller, message)?;
    let attempt_id = format!("a{:016x}", rand::random::<u64>());
    let created = OffsetDateTime::now_utc();
    let progress = timestamp(
        created + time::Duration::seconds(poller.identity.manifest.board.progress_seconds as i64),
    )?;
    let hard = timestamp(
        created + time::Duration::seconds(poller.identity.manifest.board.hard_seconds as i64),
    )?;
    let intent = json!({"attempt":attempt_id,"task":id,"status":"claiming","at":now()});
    poller.update(|state| {
        if state.operations.values().any(|value| {
            value["task"] == id && matches!(value["status"].as_str(), Some("claiming" | "unknown"))
        }) || state.attempts.values().any(|a| {
            a.task == id && matches!(a.status, AttemptStatus::Active | AttemptStatus::Unknown)
        }) {
            bail!("task_refused: an active or uncertain local attempt exists");
        }
        state.operations.insert(attempt_id.clone(), intent);
        audit(state, "claim", id, &attempt_id, "intent");
        Ok(())
    })?;
    let response = match poller.client.claim(id, Some(lease)) {
        Ok(response) => response,
        Err(error) => {
            poller.update(|state| { state.operations.insert(attempt_id.clone(),json!({"attempt":attempt_id,"task":id,"status":if error.uncertain() {"unknown"} else {"refused"},"at":now()}));audit(state,"claim",id,&attempt_id,if error.uncertain() {"unknown; do not retry"} else {"refused"});Ok(()) })?;
            return Err(error.into());
        }
    };
    let proof = response.claim.token()?;
    let valid = response.task.id == id
        && response.task.channel == poller.identity.scope.channel
        && response.task.revision == message.revision
        && response.task.task.as_ref().is_some_and(|t| {
            t.state == "claimed"
                && t.epoch == response.claim.epoch
                && t.owner
                    == message
                        .task
                        .as_ref()
                        .map(|t| t.owner.as_str())
                        .unwrap_or_default()
                && t.claim
                    .as_ref()
                    .is_some_and(|c| c.actor == poller.identity.me.actor)
        });
    if !valid {
        let _ = poller.client.release(id, response.claim.epoch, &proof);
        poller.update(|state| {
            state
                .operations
                .insert(attempt_id.clone(), json!({"task":id,"status":"unknown"}));
            Ok(())
        })?;
        bail!("claim_lost: claim response did not match original task and actor; reconcile before retrying");
    }
    let record = AttemptRecord {
        attempt: attempt_id.clone(),
        task: id.into(),
        channel: message.channel.clone(),
        board_epoch: response.claim.epoch,
        token: proof.clone(),
        actor: poller.identity.me.actor.clone(),
        principal: poller.identity.me.principal.clone(),
        created_at: timestamp(created)?,
        lease_until: response.claim.until.clone(),
        progress_deadline: progress.clone(),
        hard_deadline: hard.clone(),
        status: AttemptStatus::Active,
        frozen_reason: None,
        last_progress_at: None,
        result_digest: None,
        manifest_id: None,
    };
    if poller
        .update(|state| {
            crate::poll::merge(state, poller.identity, &response.task)?;
            state.attempts.insert(attempt_id.clone(), record);
            state.operations.remove(&attempt_id);
            audit(state, "claim", id, &attempt_id, "confirmed");
            Ok(())
        })
        .is_err()
    {
        let _ = poller.client.release(id, response.claim.epoch, &proof);
        bail!("unavailable: claim persistence failed; release attempted; outcome unknown, reconcile before retrying");
    }
    Ok(
        json!({"ok":true,"attempt":attempt_id,"task":id,"epoch":response.claim.epoch,"until":response.claim.until,"progress_deadline":progress,"hard_deadline":hard}),
    )
}
fn timestamp(value: OffsetDateTime) -> Result<String> {
    value.format(&Rfc3339).map_err(Into::into)
}
fn expired(value: &str) -> bool {
    OffsetDateTime::parse(value, &Rfc3339).map_or(true, |value| OffsetDateTime::now_utc() >= value)
}
pub fn attempt(
    poller: &Poller<'_>,
    id: &str,
    reference: &str,
    cleanup: bool,
) -> Result<AttemptRecord> {
    poller.identity.require_write(&["label"])?;
    let record = poller
        .snapshot()?
        .attempts
        .get(reference)
        .cloned()
        .ok_or_else(|| anyhow!("task_refused: unknown attempt; never substitute a newer claim"))?;
    if record.task != id
        || record.actor != poller.identity.me.actor
        || record.channel != poller.identity.scope.channel
    {
        bail!("identity_mismatch: attempt does not match task, actor and channel");
    }
    match record.status {
        AttemptStatus::Active => {
            if !cleanup
                && (expired(&record.lease_until)
                    || expired(&record.progress_deadline)
                    || expired(&record.hard_deadline))
            {
                freeze(
                    poller,
                    reference,
                    "lease, progress or hard deadline reached",
                )?;
                bail!(
                    "claim_lost: attempt is permanently frozen; only release or status is allowed"
                );
            }
        }
        AttemptStatus::Frozen | AttemptStatus::Unknown => {
            if !cleanup {
                bail!("claim_lost: attempt is frozen; only release or status is allowed");
            }
        }
        AttemptStatus::Completed | AttemptStatus::Released | AttemptStatus::Failed => {
            bail!("task_refused: attempt already settled");
        }
    }
    Ok(record)
}
fn freeze(poller: &Poller<'_>, reference: &str, reason: &str) -> Result<()> {
    poller.update(|state| {
        if let Some(record) = state.attempts.get_mut(reference) {
            record.status = AttemptStatus::Frozen;
            record.frozen_reason = Some(reason.into());
        }
        audit(state, "freeze", "", reference, reason);
        Ok(())
    })
}
fn mark_release_unknown(
    poller: &Poller<'_>,
    reference: &str,
    observed: &Message,
) -> Result<String> {
    let observed_state = observed
        .task
        .as_ref()
        .map(|task| task.state.clone())
        .unwrap_or_else(|| "unknown".into());
    let status = if matches!(observed_state.as_str(), "ready" | "waiting") {
        AttemptStatus::Released
    } else {
        AttemptStatus::Frozen
    };
    let frozen = matches!(status, AttemptStatus::Frozen);
    poller.update(|state| {
        crate::poll::merge(state, poller.identity, observed)?;
        if let Some(record) = state.attempts.get_mut(reference) {
            record.status = status;
            if frozen {
                record.frozen_reason =
                    Some("released_or_unknown: original outcome cannot be attributed".into());
            }
        }
        audit(state, "release", "", reference, "released_or_unknown");
        Ok(())
    })?;
    Ok(observed_state)
}

fn held_by(message: &Message, record: &AttemptRecord) -> bool {
    message.id == record.task
        && message.channel == record.channel
        && message.task.as_ref().is_some_and(|task| {
            task.epoch == record.board_epoch
                && task.state == "claimed"
                && task
                    .claim
                    .as_ref()
                    .is_some_and(|c| c.actor == record.actor && !expired(&c.until))
        })
}
pub fn verify_held(poller: &Poller<'_>, record: &AttemptRecord) -> Result<Message> {
    let message = poller.client.message(&record.task)?.message;
    if !held_by(&message, record) {
        freeze(poller, &record.attempt, "server claim changed")?;
        bail!("claim_lost: server no longer confirms the original attempt");
    }
    Ok(message)
}
pub fn progress(
    poller: &Poller<'_>,
    id: &str,
    reference: &str,
    text: &str,
    op: Option<&str>,
) -> Result<Value> {
    poller.identity.require_write(&["post", "label"])?;
    let record = attempt(poller, id, reference, false)?;
    let message = verify_held(poller, &record)?;
    let digest = hex::encode(Sha256::digest(text.as_bytes()));
    let fallback = format!("{reference}/progress/{}", &digest[..16]);
    crate::inbox::post_checked(
        poller,
        message.root_id(),
        op.unwrap_or(&fallback),
        text,
        Default::default(),
    )?;
    let renewed = match poller.client.renew(
        id,
        record.board_epoch,
        &record.token,
        Some(poller.identity.manifest.board.lease_seconds),
    ) {
        Ok(response) => response,
        Err(error) => {
            freeze(
                poller,
                reference,
                "renewal failed; original claim must be reconciled",
            )?;
            return Err(error.into());
        }
    };
    if !held_by(&renewed.task, &record) {
        freeze(
            poller,
            reference,
            "renewal returned a different epoch or actor",
        )?;
        bail!("claim_lost: renewal did not confirm the original attempt");
    }
    let until = renewed
        .until
        .or_else(|| {
            renewed
                .task
                .task
                .as_ref()
                .and_then(|t| t.claim.as_ref().map(|c| c.until.clone()))
        })
        .ok_or_else(|| anyhow!("claim_lost: renewal omitted lease expiry"))?;
    let hard = OffsetDateTime::parse(&record.hard_deadline, &Rfc3339)?;
    let deadline = timestamp(
        (OffsetDateTime::now_utc()
            + time::Duration::seconds(poller.identity.manifest.board.progress_seconds as i64))
        .min(hard),
    )?;
    poller.update(|state| {
        crate::poll::merge(state, poller.identity, &renewed.task)?;
        if let Some(record) = state.attempts.get_mut(reference) {
            record.lease_until = until.clone();
            record.progress_deadline = deadline.clone();
            record.last_progress_at = Some(now());
        }
        audit(state, "progress", id, reference, "confirmed");
        Ok(())
    })?;
    Ok(json!({"ok":true,"task":id,"attempt":reference,"until":until,"progress_deadline":deadline}))
}
pub fn finish(poller: &Poller<'_>, id: &str, reference: &str, path: &Path) -> Result<Value> {
    let input: Value = serde_json::from_slice(
        &std::fs::read(path).map_err(|_| anyhow!("cannot read result file"))?,
    )
    .map_err(|_| anyhow!("result must be a JSON object"))?;
    if !input.is_object() {
        bail!("result must be a JSON object");
    }
    let snapshot = poller.snapshot()?;
    if let Some(record) = snapshot
        .attempts
        .get(reference)
        .filter(|a| matches!(a.status, AttemptStatus::Completed))
    {
        if record.task != id || record.actor != poller.identity.me.actor {
            bail!("identity_mismatch: completed attempt belongs to another task or actor");
        }
        let intent = snapshot
            .operations
            .get(&format!("{reference}/complete"))
            .and_then(|v| v.get("content"))
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("operation_conflict: original completion result unavailable"))?;
        let mut canonical = input.clone();
        canonical["attempt"] = json!(reference);
        canonical["by"] = json!(record.actor);
        if let Some(manifest) = &record.manifest_id {
            canonical["manifest"] = json!(manifest);
            canonical["digest"] = json!(record.result_digest);
        }
        let expected: Value = serde_json::from_str(intent)?;
        for key in ["manifest", "digest", "plan", "handoffs"] {
            if expected.get(key).is_some() && canonical.get(key).is_none() {
                canonical[key] = expected[key].clone();
            }
        }
        if canonical != expected {
            bail!("operation_conflict: completed attempt result differs from the original result");
        }
        let message = poller.client.message(id)?.message;
        if !message.task.as_ref().is_some_and(|task| {
            task.epoch == record.board_epoch
                && task.state == "completed"
                && task.result.as_deref() == Some(intent)
        }) {
            bail!("operation_conflict: Board no longer confirms the original completion");
        }
        return Ok(
            json!({"ok":true,"task":id,"attempt":reference,"epoch":record.board_epoch,"status":"completed"}),
        );
    }
    if let Some(record) = snapshot
        .attempts
        .get(reference)
        .filter(|attempt| matches!(attempt.status, AttemptStatus::Active))
    {
        if let Some(content) = snapshot
            .operations
            .get(&format!("{reference}/complete"))
            .and_then(|value| value.get("content"))
            .and_then(Value::as_str)
        {
            let message = poller.client.message(id)?.message;
            if message.id == record.task
                && message.task.as_ref().is_some_and(|task| {
                    task.epoch == record.board_epoch && task.state == "completed"
                })
            {
                let same_result = message
                    .task
                    .as_ref()
                    .and_then(|task| task.result.as_deref())
                    == Some(content);
                if same_result {
                    let epoch = record.board_epoch;
                    poller.update(|state| {
                        crate::poll::merge(state, poller.identity, &message)?;
                        if let Some(attempt) = state.attempts.get_mut(reference) {
                            attempt.status = AttemptStatus::Completed;
                        }
                        audit(state, "finish", id, reference, "recovered completed result");
                        Ok(())
                    })?;
                    return Ok(
                        json!({"ok":true,"task":id,"attempt":reference,"epoch":epoch,"status":"completed"}),
                    );
                }
                freeze(
                    poller,
                    reference,
                    "Board completed with a different persisted result",
                )?;
                bail!("operation_conflict: Board completed with a different result");
            }
        }
    }
    let record = attempt(poller, id, reference, false)?;
    let mut result: Value = serde_json::from_slice(
        &std::fs::read(path).map_err(|_| anyhow!("cannot read result file"))?,
    )
    .map_err(|_| anyhow!("result must be a JSON object"))?;
    if !result.is_object() {
        bail!("result must be a JSON object");
    }
    verify_held(poller, &record)?;
    if serde_json::to_vec(&result)?.len() > 1000 {
        bail!("task_refused: result exceeds the 1000 UTF-8 byte Board limit");
    }
    crate::handoff::adopt(poller, &record, &mut result)?;
    let encoded = serde_json::to_string(&result)?;
    if encoded.len() > 1000 {
        bail!("task_refused: result exceeds the 1000 UTF-8 byte Board limit");
    }
    settle(poller, id, reference, "complete", Some(&encoded))
}
pub fn settle(
    poller: &Poller<'_>,
    id: &str,
    reference: &str,
    operation: &str,
    content: Option<&str>,
) -> Result<Value> {
    let record = attempt(poller, id, reference, operation == "release")?;
    if operation == "release" {
        let observed = poller.client.message(id)?.message;
        if !held_by(&observed, &record) {
            let observed_state = mark_release_unknown(poller, reference, &observed)?;
            return Ok(
                json!({"ok":true,"task":id,"attempt":reference,"epoch":record.board_epoch,"status":"released_or_unknown","observed_state":observed_state,"pending":false}),
            );
        }
    } else {
        verify_held(poller, &record)?;
    }
    let key = format!("{reference}/{operation}");
    let intent = json!({"operation":operation,"epoch":record.board_epoch,"content":content});
    poller.update(|state| {
        if state.operations.get(&key).is_some_and(|old| old != &intent) {
            bail!("operation_conflict: original settlement intent differs");
        }
        state.operations.insert(key.clone(), intent);
        audit(state, operation, id, reference, "intent");
        Ok(())
    })?;
    let call = || match operation {
        "complete" => poller
            .client
            .complete(id, record.board_epoch, &record.token, content),
        "release" => poller.client.release(id, record.board_epoch, &record.token),
        "fail" => poller.client.fail(
            id,
            record.board_epoch,
            &record.token,
            content.unwrap_or_default(),
        ),
        "block" => poller.client.block(
            id,
            record.board_epoch,
            &record.token,
            content.unwrap_or_default(),
            None,
        ),
        _ => Err(crate::board::BoardError::local(
            "invalid_operation",
            "unsupported settlement",
        )),
    };
    let response = match call() {
        Ok(response) => response.task,
        Err(error) if error.uncertain() => {
            let observed = match poller.client.message(id) {
                Ok(thread) => thread.message,
                Err(_) => {
                    freeze(poller, reference, "settlement unknown")?;
                    return Err(error.into());
                }
            };
            if operation == "release" {
                if !held_by(&observed, &record) {
                    let observed_state = mark_release_unknown(poller, reference, &observed)?;
                    return Ok(
                        json!({"ok":true,"task":id,"attempt":reference,"epoch":record.board_epoch,"status":"released_or_unknown","observed_state":observed_state,"pending":false}),
                    );
                }
                match call() {
                    Ok(response) => response.task,
                    Err(_) => {
                        let observed_state = mark_release_unknown(poller, reference, &observed)?;
                        return Ok(
                            json!({"ok":true,"task":id,"attempt":reference,"epoch":record.board_epoch,"status":"released_or_unknown","observed_state":observed_state,"pending":true}),
                        );
                    }
                }
            } else {
                let same = observed.task.as_ref().is_some_and(|t| {
                    t.epoch == record.board_epoch
                        && match operation {
                            "complete" => t.state == "completed" && t.result.as_deref() == content,
                            "fail" => t.state == "failed" && t.reason.as_deref() == content,
                            "block" => {
                                t.state == "blocked"
                                    && t.reason.as_deref() == content
                                    && t.blocked
                                        .as_ref()
                                        .and_then(|v| v.get("kind"))
                                        .is_none_or(Value::is_null)
                            }
                            _ => false,
                        }
                });
                if same {
                    observed
                } else if operation == "complete" && held_by(&observed, &record) {
                    call()?.task
                } else {
                    freeze(
                        poller,
                        reference,
                        "settlement outcome unknown or epoch changed",
                    )?;
                    bail!("claim_lost: settlement unknown; newer attempts were not touched");
                }
            }
        }
        Err(error) => {
            if matches!(error.code.as_str(), "claim_lost" | "epoch_mismatch") {
                freeze(poller, reference, "server rejected original claim")?;
            }
            return Err(error.into());
        }
    };
    let valid = response.id == record.task
        && response.channel == record.channel
        && response.task.as_ref().is_some_and(|task| {
            task.epoch == record.board_epoch
                && match operation {
                    "complete" => task.state == "completed" && task.result.as_deref() == content,
                    "release" => task.state == "ready" || task.state == "waiting",
                    "fail" => task.state == "failed" && task.reason.as_deref() == content,
                    "block" => {
                        task.state == "blocked"
                            && task.reason.as_deref() == content
                            && task
                                .blocked
                                .as_ref()
                                .and_then(|value| value.get("kind"))
                                .is_none_or(Value::is_null)
                    }
                    _ => false,
                }
        });
    if !valid {
        freeze(poller, reference, "settlement response mismatch")?;
        bail!("operation_conflict: settlement returned a different epoch or result");
    }
    let status = response.task.as_ref().map(|task| task.state.clone());
    poller.update(|state| {
        crate::poll::merge(state, poller.identity, &response)?;
        if let Some(record) = state.attempts.get_mut(reference) {
            record.status = match operation {
                "complete" => AttemptStatus::Completed,
                "release" => AttemptStatus::Released,
                "fail" => AttemptStatus::Failed,
                _ => AttemptStatus::Frozen,
            };
        }
        audit(state, operation, id, reference, "confirmed");
        Ok(())
    })?;
    Ok(json!({"ok":true,"task":id,"attempt":reference,"epoch":record.board_epoch,"status":status}))
}
pub fn audit(state: &mut State, command: &str, task: &str, attempt: &str, outcome: &str) {
    state.append_audit(AuditRecord {
        command: command.into(),
        task: task.into(),
        attempt: attempt.into(),
        outcome: outcome.into(),
        at: now(),
        ..AuditRecord::default()
    });
}
