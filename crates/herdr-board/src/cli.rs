use std::ffi::OsString;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use serde_json::{json, Value};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::board::{BoardClient, BoardError, Secret};
use crate::config::{self, BoardMode, Connections, Identity, Manifest};
use crate::state::StateStore;
use crate::VERSION;

pub const GUIDE: &str = "Run herdr-board whoami and verify the intended team and actor.\nUse herdr-board next in the foreground. Read the relevant thread and acknowledge\nonly the revision you read. Claim a task before starting shared work.\nCheck for corrections before handoff and before submitting. Cite reproducible evidence.\nUse a short foreground wait only within a known tool budget. Carry forward the\nreturned result position. Stop at the user's deadline, idle limit, or stop request.\nIf nobody is polling, report that work is waiting. Never type into another session.";

#[derive(Debug, Parser)]
#[command(name = "herdr-board", version = VERSION, about = "Pure-pull Board collaboration; no terminal input or background delivery")]
pub struct Cli {
    #[arg(short = 'f', long, global = true, env = "HERDR_BOARD_FILE")]
    pub file: Option<PathBuf>,
    #[arg(long, global = true, env = "HERDR_BOARD_AGENT")]
    pub agent: Option<String>,
    #[arg(long, global = true, env = "HERDR_BOARD_CONNECTIONS")]
    pub connections: Option<PathBuf>,
    #[arg(long, global = true, env = "HERDR_BOARD_STATE_DIR")]
    pub state_dir: Option<PathBuf>,
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Command,
}
#[derive(Debug, Subcommand)]
pub enum Command {
    Guide,
    Whoami,
    Doctor,
    Up {
        #[arg(long)]
        dry_run: bool,
    },
    Down,
    Ps,
    Show {
        r#ref: String,
    },
    Run {
        #[arg(long)]
        kind: String,
        #[arg(long)]
        op: String,
        #[arg(long)]
        acceptor: String,
        #[arg(long)]
        goal: Option<String>,
        #[arg(long, default_value = "")]
        independent_review: String,
    },
    Next {
        #[arg(long)]
        thread: Option<String>,
        #[arg(long, value_parser = config::parse_duration)]
        wait: Option<std::time::Duration>,
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        reset: bool,
    },
    Inbox {
        #[arg(long)]
        limit: Option<u16>,
    },
    Read {
        r#ref: String,
    },
    Ack {
        r#ref: String,
        #[arg(long)]
        revision: Option<i64>,
        #[arg(long)]
        receipt: bool,
        #[arg(long)]
        op: Option<String>,
    },
    Reply {
        id: String,
        #[arg(long)]
        op: String,
        #[arg(long = "label")]
        labels: Vec<String>,
        #[arg(required = true, num_args = 1.., allow_hyphen_values = true)]
        text: Vec<String>,
    },
    Claim {
        id: String,
        #[arg(long)]
        lease: Option<u64>,
    },
    Progress(AttemptText),
    Delegate {
        id: String,
        #[arg(long)]
        attempt: String,
        #[arg(long)]
        op: String,
        #[arg(long)]
        plan: PathBuf,
    },
    Finish {
        id: String,
        #[arg(long)]
        attempt: String,
        #[arg(long)]
        result: PathBuf,
    },
    Block(AttemptText),
    Release {
        id: String,
        #[arg(long)]
        attempt: String,
    },
    Fail(AttemptText),
    Cancel {
        wait_id: String,
    },
    Accept {
        id: String,
        #[arg(long)]
        manifest: String,
        #[arg(long)]
        digest: String,
        #[arg(long)]
        op: Option<String>,
    },
    Manifest {
        id: String,
        #[arg(long)]
        body: PathBuf,
        #[arg(long)]
        supersedes: Option<String>,
        #[arg(long)]
        op: Option<String>,
    },
    Version,
}
#[derive(Debug, Args)]
pub struct AttemptText {
    pub id: String,
    #[arg(long)]
    pub attempt: String,
    #[arg(long)]
    pub op: Option<String>,
    #[arg(required = true, num_args = 1.., allow_hyphen_values = true)]
    pub text: Vec<String>,
}

#[derive(Debug)]
pub struct CliError {
    pub exit: u8,
    pub error: Value,
}
impl CliError {
    fn new(exit: u8, code: &str, message: &str) -> Self {
        Self {
            exit,
            error: json!({"code":code,"message":message}),
        }
    }
    pub fn from_error(error: anyhow::Error) -> Self {
        let message = error.to_string();
        let prefix = message.split(':').next().unwrap_or_default();
        let identity = [
            "profile_mismatch",
            "identity_mismatch",
            "scope_changed",
            "schema_changed",
            "wrong_board",
        ];
        if let Some(board) = error.downcast_ref::<BoardError>() {
            return Self {
                exit: if identity.contains(&board.code.as_str()) {
                    2
                } else {
                    1
                },
                error: json!(board),
            };
        }
        let refusals = [
            "read_only",
            "forbidden",
            "unauthorized",
            "task_refused",
            "coverage_gap",
            "failed_acceptance",
            "acceptance_conflict",
            "independent_review_required",
            "ownership_mismatch",
            "unsafe_terminal",
            "start_unknown",
            "pending_adoption",
            "superseded",
            "epoch_mismatch",
            "attempt_frozen",
            "claim_lost",
            "not_eligible",
            "unavailable",
            "operation_conflict",
        ];
        let (exit, code) = if identity.contains(&prefix) {
            (2, prefix)
        } else if refusals.contains(&prefix) {
            (1, prefix)
        } else {
            (2, "config_error")
        };
        Self::new(exit, code, &message)
    }
}

struct Context {
    identity: Identity,
    connection: config::Connection,
    token: Secret,
    client: BoardClient,
}

fn redact(value: &mut Value, token: &Secret) {
    match value {
        Value::String(text) => *text = text.replace(token.expose(), "[redacted]"),
        Value::Array(values) => values.iter_mut().for_each(|v| redact(v, token)),
        Value::Object(values) => {
            let old = std::mem::take(values);
            for (key, mut value) in old {
                redact(&mut value, token);
                values.insert(key.replace(token.expose(), "[redacted]"), value);
            }
        }
        _ => {}
    }
}
fn resolve(cli: &Cli) -> Result<Context> {
    let path = config::absolute(
        cli.file
            .as_deref()
            .unwrap_or(std::path::Path::new("herdr-board.yml")),
    )?;
    let manifest = Manifest::load(&path)?;
    let (agent, agent_config) = manifest.select_agent(cli.agent.as_deref())?;
    let connections_path = match &cli.connections {
        Some(path) => path.clone(),
        None => config::default_connections()?,
    };
    let connections = Connections::load(&connections_path)?;
    let connection = connections.get(&manifest.board.connection)?.clone();
    let token = connection.token()?;
    let client = BoardClient::new(&connection, &agent_config.profile, token.clone())?;
    if let Command::Next { wait, .. } = &cli.command {
        let wait = wait.unwrap_or(manifest.poll.default_wait.0);
        client.set_deadline(Some(
            std::time::Instant::now()
                + if wait.is_zero() {
                    std::time::Duration::from_secs(4)
                } else {
                    wait
                },
        ));
    }
    let state_dir = match &cli.state_dir {
        Some(path) => config::absolute(path)?,
        None => config::default_state_dir()?,
    };
    let identity = Identity::resolve(path, manifest, agent, agent_config, &client, &state_dir)?;
    if !matches!(cli.command, Command::Next { reset: true, .. }) {
        StateStore::open(&identity.state_path)?.load(&identity.scope, &identity.me.actor)?;
    }
    Ok(Context {
        identity,
        connection,
        token,
        client,
    })
}

pub fn execute(cli: &Cli) -> std::result::Result<Value, CliError> {
    match &cli.command {
        Command::Guide => Ok(json!({"ok":true,"guide":GUIDE})),
        Command::Version => Ok(json!({"ok":true,"version":VERSION})),
        Command::Whoami => {
            let context = resolve(cli).map_err(CliError::from_error)?;
            let mut value = whoami(&context.identity).map_err(CliError::from_error)?;
            redact(&mut value, &context.token);
            Ok(value)
        }
        Command::Doctor => doctor(cli),
        Command::Show { r#ref } => match resolve(cli) {
            Ok(context) => {
                let poller = crate::poll::Poller::new(&context.identity, &context.client)
                    .map_err(CliError::from_error)?;
                let mut value =
                    crate::handoff::show(&poller, r#ref).map_err(CliError::from_error)?;
                redact(&mut value, &context.token);
                Ok(value)
            }
            Err(_) => cached_show(cli, r#ref).map_err(CliError::from_error),
        },
        Command::Ps => local_observation(cli, None).map_err(CliError::from_error),
        Command::Cancel { wait_id } => {
            local_observation(cli, Some(wait_id)).map_err(CliError::from_error)
        }
        Command::Ack {
            r#ref,
            revision,
            receipt,
            op,
        } => {
            if !*receipt {
                return cached_ack(cli, r#ref, *revision).map_err(CliError::from_error);
            }
            let context = resolve(cli).map_err(CliError::from_error)?;
            let poller = crate::poll::Poller::new(&context.identity, &context.client)
                .map_err(CliError::from_error)?;
            match crate::inbox::ack(&poller, r#ref, *revision, true, op.as_deref()) {
                Ok(mut value) => {
                    redact(&mut value, &context.token);
                    Ok(value)
                }
                Err(error) => {
                    let mut error = CliError::from_error(error);
                    redact(&mut error.error, &context.token);
                    Err(error)
                }
            }
        }
        Command::Down => match resolve(cli) {
            Ok(context) => {
                let poller = crate::poll::Poller::new(&context.identity, &context.client)
                    .map_err(CliError::from_error)?;
                let mut value = crate::core::down(&poller).map_err(CliError::from_error)?;
                redact(&mut value, &context.token);
                Ok(value)
            }
            Err(_) => cached_down(cli).map_err(CliError::from_error),
        },
        Command::Next { .. }
        | Command::Inbox { .. }
        | Command::Read { .. }
        | Command::Reply { .. }
        | Command::Claim { .. }
        | Command::Progress(_)
        | Command::Finish { .. }
        | Command::Release { .. }
        | Command::Fail(_)
        | Command::Block(_)
        | Command::Delegate { .. }
        | Command::Run { .. }
        | Command::Manifest { .. }
        | Command::Accept { .. }
        | Command::Up { .. } => {
            let context = resolve(cli).map_err(CliError::from_error)?;
            let poller = crate::poll::Poller::new(&context.identity, &context.client)
                .map_err(CliError::from_error)?;
            let result = match &cli.command {
                Command::Next {
                    thread,
                    wait,
                    since,
                    reset,
                } => poller.next(
                    thread.as_deref(),
                    wait.unwrap_or(context.identity.manifest.poll.default_wait.0),
                    since.as_deref(),
                    *reset,
                ),
                Command::Inbox { limit } => crate::inbox::inbox(&poller, *limit),
                Command::Read { r#ref } => crate::inbox::read(&poller, r#ref),
                Command::Reply {
                    id,
                    op,
                    labels,
                    text,
                } => crate::inbox::reply(&poller, id, op, &text.join(" "), labels),
                Command::Claim { id, lease } => crate::tasks::claim(&poller, id, *lease),
                Command::Progress(args) => crate::tasks::progress(
                    &poller,
                    &args.id,
                    &args.attempt,
                    &args.text.join(" "),
                    args.op.as_deref(),
                ),
                Command::Finish {
                    id,
                    attempt,
                    result,
                } => crate::tasks::finish(&poller, id, attempt, result),
                Command::Release { id, attempt } => {
                    crate::tasks::settle(&poller, id, attempt, "release", None)
                }
                Command::Fail(args) => crate::tasks::settle(
                    &poller,
                    &args.id,
                    &args.attempt,
                    "fail",
                    Some(&args.text.join(" ")),
                ),
                Command::Block(args) => crate::tasks::settle(
                    &poller,
                    &args.id,
                    &args.attempt,
                    "block",
                    Some(&args.text.join(" ")),
                ),
                Command::Delegate {
                    id,
                    attempt,
                    op,
                    plan,
                } => crate::handoff::delegate(&poller, id, attempt, op, plan),
                Command::Run {
                    kind,
                    op,
                    acceptor,
                    goal,
                    independent_review,
                } => crate::handoff::run(
                    &poller,
                    kind,
                    op,
                    acceptor,
                    goal.as_deref(),
                    independent_review,
                ),
                Command::Manifest {
                    id,
                    body,
                    supersedes,
                    op,
                } => crate::handoff::publish_manifest(
                    &poller,
                    id,
                    body,
                    supersedes.as_deref(),
                    op.as_deref(),
                ),
                Command::Accept {
                    id,
                    manifest,
                    digest,
                    op,
                } => crate::handoff::accept(&poller, id, manifest, digest, op.as_deref()),
                Command::Show { r#ref } => crate::handoff::show(&poller, r#ref),
                Command::Up { dry_run } => crate::core::up(&poller, *dry_run),
                _ => Err(anyhow::anyhow!("unsupported command dispatch")),
            };
            match result {
                Ok(mut value) => {
                    redact(&mut value, &context.token);
                    Ok(value)
                }
                Err(error) => {
                    let mut error = CliError::from_error(error);
                    redact(&mut error.error, &context.token);
                    Err(error)
                }
            }
        }
    }
}
fn cached_down(cli: &Cli) -> Result<Value> {
    use sha2::{Digest, Sha256};
    let manifest = Manifest::load(&config::absolute(
        cli.file
            .as_deref()
            .unwrap_or(std::path::Path::new("herdr-board.yml")),
    )?)?;
    let (agent, agent_config) = manifest.select_agent(cli.agent.as_deref())?;
    let connections = Connections::load(&match &cli.connections {
        Some(path) => path.clone(),
        None => config::default_connections()?,
    })?;
    let connection = connections.get(&manifest.board.connection)?;
    let dir = match &cli.state_dir {
        Some(path) => config::absolute(path)?,
        None => config::default_state_dir()?,
    };
    let digest = hex::encode(Sha256::digest(
        connection.url.trim_end_matches('/').as_bytes(),
    ));
    let store = StateStore::open(
        dir.join(&manifest.name)
            .join(&digest[..12])
            .join(format!("{agent}.json")),
    )?;
    let state = store.load_local()?.ok_or_else(|| {
        anyhow::anyhow!("no cached state; run ps while Board is reachable before down")
    })?;
    let expected = config::Scope {
        board_url: connection.url.trim_end_matches('/').into(),
        team: manifest.name,
        channel: manifest.board.channel,
        allowed_owners: manifest.board.allowed_owners,
        acceptors: manifest.board.acceptors,
        agent,
        profile: agent_config.profile,
        accepts: agent_config.accepts,
        ..state.scope.clone()
    };
    state.check_scope(&expected, &state.actor)?;
    crate::core::down_cached(&store, &expected, &state.actor)
}

fn cached_ack(cli: &Cli, reference: &str, revision: Option<i64>) -> Result<Value> {
    use sha2::{Digest, Sha256};
    let manifest = Manifest::load(&config::absolute(
        cli.file
            .as_deref()
            .unwrap_or(std::path::Path::new("herdr-board.yml")),
    )?)?;
    let (agent, agent_config) = manifest.select_agent(cli.agent.as_deref())?;
    let connections = Connections::load(&match &cli.connections {
        Some(path) => path.clone(),
        None => config::default_connections()?,
    })?;
    let connection = connections.get(&manifest.board.connection)?;
    let dir = match &cli.state_dir {
        Some(path) => config::absolute(path)?,
        None => config::default_state_dir()?,
    };
    let digest = hex::encode(Sha256::digest(
        connection.url.trim_end_matches('/').as_bytes(),
    ));
    let store = StateStore::open(
        dir.join(&manifest.name)
            .join(&digest[..12])
            .join(format!("{agent}.json")),
    )?;
    let state = store.load_local()?.ok_or_else(|| anyhow::anyhow!("no cached state; run whoami/next while Board is reachable before acknowledging offline"))?;
    let expected = config::Scope {
        board_url: connection.url.trim_end_matches('/').into(),
        team: manifest.name,
        channel: manifest.board.channel,
        allowed_owners: manifest.board.allowed_owners,
        acceptors: manifest.board.acceptors,
        agent,
        profile: agent_config.profile,
        accepts: agent_config.accepts,
        ..state.scope.clone()
    };
    state.check_scope(&expected, &state.actor)?;
    crate::inbox::ack_cached(&store, &expected, &state.actor, reference, revision)
}

fn cached_show(cli: &Cli, reference: &str) -> Result<Value> {
    use sha2::{Digest, Sha256};
    let manifest = Manifest::load(&config::absolute(
        cli.file
            .as_deref()
            .unwrap_or(std::path::Path::new("herdr-board.yml")),
    )?)?;
    let (agent, agent_config) = manifest.select_agent(cli.agent.as_deref())?;
    let connections = Connections::load(&match &cli.connections {
        Some(path) => path.clone(),
        None => config::default_connections()?,
    })?;
    let connection = connections.get(&manifest.board.connection)?;
    let dir = match &cli.state_dir {
        Some(path) => path.clone(),
        None => config::default_state_dir()?,
    };
    let digest = hex::encode(Sha256::digest(
        connection.url.trim_end_matches('/').as_bytes(),
    ));
    let state = StateStore::open(
        dir.join(&manifest.name)
            .join(&digest[..12])
            .join(format!("{agent}.json")),
    )?
    .load_local()?
    .ok_or_else(|| anyhow::anyhow!("unavailable: Board unreachable and no cached state exists"))?;
    let expected = config::Scope {
        board_url: connection.url.trim_end_matches('/').into(),
        team: manifest.name,
        channel: manifest.board.channel,
        allowed_owners: manifest.board.allowed_owners,
        acceptors: manifest.board.acceptors,
        agent,
        profile: agent_config.profile,
        accepts: agent_config.accepts,
        ..state.scope.clone()
    };
    state.check_scope(&expected, &state.actor)?;
    let (id, _) = crate::inbox::resolve_ref(&state, reference)?;
    Ok(
        json!({"ok":true,"source":"cache","stale":true,"observed_at":state.progress.as_ref().and_then(|p| p.last_observed_at.clone()),"message":state.messages.get(&id),"task":state.tasks.get(&id),"acceptance":state.acceptances.get(&id)}),
    )
}

fn local_observation(cli: &Cli, cancel: Option<&str>) -> Result<Value> {
    use sha2::{Digest, Sha256};
    let path = config::absolute(
        cli.file
            .as_deref()
            .unwrap_or(std::path::Path::new("herdr-board.yml")),
    )?;
    let manifest = Manifest::load(&path)?;
    let (agent, agent_config) = manifest.select_agent(cli.agent.as_deref())?;
    let connections = Connections::load(&match &cli.connections {
        Some(path) => path.clone(),
        None => config::default_connections()?,
    })?;
    let connection = connections.get(&manifest.board.connection)?;
    let dir = match &cli.state_dir {
        Some(path) => config::absolute(path)?,
        None => config::default_state_dir()?,
    };
    let digest = hex::encode(Sha256::digest(
        connection.url.trim_end_matches('/').as_bytes(),
    ));
    let store = StateStore::open(
        dir.join(&manifest.name)
            .join(&digest[..12])
            .join(format!("{agent}.json")),
    )?;
    let Some(state) = store.load_local()? else {
        if cancel.is_some() {
            anyhow::bail!("unknown wait_id on this machine");
        }
        return Ok(
            json!({"ok":true,"waits":[],"last_poll":null,"unacked":0,"attempts":[],"source":"local","freshness":"unknown"}),
        );
    };
    let mut expected = state.scope.clone();
    expected.team = manifest.name.clone();
    expected.channel = manifest.board.channel.clone();
    expected.allowed_owners = manifest.board.allowed_owners.clone();
    expected.acceptors = manifest.board.acceptors.clone();
    expected.agent = agent;
    expected.profile = agent_config.profile;
    expected.accepts = agent_config.accepts;
    state.check_scope(&expected, &state.actor)?;
    if let Some(id) = cancel {
        return store.with_lock(&expected, &state.actor, |state| {
            let actor = state.actor.clone();
            let wait = state
                .waits
                .get_mut(id)
                .ok_or_else(|| anyhow::anyhow!("unknown wait_id on this machine"))?;
            if wait.actor != actor {
                anyhow::bail!("identity_mismatch: wait belongs to another actor");
            }
            wait.status = crate::state::WaitStatus::Canceled;
            Ok((json!({"ok":true,"wait_id":id,"status":"canceled"}), true))
        });
    }
    let core = if state.managed_terminals.is_empty() {
        None
    } else {
        crate::core::Core::discover().ok()
    };
    let terminals: Vec<_> = state.managed_terminals.values().map(|terminal| {
        let current = core.as_ref().and_then(|core| core.get(&terminal.address).ok());
        let live = current.as_ref().is_some_and(|current| current.state == "live");
        let verified = live && current.as_ref().is_some_and(|current| current.instance() == terminal.instance && current.labels.get("herdr.module").is_some_and(|v| v == "board") && current.labels.get("herdr.team") == Some(&state.team));
        json!({"agent":terminal.agent,"instance":terminal.instance,"address":terminal.address,"status":match current.as_ref() {Some(current) if current.state != "live" => current.state.as_str(),Some(_) if verified => "owned",_ => "unknown"},"hc_state":current.as_ref().map(|current| current.state.clone()),"exit_code":current.as_ref().and_then(|current| current.exit_code),"freshness":if live && verified {"fresh"} else {"stale"},"model_presence":"unknown"})
    }).collect();
    let client = connection
        .token()
        .ok()
        .and_then(|token| BoardClient::new(connection, &state.profile, token).ok());
    let attempts: Vec<_> = state.attempts.values().map(|a| {
        let current = client.as_ref().and_then(|client| client.message(&a.task).ok());
        let remaining = |deadline: &str| OffsetDateTime::parse(deadline,&Rfc3339).ok().map(|time| (time-OffsetDateTime::now_utc()).whole_seconds().max(0));
        let active = matches!(a.status,crate::state::AttemptStatus::Active | crate::state::AttemptStatus::Frozen | crate::state::AttemptStatus::Unknown);
        let mut value = json!({"attempt":a.attempt,"task":a.task,"status":a.status,"lease_until":a.lease_until,"server_state":current.as_ref().and_then(|thread| thread.message.task.as_ref().map(|t| t.state.clone())),"freshness":if current.is_some() {"fresh"} else {"unknown"}});
        if active {
            value["lease_remaining"] = json!(remaining(&a.lease_until));
            value["progress_remaining"] = json!(remaining(&a.progress_deadline));
            value["hard_remaining"] = json!(remaining(&a.hard_deadline));
        }
        value
    }).collect();
    let active_tasks: std::collections::BTreeSet<_> = state
        .attempts
        .values()
        .filter(|attempt| {
            matches!(
                attempt.status,
                crate::state::AttemptStatus::Active
                    | crate::state::AttemptStatus::Frozen
                    | crate::state::AttemptStatus::Unknown
            )
        })
        .map(|attempt| attempt.task.as_str())
        .collect();
    let cached_ready_count = state
        .tasks
        .values()
        .filter(|task| task.state == "ready")
        .count();
    let mut cached_ready_ids: Vec<String> = state
        .tasks
        .values()
        .filter(|task| task.state == "ready")
        .map(|task| task.id.clone())
        .collect();
    cached_ready_ids.sort();
    let cached_ready_truncated = cached_ready_ids.len() > 20;
    cached_ready_ids.truncate(20);
    let (ready_count, mut ready_ids, mut ready_truncated, task_source, tasks_freshness) =
        match client.as_ref() {
            Some(client) => match client.tasks(&expected.channel, "ready", None, 21) {
                Ok(page) => {
                    let mut ids: Vec<String> = page
                        .tasks
                        .iter()
                        .map(|task| task.message.id.clone())
                        .collect();
                    ids.sort();
                    ids.dedup();
                    let count = ids.len();
                    let truncated = count > 20;
                    ids.truncate(20);
                    (count, ids, truncated, "board", "fresh")
                }
                Err(_) => (
                    cached_ready_count,
                    cached_ready_ids.clone(),
                    cached_ready_truncated,
                    "cache",
                    "stale",
                ),
            },
            None => (
                cached_ready_count,
                cached_ready_ids.clone(),
                cached_ready_truncated,
                "cache",
                "stale",
            ),
        };
    ready_ids.sort();
    ready_truncated |= ready_ids.len() > 20;
    ready_ids.truncate(20);
    let mut held_ids: Vec<String> = state
        .tasks
        .values()
        .filter(|task| task.state == "claimed" && active_tasks.contains(task.id.as_str()))
        .map(|task| task.id.clone())
        .collect();
    held_ids.sort();
    let held_truncated = held_ids.len() > 20;
    held_ids.truncate(20);
    let unacked = crate::poll::current_items(&state, None, 0, true).len();
    Ok(
        json!({"ok":true,"waits":state.waits.values().collect::<Vec<_>>(),"last_poll":state.progress.as_ref().and_then(|p| p.last_observed_at.clone()),"unacked":unacked,"attempts":attempts,"terminals":terminals,"ready_tasks":ready_count,"ready_task_ids":ready_ids,"ready_truncated":ready_truncated,"task_source":task_source,"tasks_freshness":tasks_freshness,"held_tasks":state.tasks.values().filter(|t| t.state == "claimed" && active_tasks.contains(t.id.as_str())).count(),"held_task_ids":held_ids,"held_truncated":held_truncated,"source":"local","freshness":"cached","observed_at":observed_at()}),
    )
}

fn whoami(identity: &Identity) -> Result<Value> {
    Ok(json!({
        "ok":true,"version":VERSION,"board":identity.discovery,
        "manifest":identity.manifest_path,"team":identity.manifest.name,
        "team_epoch":identity.scope.team_epoch()?,"agent":identity.agent,
        "machine":identity.agent_config.machine,"profile":identity.agent_config.profile,
        "actor":identity.me.actor,"principal":identity.me.principal,"handle":identity.me.handle,
        "channel":identity.scope.channel,"allowed_owners":identity.scope.allowed_owners,
        "acceptors":identity.scope.acceptors,"read_only":identity.read_only,
        "can_write":!identity.read_only,"permissions":identity.permissions,
        "state":identity.state_path,"host":hostname(),
        "cwd":std::env::current_dir().ok(),
        "hc":hc_info()
    }))
}
fn hc_info() -> Value {
    match crate::core::Core::discover() {
        Ok(core) => {
            json!({"path":core.path,"version":core.version,"available":true,"checked":true})
        }
        Err(_) => json!({"path":null,"version":null,"available":false,"checked":true}),
    }
}
fn hostname() -> String {
    let mut buffer = [0u8; 256];
    let result = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if result != 0 {
        return "unknown".into();
    }
    let end = buffer.iter().position(|b| *b == 0).unwrap_or(buffer.len());
    String::from_utf8_lossy(&buffer[..end]).into_owned()
}
fn observed_at() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "unknown".into())
}
fn doctor(cli: &Cli) -> std::result::Result<Value, CliError> {
    let mut checks = vec![
        json!({"name":"delivery","status":"ok","detail":"pure pull only; no terminal input or background poller"}),
    ];
    match resolve(cli) {
        Err(error) => {
            let error = CliError::from_error(error);
            checks.push(json!({"name":"identity","status":"fail","detail":error.error}));
            Err(CliError {
                exit: error.exit,
                error: json!({"code":error.error["code"],"message":error.error["message"],"checks":checks,"observed_at":observed_at()}),
            })
        }
        Ok(context) => {
            let identity = context.identity;
            checks.push(json!({"name":"identity","status":"ok","detail":"discovery, profile and stored scope verified"}));
            let allowed = identity
                .scope
                .allowed_owners
                .contains(&identity.me.principal);
            checks.push(json!({"name":"allowed_owner","status":if allowed {"ok"} else {"fail"},"detail":if allowed {"principal is allowed"} else {"principal is not allowed; all collaboration writes, including own tasks, are refused"}}));
            checks.push(json!({"name":"permissions","status":if identity.permissions.read {"ok"} else {"fail"},"detail":identity.permissions}));
            if identity.read_only {
                checks.push(json!({"name":"writes","status":"warn","detail":"read-only; collaboration writes are refused"}));
            }
            if let Some(path) = context.connection.token_file {
                match std::fs::metadata(path) {
                    Ok(metadata) => checks.push(json!({"name":"token_file_permissions","status":if metadata.permissions().mode() & 0o077 == 0 {"ok"} else {"warn"},"detail":if metadata.permissions().mode() & 0o077 == 0 {"token file has private permissions"} else {"token file is accessible to group/others; set mode 0600"}})),
                    Err(_) => checks.push(json!({"name":"token_file_permissions","status":"warn","detail":"configured token file is unavailable; environment credentials may be in use"})),
                }
            }
            checks.push(json!({"name":"board_service","status":if identity.manifest.board.mode == BoardMode::Local {"warn"} else {"ok"},"detail":"Board service lifecycle is user-managed; up/down only manage terminals"}));
            let hc = hc_info();
            checks.push(json!({"name":"hc","status":if hc["available"] == true {"ok"} else {"warn"},"detail":hc}));
            if let Ok(core) = crate::core::Core::discover() {
                match core.machines() {
                    Ok(machines) => {
                        for (name,agent) in &identity.manifest.agents {
                            let mapped = agent.machine.as_ref().is_none_or(|configured| machines.iter().any(|m| &m.id == configured || &m.name == configured));
                            checks.push(json!({"name":format!("machine:{name}"),"status":if mapped {"ok"} else {"warn"},"detail":if mapped {"configured machine mapped"} else {"machine mapping unavailable"}}));
                        }
                    }
                    Err(_) => checks.push(json!({"name":"machines","status":"warn","detail":"machine metadata unavailable; managed starts must recheck"})),
                }
            }
            let probe = context
                .client
                .tasks(&identity.scope.channel, "all", None, 1);
            checks.push(json!({"name":"tasks_support","status":if probe.is_ok() {"ok"} else {"warn"},"detail":if probe.is_ok() {"Board task channel is readable"} else {"task channel readability or backend support is unknown"}}));
            checks.push(json!({"name":"state","status":"ok","detail":"stored scope checked"}));
            let state_probe = crate::state::probe_writable(&identity.state_path);
            checks.push(json!({"name":"state_writable","status":if state_probe.is_ok() {"ok"} else {"fail"},"detail":match state_probe {Ok(()) => "state directory, file and lock probe succeeded; no state or cursor was created".to_owned(),Err(error) => error.to_string().chars().take(200).collect()}}));
            checks.push(json!({"name":"wait_budget","status":"warn","detail":"host foreground budget is not verified; use default zero wait until measured"}));
            if is_loopback(&identity.scope.board_url) {
                checks.push(json!({"name":"connectivity","status":"warn","detail":"loopback Board or forwarding may disappear with this host; separate localhost services do not share tasks"}));
            }
            let ok = checks.iter().all(|c| c["status"] != "fail");
            let value = json!({"ok":ok,"checks":checks,"observed_at":observed_at()});
            if ok {
                Ok(value)
            } else {
                Err(CliError {
                    exit: 1,
                    error: json!({"code":"doctor_failed","message":"doctor checks failed","checks":value["checks"],"observed_at":value["observed_at"]}),
                })
            }
        }
    }
}
fn is_loopback(url: &str) -> bool {
    url.parse::<ureq::http::Uri>()
        .ok()
        .and_then(|u| u.host().map(str::to_owned))
        .is_some_and(|h| matches!(h.as_str(), "localhost" | "127.0.0.1" | "[::1]" | "::1"))
}

fn clap_exit(
    error: clap::Error,
    json_mode: bool,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> u8 {
    let help = matches!(
        error.kind(),
        clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
    );
    if json_mode {
        let value = if help {
            json!({"ok":true,"help":error.to_string()})
        } else {
            json!({"ok":false,"error":{"code":"usage_error","message":"invalid command arguments; use --help"}})
        };
        if writeln!(stdout, "{value}").is_err() {
            return 1;
        }
    } else if help {
        if write!(stdout, "{error}").is_err() {
            return 1;
        }
    } else {
        let _ = writeln!(stderr, "usage_error: invalid command arguments; use --help");
    }
    if help {
        0
    } else {
        2
    }
}

pub fn run() -> u8 {
    run_from_as(
        "herdr-board",
        std::env::args_os(),
        &mut io::stdout(),
        &mut io::stderr(),
    )
}
pub fn run_from(
    args: impl IntoIterator<Item = OsString>,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> u8 {
    run_from_as("herdr-board", args, stdout, stderr)
}
pub fn run_from_as(
    program: &str,
    args: impl IntoIterator<Item = OsString>,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> u8 {
    let program: &'static str = Box::leak(program.to_owned().into_boxed_str());
    let args: Vec<_> = args.into_iter().collect();
    let json_mode = args.iter().any(|v| v == "--json");
    let command = Cli::command().name(program);
    let matches = match command.try_get_matches_from(args) {
        Ok(matches) => matches,
        Err(error) => return clap_exit(error, json_mode, stdout, stderr),
    };
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(error) => return clap_exit(error, json_mode, stdout, stderr),
    };
    match execute(&cli) {
        Ok(value) => {
            let output = if cli.json {
                value.to_string()
            } else if let Some(guide) = value.get("guide").and_then(Value::as_str) {
                guide.to_owned()
            } else if matches!(cli.command, Command::Version) {
                format!("{program} {VERSION}")
            } else {
                serde_json::to_string_pretty(&value).unwrap_or_else(|_| "output unavailable".into())
            };
            if writeln!(stdout, "{output}").is_err() {
                1
            } else {
                0
            }
        }
        Err(error) => {
            if cli.json {
                let mut value = json!({"ok":false,"error":error.error});
                if matches!(cli.command, Command::Doctor) {
                    value["checks"] = value["error"]["checks"].take();
                    value["observed_at"] = value["error"]["observed_at"].take();
                }
                let _ = writeln!(stdout, "{value}");
            } else {
                let _ = writeln!(
                    stderr,
                    "{}: {}",
                    error.error["code"].as_str().unwrap_or("error"),
                    error.error["message"].as_str().unwrap_or("command failed")
                );
            }
            error.exit
        }
    }
}
