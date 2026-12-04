use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use crate::board::{BoardClient, BoardError, Message};
use crate::config::Identity;
use crate::state::*;

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
extern "C" fn interrupt(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}
struct SignalGuard(libc::sighandler_t);
impl SignalGuard {
    fn install() -> Result<Self> {
        INTERRUPTED.store(false, Ordering::SeqCst);
        let previous =
            unsafe { libc::signal(libc::SIGINT, interrupt as *const () as libc::sighandler_t) };
        if previous == libc::SIG_ERR {
            bail!("unavailable: cannot install interrupt handler");
        }
        Ok(Self(previous))
    }
}
impl Drop for SignalGuard {
    fn drop(&mut self) {
        unsafe {
            libc::signal(libc::SIGINT, self.0);
        }
    }
}

pub fn now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "unknown".into())
}
pub fn ack_key(id: &str, revision: i64) -> String {
    format!("{id}:r{revision}")
}
fn next_seq(state: &mut State) -> Result<u64> {
    state.last_seq = state
        .last_seq
        .checked_add(1)
        .ok_or_else(|| anyhow!("local sequence exhausted"))?;
    Ok(state.last_seq)
}

pub fn merge(state: &mut State, identity: &Identity, message: &Message) -> Result<()> {
    if message.channel != identity.scope.channel {
        return Ok(());
    }
    let old = state.messages.get(&message.id).cloned();
    if old
        .as_ref()
        .is_some_and(|old| old.version > message.version || old.deleted)
    {
        return Ok(());
    }
    if old
        .as_ref()
        .is_some_and(|old| old.version == message.version)
    {
        return merge_task(state, identity, message);
    }
    let own = message.by.actor == identity.me.actor;
    let (routed, unresolved, reason) = route(state, identity, message);
    let visible = routed
        && !own
        && !message.deleted
        && message.task.is_none()
        && !message.labels.contains_key("herdr.receipt");
    let acked = state
        .acks
        .contains_key(&ack_key(&message.id, message.revision));
    let changed = visible
        && !acked
        && old
            .as_ref()
            .is_none_or(|old| !old.visible || old.revision != message.revision);
    let mut first_seq = old.as_ref().map_or(0, |old| old.first_seq);
    let mut last_seq = old.as_ref().map_or(0, |old| old.last_seq);
    if changed {
        last_seq = next_seq(state)?;
        if first_seq == 0 {
            first_seq = last_seq;
        }
        let id = format!("n{last_seq}");
        state.items.insert(
            id.clone(),
            ItemRecord {
                id,
                seq: last_seq,
                kind: ItemKind::Message,
                target: message.id.clone(),
                revision: Some(message.revision),
                summary: message.text.chars().take(500).collect(),
                observed_at: now(),
                returned_at: None,
            },
        );
    }
    if unresolved && !own && !message.deleted {
        state.pending.insert(
            message.id.clone(),
            PendingRecord {
                id: message.id.clone(),
                root_id: Some(message.root_id().into()),
                revision: Some(message.revision),
                version: Some(message.version),
                reason: "routing requires thread context".into(),
                observed_at: now(),
            },
        );
    } else {
        state.pending.remove(&message.id);
    }
    state.messages.insert(
        message.id.clone(),
        MessageRecord {
            id: message.id.clone(),
            root_id: message.root_id().into(),
            channel: message.channel.clone(),
            text: if message.deleted {
                String::new()
            } else {
                message.text.clone()
            },
            by_actor: message.by.actor.clone(),
            by_principal: message.by.principal.clone(),
            profile: message.by.profile.clone(),
            author_handle: message.author.as_ref().and_then(|a| a.handle.clone()),
            revision: message.revision,
            version: message.version,
            created_at: message.created_at.clone(),
            edited_at: message.edited_at.clone(),
            deleted: message.deleted,
            labels: message.labels.clone(),
            re: message.re.clone(),
            reply_to: message.reply_to.clone(),
            visible,
            route_reason: reason,
            first_seq,
            last_seq,
            routed_to_us: routed,
        },
    );
    merge_task(state, identity, message)
}

fn merge_task(state: &mut State, identity: &Identity, message: &Message) -> Result<()> {
    if let Some(task) = &message.task {
        if state
            .tasks
            .get(&message.id)
            .is_some_and(|record| record.epoch > task.epoch)
        {
            return Ok(());
        }
        let (eligible, why) = crate::tasks::eligible(state, identity, message);
        let previous = state.tasks.get(&message.id);
        let was_eligible = previous.is_some_and(|record| record.eligible);
        let mut seq = previous.map_or(0, |record| record.last_seq);
        if eligible && !was_eligible {
            seq = next_seq(state)?;
            let id = format!("n{seq}");
            state.items.insert(
                id.clone(),
                ItemRecord {
                    id,
                    seq,
                    kind: ItemKind::Task,
                    target: message.id.clone(),
                    revision: Some(message.revision),
                    summary: message.text.chars().take(500).collect(),
                    observed_at: now(),
                    returned_at: None,
                },
            );
        }
        state.tasks.insert(
            message.id.clone(),
            TaskRecord {
                id: message.id.clone(),
                channel: message.channel.clone(),
                state: task.state.clone(),
                owner: task.owner.clone(),
                by_actor: message.by.actor.clone(),
                for_actor: task.for_.clone(),
                epoch: task.epoch,
                needs: task.needs.clone(),
                result: task.result.clone(),
                reason: task.reason.clone(),
                updated_at: now(),
                last_seq: seq,
                eligible,
                eligibility_reason: why,
                adopted: state
                    .tasks
                    .get(&message.id)
                    .and_then(|task| task.adopted.clone()),
            },
        );
    }
    Ok(())
}
fn mention(text: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let needle = format!("@{name}");
    text.match_indices(&needle).any(|(index, _)| {
        let before = text[..index].chars().next_back();
        let after = text[index + needle.len()..].chars().next();
        before.is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '@')
            && after.is_none_or(|c| !c.is_alphanumeric() && !matches!(c, '_' | '-' | '+'))
    })
}
fn route(state: &State, identity: &Identity, message: &Message) -> (bool, bool, String) {
    let explicit = message.text.contains(&format!("@[{}]", identity.me.actor))
        || mention(&message.text, &identity.me.handle)
        || mention(&message.text, &identity.agent_config.profile)
        || message.labels.get("herdr.to").is_some_and(|v| {
            v == &identity.me.actor || v == &identity.agent || v == &identity.agent_config.profile
        });
    if explicit {
        return (true, false, "directed".into());
    }
    let parent = message.reply_to.as_ref().or(message.re.as_ref());
    if let Some(parent) = parent {
        if let Some(parent) = state.messages.get(parent) {
            return (
                parent.by_actor == identity.me.actor,
                false,
                "direct reply".into(),
            );
        }
        return (false, true, "unresolved parent".into());
    }
    (false, false, "not directed".into())
}

pub fn reroute(state: &mut State, identity: &Identity) -> Result<()> {
    let candidates: Vec<_> = state
        .messages
        .values()
        .filter(|m| !m.deleted)
        .cloned()
        .collect();
    for record in candidates {
        let directed_parent = record
            .reply_to
            .as_ref()
            .or(record.re.as_ref())
            .and_then(|id| state.messages.get(id))
            .is_some_and(|m| m.by_actor == identity.me.actor);
        if directed_parent
            && record.by_actor != identity.me.actor
            && !record.visible
            && !record.labels.contains_key("herdr.receipt")
        {
            let acked = state
                .acks
                .contains_key(&ack_key(&record.id, record.revision));
            let seq = if acked {
                record.last_seq
            } else {
                next_seq(state)?
            };
            if !acked {
                let id = format!("n{seq}");
                state.items.insert(
                    id.clone(),
                    ItemRecord {
                        id,
                        seq,
                        kind: ItemKind::Message,
                        target: record.id.clone(),
                        revision: Some(record.revision),
                        summary: record.text.chars().take(500).collect(),
                        observed_at: now(),
                        returned_at: None,
                    },
                );
            }
            if let Some(message) = state.messages.get_mut(&record.id) {
                message.visible = true;
                message.routed_to_us = true;
                message.last_seq = seq;
            }
        }
        if record
            .reply_to
            .as_ref()
            .or(record.re.as_ref())
            .is_some_and(|id| state.messages.contains_key(id))
        {
            state.pending.remove(&record.id);
        }
    }
    state.pending.retain(|id, _| {
        state.messages.get(id).is_none_or(|message| {
            let parent_known = message
                .reply_to
                .as_ref()
                .or(message.re.as_ref())
                .is_none_or(|parent| state.messages.contains_key(parent));
            !parent_known || !message.text.contains("@[")
        })
    });
    crate::tasks::reevaluate(state, identity)
}

pub fn rotate_candidates(ids: &[String], offset: usize, limit: usize) -> (Vec<String>, usize) {
    if ids.is_empty() {
        return (Vec::new(), 0);
    }
    let start = offset % ids.len();
    let count = limit.min(ids.len());
    let selected = (0..count)
        .map(|index| ids[(start + index) % ids.len()].clone())
        .collect();
    (selected, (start + count) % ids.len())
}

pub struct Poller<'a> {
    pub identity: &'a Identity,
    pub client: &'a BoardClient,
    pub store: StateStore,
}
impl<'a> Poller<'a> {
    pub fn new(identity: &'a Identity, client: &'a BoardClient) -> Result<Self> {
        Ok(Self {
            identity,
            client,
            store: StateStore::open(&identity.state_path)?,
        })
    }
    pub fn snapshot(&self) -> Result<State> {
        self.store
            .load(&self.identity.scope, &self.identity.me.actor)?
            .map_or_else(
                || State::new(self.identity.scope.clone(), self.identity.me.actor.clone()),
                Ok,
            )
    }
    pub fn update<T>(&self, apply: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        self.store
            .with_lock(&self.identity.scope, &self.identity.me.actor, |state| {
                apply(state).map(|v| (v, true))
            })
    }
    pub fn store_thread(&self, thread: &crate::board::Thread) -> Result<()> {
        self.update(|state| {
            merge(state, self.identity, &thread.message)?;
            for reply in &thread.replies {
                merge(state, self.identity, reply)?;
            }
            reroute(state, self.identity)
        })
    }
    fn baseline(&self, deadline: Instant) -> Result<bool> {
        if self.snapshot()?.progress.is_none() {
            let head = self.client.events(&self.identity.scope.channel, None)?;
            self.update(|state| {
                if state.progress.is_none() {
                    state.progress = Some(Progress {
                        cursor: head.cursor.clone(),
                        baseline: Some(Baseline {
                            message_after: Some("0".into()),
                            tasks_after: None,
                            complete: false,
                            started_at: now(),
                            counts: BTreeMap::new(),
                        }),
                        task_scan: TaskScan::default(),
                        initialised: false,
                        last_observed_at: None,
                    });
                }
                Ok(())
            })?;
        }
        for _ in 0..16 {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            let state = self.snapshot()?;
            let progress = state
                .progress
                .as_ref()
                .ok_or_else(|| anyhow!("baseline unavailable"))?;
            if progress.initialised {
                return Ok(true);
            }
            let baseline = progress
                .baseline
                .as_ref()
                .ok_or_else(|| anyhow!("baseline missing"))?;
            let messages_done = baseline.counts.contains_key("messages_done");
            let tasks_done = baseline.counts.contains_key("tasks_done");
            if messages_done && tasks_done {
                self.update(|state| {
                    if let Some(progress) = &mut state.progress {
                        progress.initialised = true;
                        if let Some(b) = &mut progress.baseline {
                            progress.cursor = b.message_after.clone().or(progress.cursor.clone());
                            b.complete = true;
                        }
                    }
                    Ok(())
                })?;
                return Ok(true);
            }
            if !messages_done {
                let after = baseline.message_after.clone().unwrap_or_else(|| "0".into());
                let page = match self
                    .client
                    .events(&self.identity.scope.channel, Some(&after))
                {
                    Ok(page) => page,
                    Err(error)
                        if matches!(
                            error.code.as_str(),
                            "invalid_cursor" | "unsupported" | "not_implemented" | "not_supported"
                        ) =>
                    {
                        self.baseline_threads(deadline)?;
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                self.update(|state| {
                    let current = state.progress.as_ref().and_then(|p| p.baseline.as_ref());
                    if current.is_none_or(|b| {
                        b.message_after.as_deref().unwrap_or("0") != after
                            || b.counts.contains_key("messages_done")
                    }) {
                        return Ok(());
                    }
                    for event in &page.events {
                        if let Some(message) = event
                            .message
                            .clone()
                            .or_else(|| {
                                event
                                    .payload
                                    .get("message")
                                    .and_then(|value| serde_json::from_value(value.clone()).ok())
                            })
                            .or_else(|| serde_json::from_value(event.payload.clone()).ok())
                        {
                            merge(state, self.identity, &message)?;
                        }
                    }
                    reroute(state, self.identity)?;
                    let head = state.progress.as_ref().and_then(|p| p.cursor.clone());
                    if let Some(b) = state.progress.as_mut().and_then(|p| p.baseline.as_mut()) {
                        *b.counts.entry("events".into()).or_default() += page.events.len() as u64;
                        if page.cursor.as_deref().is_none_or(|cursor| cursor == after)
                            || page.cursor == head
                        {
                            b.counts.insert("messages_done".into(), 1);
                        }
                        b.message_after = page.cursor.clone().or(Some(after.clone()));
                    }
                    Ok(())
                })?;
            }
            if !tasks_done && Instant::now() < deadline {
                let page = self.client.tasks(
                    &self.identity.scope.channel,
                    "all",
                    baseline.tasks_after.as_deref(),
                    self.identity.manifest.poll.page_limit,
                )?;
                let after = baseline.tasks_after.clone();
                self.update(|state| {
                    let current = state.progress.as_ref().and_then(|p| p.baseline.as_ref());
                    if current.is_none_or(|b| {
                        b.tasks_after != after || b.counts.contains_key("tasks_done")
                    }) {
                        return Ok(());
                    }
                    for task in &page.tasks {
                        merge(state, self.identity, &task.message)?;
                    }
                    reroute(state, self.identity)?;
                    if let Some(b) = state.progress.as_mut().and_then(|p| p.baseline.as_mut()) {
                        *b.counts.entry("tasks".into()).or_default() += page.tasks.len() as u64;
                        if page.cursor.is_none() || page.cursor == after {
                            b.counts.insert("tasks_done".into(), 1);
                        }
                        b.tasks_after = page.cursor.clone();
                    }
                    Ok(())
                })?;
            }
        }
        Ok(false)
    }
    fn baseline_threads(&self, deadline: Instant) -> Result<bool> {
        let snapshot = self.snapshot()?;
        let before = snapshot
            .operations
            .get("baseline-threads")
            .and_then(|value| value["before"].as_str());
        match self.client.threads(
            &self.identity.scope.channel,
            before,
            self.identity.manifest.poll.page_limit,
        ) {
            Ok(page) => {
                let threads = page
                    .get("threads")
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        anyhow!("unavailable: thread fallback response missing threads")
                    })?;
                for entry in threads {
                    if Instant::now() >= deadline {
                        return Ok(false);
                    }
                    let root = entry
                        .get("message")
                        .unwrap_or(entry)
                        .get("id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("unavailable: thread fallback missing root ID"))?;
                    let marker = format!("baseline-thread/{root}");
                    if self.snapshot()?.operations.contains_key(&marker) {
                        continue;
                    }
                    self.store_thread(&self.client.thread_all(root)?)?;
                    self.update(|state| {
                        state.operations.insert(marker, json!(true));
                        Ok(())
                    })?;
                }
                let next = page
                    .get("older")
                    .filter(|value| !value.is_null())
                    .or_else(|| page.get("before"))
                    .and_then(Value::as_str);
                self.update(|state| {
                    state
                        .operations
                        .insert("baseline-threads".into(), json!({"before":next}));
                    if next.is_none() {
                        if let Some(b) = state.progress.as_mut().and_then(|p| p.baseline.as_mut()) {
                            b.counts.insert("messages_done".into(), 1);
                            b.message_after =
                                snapshot.progress.as_ref().and_then(|p| p.cursor.clone());
                        }
                    } else if next == before {
                        state.gaps.push(format!(
                            "{} thread fallback cannot prove full history",
                            now()
                        ));
                    }
                    Ok(())
                })?;
                Ok(false)
            }
            Err(_) => {
                self.update(|state| {
                    let gap =
                        "event history unavailable; thread fallback cannot prove full history"
                            .to_owned();
                    if !state.gaps.contains(&gap) {
                        state.gaps.push(gap);
                    }
                    Ok(())
                })?;
                Ok(false)
            }
        }
    }

    fn ready_tasks(&self, deadline: Instant) -> Result<bool> {
        let previous = self
            .snapshot()?
            .progress
            .and_then(|p| p.task_scan.next_after);
        let first = self.client.tasks(
            &self.identity.scope.channel,
            "ready",
            None,
            self.identity.manifest.poll.page_limit,
        )?;
        self.update(|state| {
            for task in &first.tasks {
                merge(state, self.identity, &task.message)?;
            }
            reroute(state, self.identity)
        })?;
        let mut cursor = first.cursor.clone();
        if let Some(after) = previous.filter(|v| Some(v) != first.cursor.as_ref()) {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            let page = self.client.tasks(
                &self.identity.scope.channel,
                "ready",
                Some(&after),
                self.identity.manifest.poll.page_limit,
            )?;
            self.update(|state| {
                for task in &page.tasks {
                    merge(state, self.identity, &task.message)?;
                }
                reroute(state, self.identity)
            })?;
            cursor = page.cursor.filter(|v| v != &after);
        } else if let Some(after) = cursor.clone() {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            let page = self.client.tasks(
                &self.identity.scope.channel,
                "ready",
                Some(&after),
                self.identity.manifest.poll.page_limit,
            )?;
            self.update(|state| {
                for task in &page.tasks {
                    merge(state, self.identity, &task.message)?;
                }
                reroute(state, self.identity)
            })?;
            cursor = page.cursor.filter(|v| v != &after);
        }
        let complete = cursor.is_none();
        self.update(|state| {
            if let Some(p) = &mut state.progress {
                p.task_scan.first_cursor = first.cursor.clone();
                p.task_scan.next_after = cursor;
                p.task_scan.completed_pass = complete;
            }
            Ok(())
        })?;
        Ok(complete)
    }
    fn event_pages(&self, deadline: Instant) -> Result<bool> {
        for _ in 0..8 {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            let old = self.snapshot()?;
            let cursor = old.progress.as_ref().and_then(|p| p.cursor.clone());
            let page = self
                .client
                .events(&self.identity.scope.channel, cursor.as_deref())?;
            let caught_up = page.cursor == cursor && page.events.is_empty();
            let result = self.store.compare_and_swap_cursor(
                &self.identity.scope,
                &self.identity.me.actor,
                cursor.as_deref(),
                &old.team_epoch,
                |state| {
                    if state.local_generation != old.local_generation {
                        bail!("stale_cursor: local generation changed");
                    }
                    for event in &page.events {
                        let message = event
                            .message
                            .clone()
                            .or_else(|| {
                                event
                                    .payload
                                    .get("message")
                                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                            })
                            .or_else(|| serde_json::from_value(event.payload.clone()).ok());
                        if let Some(message) = message {
                            merge(state, self.identity, &message)?;
                        }
                    }
                    reroute(state, self.identity)?;
                    if let Some(progress) = &mut state.progress {
                        progress.cursor = page.cursor.clone();
                        progress.last_observed_at = Some(now());
                    }
                    Ok(())
                },
            );
            if let Err(error) = result {
                if error.to_string().starts_with("stale_cursor:") {
                    continue;
                }
                return Err(error);
            }
            if caught_up {
                return Ok(true);
            }
        }
        Ok(false)
    }
    fn refresh_context(&self, deadline: Instant) -> Result<bool> {
        let state = self.snapshot()?;
        let mut ids: Vec<String> = state
            .pending
            .values()
            .filter_map(|p| p.root_id.clone())
            .collect();
        ids.extend(
            state
                .attempts
                .values()
                .filter(|a| matches!(a.status, AttemptStatus::Active))
                .map(|a| a.task.clone()),
        );
        ids.sort();
        ids.dedup();
        let mut complete = ids.len() <= 5;
        for id in ids.into_iter().take(5) {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            match self.client.message(&id) {
                Ok(thread) => self.store_thread(&thread)?,
                Err(_) => complete = false,
            }
        }
        self.update(|state| {
            for attempt in state
                .attempts
                .values_mut()
                .filter(|a| matches!(a.status, AttemptStatus::Active))
            {
                let valid = state
                    .tasks
                    .get(&attempt.task)
                    .is_some_and(|t| t.epoch == attempt.board_epoch && t.state == "claimed");
                if !valid {
                    attempt.status = AttemptStatus::Frozen;
                    attempt.frozen_reason =
                        Some("claim state changed; reconcile before any write".into());
                }
            }
            Ok(())
        })?;
        Ok(complete)
    }
    pub fn refresh_authorization(&self, deadline: Instant) -> Result<bool> {
        let state = self.snapshot()?;
        let candidates: Vec<_> = state
            .tasks
            .values()
            .filter(|task| {
                task.state == "ready"
                    && (task.eligibility_reason == "pending_adoption"
                        || task.adopted.is_some()
                        || state.authorizations.contains_key(&task.id))
            })
            .map(|task| task.id.clone())
            .collect();
        let mut complete = candidates.len() <= 3;
        let offset = state
            .operations
            .get("authorization-scan-offset")
            .and_then(Value::as_u64)
            .unwrap_or_default() as usize;
        let (selected, next_offset) = rotate_candidates(&candidates, offset, 3);
        self.update(|state| {
            state
                .operations
                .insert("authorization-scan-offset".into(), json!(next_offset));
            Ok(())
        })?;
        let mut invalid = Vec::new();
        for id in selected {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            let message = match self.client.message(&id) {
                Ok(thread) => thread.message,
                Err(_) => {
                    complete = false;
                    continue;
                }
            };
            if let Err(error) = crate::tasks::authorize(self, &message) {
                complete = false;
                let transient = error
                    .downcast_ref::<BoardError>()
                    .is_some_and(|error| error.uncertain());
                if !transient {
                    invalid.push(id);
                }
            }
        }
        self.update(|state| {
            for id in invalid {
                state.authorizations.remove(&id);
            }
            crate::tasks::reevaluate(state, self.identity)
        })?;
        Ok(complete)
    }

    pub fn round(&self, deadline: Instant) -> Result<Value> {
        let mut sources = BTreeMap::<String, String>::new();
        let history = match self.baseline(deadline) {
            Ok(true) => "complete",
            Ok(false) => "scanning",
            Err(error) => {
                sources.insert("history".into(), source_error(&error));
                "partial"
            }
        };
        for (name, result) in [
            ("tasks", self.ready_tasks(deadline)),
            (
                "events",
                if history == "complete" {
                    self.event_pages(deadline)
                } else {
                    Ok(false)
                },
            ),
            ("context", self.refresh_context(deadline)),
            ("authorization", self.refresh_authorization(deadline)),
        ] {
            match result {
                Ok(complete) => {
                    sources.insert(
                        name.into(),
                        if complete { "complete" } else { "partial" }.into(),
                    );
                }
                Err(error) => {
                    if error
                        .downcast_ref::<BoardError>()
                        .is_some_and(|e| e.code == "invalid_cursor")
                    {
                        self.update(|state| {
                            state.progress = None;
                            state.gaps.push(format!(
                                "{} invalid_cursor: history may be incomplete",
                                now()
                            ));
                            Ok(())
                        })?;
                    }
                    sources.insert(name.into(), source_error(&error));
                }
            }
        }
        let state = self.snapshot()?;
        let complete = history == "complete"
            && state.pending.is_empty()
            && sources.values().all(|s| s == "complete");
        let status = if !state.gaps.is_empty() {
            "gap"
        } else if complete {
            "complete"
        } else {
            "partial"
        };
        Ok(
            json!({"status":status,"sources":sources,"history":history,"observed_at":now(),"gaps":state.gaps}),
        )
    }
    pub fn next(
        &self,
        thread: Option<&str>,
        wait: Duration,
        since: Option<&str>,
        reset: bool,
    ) -> Result<Value> {
        if wait > self.identity.manifest.poll.max_wait.0 {
            bail!("wait exceeds configured max_wait");
        }
        let _signal = SignalGuard::install()?;
        let budget = if wait.is_zero() {
            Duration::from_secs(4)
        } else {
            wait
        };
        let deadline = self.client.deadline().unwrap_or(Instant::now() + budget);
        self.client.set_deadline(Some(deadline));
        self.store.set_deadline(Some(deadline));
        if reset {
            self.store
                .reset_scope(&self.identity.scope, &self.identity.me.actor)?;
        }
        let filter = watermark_key(self.identity, thread);
        let since_seq = validate_since(&self.snapshot()?, &filter, since)?;
        let wait_id = (!wait.is_zero()).then(|| format!("wait-{:016x}", rand::random::<u64>()));
        if let Some(id) = &wait_id {
            let until = OffsetDateTime::now_utc()
                + time::Duration::try_from(budget).map_err(|_| anyhow!("invalid wait"))?;
            self.update(|state| {
                state.waits.insert(
                    id.clone(),
                    WaitRecord {
                        wait_id: id.clone(),
                        pid: std::process::id(),
                        actor: self.identity.me.actor.clone(),
                        thread: thread.map(str::to_owned),
                        since: since.map(str::to_owned),
                        started_at: now(),
                        deadline: until.format(&Rfc3339).unwrap_or_default(),
                        status: WaitStatus::Active,
                        last_seen_seq: since_seq,
                    },
                );
                Ok(())
            })?;
        }
        let result = self.wait_loop(
            thread,
            wait,
            since_seq,
            &filter,
            wait_id.as_deref(),
            deadline,
        );
        self.client.set_deadline(None);
        self.store
            .set_deadline(Some(Instant::now() + Duration::from_millis(100)));
        if let Some(id) = wait_id {
            self.update(|state| {
                state.waits.remove(&id);
                Ok(())
            })?;
        }
        result
    }
    fn wait_loop(
        &self,
        thread: Option<&str>,
        wait: Duration,
        since: u64,
        filter: &str,
        wait_id: Option<&str>,
        deadline: Instant,
    ) -> Result<Value> {
        let mut latest_coverage =
            json!({"status":"partial","sources":{},"history":"partial","observed_at":now()});
        loop {
            if Instant::now() >= deadline {
                return self.result(
                    thread,
                    since,
                    filter,
                    wait_id,
                    if wait.is_zero() { "partial" } else { "timeout" },
                    latest_coverage,
                );
            }
            if self.canceled(wait_id)? {
                return self.result(thread,since,filter,wait_id,"canceled",json!({"status":"partial","sources":{},"history":"partial","observed_at":now()}));
            }
            let coverage = self.round(deadline)?;
            latest_coverage = coverage.clone();
            if self.canceled(wait_id)? {
                return self.result(thread, since, filter, wait_id, "canceled", coverage);
            }
            let has_items = !current_items(&self.snapshot()?, thread, since, false).is_empty();
            let reason = if has_items {
                "items"
            } else if Instant::now() >= deadline {
                if wait.is_zero() {
                    "partial"
                } else {
                    "timeout"
                }
            } else if wait.is_zero() {
                if coverage["status"] == "complete" {
                    "empty"
                } else {
                    "partial"
                }
            } else {
                "waiting"
            };
            if reason != "waiting" {
                return self.result(thread, since, filter, wait_id, reason, coverage);
            }
            let sleep_until =
                (Instant::now() + self.identity.manifest.poll.interval.0).min(deadline);
            while Instant::now() < sleep_until {
                if self.canceled(wait_id)? {
                    break;
                }
                std::thread::sleep(
                    sleep_until
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(20)),
                );
            }
        }
    }
    fn canceled(&self, wait_id: Option<&str>) -> Result<bool> {
        Ok(INTERRUPTED.load(Ordering::SeqCst)
            || wait_id.is_some_and(|id| {
                self.snapshot()
                    .ok()
                    .and_then(|s| {
                        s.waits
                            .get(id)
                            .map(|w| matches!(w.status, WaitStatus::Canceled))
                    })
                    .unwrap_or(true)
            }))
    }
    fn result(
        &self,
        thread: Option<&str>,
        since: u64,
        filter: &str,
        wait_id: Option<&str>,
        reason: &str,
        mut coverage: Value,
    ) -> Result<Value> {
        self.update(|state| {
            let candidates = if reason == "canceled" { vec![] } else { current_items(state,thread,since,false) };
            let previous = state.watermarks.get(filter).copied().unwrap_or(0);
            let mut items = Vec::new();let mut bytes = 0;let mut position = since.max(previous);
            for item in candidates.iter().take(100) {
                let value = item_output(state,item);
                let size = serde_json::to_vec(&value)?.len();
                if bytes + size > 256 * 1024 { break; }
                bytes += size;position = position.max(item.seq);
                items.push(value);
                if let Some(stored) = state.items.get_mut(&item.id) { stored.returned_at = Some(now()); }
            }
            if items.len() < candidates.len() { coverage["status"] = json!("partial"); }
            state.watermarks.insert(filter.to_owned(),position);
            state.watermarks.insert(format!("{filter}:w{position}"),position);
            let final_reason = if reason == "timeout" && coverage["status"] != "complete" { "partial" } else { reason };
            Ok(json!({"ok":true,"items":items,"next_position":format!("w{position}"),"coverage":coverage,"wait_id":wait_id,"reason":final_reason}))
        })
    }
    pub fn cancel(&self, id: &str) -> Result<Value> {
        self.update(|state| {
            let wait = state
                .waits
                .get_mut(id)
                .ok_or_else(|| anyhow!("unknown wait_id on this machine"))?;
            if wait.actor != self.identity.me.actor {
                bail!("identity_mismatch: wait belongs to another actor");
            }
            wait.status = WaitStatus::Canceled;
            Ok(json!({"ok":true,"wait_id":id,"status":"canceled"}))
        })
    }
}
fn source_error(error: &anyhow::Error) -> String {
    error
        .downcast_ref::<BoardError>()
        .map_or("unknown", |e| match e.classification.as_str() {
            "forbidden" => "forbidden",
            "rate_limited" => "rate_limited",
            _ => "unavailable",
        })
        .into()
}
pub fn watermark_key(identity: &Identity, thread: Option<&str>) -> String {
    hex::encode(Sha256::digest(
        format!(
            "{}:{}:{}",
            identity.scope.signature().unwrap_or_default(),
            identity.me.actor,
            thread.unwrap_or("*")
        )
        .as_bytes(),
    ))
}
pub fn validate_since(state: &State, filter: &str, since: Option<&str>) -> Result<u64> {
    let Some(since) = since else {
        return Ok(0);
    };
    let seq = since
        .strip_prefix('w')
        .and_then(|v| v.parse::<u64>().ok())
        .ok_or_else(|| anyhow!("invalid result position; use the returned next_position"))?;
    if seq > state.last_seq || state.watermarks.get(&format!("{filter}:{since}")) != Some(&seq) {
        bail!("scope_changed: result position is unknown for this actor/thread/filter; query without --since");
    }
    Ok(seq)
}
pub fn current_items(
    state: &State,
    thread: Option<&str>,
    since: u64,
    messages_only: bool,
) -> Vec<ItemRecord> {
    let mut items: Vec<_> = state
        .items
        .values()
        .filter(|item| {
            if item.seq <= since {
                return false;
            }
            let message = state.messages.get(&item.target);
            if thread.is_some_and(|thread| message.is_none_or(|m| m.root_id != thread)) {
                return false;
            }
            match item.kind {
                ItemKind::Message => message.is_some_and(|m| {
                    m.visible
                        && !m.deleted
                        && m.revision == item.revision.unwrap_or(-1)
                        && m.last_seq == item.seq
                        && !state.acks.contains_key(&ack_key(&m.id, m.revision))
                }),
                ItemKind::Task if !messages_only => state
                    .tasks
                    .get(&item.target)
                    .is_some_and(|t| t.eligible && t.last_seq == item.seq),
                _ => false,
            }
        })
        .cloned()
        .collect();
    items.sort_by_key(|i| i.seq);
    items
}
pub fn item_output(state: &State, item: &ItemRecord) -> Value {
    let message = state.messages.get(&item.target);
    json!({"id":item.id,"seq":item.seq,"kind":item.kind,"target":item.target,"revision":item.revision,"summary":message.map(|m| &m.text),"root_id":message.map(|m| &m.root_id),"observed_at":item.observed_at})
}
