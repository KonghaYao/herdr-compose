use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::board::{BatchRequest, BatchTask, Message, PostRequest, TaskRequest};
use crate::poll::{now, Poller};
use crate::state::{AttemptRecord, HandoffRecord};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlanTask {
    pub key: Option<String>,
    pub text: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub needs: Vec<String>,
    #[serde(rename = "for")]
    pub for_: Option<String>,
}
pub fn parse_plan(value: Value, parent: &str) -> Result<Vec<PlanTask>> {
    let array = if value.is_array() {
        value
    } else {
        value
            .get("tasks")
            .cloned()
            .ok_or_else(|| anyhow!("plan must be an array or an object containing tasks"))?
    };
    let mut tasks: Vec<PlanTask> = serde_json::from_value(array)
        .map_err(|_| anyhow!("invalid plan tasks or unknown fields"))?;
    if tasks.is_empty() || tasks.len() > 100 {
        bail!("plan must contain 1..=100 tasks");
    }
    let mut keys = BTreeSet::new();
    for (index, task) in tasks.iter_mut().enumerate() {
        let key = task.key.get_or_insert_with(|| format!("task-{index}"));
        if key.is_empty()
            || !key
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            || !keys.insert(key.clone())
        {
            bail!("plan keys must be unique safe tokens");
        }
        if task.text.trim().is_empty()
            || task.text.len() > 64 * 1024
            || task.needs.len() > 19
            || task.labels.keys().any(|k| {
                k.is_empty()
                    || k.starts_with("board.")
                    || k.starts_with("herdr.") && !matches!(k.as_str(), "herdr.kind" | "herdr.role")
            })
        {
            bail!("invalid plan text, reserved labels or too many needs (maximum 19 plus parent)");
        }
        if task.needs.iter().any(|need| need == key || need == parent) {
            bail!("plan has self-wait or explicit parent dependency");
        }
        for need in &task.needs {
            if need.starts_with('{') || need.ends_with('}') {
                bail!("needs must name plan keys, not key objects or interpolations");
            }
        }
    }
    for task in &tasks {
        if task.needs.iter().any(|need| !keys.contains(need)) {
            bail!("plan need references an unknown key");
        }
    }
    let mut ordered = Vec::new();
    let mut done = BTreeSet::new();
    while !tasks.is_empty() {
        let Some(index) = tasks
            .iter()
            .position(|task| task.needs.iter().all(|need| done.contains(need)))
        else {
            bail!("plan dependency cycle");
        };
        let task = tasks.remove(index);
        done.insert(task.key.clone().unwrap_or_default());
        ordered.push(task);
    }
    Ok(ordered)
}
pub fn digest(value: &impl Serialize) -> Result<String> {
    let value = serde_json::to_value(value)?;
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&value)?)))
}
fn chunks(tasks: Vec<PlanTask>) -> Vec<Vec<PlanTask>> {
    let mut output = Vec::new();
    let mut current: Vec<PlanTask> = Vec::new();
    for task in tasks {
        if current.len() >= 10
            || task
                .needs
                .iter()
                .any(|need| current.iter().any(|t| t.key.as_ref() == Some(need)))
        {
            output.push(std::mem::take(&mut current));
        }
        current.push(task);
    }
    if !current.is_empty() {
        output.push(current);
    }
    output
}
pub fn delegate(
    poller: &Poller<'_>,
    parent: &str,
    reference: &str,
    op: &str,
    path: &Path,
) -> Result<Value> {
    poller.identity.require_write(&["post", "label"])?;
    let record = crate::tasks::attempt(poller, parent, reference, false)?;
    let parent_message = crate::tasks::verify_held(poller, &record)?;
    let inherited: BTreeMap<String, String> = ["herdr.reg", "herdr.run"]
        .iter()
        .filter_map(|key| {
            parent_message
                .labels
                .get(*key)
                .map(|value| ((*key).to_string(), value.clone()))
        })
        .collect();
    let value: Value =
        serde_json::from_slice(&std::fs::read(path).map_err(|_| anyhow!("cannot read plan file"))?)
            .map_err(|_| anyhow!("invalid plan JSON"))?;
    let tasks = parse_plan(value, parent)?;
    let plan_digest = digest(&tasks)?;
    poller.update(|state| {
        if let Some(existing) = state.handoffs.get(op) {
            if existing.parent != parent
                || existing.parent_epoch != record.board_epoch
                || existing.plan_digest != plan_digest
            {
                bail!("operation_conflict: delegate op differs from its persisted intent");
            }
        } else {
            state.handoffs.insert(
                op.into(),
                HandoffRecord {
                    op: op.into(),
                    parent: parent.into(),
                    parent_epoch: record.board_epoch,
                    plan_digest: plan_digest.clone(),
                    chunk_ids: vec![],
                    entries: BTreeMap::new(),
                    status: "creating".into(),
                    created_at: now(),
                },
            );
        }
        crate::tasks::audit(state, "delegate", parent, reference, "intent");
        Ok(())
    })?;
    for chunk in chunks(tasks) {
        create_chunk(poller, &record, op, &plan_digest, &inherited, &chunk)?;
    }
    poller.update(|state| {
        if let Some(handoff) = state.handoffs.get_mut(op) {
            handoff.status = "created".into();
        }
        crate::tasks::audit(
            state,
            "delegate",
            parent,
            reference,
            "created; adoption pending parent finish",
        );
        Ok(())
    })?;
    let state = poller.snapshot()?;
    let handoff = state
        .handoffs
        .get(op)
        .ok_or_else(|| anyhow!("handoff persistence missing"))?;
    Ok(
        json!({"ok":true,"op":op,"digest":plan_digest,"chunk_count":handoff.chunk_ids.len(),"entries":handoff.entries,"status":handoff.status}),
    )
}
fn create_chunk(
    poller: &Poller<'_>,
    record: &AttemptRecord,
    op: &str,
    plan_digest: &str,
    inherited: &BTreeMap<String, String>,
    chunk: &[PlanTask],
) -> Result<()> {
    crate::tasks::attempt(poller, &record.task, &record.attempt, false)?;
    let state = poller.snapshot()?;
    let handoff = state
        .handoffs
        .get(op)
        .ok_or_else(|| anyhow!("missing handoff intent"))?;
    if chunk.iter().all(|task| {
        task.key
            .as_ref()
            .is_some_and(|key| handoff.entries.contains_key(key))
    }) {
        return Ok(());
    }
    let mut tasks = Vec::new();
    for task in chunk {
        let mut needs = vec![record.task.clone()];
        for need in &task.needs {
            needs.push(
                handoff
                    .entries
                    .get(need)
                    .cloned()
                    .ok_or_else(|| anyhow!("dependency chunk is not confirmed"))?,
            );
        }
        let mut labels = task.labels.clone();
        labels.insert("herdr.parent".into(), record.task.clone());
        labels.insert("herdr.plan".into(), op.into());
        labels.insert("herdr.digest".into(), plan_digest.into());
        labels.insert("herdr.parent_epoch".into(), record.board_epoch.to_string());
        labels.insert("herdr.key".into(), task.key.clone().unwrap_or_default());
        for (key, value) in inherited {
            labels.insert(key.clone(), value.clone());
        }
        tasks.push(BatchTask {
            key: task.key.clone(),
            text: task.text.clone(),
            labels,
            needs,
            for_: task.for_.clone(),
        });
    }
    let hash = digest(&tasks)?;
    let id = format!("{op}/{}", &hash[..24]);
    poller.update(|state| {
        if let Some(handoff) = state.handoffs.get_mut(op) {
            if !handoff.chunk_ids.contains(&id) {
                handoff.chunk_ids.push(id.clone());
            }
        }
        Ok(())
    })?;
    let request = BatchRequest {
        channel: record.channel.clone(),
        tasks,
        id: id.clone(),
    };
    let response = match poller.client.batch(&request) {
        Ok(response) => response,
        Err(error) if error.code == "duplicate_id" => poller.client.batch_by_id(&id)?,
        Err(error) if error.code == "batch_too_large" && chunk.len() > 1 => {
            let middle = chunk.len() / 2;
            create_chunk(poller, record, op, plan_digest, inherited, &chunk[..middle])?;
            return create_chunk(poller, record, op, plan_digest, inherited, &chunk[middle..]);
        }
        Err(error) => return Err(error.into()),
    };
    if response.tasks.len() != request.tasks.len() {
        bail!("operation_conflict: batch receipt has an unexpected task count");
    }
    let mut entries = BTreeMap::new();
    for (message, expected) in response.tasks.iter().zip(&request.tasks) {
        let valid = message.re.is_none()
            && message.channel == record.channel
            && message.by.actor == record.actor
            && message.text == expected.text
            && expected
                .labels
                .iter()
                .all(|(k, v)| message.labels.get(k) == Some(v))
            && message
                .task
                .as_ref()
                .is_some_and(|task| task.needs == expected.needs && task.for_ == expected.for_);
        if !valid {
            bail!("operation_conflict: batch receipt differs from persisted plan");
        }
        entries.insert(expected.key.clone().unwrap_or_default(), message.id.clone());
    }
    poller.update(|state| {
        if let Some(handoff) = state.handoffs.get_mut(op) {
            handoff.entries.extend(entries);
        }
        Ok(())
    })
}

pub(crate) fn adoption_plan(
    body: &Value,
    plan: &str,
) -> Result<(String, BTreeMap<String, String>)> {
    if let Some(plans) = body.get("plans").and_then(Value::as_object) {
        let entry = plans.get(plan).ok_or_else(|| {
            anyhow!("pending_adoption: plan is not listed in the consolidated manifest")
        })?;
        let digest = entry["digest"]
            .as_str()
            .ok_or_else(|| anyhow!("pending_adoption: plan digest is missing"))?;
        let branches = entry["branches"]
            .as_object()
            .ok_or_else(|| anyhow!("pending_adoption: plan branches are missing"))?
            .iter()
            .filter_map(|(key, id)| id.as_str().map(|id| (key.clone(), id.to_owned())))
            .collect();
        return Ok((digest.to_owned(), branches));
    }
    if body.get("plan").and_then(Value::as_str) != Some(plan) {
        bail!("pending_adoption: single-plan manifest does not match child plan");
    }
    let digest = body["digest"]
        .as_str()
        .ok_or_else(|| anyhow!("pending_adoption: plan digest is missing"))?;
    let branches = body["branches"]
        .as_object()
        .ok_or_else(|| anyhow!("pending_adoption: plan branches are missing"))?
        .iter()
        .filter_map(|(key, id)| id.as_str().map(|id| (key.clone(), id.to_owned())))
        .collect();
    Ok((digest.to_owned(), branches))
}

pub fn adopt(poller: &Poller<'_>, record: &AttemptRecord, result: &mut Value) -> Result<()> {
    let state = poller.snapshot()?;
    let handoffs: Vec<_> = state
        .handoffs
        .values()
        .filter(|h| h.parent == record.task && h.parent_epoch == record.board_epoch)
        .cloned()
        .collect();
    if handoffs.is_empty() {
        result["attempt"] = json!(record.attempt);
        result["by"] = json!(record.actor);
        return Ok(());
    }
    for handoff in &handoffs {
        if handoff.status != "created" || handoff.entries.is_empty() {
            bail!("task_refused: delegated branches are not all confirmed");
        }
        for child in handoff.entries.values() {
            let message = poller.client.message(child)?.message;
            if !message
                .task
                .as_ref()
                .is_some_and(|task| task.needs.contains(&record.task))
                || message.labels.get("herdr.plan") != Some(&handoff.op)
                || message.labels.get("herdr.digest") != Some(&handoff.plan_digest)
            {
                bail!("pending_adoption: delegated child no longer matches the original plan");
            }
        }
    }
    let (body, op, result_digest, plan_names) = if handoffs.len() == 1 {
        let handoff = &handoffs[0];
        (
            json!({"version":1,"plan":handoff.op,"digest":handoff.plan_digest,"parent":record.task,"parent_epoch":record.board_epoch,"branches":handoff.entries,"by":record.actor}),
            format!("{}/{}/handoff", handoff.op, record.attempt),
            handoff.plan_digest.clone(),
            vec![handoff.op.clone()],
        )
    } else {
        let mut plans = BTreeMap::new();
        let mut branches = BTreeMap::new();
        for handoff in &handoffs {
            plans.insert(
                handoff.op.clone(),
                json!({"digest":handoff.plan_digest,"branches":handoff.entries}),
            );
            for (key, id) in &handoff.entries {
                if let Some(existing) = branches.insert(key.clone(), id.clone()) {
                    if existing != *id {
                        bail!("coordination_conflict: plan keys map to different child IDs");
                    }
                }
            }
        }
        let mut body = json!({
            "version":1,
            "kind":"handoff",
            "parent":record.task,
            "parent_epoch":record.board_epoch,
            "plans":plans,
            "branches":branches,
            "by":record.actor
        });
        let overall_digest = manifest_digest(&body)?;
        body["digest"] = json!(overall_digest);
        (
            body,
            format!("{}/handoff", record.attempt),
            overall_digest,
            plans.keys().cloned().collect(),
        )
    };
    let message = crate::inbox::post_checked(
        poller,
        &record.task,
        &op,
        &serde_json::to_string(&body)?,
        BTreeMap::from([("herdr.handoff".into(), "1".into())]),
    )?;
    result["manifest"] = json!(message.id);
    result["digest"] = json!(result_digest);
    result["attempt"] = json!(record.attempt);
    result["by"] = json!(record.actor);
    if plan_names.len() == 1 {
        result["plan"] = json!(plan_names[0]);
    } else {
        result["plans"] = json!(plan_names);
    }
    poller.update(|state| {
        if let Some(attempt) = state.attempts.get_mut(&record.attempt) {
            attempt.manifest_id = Some(message.id.clone());
            attempt.result_digest = Some(result_digest.clone());
        }
        Ok(())
    })
}

pub fn manifest_digest(body: &Value) -> Result<String> {
    if !body.is_object() {
        bail!("invalid manifest body; expected object");
    }
    let mut canonical = body.clone();
    if let Some(fields) = canonical.as_object_mut() {
        fields.remove("digest");
    }
    digest(&canonical)
}
fn validate_manifest(body: &Value, task: &str) -> Result<()> {
    if body["version"] != 1
        || body["kind"] != "manifest"
        || body["task"] != task
        || !body["branches"].is_array()
        || !body["evidence"].is_array()
    {
        bail!("invalid manifest version, kind, task, branches or evidence");
    }
    let mut ids = BTreeSet::new();
    for branch in body["branches"].as_array().into_iter().flatten() {
        let id = branch["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| anyhow!("manifest branch requires an ID"))?;
        if !ids.insert(id) || !branch["required"].is_boolean() {
            bail!("manifest branches must be unique with explicit required flags");
        }
        if !branch["exemption"].is_null()
            && branch["exemption"]
                .as_str()
                .is_none_or(|v| v.trim().is_empty())
        {
            bail!("branch exemption requires a reason");
        }
    }
    Ok(())
}
struct Registration {
    independent: bool,
    entry: Option<String>,
}
fn registered_acceptor(
    poller: &Poller<'_>,
    task: &Message,
    thread: &crate::board::Thread,
) -> Result<Registration> {
    let mut root = None;
    if let Some(id) = task.labels.get("herdr.reg") {
        root = Some(poller.client.thread_all(id)?);
    }
    let registration_thread = root.as_ref().unwrap_or(thread);
    let registrations: Vec<Value> = std::iter::once(&registration_thread.message)
        .chain(&registration_thread.replies)
        .filter(|m| {
            m.labels.contains_key("herdr.registration")
                && poller
                    .identity
                    .scope
                    .allowed_owners
                    .contains(&m.by.principal)
        })
        .filter_map(|m| {
            serde_json::from_str::<Value>(&m.text).ok().filter(|body| {
                body["by"] == m.by.actor && body["root"] == registration_thread.message.root_id()
            })
        })
        .collect();
    let mut configurations = std::collections::BTreeSet::new();
    for body in &registrations {
        configurations.insert((
            body["acceptor"].as_str().unwrap_or_default().to_owned(),
            body["independent_review"]
                .as_str()
                .is_some_and(|value| !value.is_empty()),
        ));
    }
    if configurations.len() > 1 {
        bail!("coordination_conflict: multiple run registrations disagree on acceptor or independence");
    }
    if let Some(body) = registrations.last() {
        if body["acceptor"] != poller.identity.me.actor
            || !poller
                .identity
                .scope
                .allowed_owners
                .contains(&poller.identity.me.principal)
        {
            bail!("forbidden: caller is not the designated run acceptor");
        }
        Ok(Registration {
            independent: body["independent_review"]
                .as_str()
                .is_some_and(|v| !v.is_empty()),
            entry: body["entry"].as_str().map(str::to_owned),
        })
    } else if task.labels.contains_key("herdr.entry") || task.labels.contains_key("herdr.run") {
        bail!("pending_adoption: run registration is missing or unauthorized");
    } else if poller
        .identity
        .effective_acceptors()
        .contains(&poller.identity.me.principal)
    {
        Ok(Registration {
            independent: false,
            entry: None,
        })
    } else {
        bail!("forbidden: principal is not a configured acceptor");
    }
}
pub fn publish_manifest(
    poller: &Poller<'_>,
    id: &str,
    path: &Path,
    supersedes: Option<&str>,
    op: Option<&str>,
) -> Result<Value> {
    poller.identity.require_write(&["post", "label"])?;
    let thread = poller.client.thread_all(id)?;
    poller.identity.ensure_channel(&thread.message.channel)?;
    registered_acceptor(poller, &thread.message, &thread)?;
    let mut body: Value = serde_json::from_slice(
        &std::fs::read(path).map_err(|_| anyhow!("cannot read manifest body"))?,
    )
    .map_err(|_| anyhow!("manifest body must be JSON"))?;
    validate_manifest(&body, id)?;
    if let Some(previous) = supersedes {
        body["supersedes"] = json!(previous);
    }
    if let Some(previous) = body["supersedes"].as_str() {
        if !thread.replies.iter().any(|m| {
            m.id == previous
                && m.labels.contains_key("herdr.manifest")
                && m.by.actor == poller.identity.me.actor
        }) {
            bail!("acceptance_conflict: superseded manifest is missing from this thread");
        }
    }
    let digest = manifest_digest(&body)?;
    body["digest"] = json!(digest);
    let fallback = format!("manifest/{}", &digest[..16]);
    let op = op.unwrap_or(&fallback);
    let text = serde_json::to_string(&body)?;
    let request = PostRequest {
        channel: None,
        re: Some(thread.message.root_id().into()),
        text,
        labels: BTreeMap::from([("herdr.manifest".into(), "1".into())]),
        id: op.into(),
        no_sync: None,
    };
    let existing = poller.client.post_by_id(op);
    let duplicate = existing.is_ok();
    let message = match existing {
        Ok(found) => {
            verify_post(poller, &found.message, &request)?;
            found.message
        }
        Err(error) if error.status == Some(404) => run_post(poller, &request)?,
        Err(error) => return Err(error.into()),
    };
    let current = !thread.replies.iter().any(|other| {
        other.id != message.id
            && other.labels.contains_key("herdr.manifest")
            && poller
                .identity
                .effective_acceptors()
                .contains(&other.by.principal)
            && (other.created_at > message.created_at
                || (other.created_at == message.created_at && other.id > message.id))
    });
    Ok(
        json!({"ok":true,"manifest":message.id,"revision":message.revision,"digest":digest,"duplicate":duplicate,"current":current}),
    )
}
fn completed_principal(poller: &Poller<'_>, task: &str) -> Result<String> {
    let mut after = task.to_owned();
    let mut actor = None;
    for _ in 0..8 {
        let page = poller.client.thread_events(task, &after)?;
        for event in &page.events {
            if event.type_ == "task.completed" {
                actor = event
                    .actor
                    .as_ref()
                    .and_then(|a| a.id.as_deref())
                    .map(|id| id.split('+').next().unwrap_or_default().to_owned())
                    .or_else(|| {
                        event
                            .payload
                            .pointer("/by/principal")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .or_else(|| {
                        event
                            .payload
                            .get("by")
                            .and_then(Value::as_str)
                            .map(|actor| actor.split('+').next().unwrap_or_default().to_owned())
                    })
                    .or(actor);
            }
        }
        let next = page.cursor.unwrap_or_else(|| after.clone());
        if next == after {
            return actor.ok_or_else(|| {
                anyhow!("independent_review_required: completion actor is unknown")
            });
        }
        after = next;
    }
    bail!("coverage_gap: completion event pagination incomplete")
}
fn supersedes_chain(
    thread: &crate::board::Thread,
    current: &str,
    previous: &str,
    actor: &str,
) -> bool {
    let _ = actor;
    let mut cursor = current.to_owned();
    let mut seen = BTreeSet::new();
    while seen.insert(cursor.clone()) {
        if cursor == previous {
            return true;
        }
        let Some(message) = thread
            .replies
            .iter()
            .find(|m| m.id == cursor && m.labels.contains_key("herdr.manifest"))
        else {
            return false;
        };
        let Ok(body) = serde_json::from_str::<Value>(&message.text) else {
            return false;
        };
        let Some(parent) = body["supersedes"].as_str() else {
            return false;
        };
        cursor = parent.to_owned();
    }
    false
}

pub fn accept(
    poller: &Poller<'_>,
    id: &str,
    manifest_id: &str,
    expected_digest: &str,
    op: Option<&str>,
) -> Result<Value> {
    poller.identity.require_write(&["post", "label"])?;
    let state = poller.snapshot()?;
    let thread = poller.client.thread_all(id)?;
    poller.identity.ensure_channel(&thread.message.channel)?;
    let root_id = thread.message.root_id().to_owned();
    if thread.message.task.is_some()
        && !thread
            .message
            .task
            .as_ref()
            .is_some_and(|task| task.state == "completed")
    {
        bail!("failed_acceptance: task target is not completed");
    }
    let registration = registered_acceptor(poller, &thread.message, &thread)?;
    let independent = registration.independent;
    let executor_id = if thread.message.task.is_some() {
        Some(id.to_owned())
    } else {
        registration.entry
    };
    if let Some(executor) = executor_id.as_deref().filter(|executor| *executor != id) {
        let message = poller.client.message(executor)?.message;
        if !message
            .task
            .as_ref()
            .is_some_and(|task| task.state == "completed")
        {
            bail!("failed_acceptance: run entry is not completed");
        }
    }
    if state
        .gaps
        .iter()
        .any(|gap| gap.contains(&root_id) || gap.contains(id))
        || state
            .pending
            .values()
            .any(|pending| pending.root_id.as_deref() == Some(root_id.as_str()))
    {
        bail!("coverage_gap: target thread has unresolved routing or historical gaps");
    }
    let resolved = poller.client.thread_all(manifest_id)?;
    let manifest = std::iter::once(&resolved.message)
        .chain(&resolved.replies)
        .find(|m| m.id == manifest_id)
        .ok_or_else(|| anyhow!("acceptance_conflict: manifest message missing"))?;
    poller.identity.ensure_channel(&manifest.channel)?;
    if manifest.root_id() != thread.message.root_id()
        || !manifest.labels.contains_key("herdr.manifest")
        || manifest.by.actor != poller.identity.me.actor
    {
        bail!("forbidden: manifest author, thread or designated acceptor mismatch");
    }
    let body: Value =
        serde_json::from_str(&manifest.text).map_err(|_| anyhow!("invalid manifest JSON"))?;
    validate_manifest(&body, id)?;
    let digest = manifest_digest(&body)?;
    if digest != expected_digest || body["digest"] != digest {
        bail!("acceptance_conflict: manifest digest differs from requested fixed snapshot");
    }
    if let Some(previous) = body["supersedes"].as_str() {
        if !thread.replies.iter().any(|m| {
            m.id == previous
                && m.labels.contains_key("herdr.manifest")
                && m.created_at <= manifest.created_at
        }) {
            bail!("coverage_gap: superseded manifest is missing or not earlier");
        }
    }
    if thread.replies.iter().any(|m| {
        m.labels.contains_key("herdr.manifest")
            && m.by.actor == manifest.by.actor
            && m.created_at > manifest.created_at
    }) {
        bail!("acceptance_conflict: a newer manifest exists");
    }
    let mut branches = Vec::new();
    let mut snapshots = BTreeMap::new();
    for branch in body["branches"].as_array().into_iter().flatten() {
        let child_id = branch["id"]
            .as_str()
            .ok_or_else(|| anyhow!("invalid branch ID"))?;
        let child = poller.client.message(child_id)?.message;
        snapshots.insert(
            child_id.to_owned(),
            json!({"version":child.version,"revision":child.revision,"task":child.task}),
        );
        if branch["required"] == true && branch["exemption"].as_str().is_none() {
            let replacement = body["branches"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|b| b["replaces"] == child_id);
            if let Some(replacement) = replacement {
                let replacement_id = replacement["id"]
                    .as_str()
                    .ok_or_else(|| anyhow!("invalid replacement ID"))?;
                let replacement = poller.client.message(replacement_id)?.message;
                if !replacement
                    .task
                    .as_ref()
                    .is_some_and(|t| t.state == "completed")
                    || !replacement.labels.contains_key("herdr.parent")
                {
                    bail!("failed_acceptance: replacement is not completed or lacks adoption provenance");
                }
                verify_adoption_for_accept(poller, &replacement)?;
            } else if !child
                .task
                .as_ref()
                .is_some_and(|task| task.state == "completed")
            {
                bail!("failed_acceptance: required branch is not completed and has no authorized exemption or replacement");
            } else {
                let executor = executor_id
                    .as_deref()
                    .ok_or_else(|| anyhow!("pending_adoption: no executor is registered"))?;
                if child.labels.get("herdr.parent").map(String::as_str) != Some(executor) {
                    bail!("pending_adoption: required child does not name the registered executor as parent");
                }
                verify_adoption_for_accept(poller, &child)?;
            }
        }
        branches.push(child_id.to_owned());
    }
    let mut reviewer = Value::Null;
    if independent || !body["review"].is_null() {
        let review_id = body
            .pointer("/review/task")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("independent_review_required: review task is required"))?;
        let review = poller.client.message(review_id)?.message;
        let task = review
            .task
            .as_ref()
            .filter(|task| task.state == "completed")
            .ok_or_else(|| anyhow!("failed_acceptance: review task is not completed"))?;
        let verdict: Value = serde_json::from_str(task.result.as_deref().unwrap_or(""))
            .map_err(|_| anyhow!("failed_acceptance: review result is not a verdict"))?;
        if verdict["verdict"] != "approve" {
            bail!("failed_acceptance: review verdict is not approve");
        }
        if verdict
            .get("manifest")
            .and_then(Value::as_str)
            .is_some_and(|value| value != manifest_id)
            || verdict
                .get("digest")
                .and_then(Value::as_str)
                .is_some_and(|value| value != digest)
        {
            bail!("failed_acceptance: review verdict is bound to a different manifest or digest");
        }
        let review_principal = completed_principal(poller, review_id)?;
        let executor = completed_principal(
            poller,
            executor_id.as_deref().ok_or_else(|| {
                anyhow!("independent_review_required: no executor task registered")
            })?,
        )?;
        if independent && review_principal == executor {
            bail!("independent_review_required: different profiles of the same principal are not independent");
        }
        reviewer = json!({"task":review_id,"principal":review_principal});
    }
    if thread.replies.iter().any(|other| {
        other.id != manifest_id
            && other.labels.contains_key("herdr.manifest")
            && poller
                .identity
                .effective_acceptors()
                .contains(&other.by.principal)
            && (other.created_at > manifest.created_at
                || (other.created_at == manifest.created_at && other.id > manifest.id))
    }) {
        bail!("acceptance_conflict: a newer authorized manifest exists");
    }
    let mut existing_receipt = None;
    for receipt in thread
        .replies
        .iter()
        .filter(|m| m.labels.contains_key("herdr.acceptance"))
    {
        let prior: Value = serde_json::from_str(&receipt.text)
            .map_err(|_| anyhow!("acceptance_conflict: malformed prior acceptance"))?;
        if prior["manifest"] == manifest_id {
            if prior["digest"] != digest || prior["manifest_revision"] != manifest.revision {
                bail!("acceptance_conflict: receipts disagree on the same manifest revision");
            }
            existing_receipt = Some(receipt.id.clone());
        } else {
            let prior_id = prior["manifest"]
                .as_str()
                .ok_or_else(|| anyhow!("acceptance_conflict: receipt has no manifest"))?;
            if !supersedes_chain(&thread, manifest_id, prior_id, &poller.identity.me.actor)
                && !supersedes_chain(&thread, prior_id, manifest_id, &poller.identity.me.actor)
            {
                bail!(
                    "acceptance_conflict: prior receipt is not on the authorized supersedes chain"
                );
            }
            if supersedes_chain(&thread, prior_id, manifest_id, &poller.identity.me.actor) {
                bail!("acceptance_conflict: requested manifest is historical; use its existing receipt");
            }
        }
    }
    if let Some(receipt) = existing_receipt {
        return Ok(
            json!({"ok":true,"receipt":receipt,"manifest":manifest_id,"digest":digest,"duplicate":true}),
        );
    }
    let key = format!("accept/{manifest_id}/{}", manifest.revision);
    let observed_at = poller.update(|state| {
        let entry = state
            .operations
            .entry(key.clone())
            .or_insert_with(|| json!({"observed_at":now()}));
        Ok(entry["observed_at"].as_str().unwrap_or_default().to_owned())
    })?;
    let receipt_body = json!({"version":1,"task":id,"manifest":manifest_id,"manifest_revision":manifest.revision,"digest":digest,"branches":branches,"verdict":"approve","reviewer":reviewer,"notes":body["notes"],"observed_at":observed_at,"by":poller.identity.me.actor,"task_version":thread.message.version,"task_state":thread.message.task,"branch_snapshots":snapshots});
    let receipt = crate::inbox::post_checked(
        poller,
        thread.message.root_id(),
        op.unwrap_or(&key),
        &serde_json::to_string(&receipt_body)?,
        BTreeMap::from([("herdr.acceptance".into(), "1".into())]),
    )?;
    poller.update(|state| {
        state.acceptances.insert(
            id.into(),
            crate::state::AcceptanceRecord {
                task: id.into(),
                manifest_id: manifest_id.into(),
                manifest_revision: manifest.revision,
                digest: digest.clone(),
                branches: branches.clone(),
                verdict: "approve".into(),
                created_at: observed_at.clone(),
                stale: false,
            },
        );
        crate::tasks::audit(state, "accept", id, "", "fixed snapshot accepted");
        Ok(())
    })?;
    Ok(
        json!({"ok":true,"receipt":receipt.id,"manifest":manifest_id,"revision":manifest.revision,"digest":digest,"duplicate":false}),
    )
}
fn verify_adoption_for_accept(poller: &Poller<'_>, message: &Message) -> Result<()> {
    let parent_id = message
        .labels
        .get("herdr.parent")
        .ok_or_else(|| anyhow!("pending_adoption: replacement has no parent"))?;
    let parent = poller.client.thread_all(parent_id)?;
    let task = parent
        .message
        .task
        .as_ref()
        .filter(|task| task.state == "completed")
        .ok_or_else(|| anyhow!("pending_adoption: replacement parent not complete"))?;
    let result: Value = serde_json::from_str(task.result.as_deref().unwrap_or(""))
        .map_err(|_| anyhow!("pending_adoption: invalid parent result"))?;
    let manifest_id = result["manifest"]
        .as_str()
        .ok_or_else(|| anyhow!("pending_adoption: missing adoption manifest"))?;
    let manifest = parent
        .replies
        .iter()
        .find(|m| m.id == manifest_id && m.by.principal == task.owner)
        .ok_or_else(|| anyhow!("pending_adoption: unauthorized adoption manifest"))?;
    let body: Value = serde_json::from_str(&manifest.text)?;
    let (plan_digest, branches) = if body.get("plans").is_some() {
        let plan = message
            .labels
            .get("herdr.plan")
            .map(String::as_str)
            .or_else(|| body["plan"].as_str())
            .ok_or_else(|| anyhow!("pending_adoption: child has no plan"))?;
        adoption_plan(&body, plan)?
    } else {
        let digest = body["digest"]
            .as_str()
            .ok_or_else(|| anyhow!("pending_adoption: plan digest is missing"))?
            .to_owned();
        let branches = body["branches"]
            .as_object()
            .ok_or_else(|| anyhow!("pending_adoption: plan branches are missing"))?
            .iter()
            .filter_map(|(key, id)| id.as_str().map(|id| (key.clone(), id.to_owned())))
            .collect();
        (digest, branches)
    };
    let parent_matches = if body.get("plans").is_some() {
        body["parent"] == *parent_id
    } else {
        body["parent"].is_null() || body["parent"] == *parent_id
    };
    if !parent_matches
        || !branches.values().any(|id| id == &message.id)
        || body["parent_epoch"].as_u64() != Some(task.epoch)
        || body["digest"] != result["digest"]
        || result["by"] != manifest.by.actor
        || message
            .labels
            .get("herdr.digest")
            .is_some_and(|digest| *digest != plan_digest)
    {
        bail!("pending_adoption: replacement missing from fixed parent result");
    }
    Ok(())
}
pub fn show(poller: &Poller<'_>, reference: &str) -> Result<Value> {
    let state = poller.snapshot()?;
    let (id, _) = crate::inbox::resolve_ref(&state, reference)?;
    let thread = match poller.client.thread_all(&id) {
        Ok(thread) => {
            poller.identity.ensure_channel(&thread.message.channel)?;
            thread
        }
        Err(_) => {
            if let Some(message) = state.messages.get(&id) {
                poller.identity.ensure_channel(&message.channel)?;
            }
            return Ok(
                json!({"ok":true,"source":"cache","stale":true,"observed_at":state.progress.and_then(|p| p.last_observed_at),"message":state.messages.get(&id),"task":state.tasks.get(&id),"acceptance":state.acceptances.get(&id)}),
            );
        }
    };
    let receipts: Vec<_> = thread
        .replies
        .iter()
        .filter(|m| m.labels.contains_key("herdr.acceptance"))
        .filter_map(|m| serde_json::from_str::<Value>(&m.text).ok())
        .collect();
    let latest = receipts.iter().max_by(|a, b| {
        let a_id = a["manifest"].as_str().unwrap_or_default();
        let b_id = b["manifest"].as_str().unwrap_or_default();
        if a_id != b_id && supersedes_chain(&thread, a_id, b_id, &poller.identity.me.actor) {
            std::cmp::Ordering::Greater
        } else if a_id != b_id && supersedes_chain(&thread, b_id, a_id, &poller.identity.me.actor) {
            std::cmp::Ordering::Less
        } else {
            a["observed_at"].as_str().cmp(&b["observed_at"].as_str())
        }
    });
    let mut historical = Vec::new();
    let mut latest_stale = false;
    for receipt in &receipts {
        let mut stale = false;
        stale |= receipt["task_version"] != thread.message.version
            || receipt["task_state"] != json!(thread.message.task);
        stale |= thread.replies.iter().any(|message| {
            message.labels.contains_key("herdr.manifest")
                && message.created_at.as_str() > receipt["observed_at"].as_str().unwrap_or_default()
        });
        let manifest = thread
            .replies
            .iter()
            .find(|m| Some(m.id.as_str()) == receipt["manifest"].as_str());
        stale |= manifest.is_none_or(|m| {
            receipt["manifest_revision"] != m.revision
                || serde_json::from_str::<Value>(&m.text)
                    .ok()
                    .and_then(|body| manifest_digest(&body).ok())
                    .is_none_or(|digest| receipt["digest"] != digest)
        });
        for (id, snapshot) in receipt["branch_snapshots"]
            .as_object()
            .into_iter()
            .flatten()
        {
            stale |= poller.client.message(id).map_or(true, |thread| {
                snapshot["version"] != thread.message.version
                    || snapshot["task"] != json!(thread.message.task)
            });
        }
        stale |= thread.replies.iter().any(|message| {
            message.labels.contains_key("herdr.manifest")
                && message.id != receipt["manifest"].as_str().unwrap_or_default()
                && supersedes_chain(
                    &thread,
                    &message.id,
                    receipt["manifest"].as_str().unwrap_or_default(),
                    &poller.identity.me.actor,
                )
        });
        if latest == Some(receipt) {
            latest_stale = stale;
        }
        let mut record = receipt.clone();
        record["stale"] = json!(stale);
        record["historical"] = json!(latest != Some(receipt));
        historical.push(record);
    }
    let conflicts = receipts.iter().enumerate().any(|(index, a)| {
        receipts.iter().skip(index + 1).any(|b| {
            let a_id = a["manifest"].as_str().unwrap_or_default();
            let b_id = b["manifest"].as_str().unwrap_or_default();
            if a_id == b_id {
                a["digest"] != b["digest"] || a["manifest_revision"] != b["manifest_revision"]
            } else {
                !supersedes_chain(&thread, a_id, b_id, &poller.identity.me.actor)
                    && !supersedes_chain(&thread, b_id, a_id, &poller.identity.me.actor)
            }
        })
    });
    Ok(
        json!({"ok":true,"source":"board","observed_at":now(),"thread":thread,"latest_acceptance":latest,"acceptances":historical,"stale":latest_stale||conflicts,"conflicts":conflicts}),
    )
}

fn verify_post(poller: &Poller<'_>, message: &Message, request: &PostRequest) -> Result<()> {
    if message.by.actor != poller.identity.me.actor
        || message.channel != poller.identity.scope.channel
        || message.re != request.re
        || message.text != request.text
        || !request
            .labels
            .iter()
            .all(|(k, v)| message.labels.get(k) == Some(v))
    {
        bail!("operation_conflict: run post differs from original intent");
    }
    Ok(())
}
fn run_post(poller: &Poller<'_>, request: &PostRequest) -> Result<Message> {
    let message = match poller.client.post_by_id(&request.id) {
        Ok(found) => found.message,
        Err(error) if error.code == "post_not_found" || error.status == Some(404) => {
            match poller.client.post(request) {
                Ok(found) => found.message,
                Err(error) if error.code == "duplicate_id" => {
                    poller.client.post_by_id(&request.id)?.message
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(error) => return Err(error.into()),
    };
    verify_post(poller, &message, request)?;
    Ok(message)
}
pub fn run(
    poller: &Poller<'_>,
    kind: &str,
    op: &str,
    acceptor: &str,
    goal: Option<&str>,
    independent_review: &str,
) -> Result<Value> {
    poller.identity.require_write(&["post", "label"])?;
    if kind.is_empty()
        || !kind
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
        || op.is_empty()
    {
        bail!("invalid run kind or operation ID");
    }
    let principal = acceptor.split('+').next().unwrap_or_default();
    if !poller
        .identity
        .effective_acceptors()
        .iter()
        .any(|p| p == principal)
    {
        bail!("forbidden: designated acceptor is not authorized");
    }
    let goal = goal.unwrap_or(independent_review);
    if goal.trim().is_empty() {
        bail!("run requires --goal or --independent-review text");
    }
    let intent_key = format!("run/{op}");
    let intent = json!({"kind":kind,"op":op,"acceptor":acceptor,"goal":goal,"independent_review":independent_review});
    let created_at = poller.update(|state| {
        if let Some(existing) = state.operations.get(&intent_key) {
            if existing["intent"] != intent {
                bail!("operation_conflict: run operation differs from persisted intent");
            }
            return Ok(existing["created_at"]
                .as_str()
                .unwrap_or_default()
                .to_owned());
        }
        let created_at = now();
        state.operations.insert(
            intent_key.clone(),
            json!({"intent":intent,"created_at":created_at}),
        );
        crate::tasks::audit(state, "run", "", "", "intent");
        Ok(created_at)
    })?;
    let root = run_post(
        poller,
        &PostRequest {
            channel: Some(poller.identity.scope.channel.clone()),
            re: None,
            text: goal.into(),
            labels: BTreeMap::from([
                ("herdr.run".into(), op.into()),
                ("herdr.root".into(), "1".into()),
            ]),
            id: format!("{op}/root"),
            no_sync: None,
        },
    )?;
    let request = TaskRequest {
        channel: Some(poller.identity.scope.channel.clone()),
        re: None,
        text: goal.into(),
        labels: BTreeMap::from([
            ("herdr.entry".into(), "1".into()),
            ("herdr.run".into(), op.into()),
            ("herdr.kind".into(), kind.into()),
            ("herdr.reg".into(), root.id.clone()),
        ]),
        needs: vec![],
        for_: None,
        id: format!("{op}/entry"),
    };
    let entry = match poller.client.post_by_id(&request.id) {
        Ok(found) => found.message,
        Err(error) if error.status == Some(404) => poller.client.create_task(&request)?.task,
        Err(error) => return Err(error.into()),
    };
    if entry.by.actor != poller.identity.me.actor
        || entry.channel != poller.identity.scope.channel
        || entry.text != request.text
        || !request
            .labels
            .iter()
            .all(|(k, v)| entry.labels.get(k) == Some(v))
        || entry.task.is_none()
    {
        bail!("operation_conflict: existing entry differs from run intent");
    }
    let body = json!({"version":1,"kind":"registration","op":op,"root":root.id,"entry":entry.id,"kind_label":kind,"acceptor":acceptor,"independent_review":independent_review,"by":poller.identity.me.actor,"created_at":created_at});
    let registration = run_post(
        poller,
        &PostRequest {
            channel: None,
            re: Some(root.id.clone()),
            text: serde_json::to_string(&body)?,
            labels: BTreeMap::from([("herdr.registration".into(), "1".into())]),
            id: format!("{op}/reg"),
            no_sync: None,
        },
    )?;
    let observed = poller
        .snapshot()?
        .progress
        .as_ref()
        .and_then(|p| p.last_observed_at.as_ref())
        .is_some_and(|at| at >= &registration.created_at);
    poller.update(|state| {
        crate::tasks::audit(state, "run", &entry.id, "", "registered");
        Ok(())
    })?;
    Ok(
        json!({"ok":true,"root":root.id,"entry":entry.id,"registration":registration.id,"acceptor":acceptor,"observation":if observed {"registered; local poll observed"} else {"registered; no poll observed from this state yet"},"note":"root is the goal thread; entry is a separate task whose own thread root is its entry ID"}),
    )
}
