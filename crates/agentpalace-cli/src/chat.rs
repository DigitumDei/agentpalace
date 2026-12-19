//! `agentpalace chat`: a local chat between one person and the agents on this machine.
//!
//! A chat room is an ordinary coordination task in the chosen wing whose title starts with
//! [`CHAT_TITLE_PREFIX`]. Every chat message is a coordination message on that task with kind
//! [`CHAT_KIND`], addressed to the shared room address [`CHAT_RECIPIENT`], so a single indexed
//! inbox read finds new chat traffic for every room at once. Agents reply with the ordinary
//! `agentpalace_message_send` MCP tool; there is deliberately no chat-specific send command.
//! Nothing here leaves the machine:
//! the web page is served on a loopback address only and reads and writes the local palace
//! directly, never a configured remote.

use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agentpalace_storage::{
    CoordinationCursor, CoordinationStore, CoordinationVisibility, Message, NewMessage, NewTask,
    RevisionedWrite, TASK_LIST_MAX_LIMIT, TASK_LIST_PAGE_BYTES, Task, TaskListFilter, TaskState,
};
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;

/// Shared address every chat message is sent to. Agents read it like any other inbox.
pub(crate) const CHAT_RECIPIENT: &str = "agentpalace:chat";
/// Message kind of a chat line.
pub(crate) const CHAT_KIND: &str = "chat";
/// Message kind of the notice written when a room is opened, so listening agents hear of a
/// room before anyone has spoken in it.
pub(crate) const CHAT_STARTED_KIND: &str = "chat_started";
/// Message kind of the notice written when a room is ended, so listening agents find out.
pub(crate) const CHAT_ENDED_KIND: &str = "chat_ended";
/// Title prefix that marks a coordination task as a chat room.
pub(crate) const CHAT_TITLE_PREFIX: &str = "[chat] ";
/// Default loopback address of the web chat. One above the federation server's default port.
pub(crate) const DEFAULT_CHAT_BIND: &str = "127.0.0.1:8766";
/// How often `chat wait` re-reads the inbox index.
pub(crate) const WAIT_POLL_INTERVAL: Duration = Duration::from_secs(2);

const ROOM_DESCRIPTION: &str = "Local chat room opened with `agentpalace chat`. This is a conversation, not claimable work: do not claim or transition it. Join with `agentpalace chat wait` and reply with `agentpalace_message_send` (recipient `agentpalace:chat`, kind `chat`, payload `{\"text\": ...}`).";
const MAX_TOPIC_CHARS: usize = 200;
const MAX_TEXT_BYTES: usize = 64 * 1024;
const MAX_DELIVERED_PER_ROOM: usize = 100;
const INBOX_PAGE: usize = 200;

static KEY_COUNTER: AtomicU64 = AtomicU64::new(0);

/// An idempotency key that is unique per call: chat lines are never deduplicated.
fn unique_key(prefix: &str) -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_nanos());
    let count = KEY_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{nanos}-{}-{count}", std::process::id())
}

fn storage(error: agentpalace_storage::StorageError) -> String {
    error.to_string()
}

/// Kinds the chat reads: lines, and the notices that open and end a room.
fn is_chat_kind(kind: &str) -> bool {
    kind == CHAT_KIND || kind == CHAT_STARTED_KIND || kind == CHAT_ENDED_KIND
}

fn is_chat_room(task: &Task) -> bool {
    task.title.starts_with(CHAT_TITLE_PREFIX)
}

fn topic_of(title: &str) -> &str {
    title.strip_prefix(CHAT_TITLE_PREFIX).unwrap_or(title)
}

/// The text of a chat line. Agents write lines through the general MCP send tool, so a bare
/// string payload is accepted as well as the documented `{"text": ...}`.
fn message_text(message: &Message) -> &str {
    message
        .payload
        .get("text")
        .and_then(Value::as_str)
        .or_else(|| message.payload.as_str())
        .unwrap_or_default()
}

fn message_json(message: &Message) -> Value {
    json!({
        "sequence": message.sequence,
        "kind": message.kind,
        "from": message.sender,
        "text": message_text(message),
        "at": message.created_at.format(&Rfc3339).unwrap_or_default(),
    })
}

fn room_json(task: &Task) -> Value {
    json!({
        "room": task.task_id,
        "wing": task.wing,
        "topic": topic_of(&task.title),
        "open": task.state == TaskState::Pending,
        "started_by": task.created_by,
        "started_at": task.created_at.format(&Rfc3339).unwrap_or_default(),
    })
}

/// Open a chat room in `wing`.
pub(crate) fn create_room(
    store: &CoordinationStore,
    human: &str,
    wing: &str,
    topic: &str,
) -> Result<Task, String> {
    let topic = topic.trim();
    if topic.is_empty() {
        return Err("a chat needs a topic".into());
    }
    if topic.chars().count() > MAX_TOPIC_CHARS {
        return Err(format!("topic is longer than {MAX_TOPIC_CHARS} characters"));
    }
    if wing.trim().is_empty() {
        return Err("a chat needs a wing".into());
    }
    let room = store
        .create_task(&NewTask {
            title: format!("{CHAT_TITLE_PREFIX}{topic}"),
            description: ROOM_DESCRIPTION.into(),
            created_by: human.into(),
            wing: wing.trim().into(),
            idempotency_key: unique_key("chat-room"),
            parent_id: None,
            dependencies: Vec::new(),
            budget: None,
            expires_at: None,
        })
        .map_err(storage)?;
    send_line(store, &room.task_id, human, CHAT_STARTED_KIND, &format!("{human} started \"{topic}\""))?;
    Ok(room)
}

/// The wings a wait on `wing` should listen to: every known wing whose name differs from it
/// only in punctuation or case, `wing` itself included when it is known.
///
/// Agents get wing names wrong (`wing_sunsapart` for `wing_suns_apart`), and both spellings
/// can come to exist in one palace. A wait on the wrong one blocks in silence, and a blocked
/// command cannot warn anyone, so near-identical names are listened to as one wing. A name
/// that matches nothing in `known` is refused before waiting. `known` is every wing that holds
/// drawers or coordination records.
pub(crate) fn listening_wings(wing: &str, known: &BTreeSet<String>) -> Result<Vec<String>, String> {
    let wing = agentpalace_core::WingId::normalized(wing).map_err(|err| err.to_string())?.to_string();
    let squash = |name: &str| {
        name.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>()
    };
    let alike = known.iter().filter(|name| squash(name) == squash(&wing)).cloned().collect::<Vec<_>>();
    if alike.is_empty() {
        return Err(format!(
            "this palace has no wing `{wing}`, so a wait on it would never hear a chat. Run `agentpalace status` to see the wings that exist, then pass the exact wing, or leave out --wing to listen to every wing. (A wing with nothing in it yet can be listened to once a chat has been started there.)"
        ));
    }
    Ok(alike)
}

fn require_room(store: &CoordinationStore, room: &str) -> Result<Task, String> {
    store
        .get_task(room)
        .map_err(storage)?
        .filter(is_chat_room)
        .ok_or_else(|| format!("`{room}` is not a chat room"))
}

/// Post one chat line to an open room.
pub(crate) fn post_message(
    store: &CoordinationStore,
    room: &str,
    sender: &str,
    text: &str,
) -> Result<Message, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("message text is empty".into());
    }
    if text.len() > MAX_TEXT_BYTES {
        return Err(format!("message text is larger than {MAX_TEXT_BYTES} bytes"));
    }
    let task = require_room(store, room)?;
    if task.state != TaskState::Pending {
        return Err(format!("chat room `{room}` has ended"));
    }
    send_line(store, &task.task_id, sender, CHAT_KIND, text)
}

fn send_line(
    store: &CoordinationStore,
    room: &str,
    sender: &str,
    kind: &str,
    text: &str,
) -> Result<Message, String> {
    store
        .send_message(&NewMessage {
            task_id: room.into(),
            sender: sender.into(),
            recipient: CHAT_RECIPIENT.into(),
            kind: kind.into(),
            payload: json!({ "text": text }),
            idempotency_key: unique_key("chat"),
            envelope_version: 1,
        })
        .map_err(storage)
}

/// End a room. Ending an already ended room is a no-op.
///
/// The task is cancelled first and a [`CHAT_ENDED_KIND`] notice is written second, so agents
/// blocked in `chat wait` are woken and told, and are never told about an ending that then
/// failed. The notice carries a per-room idempotency key: calling this again, including after
/// a failure between the two writes, completes the notice without ever writing a second one.
pub(crate) fn close_room(store: &CoordinationStore, room: &str, actor: &str) -> Result<Task, String> {
    for _ in 0..3 {
        let mut task = require_room(store, room)?;
        if task.state == TaskState::Pending {
            match store
                .transition_task(&task.task_id, actor, task.revision, TaskState::Cancelled, None)
                .map_err(storage)?
            {
                RevisionedWrite::Applied(ended) => task = ended,
                RevisionedWrite::Conflict { .. } => continue,
            }
        }
        if task.state == TaskState::Cancelled {
            store
                .send_message(&NewMessage {
                    task_id: task.task_id.clone(),
                    sender: actor.into(),
                    recipient: CHAT_RECIPIENT.into(),
                    kind: CHAT_ENDED_KIND.into(),
                    payload: json!({ "text": format!("{actor} ended the chat") }),
                    idempotency_key: format!("chat-ended-{}", task.task_id),
                    envelope_version: 1,
                })
                .map_err(storage)?;
        }
        return Ok(task);
    }
    Err(format!("chat room `{room}` kept changing; try again"))
}

/// Chat rooms, newest first, optionally limited to one wing.
pub(crate) fn list_rooms(store: &CoordinationStore, wing: Option<&str>) -> Result<Vec<Value>, String> {
    let filter = TaskListFilter { wing: wing.map(str::to_owned), ..TaskListFilter::default() };
    let mut rooms = Vec::new();
    let mut cursor = None;
    loop {
        let page = store
            .tasks(
                cursor,
                &filter,
                TASK_LIST_MAX_LIMIT,
                TASK_LIST_PAGE_BYTES,
                CoordinationVisibility::Trusted,
            )
            .map_err(storage)?;
        for task in &page.tasks {
            if task.title.starts_with(CHAT_TITLE_PREFIX) {
                rooms.push(json!({
                    "room": task.task_id,
                    "wing": task.wing,
                    "topic": topic_of(&task.title),
                    "open": task.state == TaskState::Pending,
                    "started_by": task.created_by,
                    "started_at": task.created_at,
                }));
            }
        }
        match page.next_cursor.and_then(|next| next.parse::<i64>().ok()) {
            Some(next) => cursor = Some(CoordinationCursor(next)),
            None => break,
        }
    }
    rooms.reverse();
    Ok(rooms)
}

/// Whether `text` calls on `agent` by `@name`, or on every agent with `@all` / `@everyone`.
///
/// An agent named `claude-suns_apart` is one session of `claude`: `@claude` calls on every
/// such session, `@claude-suns_apart` on that one only.
fn mentions(text: &str, agent: &str) -> bool {
    let text = text.to_lowercase();
    let agent = agent.to_lowercase();
    let mut needles = vec![format!("@{agent}"), "@all".to_owned(), "@everyone".to_owned()];
    if let Some((harness, _session)) = agent.split_once('-') {
        needles.push(format!("@{harness}"));
    }
    needles.iter().any(
        |needle| {
            text.match_indices(needle.as_str()).any(|(at, _)| {
                text[at + needle.len()..]
                    .chars()
                    .next()
                    .is_none_or(|next| !(next.is_alphanumeric() || next == '_' || next == '-'))
            })
        },
    )
}

/// The cursor saved by an earlier `chat wait --cursor-file`, or `None` when there is no file
/// yet, which starts from the open chats like a wait without `--after`.
pub(crate) fn read_cursor_file(path: &Path) -> Result<Option<i64>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => text.trim().parse::<i64>().map(Some).map_err(|_| {
            format!(
                "cursor file `{}` does not hold a cursor; delete it to start from the open chats",
                path.display()
            )
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("cannot read cursor file `{}`: {err}", path.display())),
    }
}

/// Save `cursor` for the next `chat wait --cursor-file`. Written to a temporary file beside it
/// and renamed into place, so a wait killed part-way leaves the previous cursor whole.
pub(crate) fn write_cursor_file(path: &Path, cursor: i64) -> Result<(), String> {
    let failed = |err: std::io::Error| format!("cannot save cursor file `{}`: {err}", path.display());
    if let Some(folder) = path.parent().filter(|folder| !folder.as_os_str().is_empty()) {
        std::fs::create_dir_all(folder).map_err(failed)?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}.tmp", std::process::id()));
    let temporary = PathBuf::from(temporary);
    std::fs::write(&temporary, format!("{cursor}\n")).map_err(failed)?;
    std::fs::rename(&temporary, path).map_err(|err| {
        let _ = std::fs::remove_file(&temporary);
        failed(err)
    })
}

/// What the page offers after `@` in a wing: every name that has written a chat line there
/// (except `exclude`, the person), then the harness part of each `<harness>-<project>` name,
/// then `all` and `everyone`. Agents that are listening but have not spoken are not known.
pub(crate) fn mention_names(store: &CoordinationStore, wing: &str, exclude: &str) -> Result<Vec<String>, String> {
    let mut speakers = BTreeSet::new();
    let mut cursor = None;
    loop {
        let page = store
            .inbox(CHAT_RECIPIENT, cursor, Some(wing), INBOX_PAGE, false, CoordinationVisibility::Trusted)
            .map_err(storage)?;
        for message in &page.messages {
            if message.kind == CHAT_KIND && message.sender != exclude {
                speakers.insert(message.sender.clone());
            }
        }
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    let harnesses: BTreeSet<String> = speakers
        .iter()
        .filter_map(|name| name.split_once('-').map(|(harness, _)| harness.to_owned()))
        .filter(|harness| !speakers.contains(harness))
        .collect();
    let mut names: Vec<String> = speakers.into_iter().chain(harnesses).collect();
    names.extend(["all".to_owned(), "everyone".to_owned()]);
    Ok(names)
}

/// What `chat wait` listens for.
pub(crate) struct WaitOptions<'a> {
    /// This agent's name; its own lines never wake it.
    pub agent: &'a str,
    /// Listen to these wings only (normalized names, see [`listening_wings`]), or to every
    /// wing when `None`.
    pub wings: Option<&'a [String]>,
    /// Cursor from the previous delivery. `None` starts from the beginning of open rooms;
    /// with a cursor, everything after it is delivered, including a room's end notice.
    pub after: Option<i64>,
    /// Wake on every line from someone else, not only the room's owner and `@mentions`.
    pub wake_all: bool,
}

struct Buffered {
    room: Task,
    message: Message,
}

/// Block until a chat line needs this agent, or until `timeout` passes.
///
/// Lines that do not wake the agent (other agents talking among themselves) are held back and
/// delivered as context with the next line that does, so a shared room does not turn into
/// agents waking each other in a loop.
pub(crate) fn wait_for_chat(
    store: &CoordinationStore,
    options: &WaitOptions<'_>,
    interval: Duration,
    timeout: Option<Duration>,
) -> Result<Value, String> {
    if options.agent.trim().is_empty() {
        return Err("--agent must not be empty".into());
    }
    let started = Instant::now();
    let start_cursor = options.after.unwrap_or(0).max(0);
    let mut cursor = start_cursor;
    let mut buffered: Vec<Buffered> = Vec::new();
    // Only the first read of a cursorless wait is a backlog; everything after it is live.
    let mut backlog = start_cursor == 0;
    loop {
        if poll_once(store, options, backlog, &mut cursor, &mut buffered)? {
            return Ok(delivery(cursor, &buffered));
        }
        backlog = false;
        let remaining = match timeout {
            Some(limit) => match limit.checked_sub(started.elapsed()) {
                Some(left) if !left.is_zero() => left,
                _ => {
                    // Held-back context is not lost: the unchanged cursor re-reads it next time.
                    let resume = if buffered.is_empty() { cursor } else { start_cursor };
                    return Ok(json!({ "cursor": resume, "timed_out": true, "rooms": [] }));
                }
            },
            None => interval,
        };
        std::thread::sleep(interval.min(remaining));
    }
}

/// Read everything after `cursor`; returns whether any new line wakes the agent.
///
/// `open_rooms_only` is the first read of a wait with no cursor: without it that read would
/// replay every chat ever held. Every later read, and every read of a resumed wait, is bounded
/// by a cursor and also reports rooms that ended, so a listener is always told.
fn poll_once(
    store: &CoordinationStore,
    options: &WaitOptions<'_>,
    open_rooms_only: bool,
    cursor: &mut i64,
    buffered: &mut Vec<Buffered>,
) -> Result<bool, String> {
    let mut rooms: HashMap<String, Option<Task>> = HashMap::new();
    let mut wake = false;
    loop {
        let page = store
            .inbox(
                CHAT_RECIPIENT,
                Some(CoordinationCursor(*cursor)),
                // The index can narrow to one wing; several are filtered per room below.
                match options.wings {
                    Some([only]) => Some(only.as_str()),
                    _ => None,
                },
                INBOX_PAGE,
                false,
                CoordinationVisibility::Trusted,
            )
            .map_err(storage)?;
        for message in page.messages {
            *cursor = message.sequence;
            let ended = message.kind == CHAT_ENDED_KIND;
            if !is_chat_kind(&message.kind) {
                continue;
            }
            let room = match rooms.get(&message.task_id) {
                Some(known) => known.clone(),
                None => {
                    let found = store
                        .get_task(&message.task_id)
                        .map_err(storage)?
                        .filter(|task| {
                            is_chat_room(task)
                                && options.wings.is_none_or(|wings| wings.contains(&task.wing))
                                && (!open_rooms_only || task.state == TaskState::Pending)
                        });
                    rooms.insert(message.task_id.clone(), found.clone());
                    found
                }
            };
            let Some(room) = room else { continue };
            if message.sender != options.agent
                && (ended
                    || options.wake_all
                    || message.sender == room.created_by
                    || mentions(message_text(&message), options.agent))
            {
                wake = true;
            }
            buffered.push(Buffered { room, message });
        }
        if page.next_cursor.is_none() {
            return Ok(wake);
        }
    }
}

fn delivery(cursor: i64, buffered: &[Buffered]) -> Value {
    let mut order: Vec<&str> = Vec::new();
    let mut by_room: HashMap<&str, (&Task, Vec<&Message>)> = HashMap::new();
    for entry in buffered {
        let id = entry.room.task_id.as_str();
        by_room
            .entry(id)
            .or_insert_with(|| {
                order.push(id);
                (&entry.room, Vec::new())
            })
            .1
            .push(&entry.message);
    }
    let rooms = order
        .iter()
        .filter_map(|id| by_room.get(id))
        .map(|(room, messages)| {
            let omitted = messages.len().saturating_sub(MAX_DELIVERED_PER_ROOM);
            let mut value = room_json(room);
            // A room cached as open earlier in this wait may have ended since; the notice is
            // the authority.
            if messages.iter().any(|message| message.kind == CHAT_ENDED_KIND) {
                value["open"] = json!(false);
            }
            value["messages"] =
                Value::Array(messages[omitted..].iter().map(|message| message_json(message)).collect());
            if omitted > 0 {
                value["earlier_omitted"] = json!(omitted);
            }
            value
        })
        .collect::<Vec<_>>();
    json!({ "cursor": cursor, "timed_out": false, "rooms": rooms })
}

/// State shared by the web chat's handlers.
pub(crate) struct ChatState {
    store: CoordinationStore,
    human: String,
    drawer_wings: Vec<String>,
}

impl ChatState {
    /// `drawer_wings` are offered in the wing picker next to wings that already hold chats.
    pub(crate) fn new(store: CoordinationStore, human: String, drawer_wings: Vec<String>) -> Self {
        Self { store, human, drawer_wings }
    }
}

type ApiResult = Result<Json<Value>, (StatusCode, Json<Value>)>;

fn bad_request(message: String) -> (StatusCode, Json<Value>) {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": message })))
}

/// Refuse a bind address other machines could reach: the page has no authentication.
pub(crate) fn require_loopback(bind: SocketAddr) -> Result<(), String> {
    if bind.ip().is_loopback() {
        Ok(())
    } else {
        Err(format!(
            "`{bind}` is not a loopback address. The chat page has no authentication, so it only binds to 127.0.0.1 or [::1]."
        ))
    }
}

/// Build the web chat router.
pub(crate) fn router(state: ChatState) -> Router {
    Router::new()
        .route("/", get(page))
        .route("/api/state", get(api_state))
        .route("/api/rooms", get(api_rooms).post(api_create_room))
        .route("/api/rooms/{room}/messages", get(api_messages).post(api_post_message))
        .route("/api/rooms/{room}/close", post(api_close_room))
        .route("/api/mentions", get(api_mentions))
        .layer(axum::middleware::from_fn(local_requests_only))
        .with_state(Arc::new(state))
}

fn host_is_loopback(host: &str) -> bool {
    let name = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or_default()
    } else {
        host.rsplit_once(':').map_or(host, |(name, _port)| name)
    };
    name.eq_ignore_ascii_case("localhost")
        || name.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Reject requests a web page on another origin could cause this browser to make.
///
/// The `Host` check stops DNS rebinding (a hostile name resolving to 127.0.0.1); the `Origin`
/// check stops a cross-site form or fetch from posting into a room.
async fn local_requests_only(request: Request, next: Next) -> Response {
    let headers = request.headers();
    let host = headers.get(header::HOST).and_then(|value| value.to_str().ok()).unwrap_or_default();
    let origin_ok = match headers.get(header::ORIGIN).map(|value| value.to_str()) {
        None => true,
        Some(Ok(origin)) => origin.strip_prefix("http://").is_some_and(|rest| rest == host),
        Some(Err(_)) => false,
    };
    if !host_is_loopback(host) || !origin_ok {
        return (StatusCode::FORBIDDEN, "agentpalace chat only answers local requests\n")
            .into_response();
    }
    next.run(request).await
}

async fn page() -> Html<&'static str> {
    Html(include_str!("chat.html"))
}

async fn api_state(State(state): State<Arc<ChatState>>) -> ApiResult {
    let mut wings: BTreeSet<String> = state.drawer_wings.iter().cloned().collect();
    wings.extend(state.store.list_wings().map_err(storage).map_err(bad_request)?);
    Ok(Json(json!({ "human": state.human, "wings": wings })))
}

async fn api_rooms(
    State(state): State<Arc<ChatState>>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult {
    let wing = query.get("wing").map(String::as_str).filter(|wing| !wing.trim().is_empty());
    let rooms = list_rooms(&state.store, wing).map_err(bad_request)?;
    Ok(Json(json!({ "rooms": rooms })))
}

async fn api_mentions(
    State(state): State<Arc<ChatState>>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult {
    let wing = query.get("wing").map(String::as_str).unwrap_or_default();
    let names = mention_names(&state.store, wing, &state.human).map_err(bad_request)?;
    Ok(Json(json!({ "names": names })))
}

fn field<'a>(body: &'a Value, name: &str) -> &'a str {
    body.get(name).and_then(Value::as_str).unwrap_or_default()
}

async fn api_create_room(
    State(state): State<Arc<ChatState>>,
    Json(body): Json<Value>,
) -> ApiResult {
    let room = create_room(&state.store, &state.human, field(&body, "wing"), field(&body, "topic"))
        .map_err(bad_request)?;
    let opening = field(&body, "text");
    if !opening.trim().is_empty() {
        post_message(&state.store, &room.task_id, &state.human, opening).map_err(bad_request)?;
    }
    Ok(Json(room_json(&room)))
}

async fn api_messages(
    State(state): State<Arc<ChatState>>,
    AxumPath(room): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult {
    let task = require_room(&state.store, &room).map_err(bad_request)?;
    let mut cursor = query.get("after").and_then(|after| after.parse::<i64>().ok()).unwrap_or(0);
    let mut messages = Vec::new();
    loop {
        let page = state
            .store
            .task_messages(&task.task_id, Some(CoordinationCursor(cursor)), 500)
            .map_err(storage)
            .map_err(bad_request)?;
        for message in page
            .messages
            .iter()
            .filter(|message| is_chat_kind(&message.kind))
        {
            messages.push(message_json(message));
        }
        match page.next_cursor {
            Some(next) => cursor = next.0,
            None => break,
        }
    }
    let mut value = room_json(&task);
    value["messages"] = Value::Array(messages);
    Ok(Json(value))
}

async fn api_post_message(
    State(state): State<Arc<ChatState>>,
    AxumPath(room): AxumPath<String>,
    Json(body): Json<Value>,
) -> ApiResult {
    let message = post_message(&state.store, &room, &state.human, field(&body, "text"))
        .map_err(bad_request)?;
    Ok(Json(message_json(&message)))
}

async fn api_close_room(
    State(state): State<Arc<ChatState>>,
    AxumPath(room): AxumPath<String>,
) -> ApiResult {
    let task = close_room(&state.store, &room, &state.human).map_err(bad_request)?;
    Ok(Json(room_json(&task)))
}

/// Serve the web chat until Ctrl-C.
pub(crate) async fn serve(state: ChatState, bind: SocketAddr) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(bind).await?;
    eprintln!("AgentPalace chat: http://{}", listener.local_addr()?);
    eprintln!("Press Ctrl-C to stop.");
    axum::serve(listener, router(state))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, CoordinationStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = CoordinationStore::new(dir.path().join("storage.sqlite3"));
        store.ensure_schema().unwrap();
        (dir, store)
    }

    fn wait(store: &CoordinationStore, agent: &str, after: Option<i64>, wake_all: bool) -> Value {
        wait_for_chat(
            store,
            &WaitOptions { agent, wings: Some(&["wing_demo".to_owned()]), after, wake_all },
            Duration::from_millis(5),
            Some(Duration::from_millis(30)),
        )
        .unwrap()
    }

    fn texts(delivery: &Value) -> Vec<String> {
        delivery["rooms"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|room| room["messages"].as_array().unwrap().iter())
            .filter(|message| message["kind"] != CHAT_STARTED_KIND)
            .map(|message| message["text"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn owner_line_wakes_an_agent_and_cursor_resumes_after_it() {
        let (_dir, store) = store();
        let room = create_room(&store, "dion", "demo", "Cursors").unwrap();
        assert_eq!(room.wing, "wing_demo");
        post_message(&store, &room.task_id, "dion", "How should paging work?").unwrap();

        let first = wait(&store, "claude", None, false);
        assert_eq!(first["timed_out"], false);
        assert_eq!(first["rooms"][0]["topic"], "Cursors");
        assert_eq!(texts(&first), ["How should paging work?"]);

        let cursor = first["cursor"].as_i64().unwrap();
        let quiet = wait(&store, "claude", Some(cursor), false);
        assert_eq!(quiet["timed_out"], true);
        assert_eq!(quiet["cursor"], cursor);
    }

    #[test]
    fn agent_chatter_is_held_back_until_a_line_needs_this_agent() {
        let (_dir, store) = store();
        let room = create_room(&store, "dion", "demo", "Loops").unwrap();
        let opening = post_message(&store, &room.task_id, "dion", "Thoughts?").unwrap();
        post_message(&store, &room.task_id, "claude", "Mine.").unwrap();
        post_message(&store, &room.task_id, "codex", "I disagree with the above.").unwrap();

        // Claude's own line and codex's unaddressed line do not wake claude...
        let quiet = wait(&store, "claude", Some(opening.sequence), false);
        assert_eq!(quiet["timed_out"], true);
        assert_eq!(quiet["cursor"], opening.sequence, "held-back lines must be re-read");

        // ...but a mention does, and the held-back lines arrive with it as context.
        post_message(&store, &room.task_id, "codex", "@Claude, what about retries?").unwrap();
        let woken = wait(&store, "claude", Some(opening.sequence), false);
        assert_eq!(
            texts(&woken),
            ["Mine.", "I disagree with the above.", "@Claude, what about retries?"]
        );

        // `wake_all` treats any line from someone else as a wake-up.
        let all = wait(&store, "gemini", Some(opening.sequence), true);
        assert_eq!(all["timed_out"], false);
    }

    #[test]
    fn a_cursor_file_starts_empty_and_keeps_the_latest_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("not-yet").join("claude.cursor");
        assert_eq!(read_cursor_file(&path).unwrap(), None);
        write_cursor_file(&path, 42).unwrap();
        assert_eq!(read_cursor_file(&path).unwrap(), Some(42));
        write_cursor_file(&path, 57).unwrap();
        assert_eq!(read_cursor_file(&path).unwrap(), Some(57));
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1, "no temporary file left");
        std::fs::write(&path, "not a number").unwrap();
        assert!(read_cursor_file(&path).unwrap_err().contains("does not hold a cursor"));
    }

    #[test]
    fn the_page_suggests_speakers_their_harnesses_and_everyone() {
        let (_dir, store) = store();
        let room = create_room(&store, "dion", "demo", "Names").unwrap();
        post_message(&store, &room.task_id, "dion", "hi").unwrap();
        post_message(&store, &room.task_id, "claude-agentpalace", "hello").unwrap();
        post_message(&store, &room.task_id, "antigravity-suns_apart", "hey").unwrap();
        post_message(&store, &room.task_id, "codex", "yo").unwrap();
        let elsewhere = create_room(&store, "dion", "other", "Elsewhere").unwrap();
        post_message(&store, &elsewhere.task_id, "gemini", "not in demo").unwrap();
        assert_eq!(
            mention_names(&store, "wing_demo", "dion").unwrap(),
            ["antigravity-suns_apart", "claude-agentpalace", "codex", "antigravity", "claude", "all", "everyone"]
        );
    }

    #[test]
    fn mentions_respect_name_boundaries() {
        assert!(mentions("hey @codex: look", "codex"));
        assert!(mentions("@ALL please weigh in", "codex"));
        assert!(!mentions("mail codex@example.test", "codex"));
        assert!(!mentions("@codex-mini only", "codex"));
    }

    #[test]
    fn a_harness_mention_reaches_each_of_its_sessions() {
        assert!(mentions("@claude thoughts?", "claude-suns_apart"));
        assert!(mentions("@Claude-Suns_Apart only you", "claude-suns_apart"));
        assert!(!mentions("@claude-agentpalace only you", "claude-suns_apart"));
        assert!(!mentions("@codex thoughts?", "claude-suns_apart"));
    }

    #[test]
    fn a_new_room_is_announced_before_anyone_speaks() {
        let (_dir, store) = store();
        let room = create_room(&store, "dion", "demo", "Quiet start").unwrap();
        let woken = wait(&store, "claude", None, false);
        assert_eq!(woken["timed_out"], false);
        assert_eq!(woken["rooms"][0]["room"], room.task_id.as_str());
        assert_eq!(woken["rooms"][0]["messages"][0]["kind"], CHAT_STARTED_KIND);
        assert_eq!(woken["rooms"][0]["messages"][0]["text"], "dion started \"Quiet start\"");
    }

    #[test]
    fn wing_names_that_differ_only_in_punctuation_are_listened_to_as_one() {
        let known: BTreeSet<String> = ["wing_suns_apart", "wing_sunsapart", "wing_demo"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(listening_wings("demo", &known).unwrap(), ["wing_demo"]);
        assert_eq!(listening_wings("wing_dem_o", &known).unwrap(), ["wing_demo"]);
        assert_eq!(
            listening_wings("wing_sunsapart", &known).unwrap(),
            ["wing_suns_apart", "wing_sunsapart"]
        );
        let unknown = listening_wings("wing_nowhere", &known).unwrap_err();
        assert!(unknown.contains("no wing `wing_nowhere`"), "{unknown}");

        // A wait on either spelling hears a chat in the other, and nothing from elsewhere.
        let (_dir, store) = store();
        let room = create_room(&store, "dion", "suns_apart", "PR 26").unwrap();
        create_room(&store, "dion", "demo", "Elsewhere").unwrap();
        let wings = listening_wings("wing_sunsapart", &known).unwrap();
        let woken = wait_for_chat(
            &store,
            &WaitOptions { agent: "codex", wings: Some(&wings), after: None, wake_all: false },
            Duration::from_millis(5),
            Some(Duration::from_millis(30)),
        )
        .unwrap();
        assert_eq!(woken["rooms"].as_array().unwrap().len(), 1);
        assert_eq!(woken["rooms"][0]["room"], room.task_id.as_str());
    }

    #[test]
    fn ended_and_foreign_rooms_are_ignored() {
        let (_dir, store) = store();
        let ended = create_room(&store, "dion", "demo", "Old").unwrap();
        post_message(&store, &ended.task_id, "dion", "stale").unwrap();
        close_room(&store, &ended.task_id, "dion").unwrap();
        close_room(&store, &ended.task_id, "dion").unwrap();
        let elsewhere = create_room(&store, "dion", "other", "Elsewhere").unwrap();
        post_message(&store, &elsewhere.task_id, "dion", "not for wing_demo").unwrap();

        assert_eq!(wait(&store, "claude", None, false)["timed_out"], true);
        assert_eq!(wait(&store, "claude", Some(0), false)["timed_out"], true);
        let notices = store
            .task_messages(&ended.task_id, None, 100)
            .unwrap()
            .messages
            .into_iter()
            .filter(|message| message.kind == CHAT_ENDED_KIND)
            .count();
        assert_eq!(notices, 1, "ending twice must not announce twice");
        assert!(post_message(&store, &ended.task_id, "claude", "late").unwrap_err().contains("ended"));
        assert_eq!(list_rooms(&store, Some("demo")).unwrap().len(), 1);
        assert_eq!(list_rooms(&store, None).unwrap().len(), 2);
    }

    #[test]
    fn ending_a_room_wakes_listeners_with_its_last_lines() {
        let (_dir, store) = store();
        let room = create_room(&store, "dion", "demo", "Wrap up").unwrap();
        let opening = post_message(&store, &room.task_id, "dion", "hello").unwrap();
        post_message(&store, &room.task_id, "codex", "one last thought").unwrap();
        close_room(&store, &room.task_id, "dion").unwrap();

        let woken = wait(&store, "claude", Some(opening.sequence), false);
        assert_eq!(woken["timed_out"], false);
        assert_eq!(woken["rooms"][0]["open"], false);
        assert_eq!(texts(&woken), ["one last thought", "dion ended the chat"]);
        assert_eq!(woken["rooms"][0]["messages"][1]["kind"], CHAT_ENDED_KIND);

        let cursor = woken["cursor"].as_i64().unwrap();
        assert_eq!(wait(&store, "claude", Some(cursor), false)["timed_out"], true);
    }

    #[test]
    fn a_delivery_holding_the_end_notice_reports_the_room_closed_whatever_the_task_says() {
        let (_dir, store) = store();
        let room = create_room(&store, "dion", "demo", "Race").unwrap();
        let opening = post_message(&store, &room.task_id, "dion", "hello").unwrap();
        // A notice on a task that still says pending: the notice wins.
        send_line(&store, &room.task_id, "dion", CHAT_ENDED_KIND, "dion ended the chat").unwrap();

        let woken = wait(&store, "claude", Some(opening.sequence), false);
        assert_eq!(woken["rooms"][0]["open"], false);
    }

    #[test]
    fn a_cursorless_listener_is_told_when_a_room_ends_while_it_waits() {
        let (_dir, store) = store();
        let writer = store.clone();
        let ender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            let room = create_room(&writer, "dion", "demo", "Brief").unwrap();
            close_room(&writer, &room.task_id, "dion").unwrap();
        });
        // The start notice may wake the listener before the room has ended; keep listening
        // from each cursor, as an agent would, until the end notice arrives.
        let mut after = None;
        let woken = loop {
            let woken = wait_for_chat(
                &store,
                &WaitOptions {
                    agent: "claude",
                    wings: Some(&["wing_demo".to_owned()]),
                    after,
                    wake_all: false,
                },
                Duration::from_millis(5),
                Some(Duration::from_secs(20)),
            )
            .unwrap();
            assert_eq!(woken["timed_out"], false);
            if texts(&woken).contains(&"dion ended the chat".to_owned()) {
                break woken;
            }
            after = woken["cursor"].as_i64();
        };
        ender.join().unwrap();
        assert_eq!(woken["rooms"][0]["open"], false);
    }

    #[test]
    fn a_reply_sent_with_the_general_message_tool_shape_is_a_chat_line() {
        let (_dir, store) = store();
        let room = create_room(&store, "dion", "demo", "MCP").unwrap();
        let opening = post_message(&store, &room.task_id, "dion", "hello").unwrap();
        // The fields an agent passes to `agentpalace_message_send`.
        for (key, payload) in [("k1", json!({ "text": "@claude from the tool" })), ("k2", json!("bare"))] {
            store
                .send_message(&NewMessage {
                    task_id: room.task_id.clone(),
                    sender: "codex".into(),
                    recipient: CHAT_RECIPIENT.into(),
                    kind: CHAT_KIND.into(),
                    payload,
                    idempotency_key: key.into(),
                    envelope_version: 1,
                })
                .unwrap();
        }
        let woken = wait(&store, "claude", Some(opening.sequence), false);
        assert_eq!(texts(&woken), ["@claude from the tool", "bare"]);
    }

    #[test]
    fn ordinary_tasks_are_not_chat_rooms() {
        let (_dir, store) = store();
        let task = store
            .create_task(&NewTask {
                title: "real work".into(),
                description: String::new(),
                created_by: "dion".into(),
                wing: "demo".into(),
                idempotency_key: "work-1".into(),
                parent_id: None,
                dependencies: Vec::new(),
                budget: None,
                expires_at: None,
            })
            .unwrap();
        assert!(post_message(&store, &task.task_id, "claude", "hi").is_err());
        assert!(close_room(&store, &task.task_id, "dion").is_err());
        assert!(list_rooms(&store, None).unwrap().is_empty());
    }

    #[test]
    fn only_loopback_binds_and_hosts_are_accepted() {
        assert!(require_loopback("127.0.0.1:8766".parse().unwrap()).is_ok());
        assert!(require_loopback("[::1]:8766".parse().unwrap()).is_ok());
        assert!(require_loopback("0.0.0.0:8766".parse().unwrap()).is_err());
        assert!(host_is_loopback("127.0.0.1:8766"));
        assert!(host_is_loopback("localhost:8766"));
        assert!(host_is_loopback("[::1]:8766"));
        assert!(!host_is_loopback("evil.example:8766"));
        assert!(!host_is_loopback(""));
    }

    #[test]
    fn web_chat_round_trip_over_http() {
        let (_dir, store) = store();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let app = router(ChatState::new(store.clone(), "dion".into(), vec!["wing_notes".into()]));
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let http = reqwest::Client::new();

            let page = http.get(&base).send().await.unwrap().text().await.unwrap();
            assert!(page.contains("AgentPalace chat"));

            let room: Value = http
                .post(format!("{base}/api/rooms"))
                .json(&json!({ "wing": "demo", "topic": "HTTP", "text": "hello agents" }))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let id = room["room"].as_str().unwrap().to_owned();

            let state: Value =
                http.get(format!("{base}/api/state")).send().await.unwrap().json().await.unwrap();
            assert_eq!(state["human"], "dion");
            assert_eq!(state["wings"], json!(["wing_demo", "wing_notes"]));

            post_message(&store, &id, "codex", "hello dion").unwrap();
            let transcript: Value = http
                .get(format!("{base}/api/rooms/{id}/messages?after=0"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(transcript["messages"][0]["kind"], CHAT_STARTED_KIND);
            assert_eq!(transcript["messages"][1]["text"], "hello agents");
            assert_eq!(transcript["messages"][2]["text"], "hello dion");

            let forged = http
                .post(format!("{base}/api/rooms/{id}/messages"))
                .header("Origin", "http://evil.example")
                .json(&json!({ "text": "cross-site" }))
                .send()
                .await
                .unwrap();
            assert_eq!(forged.status(), StatusCode::FORBIDDEN);

            let closed: Value = http
                .post(format!("{base}/api/rooms/{id}/close"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(closed["open"], false);
        });
    }
}
