use std::collections::BTreeMap;
use std::fmt;
use std::io::Read;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::Connection;
use crate::VERSION;

pub const MAX_BODY: u64 = 8 * 1024 * 1024;

#[derive(Clone)]
pub struct Secret(String);
impl Secret {
    pub fn new(value: String) -> Result<Self, BoardError> {
        if value.is_empty() || value.chars().any(char::is_control) {
            return Err(BoardError::local(
                "invalid_token",
                "token is empty or invalid",
            ));
        }
        Ok(Self(value))
    }
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct BoardError {
    pub code: String,
    pub message: Box<str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    pub classification: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<Box<str>>,
}
impl BoardError {
    pub fn local(code: &str, message: &str) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            status: None,
            classification: code.into(),
            retry_after: None,
            detail: None,
            hint: None,
        }
    }
    fn unavailable() -> Self {
        Self::local(
            "unavailable",
            "Board request failed or returned invalid data",
        )
    }
    pub fn uncertain(&self) -> bool {
        self.code == "unavailable" || self.code == "rate_limited"
    }
}
impl fmt::Display for BoardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for BoardError {}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Discovery {
    pub version: String,
    pub url: String,
    pub audience: String,
    pub team_id: Option<String>,
    pub project_id: Option<String>,
    #[serde(default)]
    pub sync: Value,
}
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Me {
    pub actor: String,
    #[serde(default)]
    pub principal: String,
    pub profile: Option<String>,
    #[serde(default)]
    pub handle: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub can: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub kind: String,
    #[serde(rename = "expiresAt")]
    pub expires_at: Option<String>,
}
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct By {
    pub actor: String,
    pub principal: String,
    pub profile: Option<String>,
}
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Author {
    pub kind: Option<String>,
    pub handle: Option<String>,
    pub name: Option<String>,
    pub via: Option<Value>,
    pub verified: Option<bool>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Actor {
    #[serde(default)]
    pub id: Option<String>,
    pub kind: Option<String>,
    pub handle: Option<String>,
    pub name: Option<String>,
    pub avatar: Option<Value>,
    pub via: Option<Value>,
    pub verified: Option<bool>,
    #[serde(default)]
    pub actor: Option<String>,
    #[serde(default)]
    pub principal: Option<String>,
    #[serde(default)]
    pub profile: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Message {
    pub id: String,
    pub channel: String,
    #[serde(default)]
    pub text: String,
    pub re: Option<String>,
    #[serde(rename = "replyTo")]
    pub reply_to: Option<String>,
    #[serde(default)]
    pub thread: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    pub by: By,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "editedAt")]
    pub edited_at: Option<String>,
    #[serde(default)]
    pub deleted: bool,
    pub version: i64,
    pub revision: i64,
    pub task: Option<TaskView>,
    pub author: Option<Author>,
    #[serde(default)]
    pub blocks: Vec<Value>,
}
impl Message {
    pub fn root_id(&self) -> &str {
        self.re.as_deref().unwrap_or(&self.id)
    }
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TaskView {
    pub state: String,
    pub owner: String,
    pub by: String,
    #[serde(rename = "for")]
    pub for_: Option<String>,
    pub epoch: u64,
    #[serde(default)]
    pub needs: Vec<String>,
    pub blocked: Option<Value>,
    pub claim: Option<ClaimView>,
    pub result: Option<String>,
    pub reason: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ClaimView {
    pub actor: String,
    pub until: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TaskSummary {
    pub message: Message,
    pub replies: u64,
    pub last: Option<Message>,
}
#[derive(Deserialize)]
pub struct Claim {
    pub epoch: u64,
    token: String,
    pub until: String,
}
impl Claim {
    pub fn token(&self) -> Result<Secret, BoardError> {
        Secret::new(self.token.clone())
    }
}
#[derive(Deserialize)]
pub struct ClaimResponse {
    pub task: Message,
    pub claim: Claim,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Event {
    pub cursor: String,
    #[serde(rename = "type")]
    pub type_: String,
    #[serde(rename = "createdAt")]
    pub created_at: Option<String>,
    pub payload: Value,
    pub message: Option<Message>,
    pub actor: Option<Actor>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MessagePage {
    pub messages: Vec<Message>,
    pub cursor: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Thread {
    pub message: Message,
    #[serde(default)]
    pub replies: Vec<Message>,
    pub cursor: Option<String>,
    #[serde(default)]
    pub schedules: Vec<Value>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EventPage {
    pub events: Vec<Event>,
    pub cursor: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TaskPage {
    pub tasks: Vec<TaskSummary>,
    pub cursor: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MessageResponse {
    pub message: Message,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TaskResponse {
    pub task: Message,
    pub until: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct BatchResponse {
    pub tasks: Vec<Message>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PostRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub re: Option<String>,
    pub text: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    pub id: String,
    #[serde(rename = "noSync", skip_serializing_if = "Option::is_none")]
    pub no_sync: Option<bool>,
}
#[derive(Clone, Debug, Serialize)]
pub struct TaskRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub re: Option<String>,
    pub text: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    #[serde(rename = "for", skip_serializing_if = "Option::is_none")]
    pub for_: Option<String>,
    pub id: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct BatchTask {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub text: String,
    pub labels: BTreeMap<String, String>,
    pub needs: Vec<String>,
    #[serde(rename = "for", skip_serializing_if = "Option::is_none")]
    pub for_: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct BatchRequest {
    pub channel: String,
    pub tasks: Vec<BatchTask>,
    pub id: String,
}

pub struct BoardClient {
    agent: ureq::Agent,
    url: String,
    token: Secret,
    profile: String,
    can: Option<String>,
    timeout: std::time::Duration,
    deadline: std::cell::Cell<Option<std::time::Instant>>,
}
impl BoardClient {
    pub fn new(connection: &Connection, profile: &str, token: Secret) -> anyhow::Result<Self> {
        connection.validate()?;
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(connection.timeout.0))
            .http_status_as_error(false)
            .max_redirects(0)
            .build()
            .into();
        Ok(Self {
            agent,
            url: connection.url.trim_end_matches('/').to_owned(),
            token,
            profile: profile.to_owned(),
            can: connection.can.clone(),
            timeout: connection.timeout.0,
            deadline: std::cell::Cell::new(None),
        })
    }

    pub fn deadline(&self) -> Option<std::time::Instant> {
        self.deadline.get()
    }

    pub fn set_deadline(&self, deadline: Option<std::time::Instant>) {
        self.deadline.set(deadline);
    }

    pub fn discover(&self) -> Result<Discovery, BoardError> {
        let discovery: Discovery = self.request("GET", "/", None, false)?;
        if discovery.url.trim_end_matches('/') != self.url
            || discovery.audience.trim_end_matches('/') != self.url
        {
            return Err(BoardError::local(
                "wrong_board",
                "discovery does not match configured URL; verify the connection",
            ));
        }
        Ok(discovery)
    }
    pub fn me(&self) -> Result<Me, BoardError> {
        self.request("GET", "/me", None, true)
    }
    pub fn messages(
        &self,
        channel: &str,
        after: Option<&str>,
        limit: u16,
    ) -> Result<MessagePage, BoardError> {
        self.request(
            "GET",
            &query(
                "/messages",
                &[
                    ("channel", Some(channel)),
                    ("after", after),
                    ("limit", Some(&limit.to_string())),
                ],
            ),
            None,
            true,
        )
    }
    pub fn message(&self, id: &str) -> Result<Thread, BoardError> {
        self.request("GET", &format!("/messages/{}", encode(id)), None, true)
    }
    pub fn thread_all(&self, id: &str) -> Result<Thread, BoardError> {
        let mut thread = self.message(id)?;
        // A non-null cursor means the default route may have returned only the newest page.
        if thread.cursor.is_none() && thread.replies.len() < 50 {
            return Ok(thread);
        }
        let root = thread.message.root_id().to_owned();
        let mut seen: std::collections::BTreeSet<String> =
            thread.replies.iter().map(|m| m.id.clone()).collect();
        let mut after = Some(root.clone());
        for _ in 0..32 {
            let page: Thread = self.request(
                "GET",
                &query(
                    &format!("/messages/{}", encode(&root)),
                    &[("after", after.as_deref()), ("limit", Some("500"))],
                ),
                None,
                true,
            )?;
            let count = page.replies.len();
            let last = page.replies.last().map(|m| m.id.clone());
            let previous = seen.len();
            for message in page.replies {
                if seen.insert(message.id.clone()) {
                    thread.replies.push(message);
                }
            }
            thread.cursor = page.cursor;
            if count < 500 {
                thread
                    .replies
                    .sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
                return Ok(thread);
            }
            if seen.len() == previous || last == after {
                return Err(BoardError::local(
                    "unavailable",
                    "thread pagination stalled; completeness unknown",
                ));
            }
            after = last;
        }
        Err(BoardError::local(
            "unavailable",
            "thread pagination budget exceeded; completeness unknown",
        ))
    }

    pub fn threads(
        &self,
        channel: &str,
        before: Option<&str>,
        limit: u16,
    ) -> Result<Value, BoardError> {
        self.request(
            "GET",
            &query(
                "/threads",
                &[
                    ("channel", Some(channel)),
                    ("limit", Some(&limit.to_string())),
                    ("before", before),
                ],
            ),
            None,
            true,
        )
    }

    pub fn thread_events(&self, root: &str, after: &str) -> Result<EventPage, BoardError> {
        self.request(
            "GET",
            &query(
                "/events",
                &[
                    ("re", Some(root)),
                    ("after", Some(after)),
                    ("wait", Some("0")),
                ],
            ),
            None,
            true,
        )
    }

    pub fn events(&self, channel: &str, after: Option<&str>) -> Result<EventPage, BoardError> {
        self.request(
            "GET",
            &query(
                "/events",
                &[
                    ("channel", Some(channel)),
                    ("after", after),
                    ("wait", Some("0")),
                ],
            ),
            None,
            true,
        )
    }
    pub fn tasks(
        &self,
        channel: &str,
        state: &str,
        after: Option<&str>,
        limit: u16,
    ) -> Result<TaskPage, BoardError> {
        self.request(
            "GET",
            &query(
                "/tasks",
                &[
                    ("channel", Some(channel)),
                    ("state", Some(state)),
                    ("after", after),
                    ("limit", Some(&limit.to_string())),
                ],
            ),
            None,
            true,
        )
    }
    pub fn post(&self, request: &PostRequest) -> Result<MessageResponse, BoardError> {
        self.validate_key(&request.id)?;
        self.idempotent("/messages", request, &request.id, false)
    }
    pub fn create_task(&self, request: &TaskRequest) -> Result<TaskResponse, BoardError> {
        self.validate_key(&request.id)?;
        let body = serde_json::to_value(request).map_err(|_| BoardError::unavailable())?;
        match self.request("POST", "/tasks", Some(&body), true) {
            Err(error) if error.uncertain() => match self.post_by_id(&request.id) {
                Ok(found) => Ok(TaskResponse {
                    task: found.message,
                    until: None,
                }),
                Err(_) => Err(error),
            },
            result => result,
        }
    }
    pub fn batch(&self, request: &BatchRequest) -> Result<BatchResponse, BoardError> {
        self.validate_key(&request.id)?;
        self.idempotent("/tasks/batch", request, &request.id, true)
    }
    pub fn batch_by_id(&self, id: &str) -> Result<BatchResponse, BoardError> {
        self.request("GET", &format!("/tasks/batch/{}", encode(id)), None, true)
    }
    pub fn post_by_id(&self, id: &str) -> Result<MessageResponse, BoardError> {
        self.request("GET", &format!("/posts/{}", encode(id)), None, true)
    }
    fn validate_key(&self, id: &str) -> Result<(), BoardError> {
        if id.is_empty() {
            return Err(BoardError::local(
                "invalid_operation",
                "a stable idempotency key is required",
            ));
        }
        Ok(())
    }
    fn idempotent<T: DeserializeOwned, B: Serialize>(
        &self,
        path: &str,
        request: &B,
        id: &str,
        batch: bool,
    ) -> Result<T, BoardError> {
        let body = serde_json::to_value(request).map_err(|_| BoardError::unavailable())?;
        match self.request("POST", path, Some(&body), true) {
            Err(error) if error.uncertain() => {
                let reconciliation = if batch {
                    format!("/tasks/batch/{}", encode(id))
                } else {
                    format!("/posts/{}", encode(id))
                };
                self.request("GET", &reconciliation, None, true)
                    .map_err(|_| error)
            }
            result => result,
        }
    }
    pub fn edit(&self, id: &str, text: &str, revision: Option<i64>) -> Result<Value, BoardError> {
        self.request(
            "POST",
            &format!("/messages/{}/edit", encode(id)),
            Some(&json!({"text":text,"revision":revision})),
            true,
        )
    }
    pub fn delete(&self, id: &str, revision: Option<i64>) -> Result<Value, BoardError> {
        self.request(
            "POST",
            &format!("/messages/{}/delete", encode(id)),
            Some(&json!({"revision":revision})),
            true,
        )
    }
    pub fn claim(&self, id: &str, lease: Option<u64>) -> Result<ClaimResponse, BoardError> {
        self.request(
            "POST",
            &format!("/tasks/{}/claim", encode(id)),
            Some(&json!({"lease":lease})),
            true,
        )
    }
    pub fn renew(
        &self,
        id: &str,
        epoch: u64,
        token: &Secret,
        lease: Option<u64>,
    ) -> Result<TaskResponse, BoardError> {
        self.held(id, "renew", epoch, token, json!({"lease":lease}))
    }
    pub fn release(
        &self,
        id: &str,
        epoch: u64,
        token: &Secret,
    ) -> Result<TaskResponse, BoardError> {
        self.held(id, "release", epoch, token, json!({}))
    }
    pub fn complete(
        &self,
        id: &str,
        epoch: u64,
        token: &Secret,
        result: Option<&str>,
    ) -> Result<TaskResponse, BoardError> {
        self.held(id, "complete", epoch, token, json!({"result":result}))
    }
    pub fn fail(
        &self,
        id: &str,
        epoch: u64,
        token: &Secret,
        reason: &str,
    ) -> Result<TaskResponse, BoardError> {
        self.held(id, "fail", epoch, token, json!({"reason":reason}))
    }
    pub fn block(
        &self,
        id: &str,
        epoch: u64,
        token: &Secret,
        reason: &str,
        kind: Option<&str>,
    ) -> Result<TaskResponse, BoardError> {
        self.held(
            id,
            "block",
            epoch,
            token,
            json!({"reason":reason,"kind":kind}),
        )
    }
    fn held(
        &self,
        id: &str,
        operation: &str,
        epoch: u64,
        token: &Secret,
        mut body: Value,
    ) -> Result<TaskResponse, BoardError> {
        body["epoch"] = json!(epoch);
        body["token"] = json!(token.expose());
        self.request(
            "POST",
            &format!("/tasks/{}/{}", encode(id), operation),
            Some(&body),
            true,
        )
    }

    fn sanitize(&self, text: &str) -> String {
        text.replace(self.token.expose(), "[redacted]")
            .chars()
            .filter(|c| !c.is_control())
            .take(300)
            .collect()
    }

    fn request<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        authenticated: bool,
    ) -> Result<T, BoardError> {
        let url = format!("{}{}", self.url, path);
        let mut builder = ureq::http::Request::builder()
            .method(method)
            .uri(url)
            .header("accept", "application/json")
            .header("user-agent", format!("herdr-board/{VERSION}"));
        if authenticated {
            builder = builder
                .header("authorization", format!("Bearer {}", self.token.expose()))
                .header("x-board-profile", &self.profile);
            if let Some(can) = &self.can {
                builder = builder.header("x-board-can", can);
            }
        }
        let bytes = match body {
            Some(body) => {
                let mut body = body.clone();
                if let Some(fields) = body.as_object_mut() {
                    fields.retain(|_, value| !value.is_null());
                }
                serde_json::to_vec(&body).map_err(|_| BoardError::unavailable())?
            }
            None => Vec::new(),
        };
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        let request = builder.body(bytes).map_err(|_| BoardError::unavailable())?;
        let limited;
        let agent = if let Some(deadline) = self.deadline.get() {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(BoardError::local(
                    "unavailable",
                    "foreground deadline reached",
                ));
            }
            limited = ureq::Agent::config_builder()
                .timeout_global(Some(remaining.min(self.timeout)))
                .http_status_as_error(false)
                .max_redirects(0)
                .build()
                .into();
            &limited
        } else {
            &self.agent
        };
        let mut response = agent.run(request).map_err(|_| BoardError::unavailable())?;
        let status = response.status().as_u16();
        if (300..400).contains(&status) {
            let mut error = BoardError::local(
                "wrong_board",
                "Board redirect refused; configure the final URL explicitly",
            );
            error.status = Some(status);
            return Err(error);
        }
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok());
        let mut bytes = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take(MAX_BODY + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| BoardError::unavailable())?;
        if bytes.len() as u64 > MAX_BODY {
            return Err(BoardError::local(
                "unavailable",
                "Board response exceeded the 8 MiB limit",
            ));
        }
        if !(200..300).contains(&status) {
            let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let board_code = value
                .pointer("/error/code")
                .and_then(Value::as_str)
                .unwrap_or("board_error");
            let safe_code = if board_code.len() <= 80
                && board_code
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
                && !board_code.contains(self.token.expose())
            {
                board_code
            } else {
                "board_error"
            };
            let private_proof = body
                .and_then(|body| body.get("token"))
                .and_then(Value::as_str);
            let sanitize = |text: &str| {
                let text = private_proof.map_or_else(
                    || text.to_owned(),
                    |proof| text.replace(proof, "[redacted]"),
                );
                self.sanitize(&text)
            };
            let (code, classification) = match status {
                401 => ("unauthorized", "forbidden"),
                403 => ("forbidden", "forbidden"),
                429 => ("rate_limited", "rate_limited"),
                501 => (safe_code, "board_error"),
                500..=599 => ("unavailable", "unavailable"),
                _ => (safe_code, "board_error"),
            };
            return Err(BoardError {
                code: code.into(),
                message: sanitize(
                    value
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("Board rejected the request"),
                )
                .into_boxed_str(),
                status: Some(status),
                classification: classification.into(),
                retry_after,
                detail: (status == 403).then(|| safe_code.into()),
                hint: value
                    .pointer("/error/hint")
                    .and_then(Value::as_str)
                    .map(|hint| sanitize(hint).into_boxed_str()),
            });
        }
        serde_json::from_slice(&bytes).map_err(|_| BoardError::unavailable())
    }
}

pub fn encode(input: &str) -> String {
    let mut result = String::new();
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            result.push(byte as char);
        } else {
            result.push_str(&format!("%{byte:02X}"));
        }
    }
    result
}
fn query(path: &str, parameters: &[(&str, Option<&str>)]) -> String {
    let pairs = parameters
        .iter()
        .filter_map(|(key, value)| value.map(|v| format!("{}={}", encode(key), encode(v))))
        .collect::<Vec<_>>();
    format!("{}?{}", path, pairs.join("&"))
}
