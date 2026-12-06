//! The tool catalog and its dispatch.
//!
//! Every tool is a thin composition of engine reads/writes from
//! [`CodeGraff`]; the only logic that lives here is argument resolution (chat
//! by prefix, project by path), sender attribution, and the "how do I
//! deliver a message to a chat in this state" choice the composer makes
//! for humans.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use harness_doc::SessionCommandPayload;
use harness_proto::{
    Chat, ChatConfig, HarnessId, ReasoningLevel, RunRequest, SandboxLevel, Session, SessionStatus,
    Space, UserInputAnswer,
};
use serde::{Deserialize, Serialize, Serializer, ser::SerializeMap};
use serde_json::{Value, json};

use crate::transcript::{RenderOptions, RenderedMessage, render_entries};
use crate::turn_replies::{REPLIES_TRUNCATED_NOTE, turn_replies};

mod bots;
mod graff_peer;
mod peer_messages;
mod relay_ledger;
mod rooms;
use crate::harness::{Harness, HarnessInfo, TurnOutcome, session_for, short};

/// Default and ceiling for the blocking waits.
const DEFAULT_WAIT: Duration = Duration::from_secs(600);
const MAX_WAIT: Duration = Duration::from_secs(3600);
/// A chat caller receives the recipient's reply asynchronously (see
/// `attribute`), so its waits are status snapshots, never blocking tool calls.
/// Attached to a chat caller's timed-out wait so it ends its turn rather than
/// waiting again.
const CHAT_WAIT_NOTE: &str = "The chat is still working. Its reply arrives in your chat as a \
    [Message from Harness chat …] message, so end your turn now instead of waiting again.";
/// A session row older than this is not trusted to still be working
/// (the UI's staleness window): a crashed host must not read as busy forever.
const SESSION_STALE: chrono::Duration = chrono::Duration::seconds(45);

#[derive(Debug, Clone)]
pub struct ToolDef {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

fn is_read_only_tool(name: &str) -> bool {
    matches!(
        name,
        "whoami"
            | "list_devices"
            | "list_projects"
            | "list_harnesses"
            | "list_models"
            | "list_chats"
            | "get_chat"
            | "read_chat"
            | "list_rooms"
            | "room_inbox"
            | "list_bots"
    )
}

impl Serialize for ToolDef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let ro = is_read_only_tool(self.name);
        let mut map = serializer.serialize_map(Some(if ro { 4 } else { 3 }))?;
        map.serialize_entry("name", self.name)?;
        map.serialize_entry("description", self.description)?;
        map.serialize_entry("inputSchema", &self.input_schema)?;
        if ro {
            map.serialize_entry("annotations", &json!({ "readOnlyHint": true }))?;
        }
        map.end()
    }
}

pub struct Tools {
    harness: Arc<Harness>,
    peer: Arc<dyn graff_peer::PeerSend>,
    relay: relay_ledger::RelayLedger,
    bots: Arc<dyn bots::BotCli>,
    settings_dir: Option<PathBuf>,
}

fn default_settings_dir() -> Option<PathBuf> {
    for key in ["HARNESS_DATA_DIR", "DATA_DIR"] {
        if let Some(dir) = std::env::var_os(key).filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(dir));
        }
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| Path::new(&home).join(".harness"))
}

fn read_design_before_after_setting(dir: Option<&Path>) -> bool {
    let Some(dir) = dir else {
        return true;
    };
    for name in ["nano-ui-settings.json", "ui-settings.json"] {
        let Ok(raw) = std::fs::read_to_string(dir.join(name)) else {
            continue;
        };
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(enabled) = obj.get("designBeforeAfterEnabled").and_then(Value::as_bool) {
            return enabled;
        }
    }
    true
}

fn chat_key_schema(extra: Value) -> Value {
    let mut properties = json!({
        "chat": {
            "type": "string",
            "description": "Chat id, unique id prefix, or exact title."
        }
    });
    if let (Some(base), Some(more)) = (properties.as_object_mut(), extra.as_object()) {
        for (k, v) in more {
            base.insert(k.clone(), v.clone());
        }
    }
    json!({ "type": "object", "properties": properties, "required": ["chat"] })
}

fn catalog() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "whoami",
            description: "Which chat and device this server speaks for, plus the engine's workspace mode. Call this first when you need to know your own chat id.",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
        ToolDef {
            name: "list_devices",
            description: "Devices in this workspace (the local engine's device is flagged). Chats and projects are hosted on a device.",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
        ToolDef {
            name: "list_projects",
            description: "Projects: a folder on a device. Each chat belongs to one project, which fixes its host device and working directory.",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
        ToolDef {
            name: "list_harnesses",
            description: "Agent harnesses (claude-code, codex, cursor, …) and whether each is available on this device.",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
        ToolDef {
            name: "list_models",
            description: "Models a harness offers on this device. Model ids are harness-specific strings; pass one to create_chat.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "harness": { "type": "string", "description": "CodeGraff id, e.g. claude-code or codex." }
                },
                "required": ["harness"]
            }),
        },
        ToolDef {
            name: "list_chats",
            description: "Chats with their project, host device, harness/model, live status, and last activity. Newest activity first.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Only chats in this project (id, path, or name)." },
                    "device": { "type": "string", "description": "Only chats hosted on this device (id or name)." },
                    "include_archived": { "type": "boolean", "default": false },
                    "parent": { "type": "string", "description": "Only chats created by this chat (id, prefix, or title) — e.g. your own id to list the chats you spawned." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 50 }
                }
            }),
        },
        ToolDef {
            name: "get_chat",
            description: "One chat's metadata, live status, and any question its agent is currently blocked on.",
            input_schema: chat_key_schema(json!({})),
        },
        ToolDef {
            name: "create_chat",
            description: "Create a chat in a project (or project-less on a device) with a harness and model. The new chat records your chat as its parent (parentChatId). Optionally send a first prompt and wait for the reply. Returns the new chat id.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project id, path, or name. Required unless device is given." },
                    "device": { "type": "string", "description": "Host device (id or name) for a project-less chat; defaults to this device." },
                    "parent": { "type": "string", "description": "Parent chat to record (id, prefix, or title). Defaults to the chat you are speaking from." },
                    "harness": { "type": "string", "description": "CodeGraff id (see list_harnesses). Defaults to claude-code when available." },
                    "model": { "type": "string", "description": "Model id from list_models. Omit for the harness default." },
                    "reasoning": { "type": "string", "description": "Reasoning level the model supports (e.g. low, medium, high, max)." },
                    "sandbox": { "type": "string", "enum": ["read-only", "workspace-write", "danger-full-access"], "default": "workspace-write" },
                    "title": { "type": "string", "description": "Sidebar title. Otherwise the engine titles it from the first exchange." },
                    "branch": { "type": "string", "description": "Branch label to record on the chat." },
                    "cwd": { "type": "string", "description": "Working directory override (an existing worktree path). Defaults to the project folder." },
                    "prompt": { "type": "string", "description": "First message to send right away." },
                    "wait": { "type": "boolean", "default": false, "description": "With prompt: block until the first turn finishes and return the reply. From a chat, returns a status snapshot immediately; replies arrive asynchronously." },
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 3600, "default": 600 }
                }
            }),
        },
        ToolDef {
            name: "read_chat",
            description: "Read a chat's transcript as plain messages (newest window by default). Tool calls are summarized one per line.",
            input_schema: chat_key_schema(json!({
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 40, "description": "How many messages, counted from the newest." },
                "offset": { "type": "integer", "minimum": 0, "default": 0, "description": "Skip this many newest messages (paging backwards)." },
                "include_reasoning": { "type": "boolean", "default": false },
                "include_tools": { "type": "boolean", "default": true }
            })),
        },
        ToolDef {
            name: "send_message",
            description: "Send an actionable question, blocker, or final requested result to a chat, not acknowledgements or progress updates. Use unmentioned room posts for progress (they wake nobody). Messages are attributed to your chat; peer reply chains are bounded and another send is refused while your earlier message is queued. mode 'auto' starts an idle chat, steers when supported, reaches a working graff chat on this device through its peer inbox, otherwise queues. With wait=true, terminal callers wait for the reply; from a chat it returns a status snapshot, so end your turn rather than polling.",
            input_schema: chat_key_schema(json!({
                "text": { "type": "string" },
                "mode": { "type": "string", "enum": ["auto", "run", "steer", "queue"], "default": "auto" },
                "wait": { "type": "boolean", "default": false },
                "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 3600, "default": 600 }
            })),
        },
        ToolDef {
            name: "wait_for_turn",
            description: "Block until a chat is no longer working: returns completed, awaitingInput (answer with respond_to_input), errored, or timedOut, with the current turn's assistant replies (long ones trimmed to their end; get_chat has the rest). From a chat, returns a status snapshot immediately; replies arrive asynchronously.",
            input_schema: chat_key_schema(json!({
                "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 3600, "default": 600 }
            })),
        },
        ToolDef {
            name: "interrupt_chat",
            description: "Stop the chat's running turn.",
            input_schema: chat_key_schema(json!({})),
        },
        ToolDef {
            name: "dismiss_input",
            description: "Cancel a pending question without answering or granting approval. Stops only its originating turn; an orphaned question is dismissed without resuming it.",
            input_schema: chat_key_schema(json!({
                "request_id": { "type": "string", "description": "The pending request id. Defaults to the chat's current pending question." }
            })),
        },
        ToolDef {
            name: "respond_to_input",
            description: "Answer a question the chat's agent is blocked on (see get_chat / wait_for_turn pendingInput). Labels are the option strings, or free text for open questions.",
            input_schema: chat_key_schema(json!({
                "request_id": { "type": "string", "description": "The pending request id. Defaults to the chat's current pending question." },
                "answers": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "question_id": { "type": "string" },
                            "labels": { "type": "array", "items": { "type": "string" } }
                        },
                        "required": ["question_id", "labels"]
                    }
                }
            })),
        },
        ToolDef {
            name: "rename_chat",
            description: "Set a chat's sidebar title, for example after its task changed. It replaces the generated title, and the engine won't retitle the chat afterwards.",
            input_schema: {
                let mut schema = chat_key_schema(json!({
                    "title": { "type": "string", "minLength": 1, "maxLength": 200 }
                }));
                schema["required"] = json!(["chat", "title"]);
                schema
            },
        },
        ToolDef {
            name: "archive_chat",
            description: "Archive a chat (hide it from the active sidebar list); pass archived=false to restore. Use it to tidy up chats you created.",
            input_schema: chat_key_schema(json!({
                "archived": { "type": "boolean", "default": true }
            })),
        },
        ToolDef {
            name: "show_visual",
            description: "Publish a bounded native visual inline in this chat. Provide a short title and Luau source returning a render function, e.g. return function() return ui.text(\"Hello\") end. Native constructors: ui.column, row, text, stat, chart, button, toggle, slider, rule. No HTML, styling, files, or network. Setup and first render are validated in an isolated bounded runtime; source stays inline. This does not send a message or start another model run.",
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "title": { "type": "string", "minLength": 1, "maxLength": 200 },
                    "script": { "type": "string", "minLength": 1, "maxLength": 65536,
                        "description": "Luau source, nonblank, at most 64 KiB UTF-8. Initialize state in locals and return function() return <node> end. DSL: ui.column{nodes...}, ui.row{nodes...}, ui.text('text'), ui.stat{label='Count',value=42}, ui.chart{label='Trend',values={1,2},labels={'A','B'}}, ui.button{label='Add',onClick=function() ... end}, ui.toggle{label='Enabled',value=false,onChange=function(value) ... end}, ui.slider{label='Target',value=3,min=0,max=10,onChange=function(value) ... end}, ui.rule{}. Only these properties; no CSS/style/HTML or external assets. Callbacks update locals; host re-renders without model calls. State is temporary and resets on reopen/eviction. Dense arrays and finite numbers only. Per render: 512 nodes, depth 24, 8 KiB total text, 256 chart values. Runtime: 16 MiB, 20 ms per setup/render/event. Keep handlers small; first-render validation does not test all interactions. Use clear labels, units and data provenance; label synthetic estimates. Mobile shows a title-only desktop notice." }
                },
                "required": ["title", "script"]
            }),
        },
        ToolDef {
            name: "show_image",
            description: "Display an existing screenshot or raster image inline in this chat for the user to inspect. The file must be inside the active chat workspace and within the image size limit. This attaches a copy; it does not capture the screen, generate an image, send a message, or start another model run.",
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 4096,
                        "description": "Image file path, relative to the active workspace or an absolute path within it."
                    },
                    "caption": {
                        "type": "string",
                        "maxLength": 200,
                        "description": "Optional short label for the image preview."
                    }
                },
                "required": ["path"]
            }),
        },
        ToolDef {
            name: "show_before_after",
            description: "Display a paired Before and After design comparison card inline in this chat when you change UI, layout, or styling. Both image files must live inside the active chat workspace.",
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "before_path": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 4096,
                        "description": "Before screenshot path, relative to the active workspace or an absolute path within it."
                    },
                    "after_path": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 4096,
                        "description": "After screenshot path, relative to the active workspace or an absolute path within it."
                    },
                    "caption": {
                        "type": "string",
                        "maxLength": 160,
                        "description": "Optional short title describing what changed visually."
                    }
                },
                "required": ["before_path", "after_path"]
            }),
        },
    ]
}

// ---- argument shapes ---------------------------------------------------------

#[derive(Deserialize)]
struct ChatArgs {
    chat: String,
}

#[derive(Deserialize)]
struct ListModelsArgs {
    harness: String,
}

#[derive(Deserialize, Default)]
struct ListChatsArgs {
    project: Option<String>,
    device: Option<String>,
    #[serde(default)]
    include_archived: bool,
    parent: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize, Default)]
struct CreateChatArgs {
    project: Option<String>,
    device: Option<String>,
    parent: Option<String>,
    harness: Option<String>,
    model: Option<String>,
    reasoning: Option<String>,
    sandbox: Option<String>,
    title: Option<String>,
    branch: Option<String>,
    cwd: Option<String>,
    prompt: Option<String>,
    #[serde(default)]
    wait: bool,
    timeout_secs: Option<u64>,
}

#[derive(Deserialize)]
struct ReadChatArgs {
    chat: String,
    limit: Option<usize>,
    #[serde(default)]
    offset: usize,
    #[serde(default)]
    include_reasoning: bool,
    include_tools: Option<bool>,
}

#[derive(Deserialize)]
struct SendArgs {
    chat: String,
    text: String,
    mode: Option<String>,
    #[serde(default)]
    wait: bool,
    timeout_secs: Option<u64>,
}

#[derive(Deserialize)]
struct WaitArgs {
    chat: String,
    timeout_secs: Option<u64>,
}

#[derive(Deserialize)]
struct ArchiveArgs {
    chat: String,
    archived: Option<bool>,
}

#[derive(Deserialize)]
struct RenameArgs {
    chat: String,
    title: String,
}

#[derive(Deserialize)]
struct RespondArgs {
    chat: String,
    request_id: Option<String>,
    #[serde(default)]
    answers: Vec<AnswerArg>,
}

#[derive(Deserialize)]
struct AnswerArg {
    question_id: String,
    labels: Vec<String>,
}

/// `show_image` args: unknown fields (chat, id, targetDeviceId) are rejected —
/// the destination is always the injected origin chat, never caller-chosen.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShowImageArgs {
    path: String,
    caption: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShowBeforeAfterArgs {
    before_path: String,
    after_path: String,
    caption: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShowVisualArgs {
    title: String,
    script: String,
}

fn parse<T: serde::de::DeserializeOwned>(args: Value) -> Result<T, String> {
    serde_json::from_value(args).map_err(|e| format!("invalid arguments: {e}"))
}

fn wait_duration(secs: Option<u64>, from_chat: bool) -> Duration {
    if from_chat {
        return Duration::ZERO;
    }
    secs.map(Duration::from_secs)
        .unwrap_or(DEFAULT_WAIT)
        .min(MAX_WAIT)
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

fn parse_enum<T: serde::de::DeserializeOwned>(what: &str, raw: &str) -> Result<T, String> {
    serde_json::from_value(Value::String(raw.trim().to_owned()))
        .map_err(|_| format!("unknown {what}: {raw:?}"))
}

// ---- summaries ---------------------------------------------------------------

/// Live posture of one chat as the tools report it.
fn status_of(session: Option<&Session>) -> (String, Option<i64>) {
    let Some(session) = session else {
        return ("idle".into(), None);
    };
    let age = chrono::Utc::now() - session.updated_at;
    let stale = age > SESSION_STALE;
    let label = match session.status {
        SessionStatus::Working if stale => "working (stale — host may be offline)",
        SessionStatus::Working => "working",
        SessionStatus::AwaitingInput => "awaitingInput",
        SessionStatus::Errored => "errored",
        SessionStatus::Idle => "idle",
    };
    (label.into(), Some(age.num_seconds().max(0)))
}

fn summarize_chat(chat: &Chat, spaces: &[Space], sessions: &[Session]) -> Value {
    let space = chat
        .space_id
        .as_deref()
        .and_then(|id| spaces.iter().find(|s| s.id == id));
    let session = session_for(sessions, chat);
    let (status, status_age) = status_of(session.as_ref());
    json!({
        "id": chat.id,
        "title": chat.title,
        "project": space.map(|s| json!({
            "id": s.id,
            "name": s.display_name(),
            "path": s.path,
        })),
        "deviceId": chat.device_id,
        "cwd": chat.cwd.clone().or_else(|| space.map(|s| s.path.clone())),
        "branch": chat.branch,
        "harness": chat.config.as_ref().map(|c| c.harness),
        "model": chat.config.as_ref().and_then(|c| c.model.clone()),
        "reasoning": chat.config.as_ref().and_then(|c| c.reasoning),
        "archived": chat.archived,
        "parentChatId": chat.parent_chat_id,
        "status": status,
        "statusAgeSecs": status_age,
        "lastMessageAt": chat.last_message_at,
        "lastMessagePreview": chat.last_message_preview,
        "createdAt": chat.created_at,
    })
}

fn last_pending_input(messages: &[RenderedMessage]) -> Option<Value> {
    messages.iter().rev().find_map(|m| m.pending_input.clone())
}

// ---- dispatch ----------------------------------------------------------------

impl Tools {
    pub fn new(harness: Arc<Harness>) -> Self {
        Self {
            harness,
            peer: Arc::new(graff_peer::GraffCli),
            relay: relay_ledger::RelayLedger::on_device(),
            bots: Arc::new(bots::GraffBots::default()),
            settings_dir: default_settings_dir(),
        }
    }

    pub fn from_chat_context(&self) -> bool {
        self.from_chat()
    }

    pub fn design_before_after_enabled(&self) -> bool {
        read_design_before_after_setting(self.settings_dir.as_deref())
    }

    pub fn list(&self) -> Vec<ToolDef> {
        let mut tools = catalog();
        let before_after_on = self.design_before_after_enabled();
        if self.harness.origin().chat_id.is_none() {
            // Without an injected origin chat there is no destination to
            // publish into; hide rather than offer an arbitrary selector.
            tools.retain(|t| !matches!(t.name, "show_image" | "show_before_after" | "show_visual"));
        } else if !before_after_on {
            tools.retain(|t| t.name != "show_before_after");
        }
        tools.extend(rooms::catalog());
        tools.extend(bots::catalog());
        tools
    }

    pub fn has(&self, name: &str) -> bool {
        catalog().iter().any(|t| t.name == name) || rooms::handles(name) || bots::handles(name)
    }

    /// `Ok` is the tool's structured result; `Err` is a message the model
    /// should read (surfaced as `isError`, never as a protocol error).
    pub async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        let result = match name {
            "whoami" => self.whoami().await,
            "list_devices" => self.list_devices().await,
            "list_projects" => self.list_projects().await,
            "list_harnesses" => self.list_harnesses().await,
            "list_models" => self.list_models(parse(args)?).await,
            "list_chats" => self.list_chats(parse(args)?).await,
            "get_chat" => self.get_chat(parse(args)?).await,
            "create_chat" => self.create_chat(parse(args)?).await,
            "read_chat" => self.read_chat(parse(args)?).await,
            "send_message" => self.send_message(parse(args)?).await,
            "wait_for_turn" => self.wait_for_turn(parse(args)?).await,
            "interrupt_chat" => self.interrupt_chat(parse(args)?).await,
            "respond_to_input" => self.respond_to_input(parse(args)?).await,
            "dismiss_input" => self.dismiss_input(parse(args)?).await,
            "rename_chat" => self.rename_chat(parse(args)?).await,
            "archive_chat" => self.archive_chat(parse(args)?).await,
            "show_image" => self.show_image(parse(args)?).await,
            "show_before_after" => self.show_before_after(parse(args)?).await,
            "show_visual" => self.show_visual(parse(args)?).await,
            other if rooms::handles(other) => return self.call_room_tool(other, args).await,
            other if bots::handles(other) => return self.call_bot_tool(other, args).await,
            other => return Err(format!("unknown tool: {other}")),
        };
        result.map_err(|e| e.to_string())
    }

    async fn whoami(&self) -> anyhow::Result<Value> {
        let origin = self.harness.origin().clone();
        let local_device = self.harness.local_device_id().await?;
        let engine = self.harness.engine_info().await.unwrap_or(Value::Null);
        let chat = match origin.chat_id.as_deref() {
            Some(id) => match self.harness.resolve_chat(id).await {
                Ok(chat) => {
                    let (spaces, sessions) =
                        tokio::try_join!(self.harness.spaces(), self.harness.sessions())?;
                    summarize_chat(&chat, &spaces, &sessions)
                }
                Err(_) => json!({ "id": id }),
            },
            None => Value::Null,
        };
        Ok(json!({
            "chat": chat,
            "originDeviceId": origin.device_id,
            "localDeviceId": local_device,
            "workspaceScope": engine.get("workspaceScope").cloned().unwrap_or(Value::Null),
            "note": if origin.chat_id.is_some() {
                "Messages you send are attributed to this chat; it cannot message itself."
            } else {
                "Not running inside a chat: messages are sent without attribution."
            },
        }))
    }

    async fn list_devices(&self) -> anyhow::Result<Value> {
        let (devices, local) =
            tokio::try_join!(self.harness.devices(), self.harness.local_device_id())?;
        Ok(json!({
            "devices": devices.iter().map(|d| json!({
                "id": d.id,
                "name": d.name,
                "platform": d.platform,
                "local": d.id == local,
                "lastSeenAt": d.last_seen_at,
                "version": d.version,
            })).collect::<Vec<_>>()
        }))
    }

    async fn list_projects(&self) -> anyhow::Result<Value> {
        let (spaces, devices) = tokio::try_join!(self.harness.spaces(), self.harness.devices())?;
        let device_name = |id: &str| devices.iter().find(|d| d.id == id).map(|d| d.name.clone());
        Ok(json!({
            "projects": spaces.iter().map(|s| json!({
                "id": s.id,
                "name": s.display_name(),
                "path": s.path,
                "deviceId": s.device_id,
                "deviceName": device_name(&s.device_id),
                "git": s.git_detected,
            })).collect::<Vec<_>>()
        }))
    }

    async fn list_harnesses(&self) -> anyhow::Result<Value> {
        let harnesses = self.harness.harnesses().await?;
        Ok(json!({
            "harnesses": harnesses.iter().map(|h| json!({
                "id": h.id,
                "name": h.name,
                "available": h.available(),
                "installed": h.installed,
                "steersMidTurn": h.steers_mid_turn(),
                "reasoningLevels": h.reasoning_levels,
            })).collect::<Vec<_>>()
        }))
    }

    async fn list_models(&self, args: ListModelsArgs) -> anyhow::Result<Value> {
        let harness: HarnessId =
            parse_enum("harness", &args.harness).map_err(anyhow::Error::msg)?;
        let models = self.harness.models(harness).await?;
        Ok(json!({
            "harness": harness,
            "models": models.iter().map(|m| json!({
                "id": m.id,
                "label": m.label,
                "description": m.description,
                "reasoningLevels": m.reasoning_levels,
            })).collect::<Vec<_>>()
        }))
    }

    async fn list_chats(&self, args: ListChatsArgs) -> anyhow::Result<Value> {
        let (mut chats, spaces, sessions) = tokio::try_join!(
            self.harness.chats(),
            self.harness.spaces(),
            self.harness.sessions()
        )?;
        if let Some(project) = args.project.as_deref() {
            let space = self.harness.resolve_space(project).await?;
            chats.retain(|c| c.space_id.as_deref() == Some(space.id.as_str()));
        }
        if args.device.is_some() {
            let device = self
                .harness
                .resolve_device_id(args.device.as_deref())
                .await?;
            chats.retain(|c| c.device_id == device);
        }
        if !args.include_archived {
            chats.retain(|c| !c.archived);
        }
        if let Some(parent) = args.parent.as_deref() {
            let parent = self.harness.resolve_chat(parent).await?;
            chats.retain(|c| c.parent_chat_id.as_deref() == Some(parent.id.as_str()));
        }
        chats.sort_by(|a, b| {
            let a_at = a.last_message_at.unwrap_or(a.created_at);
            let b_at = b.last_message_at.unwrap_or(b.created_at);
            b_at.cmp(&a_at)
        });
        let total = chats.len();
        let limit = args.limit.unwrap_or(50).clamp(1, 500);
        Ok(json!({
            "total": total,
            "chats": chats.iter().take(limit)
                .map(|c| summarize_chat(c, &spaces, &sessions))
                .collect::<Vec<_>>()
        }))
    }

    async fn get_chat(&self, args: ChatArgs) -> anyhow::Result<Value> {
        let chat = self.harness.resolve_chat(&args.chat).await?;
        let (spaces, sessions, entries) = tokio::try_join!(
            self.harness.spaces(),
            self.harness.sessions(),
            self.harness.transcript(&chat.id)
        )?;
        let rendered = render_entries(&entries, RenderOptions::default());
        let mut summary = summarize_chat(&chat, &spaces, &sessions);
        summary["messageCount"] = json!(rendered.len());
        summary["pendingInput"] = last_pending_input(&rendered).unwrap_or(Value::Null);
        summary["lastMessage"] = rendered.last().map(|m| json!(m)).unwrap_or(Value::Null);
        Ok(summary)
    }

    async fn create_chat(&self, args: CreateChatArgs) -> anyhow::Result<Value> {
        let harnesses = self.harness.harnesses().await?;
        let harness = match args.harness.as_deref() {
            Some(raw) => {
                let id: HarnessId = parse_enum("harness", raw).map_err(anyhow::Error::msg)?;
                if let Some(info) = harnesses.iter().find(|h| h.id == id)
                    && !info.available()
                {
                    anyhow::bail!(
                        "harness {raw} is not available on this device (see list_harnesses)"
                    );
                }
                id
            }
            None => default_harness(&harnesses)?,
        };
        if let Some(model) = args.model.as_deref()
            && let Ok(models) = self.harness.models(harness).await
            && !models.is_empty()
            && !models.iter().any(|m| m.id == model)
        {
            anyhow::bail!(
                "model {model:?} is not offered by {harness:?}; available: {}",
                models
                    .iter()
                    .map(|m| m.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let reasoning: Option<ReasoningLevel> = match args.reasoning.as_deref() {
            Some(raw) => Some(parse_enum("reasoning level", raw).map_err(anyhow::Error::msg)?),
            None => None,
        };
        let sandbox: SandboxLevel = match args.sandbox.as_deref() {
            Some(raw) => parse_enum("sandbox", raw).map_err(anyhow::Error::msg)?,
            None => SandboxLevel::WorkspaceWrite,
        };
        let config = ChatConfig {
            harness,
            model: args.model.clone(),
            reasoning,
            model_options: Default::default(),
            sandbox,
            chat_mode: false,
        };

        let (space, device_id) = match args.project.as_deref() {
            Some(project) => {
                let space = self.harness.resolve_space(project).await?;
                let device_id = space.device_id.clone();
                (Some(space), device_id)
            }
            None => (
                None,
                self.harness
                    .resolve_device_id(args.device.as_deref())
                    .await?,
            ),
        };

        // Parent: the explicit `parent` argument, else the chat this server
        // speaks for. Resolved so a prefix/title works and a typo fails loud.
        let parent_chat_id = match args
            .parent
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            Some(key) => Some(self.harness.resolve_chat(key).await?.id),
            None => self.harness.origin().chat_id.clone(),
        };

        let chat_id = uuid::Uuid::new_v4().to_string();
        let mut mutate = json!({
            "op": "createChat",
            "chatId": chat_id,
            "deviceId": device_id,
            "config": config,
        });
        if let Some(space) = &space {
            mutate["spaceId"] = json!(space.id);
        }
        if let Some(parent) = &parent_chat_id {
            mutate["parentChatId"] = json!(parent);
        }
        if let Some(branch) = args
            .branch
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty())
        {
            mutate["branch"] = json!(branch);
        }
        if let Some(cwd) = args.cwd.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
            mutate["cwd"] = json!(cwd);
        }
        self.harness.mutate(mutate).await?;
        if let Some(title) = args
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            self.harness
                .mutate(json!({ "op": "renameChat", "chatId": chat_id, "title": title }))
                .await?;
        }

        let mut result = json!({
            "chatId": chat_id,
            "deviceId": device_id,
            "project": space.as_ref().map(|s| json!({ "id": s.id, "name": s.display_name(), "path": s.path })),
            "harness": harness,
            "model": args.model,
            "reasoning": reasoning,
            "title": args.title,
            "parentChatId": parent_chat_id,
        });
        if let Some(prompt) = args.prompt.filter(|p| !p.trim().is_empty()) {
            // The row may not have folded into WatchChats yet; build the
            // chat locally from what we just wrote rather than re-reading.
            let chat = Chat {
                last_prompt_at: None,
                id: chat_id.clone(),
                device_id: device_id.clone(),
                title: args.title.clone(),
                archived: false,
                cwd: args.cwd.clone(),
                branch: args.branch.clone(),
                checkout_id: None,
                source_context: None,
                config: Some(config),
                last_message_preview: None,
                last_message_at: None,
                created_at: chrono::Utc::now(),
                harness_session_id: None,
                harness_session_cwd: None,
                parent_chat_id: parent_chat_id.clone(),
                space_id: space.as_ref().map(|s| s.id.clone()),
                last_seen_at: None,
                room_gen: None,
                source_context_unavailable_at: None,
            };
            let sent = self
                .deliver(&chat, space.as_ref(), &harnesses, None, prompt, "run")
                .await?;
            result["sent"] = sent;
            if args.wait {
                result["turn"] = self
                    .await_turn(
                        &chat,
                        None,
                        true,
                        self.wait_limit(args.timeout_secs),
                        now_millis(),
                    )
                    .await?;
            }
        }
        Ok(result)
    }

    async fn read_chat(&self, args: ReadChatArgs) -> anyhow::Result<Value> {
        let chat = self.harness.resolve_chat(&args.chat).await?;
        let entries = self.harness.transcript(&chat.id).await?;
        let rendered = render_entries(
            &entries,
            RenderOptions {
                include_reasoning: args.include_reasoning,
                include_tools: args.include_tools.unwrap_or(true),
            },
        );
        let total = rendered.len();
        let limit = args.limit.unwrap_or(40).clamp(1, 500);
        let end = total.saturating_sub(args.offset);
        let start = end.saturating_sub(limit);
        let window = &rendered[start..end];
        Ok(json!({
            "chatId": chat.id,
            "title": chat.title,
            "total": total,
            "returned": window.len(),
            "olderRemaining": start,
            "newerSkipped": total - end,
            "pendingInput": last_pending_input(&rendered),
            "messages": window,
        }))
    }

    async fn send_message(&self, args: SendArgs) -> anyhow::Result<Value> {
        let text = args.text.trim();
        if text.is_empty() {
            anyhow::bail!("text is empty");
        }
        let chat = self.harness.resolve_chat(&args.chat).await?;
        if self.harness.origin().chat_id.as_deref() == Some(chat.id.as_str()) {
            anyhow::bail!(
                "refusing to send a message to your own chat ({})",
                short(&chat.id)
            );
        }
        // Archived chats are out of the active collaboration set (#498). The
        // engine refuses the delivery too; this answers before any send.
        if chat.archived && self.from_chat() {
            anyhow::bail!(
                "no message was sent to chat {}: {}",
                short(&chat.id),
                harness_proto::peer_mail::ARCHIVED_REFUSAL
            );
        }
        let (spaces, sessions, harnesses) = tokio::try_join!(
            self.harness.spaces(),
            self.harness.sessions(),
            self.harness.harnesses()
        )?;
        let space = chat
            .space_id
            .as_deref()
            .and_then(|id| spaces.iter().find(|s| s.id == id));
        let baseline = session_for(&sessions, &chat);
        let mode = args.mode.as_deref().unwrap_or("auto");
        let sent_at = now_millis();
        let body = self.attribute(&chat, text).await?;
        if let Some(origin) = self.harness.origin().chat_id.as_deref() {
            let queue = self
                .harness
                .snapshot(
                    harness_rpc::methods::WATCH_QUEUE,
                    json!({ "chatId": chat.id }),
                )
                .await?;
            let items = queue
                .get("items")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow::anyhow!("WatchQueue: unexpected shape"))?;
            if items.iter().any(|item| {
                item.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| peer_messages::from_sender(text, origin))
            }) {
                anyhow::bail!(
                    "your earlier message is still queued in chat {}; no new message was sent. \
                     Do not retry or send acknowledgements/progress; use an unmentioned room post \
                     for progress and leave the pending question for the human",
                    short(&chat.id)
                );
            }
        }
        let mut result = json!({
            "chatId": chat.id,
            "title": chat.title,
        });
        result["sent"] = self
            .deliver(&chat, space, &harnesses, baseline.as_ref(), body, mode)
            .await?;
        if args.wait {
            result["turn"] = self
                .await_turn(
                    &chat,
                    baseline.as_ref(),
                    true,
                    self.wait_limit(args.timeout_secs),
                    sent_at,
                )
                .await?;
        }
        Ok(result)
    }

    async fn wait_for_turn(&self, args: WaitArgs) -> anyhow::Result<Value> {
        let chat = self.harness.resolve_chat(&args.chat).await?;
        let turn = self
            .await_turn(&chat, None, false, self.wait_limit(args.timeout_secs), 0)
            .await?;
        Ok(json!({ "chatId": chat.id, "title": chat.title, "turn": turn }))
    }

    async fn rename_chat(&self, args: RenameArgs) -> anyhow::Result<Value> {
        let title = args.title.trim();
        if title.is_empty() {
            anyhow::bail!("rename_chat needs a nonblank title");
        }
        let chat = self.harness.resolve_chat(&args.chat).await?;
        self.harness
            .mutate(json!({ "op": "renameChat", "chatId": chat.id, "title": title }))
            .await?;
        Ok(json!({ "chatId": chat.id, "previousTitle": chat.title, "title": title }))
    }

    async fn archive_chat(&self, args: ArchiveArgs) -> anyhow::Result<Value> {
        let chat = self.harness.resolve_chat(&args.chat).await?;
        let archived = args.archived.unwrap_or(true);
        self.harness
            .mutate(json!({ "op": "setChatArchived", "chatId": chat.id, "archived": archived }))
            .await?;
        Ok(json!({ "chatId": chat.id, "title": chat.title, "archived": archived }))
    }

    async fn interrupt_chat(&self, args: ChatArgs) -> anyhow::Result<Value> {
        let chat = self.harness.resolve_chat(&args.chat).await?;
        let command_id = self
            .harness
            .queue_command(&chat.id, &SessionCommandPayload::Interrupt {})
            .await?;
        Ok(json!({ "chatId": chat.id, "commandId": command_id }))
    }

    async fn dismiss_input(&self, args: RespondArgs) -> anyhow::Result<Value> {
        let chat = self.harness.resolve_chat(&args.chat).await?;
        if !args.answers.is_empty() {
            anyhow::bail!("dismiss_input never accepts answers");
        }
        let request_id = match args.request_id {
            Some(id) => id,
            None => {
                let entries = self.harness.transcript(&chat.id).await?;
                let rendered = render_entries(&entries, RenderOptions::default());
                last_pending_input(&rendered)
                    .and_then(|p| {
                        p.get("requestId")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!("chat {} has no pending question", short(&chat.id))
                    })?
            }
        };
        let command_id = self
            .harness
            .queue_command(
                &chat.id,
                &SessionCommandPayload::DismissInput {
                    request_id: request_id.clone(),
                },
            )
            .await?;
        Ok(json!({ "chatId": chat.id, "requestId": request_id, "commandId": command_id }))
    }

    async fn respond_to_input(&self, args: RespondArgs) -> anyhow::Result<Value> {
        let chat = self.harness.resolve_chat(&args.chat).await?;
        let request_id = match args.request_id {
            Some(id) => id,
            None => {
                let entries = self.harness.transcript(&chat.id).await?;
                let rendered = render_entries(&entries, RenderOptions::default());
                last_pending_input(&rendered)
                    .and_then(|p| {
                        p.get("requestId")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!("chat {} has no pending question", short(&chat.id))
                    })?
            }
        };
        if args.answers.is_empty() {
            anyhow::bail!("answers is empty");
        }
        let answers = args
            .answers
            .into_iter()
            .map(|a| UserInputAnswer {
                question_id: a.question_id,
                labels: a.labels,
            })
            .collect();
        let command_id = self
            .harness
            .queue_command(
                &chat.id,
                &SessionCommandPayload::RespondInput {
                    request_id: request_id.clone(),
                    answers,
                },
            )
            .await?;
        Ok(json!({ "chatId": chat.id, "requestId": request_id, "commandId": command_id }))
    }

    // ---- shared pieces -------------------------------------------------------

    /// Prefix the sender's identity when this server speaks for a chat, so
    /// the receiving agent (and the human reading that transcript) can tell
    /// an agent-to-agent message from a typed one.
    async fn attribute(&self, target: &Chat, text: &str) -> anyhow::Result<String> {
        let Some(origin_id) = self.harness.origin().chat_id.as_deref() else {
            return Ok(text.to_owned());
        };
        if origin_id == target.id {
            return Ok(text.to_owned());
        }
        let entries = self.harness.transcript(origin_id).await?;
        let rendered = render_entries(&entries, RenderOptions::default());
        // Peer-inbox mail is not in the transcript; the ledger carries its depth.
        let ledger = self.relay.inbound(origin_id, &rendered, now_millis());
        let inbound = peer_messages::inbound_depth(&rendered).max(ledger);
        let depth = peer_messages::checked_next(inbound)?;
        let title = match self.harness.resolve_chat(origin_id).await {
            Ok(chat) => chat.title,
            Err(_) => None,
        };
        let label = match title {
            Some(title) if !title.trim().is_empty() => {
                format!("{} ({})", title.trim(), short(origin_id))
            }
            _ => short(origin_id).to_owned(),
        };
        Ok(peer_messages::frame(&label, origin_id, depth, text))
    }

    /// Pick and perform the delivery the composer would.
    async fn deliver(
        &self,
        chat: &Chat,
        space: Option<&Space>,
        harnesses: &[HarnessInfo],
        session: Option<&Session>,
        text: String,
        mode: &str,
    ) -> anyhow::Result<Value> {
        let harness = chat
            .config
            .as_ref()
            .map(|c| c.harness)
            .map_or_else(|| default_harness(harnesses), Ok)?;
        let info = harnesses.iter().find(|h| h.id == harness);
        let (status, _) = status_of(session);
        let live = session
            .map(|s| {
                let stale = chrono::Utc::now() - s.updated_at > SESSION_STALE;
                if stale && s.status == SessionStatus::Working {
                    SessionStatus::Idle
                } else {
                    s.status
                }
            })
            .unwrap_or(SessionStatus::Idle);
        let steers = info.is_some_and(HarnessInfo::steers_mid_turn);
        // A working graff chat here reads its own peer inbox mid-turn; the
        // prompt queue would hold this until the whole turn ends (#1803).
        let peer_to = if mode == "auto" && live == SessionStatus::Working && !steers {
            self.graff_peer_target(chat, harness, session).await
        } else {
            None
        };
        let mut chosen = match mode {
            "auto" => match live {
                SessionStatus::Idle | SessionStatus::Errored => "run",
                SessionStatus::Working => {
                    if steers {
                        "steer"
                    } else if peer_to.is_some() {
                        "peer"
                    } else {
                        "queue"
                    }
                }
                SessionStatus::AwaitingInput => anyhow::bail!(
                    "chat {} is waiting for an answer; use respond_to_input (or mode 'queue' to hold this message for after the turn)",
                    short(&chat.id)
                ),
            },
            "run" | "steer" | "queue" => mode,
            other => anyhow::bail!("unknown mode {other:?}; expected auto, run, steer, or queue"),
        };
        let mut fallback = None;
        let id = match chosen {
            "run" => {
                let config = chat.config.clone();
                let cwd = chat
                    .cwd
                    .clone()
                    .or_else(|| space.map(|s| s.path.clone()))
                    .unwrap_or_else(|| "~".into());
                let request = RunRequest {
                    turn_origin: harness_proto::TurnOrigin::Peer,
                    prompt: text,
                    harness: Some(harness),
                    model: config.as_ref().and_then(|c| c.model.clone()),
                    reasoning: config.as_ref().and_then(|c| c.reasoning),
                    model_options: config
                        .as_ref()
                        .map(|c| c.model_options.clone())
                        .unwrap_or_default(),
                    cwd,
                    sandbox: config
                        .as_ref()
                        .map(|c| c.sandbox)
                        .unwrap_or(SandboxLevel::WorkspaceWrite),
                    auto_approve: false,
                    resume: None,
                    attachments: Vec::new(),
                    worktree: None,
                };
                self.harness
                    .queue_command(
                        &chat.id,
                        &SessionCommandPayload::Run {
                            request,
                            message_id: uuid::Uuid::new_v4().to_string(),
                        },
                    )
                    .await?
            }
            "steer" => {
                self.harness
                    .queue_command(
                        &chat.id,
                        &SessionCommandPayload::Steer {
                            turn_origin: harness_proto::TurnOrigin::Peer,
                            prompt: text,
                            message_id: Some(uuid::Uuid::new_v4().to_string()),
                        },
                    )
                    .await?
            }
            "peer" => {
                let to = peer_to.as_deref().unwrap_or_default();
                let origin = self.harness.origin().chat_id.as_deref();
                let from = match origin {
                    Some(origin) => format!("harness:{}", short(origin)),
                    None => "harness".to_owned(),
                };
                // Record the hop before sending: unrecorded, it would not count.
                let recorded = match origin {
                    Some(origin) => self.relay.record(
                        &chat.id,
                        peer_messages::relay_depth(&text),
                        Some(origin),
                        now_millis(),
                    ),
                    None => {
                        self.relay.clear(&chat.id);
                        Ok(())
                    }
                };
                let sent = match recorded {
                    Ok(()) => self.peer.send(&from, to, &text).await,
                    Err(err) => Err(err.context("relay depth not recorded")),
                };
                match sent {
                    Ok(detail) => {
                        return Ok(json!({
                            "delivery": "peer",
                            "id": to,
                            "detail": detail,
                            "chatStatusAtSend": status,
                        }));
                    }
                    // Explicit fallback: the queue still delivers at turn end.
                    Err(err) => {
                        chosen = "queue";
                        fallback = Some(format!("{err:#}"));
                        self.harness.queue_message(&chat.id, &text).await?
                    }
                }
            }
            _ => self.harness.queue_message(&chat.id, &text).await?,
        };
        let mut sent = json!({
            "delivery": chosen,
            "id": id,
            "chatStatusAtSend": status,
        });
        if let Some(reason) = fallback {
            sent["peerFallback"] = json!(reason);
        }
        Ok(sent)
    }

    /// The graff session id native peer mail can reach for `chat`, if any.
    async fn graff_peer_target(
        &self,
        chat: &Chat,
        harness: HarnessId,
        session: Option<&Session>,
    ) -> Option<String> {
        if harness != HarnessId::Graff {
            return None;
        }
        let local = match self.harness.origin().device_id.clone() {
            Some(id) => id,
            None => self.harness.local_device_id().await.ok()?,
        };
        graff_peer::target(chat, harness, session, &local).map(str::to_owned)
    }

    /// Wait, then report the outcome with the assistant replies of the turn
    /// being waited on (see [`turn_replies`]).
    async fn await_turn(
        &self,
        chat: &Chat,
        baseline: Option<&Session>,
        expect_turn: bool,
        timeout: Duration,
        since_millis: i64,
    ) -> anyhow::Result<Value> {
        let (outcome, session) = self
            .harness
            .wait_for_turn(chat, baseline, expect_turn, timeout)
            .await?;
        let entries = self.harness.transcript(&chat.id).await.unwrap_or_default();
        let rendered = render_entries(&entries, RenderOptions::default());
        let (replies, replies_truncated) = turn_replies(&entries, since_millis);
        let (status, _) = status_of(session.as_ref());
        let timed_out = outcome == TurnOutcome::TimedOut;
        let mut turn = json!({
            "outcome": outcome,
            "status": status,
            "timedOut": timed_out,
            "pendingInput": last_pending_input(&rendered),
            "replies": replies,
        });
        if replies_truncated {
            turn["repliesTruncated"] = json!(true);
            turn["repliesNote"] = json!(REPLIES_TRUNCATED_NOTE);
        }
        if timed_out && self.from_chat() {
            turn["note"] = json!(CHAT_WAIT_NOTE);
        }
        Ok(turn)
    }

    /// Publish an existing workspace image into the origin chat. The request
    /// id is minted per invocation (never caller-supplied), so the client's
    /// one reconnect retry re-sends the same id and dedupes to one image.
    async fn show_image(&self, args: ShowImageArgs) -> anyhow::Result<Value> {
        let chat_id = self.harness.origin().chat_id.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "show_image needs a chat context: this server is not running inside a chat"
            )
        })?;
        Self::validate_image_path("show_image path", &args.path)?;
        if args
            .caption
            .as_deref()
            .is_some_and(|c| c.chars().count() > 200)
        {
            anyhow::bail!("show_image caption is limited to 200 characters");
        }
        self.publish_image(&chat_id, &args.path, args.caption.as_deref())
            .await
    }

    async fn show_before_after(&self, args: ShowBeforeAfterArgs) -> anyhow::Result<Value> {
        let chat_id = self.harness.origin().chat_id.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "show_before_after needs a chat context: this server is not running inside a chat"
            )
        })?;
        if !self.design_before_after_enabled() {
            anyhow::bail!("show_before_after is disabled in Settings");
        }
        Self::validate_image_path("show_before_after before_path", &args.before_path)?;
        Self::validate_image_path("show_before_after after_path", &args.after_path)?;
        let caption = args
            .caption
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty());
        if caption.is_some_and(|c| c.chars().count() > 160) {
            anyhow::bail!("show_before_after caption is limited to 160 characters");
        }
        let (before_caption, after_caption) = match caption {
            Some(c) => (format!("Before: {c}"), format!("After: {c}")),
            None => ("Before".to_owned(), "After".to_owned()),
        };
        let before = self
            .publish_image(&chat_id, &args.before_path, Some(&before_caption))
            .await?;
        let after = self
            .publish_image(&chat_id, &args.after_path, Some(&after_caption))
            .await?;
        Ok(json!({
            "attached": true,
            "pair": true,
            "before": before,
            "after": after,
        }))
    }

    fn validate_image_path(label: &str, path: &str) -> anyhow::Result<()> {
        // Whitespace is legal in filenames — only a fully blank path fails;
        // the raw string forwards unchanged.
        if path.trim().is_empty() || path.chars().count() > 4096 {
            anyhow::bail!("{label} must be 1-4096 characters");
        }
        Ok(())
    }

    async fn publish_image(
        &self,
        chat_id: &str,
        path: &str,
        caption: Option<&str>,
    ) -> anyhow::Result<Value> {
        self.harness
            .call(
                harness_rpc::methods::SHOW_IMAGE,
                json!({
                    "chatId": chat_id,
                    "id": uuid::Uuid::new_v4().to_string(),
                    "path": path,
                    "caption": caption,
                }),
            )
            .await
    }

    async fn show_visual(&self, args: ShowVisualArgs) -> anyhow::Result<Value> {
        let chat_id = self.harness.origin().chat_id.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "show_visual needs a chat context: this server is not running inside a chat"
            )
        })?;
        harness_proto::visual::validate_visual(&args.title, &args.script)
            .map_err(anyhow::Error::msg)?;
        self.harness
            .call(
                harness_rpc::methods::SHOW_VISUAL,
                json!({
                    "chatId": chat_id,
                    "id": uuid::Uuid::new_v4().to_string(),
                    "title": args.title,
                    "script": args.script,
                }),
            )
            .await
    }

    /// Whether this server speaks for a chat (an agent-to-agent caller).
    fn from_chat(&self) -> bool {
        self.harness.origin().chat_id.is_some()
    }

    fn wait_limit(&self, secs: Option<u64>) -> Duration {
        wait_duration(secs, self.from_chat())
    }
}

/// claude-code when it is offered here, else the first available harness.
fn default_harness(harnesses: &[HarnessInfo]) -> anyhow::Result<HarnessId> {
    if harnesses.is_empty() {
        return Ok(HarnessId::ClaudeCode);
    }
    harnesses
        .iter()
        .find(|h| h.id == HarnessId::ClaudeCode && h.available())
        .or_else(|| {
            harnesses
                .iter()
                .find(|h| h.available() && h.id != HarnessId::Mock)
        })
        .map(|h| h.id)
        .ok_or_else(|| {
            anyhow::anyhow!("no harness is available on this device (see list_harnesses)")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::harness::Origin;
    use async_trait::async_trait;
    use futures::StreamExt;
    use harness_rpc::{RpcError, RpcReply, RpcService, memory_client, methods};
    use std::sync::Mutex;

    /// A fixed little workspace: one device, one project, one chat with a
    /// two-message transcript. Writes are recorded for assertions.
    #[derive(Default)]
    struct World {
        writes: Mutex<Vec<(String, Value)>>,
        queued: Mutex<Vec<Value>>,
        /// Chats and session rows a test adds to the fixed workspace.
        chats: Mutex<Vec<Value>>,
        sessions: Mutex<Vec<Value>>,
        /// Transcript entries by chat id, in place of the shared two-message one.
        transcripts: Mutex<std::collections::HashMap<String, Value>>,
        /// The engine's `BotsState`, for an engine that has the person's own bots.
        own_bots: Mutex<Option<Value>>,
    }

    fn stream(item: Value) -> RpcReply {
        RpcReply::Stream(futures::stream::iter(vec![item]).boxed())
    }

    #[async_trait]
    impl RpcService for World {
        async fn handle(&self, method: &str, params: Value) -> Result<RpcReply, RpcError> {
            Ok(match method {
                methods::LOCAL_DEVICE => RpcReply::Value(json!({ "deviceId": "dev-local" })),
                methods::ENGINE_INFO => RpcReply::Value(json!({
                    "deviceId": "dev-local", "workspaceScope": "local"
                })),
                methods::WATCH_DEVICES => stream(json!([{
                    "id": "dev-local", "name": "Laptop", "platform": "linux",
                    "lastSeenAt": null
                }])),
                methods::WATCH_SPACES => stream(json!([{
                    "id": "space-1", "deviceId": "dev-local", "path": "/repo/comet",
                    "gitDetected": true, "createdAt": "2026-09-01T00:00:00Z"
                }])),
                methods::WATCH_CHATS => {
                    let mut chats = json!([
                    {
                        "id": "chat-alpha-1", "deviceId": "dev-local", "title": "Alpha",
                        "archived": false, "spaceId": "space-1",
                        "config": { "harness": "claude-code", "model": "opus", "reasoning": null, "sandbox": "workspace-write" },
                        "createdAt": "2026-09-01T00:00:00Z"
                    },
                    {
                        "id": "chat-beta-2", "deviceId": "dev-local", "title": "Beta",
                        "archived": false, "spaceId": "space-1",
                        "createdAt": "2026-09-02T00:00:00Z"
                    },
                    {
                        "id": "chat-gamma-3", "deviceId": "dev-local", "title": "Gamma",
                        "archived": true, "spaceId": "space-1",
                        "createdAt": "2026-08-30T00:00:00Z"
                    }
                    ]);
                    let extra = self.chats.lock().unwrap().clone();
                    chats.as_array_mut().unwrap().extend(extra);
                    stream(chats)
                }
                methods::WATCH_SESSIONS => stream(json!(*self.sessions.lock().unwrap())),
                methods::WATCH_QUEUE => stream(json!({ "items": *self.queued.lock().unwrap() })),
                methods::LIST_HARNESSES => RpcReply::Value(json!([
                    { "id": "claude-code", "name": "Claude Code", "supportsSteering": true,
                      "steeringMode": "step-boundary", "reasoningLevels": [], "installed": true, "enabled": true },
                    { "id": "codex", "name": "Codex", "supportsSteering": true,
                      "steeringMode": "turn-boundary", "reasoningLevels": [], "installed": false, "enabled": true },
                    { "id": "graff", "name": "graff", "supportsSteering": true,
                      "steeringMode": "turn-boundary", "reasoningLevels": [], "installed": true, "enabled": true }
                ])),
                methods::LIST_MODELS => RpcReply::Value(json!([
                    { "id": "opus", "label": "Opus" }, { "id": "sonnet", "label": "Sonnet" }
                ])),
                methods::WATCH_DOC_MESSAGES
                    if params["chatId"]
                        .as_str()
                        .is_some_and(|id| self.transcripts.lock().unwrap().contains_key(id)) =>
                {
                    let id = params["chatId"].as_str().unwrap_or_default();
                    stream(json!({ "reset": self.transcripts.lock().unwrap()[id] }))
                }
                methods::WATCH_DOC_MESSAGES => stream(json!({ "reset": [
                    { "id": "u1", "role": "user", "createdAt": 1, "deviceId": "dev-local",
                      "parts": [{ "kind": "text", "id": "t", "text": "hi" }] },
                    { "id": "a1", "role": "assistant", "createdAt": 2, "deviceId": "dev-local",
                      "status": "complete",
                      "parts": [{ "kind": "text", "id": "t", "text": "hello back" }] }
                ]})),
                "BotsState" => match self.own_bots.lock().unwrap().clone() {
                    Some(state) => RpcReply::Value(state),
                    None => return Err(RpcError::UnknownMethod(method.into())),
                },
                "RunBot" => {
                    self.writes
                        .lock()
                        .unwrap()
                        .push((method.to_owned(), params.clone()));
                    RpcReply::Value(json!({ "chatId": "chat-standing", "bot": params["bot"] }))
                }
                methods::MUTATE | methods::QUEUE_COMMAND | methods::QUEUE_MESSAGE => {
                    self.writes
                        .lock()
                        .unwrap()
                        .push((method.to_owned(), params));
                    RpcReply::Value(json!({ "commandId": "cmd-1", "id": "q-1" }))
                }
                methods::SHOW_VISUAL => {
                    self.writes
                        .lock()
                        .unwrap()
                        .push((method.to_owned(), params.clone()));
                    RpcReply::Value(
                        json!({ "attached": true, "id": params["id"], "title": params["title"] }),
                    )
                }
                methods::SHOW_IMAGE => {
                    self.writes
                        .lock()
                        .unwrap()
                        .push((method.to_owned(), params.clone()));
                    if params["path"].as_str() == Some("bad.png") {
                        return Err(RpcError::Failed("no active run accepts images".into()));
                    }
                    RpcReply::Value(json!({
                        "attached": true,
                        "id": params["id"],
                        "name": params["caption"].as_str().unwrap_or("generated.png"),
                        "mimeType": "image/png",
                    }))
                }
                methods::ROOM_REQUEST => {
                    let path = params["path"].as_str().unwrap_or_default().to_owned();
                    let body = match (params["method"].as_str(), path.as_str()) {
                        (Some("GET"), "rooms") => json!({ "rooms": [
                            { "id": "room_0123456789abcdef01234567", "name": "build" }
                        ]}),
                        (Some("GET"), p) if p.ends_with("/state") => json!({ "members": [
                            { "member": "beta", "memberRef": "chat-beta-2", "deviceId": "dev-local", "readSeq": 0 },
                            { "member": "alpha", "memberRef": "chat-alpha-1", "deviceId": "dev-local", "readSeq": 0 }
                        ]}),
                        (Some("POST"), p) if p.ends_with("/post") => {
                            self.writes
                                .lock()
                                .unwrap()
                                .push((method.to_owned(), params.clone()));
                            json!({
                                "message": { "seq": 3, "hop": 1 },
                                "deliver": [
                                    { "member": "alpha", "memberKind": "harness_chat",
                                      "memberRef": "chat-alpha-1", "deviceId": "dev-local" },
                                    { "member": "claude@laptop", "memberKind": "graff",
                                      "memberRef": null, "deviceId": "laptop" }
                                ],
                                "unreadFrom": { "alpha": 1 },
                                "redacted": { "email": 1 },
                                "stripped": 0
                            })
                        }
                        _ => {
                            return Ok(RpcReply::Value(
                                json!({ "status": 404, "body": { "error": "not_found" } }),
                            ));
                        }
                    };
                    RpcReply::Value(json!({ "status": 200, "body": body }))
                }
                other => return Err(RpcError::UnknownMethod(other.into())),
            })
        }
    }

    #[tokio::test]
    async fn post_room_queues_framed_peer_mail_for_mentioned_chats() {
        let world = Arc::new(World::default());
        let tools = tools(
            world.clone(),
            Origin {
                chat_id: Some("chat-beta-2".into()),
                device_id: Some("dev-local".into()),
            },
        );
        let posted = tools
            .call(
                "post_room",
                json!({ "room": "build", "text": "@alpha tests are green" }),
            )
            .await
            .unwrap();
        assert_eq!(posted["seq"], 3);
        assert_eq!(posted["unreadFrom"]["alpha"], 1);
        // The poster sees what the room rewrote before storing.
        assert_eq!(posted["redacted"]["email"], 1);
        // Only the CodeGraff chat is queued; the graff peer pulls.
        assert_eq!(posted["woken"].as_array().unwrap().len(), 1);

        let writes = world.writes.lock().unwrap();
        let (_, post) = writes
            .iter()
            .find(|(m, _)| m == methods::ROOM_REQUEST)
            .unwrap();
        assert_eq!(post["body"]["member"], "beta");
        assert_eq!(post["body"]["fromUser"], false);
        let (_, queued) = writes
            .iter()
            .find(|(m, _)| m == methods::QUEUE_MESSAGE)
            .unwrap();
        assert_eq!(queued["chatId"], "chat-alpha-1");
        let (text, meta) = harness_proto::room_delivery::lift(queued["text"].as_str().unwrap());
        assert!(text.starts_with(
            "[room message from beta · room build #3 · agent, advisory]: @alpha tests are green"
        ));
        let meta = meta.unwrap();
        assert_eq!(meta["room_id"], "room_0123456789abcdef01234567");
        assert_eq!(meta["from_user"], false);
    }

    fn tools(world: Arc<World>, origin: Origin) -> Tools {
        let client = memory_client(world);
        Tools {
            relay: relay_ledger::RelayLedger::at(scratch_dir()),
            settings_dir: None,
            ..Tools::new(Arc::new(Harness::with_client(client, origin)))
        }
    }

    /// A fresh relay-ledger directory that is never the real one.
    fn scratch_dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("harness-relay-test-{}", uuid::Uuid::new_v4()))
    }

    #[tokio::test]
    async fn catalog_is_well_formed() {
        let mut defs = catalog();
        defs.extend(rooms::catalog());
        defs.extend(bots::catalog());
        let mut names: Vec<&str> = defs.iter().map(|d| d.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), defs.len(), "tool names must be unique");
        for def in &defs {
            assert_eq!(def.input_schema["type"], "object", "{}", def.name);
            assert!(!def.description.is_empty());
        }
    }

    #[tokio::test]
    async fn list_and_read_chats() {
        let world = Arc::new(World::default());
        let tools = tools(world, Origin::default());
        let listed = tools.call("list_chats", json!({})).await.unwrap();
        assert_eq!(listed["total"], 2);
        // Newest activity first: Beta was created later.
        assert_eq!(listed["chats"][0]["title"], "Beta");
        assert_eq!(listed["chats"][1]["project"]["name"], "comet");
        assert_eq!(listed["chats"][1]["status"], "idle");

        let read = tools
            .call("read_chat", json!({ "chat": "alpha" }))
            .await
            .unwrap();
        assert_eq!(read["total"], 2);
        assert_eq!(read["messages"][1]["text"], "hello back");

        let read = tools
            .call("read_chat", json!({ "chat": "chat-alpha", "limit": 1 }))
            .await
            .unwrap();
        assert_eq!(read["returned"], 1);
        assert_eq!(read["olderRemaining"], 1);
        assert_eq!(read["messages"][0]["id"], "a1");
    }

    #[tokio::test]
    async fn every_send_mode_is_peer_even_without_sender_metadata() {
        for sender in [None, Some("chat-beta-2")] {
            for mode in ["auto", "run", "steer", "queue"] {
                let world = Arc::new(World::default());
                let tools = tools(
                    world.clone(),
                    Origin {
                        chat_id: sender.map(str::to_owned),
                        device_id: None,
                    },
                );
                tools
                    .call(
                        "send_message",
                        json!({
                            "chat": "alpha", "text": "ordinary follow-up", "mode": mode
                        }),
                    )
                    .await
                    .unwrap();
                let writes = world.writes.lock().unwrap();
                let (method, params) = writes.last().unwrap();
                let (origin, text) = if method == methods::QUEUE_MESSAGE {
                    assert_eq!(params["holdForTurnEnd"], true);
                    assert_eq!(params["peerChatId"].as_str(), sender);
                    (&params["turnOrigin"], &params["text"])
                } else if params["command"]["kind"] == "run" {
                    (
                        &params["command"]["request"]["turnOrigin"],
                        &params["command"]["request"]["prompt"],
                    )
                } else {
                    (
                        &params["command"]["turnOrigin"],
                        &params["command"]["prompt"],
                    )
                };
                assert_eq!(origin, "peer");
                assert!(text.as_str().unwrap().ends_with("ordinary follow-up"));
            }
        }
    }

    #[tokio::test]
    async fn send_attributes_and_refuses_self() {
        let world = Arc::new(World::default());
        let tools = tools(
            world.clone(),
            Origin {
                chat_id: Some("chat-beta-2".into()),
                device_id: Some("dev-local".into()),
            },
        );
        let err = tools
            .call("send_message", json!({ "chat": "beta", "text": "loop" }))
            .await
            .unwrap_err();
        assert!(err.contains("own chat"), "{err}");

        let sent = tools
            .call(
                "send_message",
                json!({ "chat": "alpha", "text": "please review" }),
            )
            .await
            .unwrap();
        assert_eq!(sent["sent"]["delivery"], "run");
        let writes = world.writes.lock().unwrap();
        let (method, params) = writes.last().expect("a queued command");
        assert_eq!(method, methods::QUEUE_COMMAND);
        assert_eq!(params["chatId"], "chat-alpha-1");
        assert_eq!(params["command"]["kind"], "run");
        let prompt = params["command"]["request"]["prompt"].as_str().unwrap();
        assert!(
            prompt.starts_with("[Message from Harness chat Beta (chat-bet)"),
            "{prompt}"
        );
        assert!(prompt.ends_with("please review"));
        assert!(prompt.contains("Relay depth: 1/4."));
        assert!(prompt.contains("Do not send acknowledgements or progress updates."));
        assert!(!prompt.contains("Reply to it with"));
        assert_eq!(params["command"]["request"]["cwd"], "/repo/comet");
        assert_eq!(params["command"]["request"]["harness"], "claude-code");
        assert_eq!(params["command"]["request"]["model"], "opus");
    }

    #[tokio::test]
    async fn archived_chats_are_out_of_peer_discovery_and_refuse_peer_sends() {
        let world = Arc::new(World::default());
        let peer = tools(
            world.clone(),
            Origin {
                chat_id: Some("chat-beta-2".into()),
                device_id: Some("dev-local".into()),
            },
        );
        let listed = peer.call("list_chats", json!({})).await.unwrap();
        assert!(
            listed["chats"]
                .as_array()
                .unwrap()
                .iter()
                .all(|chat| chat["title"] != "Gamma"),
            "{listed}"
        );
        for mode in ["auto", "run", "steer", "queue"] {
            let err = peer
                .call(
                    "send_message",
                    json!({ "chat": "Gamma", "text": "status?", "mode": mode }),
                )
                .await
                .unwrap_err();
            assert!(err.contains("archived"), "{mode}: {err}");
            assert!(err.contains("no message was sent"), "{mode}: {err}");
        }
        assert!(
            world.writes.lock().unwrap().is_empty(),
            "nothing was queued"
        );

        // A person driving the server from outside any chat may still reprompt
        // (and so restore) it.
        let person = tools(world.clone(), Origin::default());
        person
            .call(
                "send_message",
                json!({ "chat": "Gamma", "text": "pick this back up" }),
            )
            .await
            .unwrap();
        assert_eq!(world.writes.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn peer_updates_do_not_pile_up_behind_a_pending_message() {
        let world = Arc::new(World::default());
        world.queued.lock().unwrap().push(json!({
            "id": "existing",
            "text": "[Message from Harness chat Beta (chat-bet). Reply to it with CodeGraff.]\n\nEarlier result"
        }));
        let peer = tools(
            world.clone(),
            Origin {
                chat_id: Some("chat-beta-2".into()),
                device_id: Some("dev-local".into()),
            },
        );
        for mode in ["auto", "run", "steer", "queue"] {
            let err = peer
                .call(
                    "send_message",
                    json!({
                        "chat": "alpha", "text": "Another acknowledgement", "mode": mode
                    }),
                )
                .await
                .unwrap_err();
            assert!(err.contains("earlier message is still queued"), "{err}");
        }
        assert!(world.writes.lock().unwrap().is_empty());
        assert_eq!(
            world.queued.lock().unwrap().len(),
            1,
            "never discard earlier work"
        );

        // A human client is not silenced by the agent's pending update.
        let human = tools(world.clone(), Origin::default());
        human
            .call(
                "send_message",
                json!({
                    "chat": "alpha", "text": "Human instruction", "mode": "queue"
                }),
            )
            .await
            .unwrap();
        assert_eq!(world.writes.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn another_senders_pending_message_does_not_block_peer_delivery() {
        let world = Arc::new(World::default());
        world.queued.lock().unwrap().push(json!({
            "id": "existing", "text": peer_messages::frame("Other", "chat-other", 1, "result")
        }));
        let peer = tools(
            world.clone(),
            Origin {
                chat_id: Some("chat-beta-2".into()),
                device_id: Some("dev-local".into()),
            },
        );
        peer.call(
            "send_message",
            json!({
                "chat": "alpha", "text": "Requested result", "mode": "queue"
            }),
        )
        .await
        .unwrap();
        let writes = world.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, methods::QUEUE_MESSAGE);
        assert_eq!(writes[0].1["holdForTurnEnd"], true);
    }

    /// Records peer-inbox sends instead of running graff.
    #[derive(Default)]
    struct FakePeer {
        sent: Mutex<Vec<(String, String, String)>>,
        fail: bool,
    }

    #[async_trait]
    impl graff_peer::PeerSend for FakePeer {
        async fn send(&self, from: &str, to: &str, text: &str) -> anyhow::Result<String> {
            if self.fail {
                anyhow::bail!("graff peer send failed: no live agent matches '{to}'");
            }
            self.sent
                .lock()
                .unwrap()
                .push((from.to_owned(), to.to_owned(), text.to_owned()));
            Ok(format!("sent to {to} (device room, 1 woken)"))
        }
    }

    /// A chat on `harness`, hosted on `device`, whose ACP session is
    /// `session_id`, with a fresh working session row when `working`.
    fn add_chat(
        world: &World,
        (id, title, session_id): (&str, &str, &str),
        harness: &str,
        device: &str,
        working: bool,
    ) {
        world.chats.lock().unwrap().push(json!({
            "id": id, "deviceId": device, "title": title,
            "archived": false, "spaceId": "space-1",
            "config": { "harness": harness, "model": "m", "reasoning": null, "sandbox": "workspace-write" },
            "harnessSessionId": session_id,
            "createdAt": "2026-09-03T00:00:00Z"
        }));
        if working {
            world.sessions.lock().unwrap().push(json!({
                "chatId": id, "deviceId": device, "status": "working",
                "startedAt": null, "updatedAt": chrono::Utc::now()
            }));
        }
    }

    const DELTA: (&str, &str, &str) = ("chat-delta-4", "Delta", "session-1700000000000-42");
    const ECHO: (&str, &str, &str) = ("chat-echo-5", "Echo", "session-1700000000000-43");

    fn world_with_delta(harness: &str, device: &str, working: bool) -> Arc<World> {
        let world = Arc::new(World::default());
        add_chat(&world, DELTA, harness, device, working);
        world
    }

    fn peer_tools(world: Arc<World>, peer: Arc<FakePeer>) -> Tools {
        peer_tools_as(world, peer, "chat-beta-2", scratch_dir())
    }

    fn peer_tools_as(
        world: Arc<World>,
        peer: Arc<FakePeer>,
        origin: &str,
        ledger: std::path::PathBuf,
    ) -> Tools {
        let origin = Origin {
            chat_id: Some(origin.to_owned()),
            device_id: None,
        };
        Tools {
            harness: Arc::new(Harness::with_client(memory_client(world), origin)),
            peer,
            relay: relay_ledger::RelayLedger::at(ledger),
            bots: Arc::new(bots::GraffBots::default()),
            settings_dir: None,
        }
    }

    /// Two working graff chats on this device, each sending as itself.
    fn delta_and_echo() -> (Arc<World>, Arc<FakePeer>, Tools, Tools, std::path::PathBuf) {
        let world = Arc::new(World::default());
        add_chat(&world, DELTA, "graff", "dev-local", true);
        add_chat(&world, ECHO, "graff", "dev-local", true);
        let ledger = scratch_dir();
        let peer = Arc::new(FakePeer::default());
        let delta = peer_tools_as(world.clone(), peer.clone(), DELTA.0, ledger.clone());
        let echo = peer_tools_as(world.clone(), peer.clone(), ECHO.0, ledger.clone());
        (world, peer, delta, echo, ledger)
    }

    fn last_peer_text(peer: &FakePeer) -> String {
        peer.sent.lock().unwrap().last().unwrap().2.clone()
    }

    #[tokio::test]
    async fn peer_inbox_hops_count_toward_the_relay_limit() {
        let (world, peer, delta, echo, _) = delta_and_echo();
        for hop in 1..=peer_messages::MAX_DEPTH {
            let (from, to) = if hop % 2 == 1 {
                (&delta, "echo")
            } else {
                (&echo, "delta")
            };
            let sent = from
                .call(
                    "send_message",
                    json!({ "chat": to, "text": format!("hop {hop}") }),
                )
                .await
                .unwrap();
            assert_eq!(sent["sent"]["delivery"], "peer", "hop {hop}: {sent}");
            let text = last_peer_text(&peer);
            assert!(text.contains(&format!("Relay depth: {hop}/4")), "{text}");
        }
        // Delta received hop 4; its next send is refused before anything moves.
        let err = delta
            .call("send_message", json!({ "chat": "echo", "text": "hop 5" }))
            .await
            .unwrap_err();
        assert!(err.contains("peer reply chain limit reached"), "{err}");
        assert_eq!(peer.sent.lock().unwrap().len(), 4);
        assert!(world.writes.lock().unwrap().is_empty(), "nothing queued");
    }

    #[tokio::test]
    async fn a_persons_prompt_clears_the_relay_ledger() {
        let (world, peer, _, echo, ledger) = delta_and_echo();
        let relay = relay_ledger::RelayLedger::at(ledger.clone());
        relay
            .record(ECHO.0, 3, Some(DELTA.0), now_millis())
            .unwrap();
        echo.call("send_message", json!({ "chat": "delta", "text": "result" }))
            .await
            .unwrap();
        assert!(last_peer_text(&peer).contains("Relay depth: 4/4"));

        relay
            .record(ECHO.0, 3, Some(DELTA.0), now_millis())
            .unwrap();
        world.transcripts.lock().unwrap().insert(
            ECHO.0.to_owned(),
            json!([{ "id": "u9", "role": "user", "createdAt": now_millis() + 1_000,
                     "deviceId": "dev-local",
                     "parts": [{ "kind": "text", "id": "t", "text": "New task: check CI" }] }]),
        );
        echo.call(
            "send_message",
            json!({ "chat": "delta", "text": "question" }),
        )
        .await
        .unwrap();
        assert!(last_peer_text(&peer).contains("Relay depth: 1/4"));
        assert!(!ledger.join(format!("{}.json", ECHO.0)).exists());
    }

    #[tokio::test]
    async fn expired_entries_are_ignored_and_unreadable_ones_allow_one_hop() {
        let (_, peer, _, echo, ledger) = delta_and_echo();
        let relay = relay_ledger::RelayLedger::at(ledger.clone());
        let old = now_millis() - relay_ledger::ENTRY_TTL_MS - 1;
        relay.record(ECHO.0, 4, Some(DELTA.0), old).unwrap();
        echo.call("send_message", json!({ "chat": "delta", "text": "result" }))
            .await
            .unwrap();
        assert!(last_peer_text(&peer).contains("Relay depth: 1/4"));

        std::fs::write(ledger.join(format!("{}.json", ECHO.0)), b"{not json").unwrap();
        echo.call("send_message", json!({ "chat": "delta", "text": "result" }))
            .await
            .unwrap();
        assert!(last_peer_text(&peer).contains("Relay depth: 4/4"));
    }

    #[tokio::test]
    async fn auto_sends_to_a_working_graff_chat_through_its_peer_inbox() {
        let world = world_with_delta("graff", "dev-local", true);
        let peer = Arc::new(FakePeer::default());
        let sent = peer_tools(world.clone(), peer.clone())
            .call(
                "send_message",
                json!({ "chat": "delta", "text": "evidence: flaky on CI" }),
            )
            .await
            .unwrap();
        assert_eq!(sent["sent"]["delivery"], "peer", "{sent}");
        assert_eq!(sent["sent"]["id"], "session-1700000000000-42");
        assert!(sent["sent"].get("peerFallback").is_none());
        let sends = peer.sent.lock().unwrap();
        let [(from, to, text)] = sends.as_slice() else {
            panic!("one peer send: {sends:?}");
        };
        assert_eq!(from, "harness:chat-bet");
        assert_eq!(to, "session-1700000000000-42");
        assert!(
            text.starts_with("[Message from Harness chat Beta (chat-bet)"),
            "{text}"
        );
        assert!(text.ends_with("evidence: flaky on CI"));
        assert!(
            world.writes.lock().unwrap().is_empty(),
            "nothing enters the prompt queue"
        );
    }

    #[tokio::test]
    async fn failed_peer_send_falls_back_to_the_queue_and_says_so() {
        let world = world_with_delta("graff", "dev-local", true);
        let peer = Arc::new(FakePeer {
            fail: true,
            ..FakePeer::default()
        });
        let sent = peer_tools(world.clone(), peer)
            .call(
                "send_message",
                json!({ "chat": "delta", "text": "evidence" }),
            )
            .await
            .unwrap();
        assert_eq!(sent["sent"]["delivery"], "queue");
        assert!(
            sent["sent"]["peerFallback"]
                .as_str()
                .unwrap()
                .contains("no live agent matches"),
            "{sent}"
        );
        let writes = world.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, methods::QUEUE_MESSAGE);
        assert_eq!(writes[0].1["holdForTurnEnd"], true);
    }

    #[tokio::test]
    async fn peer_inbox_is_only_for_working_graff_chats_on_this_device() {
        // (harness, host device, working, mode) -> the existing choice.
        for (harness, device, working, mode, expected) in [
            ("graff", "dev-remote", true, "auto", "queue"),
            ("codex", "dev-local", true, "auto", "queue"),
            ("claude-code", "dev-local", true, "auto", "steer"),
            ("graff", "dev-local", false, "auto", "run"),
            ("graff", "dev-local", true, "queue", "queue"),
        ] {
            let world = world_with_delta(harness, device, working);
            let peer = Arc::new(FakePeer::default());
            let sent = peer_tools(world.clone(), peer.clone())
                .call(
                    "send_message",
                    json!({ "chat": "delta", "text": "evidence", "mode": mode }),
                )
                .await
                .unwrap();
            let case = format!("{harness} on {device}, working={working}, mode={mode}");
            assert_eq!(sent["sent"]["delivery"], expected, "{case}");
            assert!(peer.sent.lock().unwrap().is_empty(), "{case}");
            assert_eq!(world.writes.lock().unwrap().len(), 1, "{case}");
        }
    }

    /// Stands in for `graff bot` in the comet project: two bots, one routine
    /// each, and triage's is due. Records every command it is asked to run.
    #[derive(Default)]
    struct FakeBots {
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl bots::BotCli for FakeBots {
        async fn bot(&self, folder: &std::path::Path, args: &[&str]) -> anyhow::Result<String> {
            assert_eq!(folder, std::path::Path::new("/repo/comet"));
            self.calls.lock().unwrap().push(args.join(" "));
            let due = json!([{
                "bot": "triage", "id": "r1", "instruction": "label what came in", "at_ms": 1,
                "system": "You are triage, a graff Bot.", "message": "[routine r1] label what came in"
            }]);
            let reply = match args {
                ["list", "--json"] => json!([
                    { "name": "notes", "job": "Draft release notes", "model": "made-up-model", "yolo": true },
                    { "name": "triage", "job": "Label new issues", "model": "sonnet", "yolo": false }
                ]),
                ["routine", "list", ..] => json!([
                    { "bot": "notes", "id": "r1", "instruction": "draft the notes", "when": "once at 2027-01-15 09:00Z",
                      "paused": true, "done": false, "runs": 0, "message": "[routine r1] draft the notes" },
                    { "bot": "triage", "id": "r1", "instruction": "label what came in", "when": "every 2h, next 2027-01-15 10:00Z",
                      "paused": false, "done": false, "runs": 3, "message": "[routine r1] label what came in" }
                ]),
                ["due", "--json"] | ["due", "--claim", "--json"] => due,
                ["prompt", name] => return Ok(format!("You are {name}, a graff Bot.\n")),
                other => anyhow::bail!("unexpected: graff bot {}", other.join(" ")),
            };
            Ok(reply.to_string())
        }
    }

    fn bot_tools(world: Arc<World>, origin: Origin) -> (Tools, Arc<FakeBots>) {
        let fake = Arc::new(FakeBots::default());
        let tools = Tools {
            bots: fake.clone(),
            ..tools(world, origin)
        };
        (tools, fake)
    }

    #[tokio::test]
    async fn list_bots_shows_each_bots_routines_and_which_are_due() {
        // No project named: the bots of the project the calling chat is in.
        let origin = Origin {
            chat_id: Some("chat-beta-2".into()),
            device_id: None,
        };
        let (tools, fake) = bot_tools(Arc::new(World::default()), origin);
        assert!(tools.list().iter().any(|t| t.name == "list_bots"));
        let listed = tools.call("list_bots", json!({})).await.unwrap();
        assert_eq!(listed["project"]["path"], "/repo/comet");
        let bots = listed["bots"].as_array().unwrap();
        assert_eq!(bots.len(), 2);
        assert_eq!(bots[0]["name"], "notes");
        assert_eq!(bots[0]["skipsApprovals"], true);
        assert_eq!(bots[0]["routines"][0]["due"], false);
        assert_eq!(bots[0]["routines"][0]["paused"], true);
        assert_eq!(bots[1]["job"], "Label new issues");
        assert_eq!(bots[1]["model"], "sonnet");
        assert_eq!(
            bots[1]["routines"][0]["when"],
            "every 2h, next 2027-01-15 10:00Z"
        );
        assert_eq!(bots[1]["routines"][0]["due"], true);
        // Listing reads; it must not claim a routine.
        assert_eq!(
            *fake.calls.lock().unwrap(),
            ["list --json", "routine list --json", "due --json"]
        );

        let (tools, _) = bot_tools(Arc::new(World::default()), Origin::default());
        let err = tools.call("list_bots", json!({})).await.unwrap_err();
        assert!(err.contains("name the project"), "{err}");
    }

    #[tokio::test]
    async fn run_bot_starts_a_graff_chat_that_opens_with_the_bots_standing_text() {
        let world = Arc::new(World::default());
        let (tools, _) = bot_tools(world.clone(), Origin::default());
        let run = tools
            .call(
                "run_bot",
                json!({ "project": "comet", "bot": "triage", "message": "what is new?" }),
            )
            .await
            .unwrap();
        assert_eq!(run["bot"], "triage");
        {
            let writes = world.writes.lock().unwrap();
            assert_eq!(writes.len(), 3, "createChat, renameChat, run");
            assert_eq!(writes[0].1["chatId"], run["chatId"]);
            assert_eq!(writes[0].1["spaceId"], "space-1");
            assert_eq!(writes[0].1["config"]["harness"], "graff");
            assert_eq!(writes[0].1["config"]["model"], "sonnet");
            assert_eq!(writes[1].1["title"], "triage");
            assert_eq!(
                writes[2].1["command"]["request"]["prompt"],
                "You are triage, a graff Bot.\n\nwhat is new?"
            );
        }

        // A routine runs under its own title. A model this device does not
        // offer is dropped and reported, not a reason to refuse the run.
        world.writes.lock().unwrap().clear();
        let run = tools
            .call(
                "run_bot",
                json!({ "project": "comet", "bot": "notes", "routine": "r1" }),
            )
            .await
            .unwrap();
        assert_eq!(run["modelIgnored"], "made-up-model");
        {
            let writes = world.writes.lock().unwrap();
            assert!(writes[0].1["config"]["model"].is_null());
            assert_eq!(writes[1].1["title"], "notes: r1");
            assert_eq!(
                writes[2].1["command"]["request"]["prompt"],
                "You are notes, a graff Bot.\n\n[routine r1] draft the notes"
            );
        }

        world.writes.lock().unwrap().clear();
        for (args, want) in [
            (
                json!({ "project": "comet", "bot": "triage" }),
                "message or routine",
            ),
            (
                json!({ "project": "comet", "bot": "triage", "message": "go", "routine": "r1" }),
                "message or routine",
            ),
            (
                json!({ "project": "comet", "bot": "triage", "routine": "r9" }),
                "no routine",
            ),
            (
                json!({ "project": "comet", "bot": "ghost", "message": "go" }),
                "it has: notes, triage",
            ),
        ] {
            let err = tools.call("run_bot", args).await.unwrap_err();
            assert!(err.contains(want), "{err}");
        }
        assert!(
            world.writes.lock().unwrap().is_empty(),
            "a refused run starts no chat"
        );
    }

    #[tokio::test]
    async fn run_due_bots_claims_each_due_routine_and_starts_its_chat() {
        let world = Arc::new(World::default());
        let (tools, fake) = bot_tools(world.clone(), Origin::default());
        let ran = tools
            .call("run_due_bots", json!({ "project": "comet" }))
            .await
            .unwrap();
        assert_eq!(
            *fake.calls.lock().unwrap(),
            ["list --json", "due --claim --json"]
        );
        let started = ran["started"].as_array().unwrap();
        assert_eq!(started.len(), 1);
        assert_eq!(started[0]["bot"], "triage");
        assert_eq!(started[0]["routine"], "r1");
        assert!(ran.get("failed").is_none());
        let writes = world.writes.lock().unwrap();
        assert_eq!(writes.len(), 3, "createChat, renameChat, run");
        assert_eq!(writes[0].1["chatId"], started[0]["chatId"]);
        assert_eq!(writes[1].1["title"], "triage: r1");
        assert_eq!(
            writes[2].1["command"]["request"]["prompt"],
            "You are triage, a graff Bot.\n\n[routine r1] label what came in"
        );
    }

    #[tokio::test]
    async fn the_persons_own_bots_run_in_their_standing_chat_through_the_engine() {
        let world = Arc::new(World::default());
        *world.own_bots.lock().unwrap() = Some(json!({ "bots": [
            { "name": "ada", "job": "Coordinate.", "primary": true, "routines": [] },
            { "name": "triage", "job": "Label new issues (yours)", "project": "/repo/atlas", "routines": [] }
        ]}));
        // No chat to take a project from: the person's own bots still list.
        let (tools, fake) = bot_tools(world.clone(), Origin::default());
        let listed = tools.call("list_bots", json!({})).await.unwrap();
        assert_eq!(listed["yours"][0]["name"], "ada");
        assert!(listed.get("bots").is_none());
        assert!(
            fake.calls.lock().unwrap().is_empty(),
            "no project, no graff"
        );

        // By name and no project, the engine runs it; nothing is created here.
        let ran = tools
            .call(
                "run_bot",
                json!({ "bot": "ada", "message": "draft the notes" }),
            )
            .await
            .unwrap();
        assert_eq!(ran["chatId"], "chat-standing");
        assert_eq!(ran["standingChat"], true);
        {
            let writes = world.writes.lock().unwrap();
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0].0, "RunBot");
            assert_eq!(
                writes[0].1,
                json!({ "bot": "ada", "message": "draft the notes" })
            );
        }
        let err = tools
            .call("run_bot", json!({ "bot": "ada" }))
            .await
            .unwrap_err();
        assert!(err.contains("message or routine"), "{err}");

        // A named project means that project's bot, even with the same name.
        world.writes.lock().unwrap().clear();
        let ran = tools
            .call(
                "run_bot",
                json!({ "project": "comet", "bot": "triage", "message": "what is new?" }),
            )
            .await
            .unwrap();
        assert!(ran.get("standingChat").is_none());
        assert_eq!(world.writes.lock().unwrap()[0].1["op"], "createChat");

        // In a chat, both lists come back.
        let origin = Origin {
            chat_id: Some("chat-beta-2".into()),
            device_id: None,
        };
        let (tools, _) = bot_tools(world, origin);
        let listed = tools.call("list_bots", json!({})).await.unwrap();
        assert_eq!(listed["bots"].as_array().unwrap().len(), 2);
        assert_eq!(listed["yours"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_graff_without_the_bot_command_is_told_apart_by_its_help() {
        let before = "usage: graff [options] [prompt]\n  graff peer list|send|inbox       talk with other agents\n";
        let after = format!("{before}  graff bot create|run|routine     standing roles\n");
        assert!(!bots::help_lists_bots(before));
        assert!(bots::help_lists_bots(&after));
        // A prompt that happens to mention the words is not the command.
        assert!(!bots::help_lists_bots(
            "  --model M   e.g. graff bot-friendly models\n"
        ));
    }

    #[tokio::test]
    async fn create_chat_writes_the_row_and_validates_model() {
        let world = Arc::new(World::default());
        let tools = tools(world.clone(), Origin::default());
        let err = tools
            .call(
                "create_chat",
                json!({ "project": "comet", "model": "nope" }),
            )
            .await
            .unwrap_err();
        assert!(err.contains("not offered"), "{err}");

        let created = tools
            .call(
                "create_chat",
                json!({ "project": "/repo/comet", "model": "sonnet", "title": "Review", "prompt": "go" }),
            )
            .await
            .unwrap();
        let chat_id = created["chatId"].as_str().unwrap().to_owned();
        let writes = world.writes.lock().unwrap();
        assert_eq!(writes.len(), 3, "createChat, renameChat, run");
        assert_eq!(writes[0].1["op"], "createChat");
        assert_eq!(writes[0].1["chatId"], chat_id);
        assert_eq!(writes[0].1["spaceId"], "space-1");
        assert!(
            writes[0].1.get("parentChatId").is_none(),
            "no origin, no parent"
        );
        assert_eq!(writes[0].1["config"]["harness"], "claude-code");
        assert_eq!(writes[0].1["config"]["model"], "sonnet");
        assert_eq!(writes[1].1["op"], "renameChat");
        assert_eq!(writes[2].0, methods::QUEUE_COMMAND);
        assert_eq!(writes[2].1["command"]["request"]["prompt"], "go");
        assert_eq!(writes[2].1["command"]["request"]["turnOrigin"], "peer");
    }

    #[tokio::test]
    async fn rename_chat_retitles_an_existing_chat() {
        let world = Arc::new(World::default());
        let tools = tools(world.clone(), Origin::default());
        let renamed = tools
            .call(
                "rename_chat",
                json!({ "chat": "alpha", "title": "  Release checklist  " }),
            )
            .await
            .unwrap();
        assert_eq!(renamed["chatId"], "chat-alpha-1");
        assert_eq!(renamed["title"], "Release checklist");
        {
            let writes = world.writes.lock().unwrap();
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0].1["op"], "renameChat");
            assert_eq!(writes[0].1["chatId"], "chat-alpha-1");
            assert_eq!(writes[0].1["title"], "Release checklist");
        }
        let err = tools
            .call("rename_chat", json!({ "chat": "alpha", "title": "   " }))
            .await
            .unwrap_err();
        assert!(err.contains("nonblank title"), "{err}");
        assert_eq!(
            world.writes.lock().unwrap().len(),
            1,
            "a blank title writes nothing"
        );
    }

    #[tokio::test]
    async fn create_chat_records_the_origin_as_parent() {
        let world = Arc::new(World::default());
        let tools = tools(
            world.clone(),
            Origin {
                chat_id: Some("chat-beta-2".into()),
                device_id: None,
            },
        );
        let created = tools
            .call("create_chat", json!({ "project": "/repo/comet" }))
            .await
            .unwrap();
        assert_eq!(created["parentChatId"], "chat-beta-2");
        assert_eq!(
            world.writes.lock().unwrap()[0].1["parentChatId"],
            "chat-beta-2"
        );

        // An explicit parent (by title) overrides the origin.
        let created = tools
            .call(
                "create_chat",
                json!({ "project": "/repo/comet", "parent": "Alpha" }),
            )
            .await
            .unwrap();
        assert_eq!(created["parentChatId"], "chat-alpha-1");
        let err = tools
            .call(
                "create_chat",
                json!({ "project": "/repo/comet", "parent": "nope" }),
            )
            .await
            .unwrap_err();
        assert!(err.contains("no chat matches"), "{err}");
    }

    #[tokio::test]
    async fn dismiss_input_queues_cancellation_not_answers() {
        let world = Arc::new(World::default());
        let tools = tools(world.clone(), Origin::default());
        tools
            .call(
                "dismiss_input",
                json!({ "chat": "alpha", "request_id": "question-1" }),
            )
            .await
            .unwrap();
        let writes = world.writes.lock().unwrap();
        let (method, params) = writes.last().unwrap();
        assert_eq!(method, methods::QUEUE_COMMAND);
        assert_eq!(params["command"]["kind"], "dismissInput");
        assert_eq!(params["command"]["requestId"], "question-1");
        assert!(params["command"].get("answers").is_none());
        drop(writes);
        assert!(
            tools
                .call(
                    "dismiss_input",
                    json!({
                        "chat": "alpha", "request_id": "question-1",
                        "answers": [{ "question_id": "q", "labels": ["Yes"] }]
                    })
                )
                .await
                .unwrap_err()
                .contains("never accepts answers")
        );
    }

    #[tokio::test]
    async fn wait_on_an_idle_chat_returns_immediately() {
        let world = Arc::new(World::default());
        let tools = tools(world, Origin::default());
        let waited = tools
            .call(
                "wait_for_turn",
                json!({ "chat": "alpha", "timeout_secs": 5 }),
            )
            .await
            .unwrap();
        assert_eq!(waited["turn"]["outcome"], "completed");
        assert_eq!(waited["turn"]["replies"][0]["text"], "hello back");
    }

    #[tokio::test]
    async fn send_with_wait_keeps_waiting_until_a_turn_lands() {
        // The stub never grows a session row, so a send-then-wait must run
        // to its deadline rather than declaring the (unstarted) run done.
        let world = Arc::new(World::default());
        let tools = tools(world, Origin::default());
        let started = std::time::Instant::now();
        let sent = tools
            .call(
                "send_message",
                json!({ "chat": "alpha", "text": "hi", "wait": true, "timeout_secs": 1 }),
            )
            .await
            .unwrap();
        assert_eq!(sent["turn"]["outcome"], "timedOut");
        assert!(started.elapsed() >= Duration::from_millis(900));
        assert!(sent["turn"].get("note").is_none());
    }

    #[test]
    fn a_chat_caller_never_blocks_on_recipient_work() {
        assert_eq!(wait_duration(Some(3600), true), Duration::ZERO);
        assert_eq!(wait_duration(None, true), Duration::ZERO);
        assert_eq!(wait_duration(Some(30), true), Duration::ZERO);
        assert_eq!(wait_duration(Some(3600), false), MAX_WAIT);
        assert_eq!(wait_duration(None, false), DEFAULT_WAIT);
    }

    #[tokio::test]
    async fn a_chat_callers_timed_out_wait_says_to_end_the_turn() {
        let world = Arc::new(World::default());
        let tools = tools(
            world,
            Origin {
                chat_id: Some("chat-beta-2".into()),
                device_id: Some("dev-local".into()),
            },
        );
        let sent = tokio::time::timeout(
            Duration::from_millis(500),
            tools.call(
                "send_message",
                json!({ "chat": "alpha", "text": "hi", "wait": true, "timeout_secs": 3600 }),
            ),
        )
        .await
        .expect("a chat caller must not wait for recipient work")
        .unwrap();
        assert_eq!(sent["turn"]["outcome"], "timedOut");
        assert_eq!(sent["turn"]["note"], CHAT_WAIT_NOTE);
        let idle = tools
            .call("wait_for_turn", json!({ "chat": "alpha" }))
            .await
            .unwrap();
        assert_eq!(idle["turn"]["outcome"], "completed");
        assert_eq!(idle["turn"]["replies"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn initialize_and_list_over_jsonrpc() {
        let world = Arc::new(World::default());
        let tools = tools(world, Origin::default());
        let init = crate::jsonrpc::handle_request(
            &tools,
            json!(1),
            "initialize",
            json!({ "protocolVersion": "2025-03-26" }),
        )
        .await;
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], "harness");
        let list =
            crate::jsonrpc::handle_request(&tools, json!(2), "tools/list", Value::Null).await;
        assert!(list["result"]["tools"].as_array().unwrap().len() >= 10);
        let bad = crate::jsonrpc::handle_request(
            &tools,
            json!(3),
            "tools/call",
            json!({ "name": "nope" }),
        )
        .await;
        assert_eq!(bad["error"]["code"], -32602);
        let whoami = crate::jsonrpc::handle_request(
            &tools,
            json!(4),
            "tools/call",
            json!({ "name": "whoami" }),
        )
        .await;
        assert_eq!(whoami["result"]["isError"], false);
        assert_eq!(
            whoami["result"]["structuredContent"]["localDeviceId"],
            "dev-local"
        );
    }
    #[tokio::test]
    async fn show_visual_requires_origin_and_rejects_spoofed_or_unbounded_args() {
        let world = Arc::new(World::default());
        let no_chat = tools(world.clone(), Origin::default());
        assert!(no_chat.has("show_visual"));
        assert!(no_chat.list().iter().all(|t| t.name != "show_visual"));
        assert!(
            no_chat
                .call("show_visual", json!({"title":"Title", "script":"source"}))
                .await
                .unwrap_err()
                .contains("chat context")
        );
        let tools = tools(
            world.clone(),
            Origin {
                chat_id: Some("chat-beta-2".into()),
                device_id: None,
            },
        );
        let def = tools
            .list()
            .into_iter()
            .find(|t| t.name == "show_visual")
            .unwrap();
        assert_eq!(def.input_schema["additionalProperties"], false);
        assert_eq!(def.input_schema["required"], json!(["title", "script"]));
        for args in [
            json!({"title":"Title", "script":"source", "chat":"other"}),
            json!({"title":"Title", "script":"source", "chatId":"other"}),
            json!({"title":"Title", "script":"source", "id":"spoof"}),
            json!({"title":"Title", "script":"source", "targetDeviceId":"other"}),
            json!({"title":" ", "script":"source"}),
            json!({"title":"x".repeat(201), "script":"source"}),
            json!({"title":"Title", "script":"\n\t"}),
            json!({"title":"Title", "script":"é".repeat(32769)}),
        ] {
            assert!(tools.call("show_visual", args).await.is_err());
        }
        assert!(world.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn show_visual_injects_origin_and_uuid_and_preserves_source() {
        let world = Arc::new(World::default());
        let tools = tools(
            world.clone(),
            Origin {
                chat_id: Some("chat-beta-2".into()),
                device_id: None,
            },
        );
        let title = "界".repeat(200);
        let script = "é".repeat(32768);
        let reply = tools
            .call("show_visual", json!({"title":title, "script":script}))
            .await
            .unwrap();
        assert_eq!(reply["attached"], true);
        assert!(reply.get("script").is_none());
        let writes = world.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        let (method, params) = &writes[0];
        assert_eq!(method, methods::SHOW_VISUAL);
        assert_eq!(params["chatId"], "chat-beta-2");
        assert_eq!(params["title"], title);
        assert_eq!(params["script"], script);
        assert!(uuid::Uuid::parse_str(params["id"].as_str().unwrap()).is_ok());
    }

    #[tokio::test]
    async fn show_image_requires_origin_chat() {
        let world = Arc::new(World::default());
        let tools = tools(world.clone(), Origin::default());
        // Hidden without an injected origin: the tool cannot publish anywhere.
        assert!(tools.has("show_image"));
        assert!(tools.list().iter().all(|t| t.name != "show_image"));
        let err = tools
            .call("show_image", json!({ "path": "shot.png" }))
            .await
            .unwrap_err();
        assert!(err.contains("chat context"), "{err}");
        assert!(world.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn show_image_rejects_unknown_fields_so_chat_and_id_cannot_be_spoofed() {
        let world = Arc::new(World::default());
        let tools = tools(
            world.clone(),
            Origin {
                chat_id: Some("chat-beta-2".into()),
                device_id: Some("dev-local".into()),
            },
        );
        for args in [
            json!({ "path": "shot.png", "chat": "chat-alpha-1" }),
            json!({ "path": "shot.png", "id": "fixed-id" }),
            json!({ "path": "shot.png", "targetDeviceId": "dev-other" }),
            json!({ "path": "shot.png", "chatId": "chat-alpha-1" }),
        ] {
            let err = tools.call("show_image", args).await.unwrap_err();
            assert!(err.contains("invalid arguments"), "{err}");
        }
        assert!(world.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn show_image_forwards_origin_chat_path_caption_and_minted_id() {
        let world = Arc::new(World::default());
        let tools = tools(
            world.clone(),
            Origin {
                chat_id: Some("chat-beta-2".into()),
                device_id: Some("dev-local".into()),
            },
        );
        assert!(tools.list().iter().any(|t| t.name == "show_image"));
        let result = tools
            .call(
                "show_image",
                json!({ "path": "shots/one.png", "caption": "build pane" }),
            )
            .await
            .unwrap();
        assert_eq!(result["attached"], true);
        assert_eq!(result["mimeType"], "image/png");
        assert_eq!(result["name"], "build pane");
        // The success payload never echoes the workspace path or image bytes.
        assert!(result.get("path").is_none());
        assert!(result.get("bytes").is_none());
        assert!(result.get("base64").is_none());

        let writes = world.writes.lock().unwrap();
        let (method, params) = writes.iter().find(|(m, _)| m == "ShowImage").unwrap();
        assert_eq!(method, "ShowImage");
        assert_eq!(params["chatId"], "chat-beta-2");
        assert_eq!(params["path"], "shots/one.png");
        assert_eq!(params["caption"], "build pane");
        assert!(uuid::Uuid::parse_str(params["id"].as_str().unwrap()).is_ok());
    }

    #[tokio::test]
    async fn show_image_schema_and_length_validation() {
        let world = Arc::new(World::default());
        let tools = tools(
            world.clone(),
            Origin {
                chat_id: Some("chat-beta-2".into()),
                device_id: Some("dev-local".into()),
            },
        );
        let def = tools
            .list()
            .into_iter()
            .find(|t| t.name == "show_image")
            .unwrap();
        assert_eq!(
            def.description,
            "Display an existing screenshot or raster image inline in this chat for the user to inspect. The file must be inside the active chat workspace and within the image size limit. This attaches a copy; it does not capture the screen, generate an image, send a message, or start another model run."
        );
        assert_eq!(def.input_schema["additionalProperties"], false);
        assert_eq!(def.input_schema["required"], json!(["path"]));
        let path = &def.input_schema["properties"]["path"];
        assert_eq!(path["minLength"], 1);
        assert_eq!(path["maxLength"], 4096);
        assert_eq!(
            path["description"],
            "Image file path, relative to the active workspace or an absolute path within it."
        );
        let caption = &def.input_schema["properties"]["caption"];
        assert_eq!(caption["maxLength"], 200);
        assert_eq!(
            caption["description"],
            "Optional short label for the image preview."
        );

        // Blank/empty and oversize inputs are rejected before the engine call.
        for args in [
            json!({ "path": "" }),
            json!({ "path": "   " }),
            json!({ "path": "x".repeat(4097) }),
            json!({ "path": "ok.png", "caption": "c".repeat(201) }),
        ] {
            assert!(tools.call("show_image", args).await.is_err());
        }
        assert!(world.writes.lock().unwrap().is_empty());
        // A legal whitespace-bearing filename forwards verbatim.
        tools
            .call("show_image", json!({ "path": " shots/one.png " }))
            .await
            .unwrap();
        let writes = world.writes.lock().unwrap();
        let (_, params) = writes.iter().find(|(m, _)| m == "ShowImage").unwrap();
        assert_eq!(params["path"], " shots/one.png ");
    }

    #[tokio::test]
    async fn show_image_engine_failure_is_a_tool_error() {
        let world = Arc::new(World::default());
        let tools = tools(
            world.clone(),
            Origin {
                chat_id: Some("chat-beta-2".into()),
                device_id: Some("dev-local".into()),
            },
        );
        let err = tools
            .call("show_image", json!({ "path": "bad.png" }))
            .await
            .unwrap_err();
        assert!(err.contains("no active run"), "{err}");
    }

    #[tokio::test]
    async fn show_before_after_requires_origin_chat() {
        let world = Arc::new(World::default());
        let tools = tools(world.clone(), Origin::default());
        assert!(tools.has("show_before_after"));
        assert!(tools.list().iter().all(|t| t.name != "show_before_after"));
        let err = tools
            .call(
                "show_before_after",
                json!({ "before_path": "before.png", "after_path": "after.png" }),
            )
            .await
            .unwrap_err();
        assert!(err.contains("chat context"), "{err}");
        assert!(world.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn show_before_after_forwards_paired_before_and_after_images_in_order() {
        let world = Arc::new(World::default());
        let tools = tools(
            world.clone(),
            Origin {
                chat_id: Some("chat-beta-2".into()),
                device_id: Some("dev-local".into()),
            },
        );
        assert!(tools.list().iter().any(|t| t.name == "show_before_after"));
        let result = tools
            .call(
                "show_before_after",
                json!({
                    "before_path": "shots/before.png",
                    "after_path": "shots/after.png",
                    "caption": "Zen Settings header",
                }),
            )
            .await
            .unwrap();
        assert_eq!(result["attached"], true);
        assert_eq!(result["pair"], true);
        assert_eq!(result["before"]["name"], "Before: Zen Settings header");
        assert_eq!(result["after"]["name"], "After: Zen Settings header");

        let writes = world.writes.lock().unwrap();
        let show_calls: Vec<_> = writes.iter().filter(|(m, _)| m == "ShowImage").collect();
        assert_eq!(show_calls.len(), 2);
        assert_eq!(show_calls[0].1["chatId"], "chat-beta-2");
        assert_eq!(show_calls[0].1["path"], "shots/before.png");
        assert_eq!(show_calls[0].1["caption"], "Before: Zen Settings header");
        assert_eq!(show_calls[1].1["chatId"], "chat-beta-2");
        assert_eq!(show_calls[1].1["path"], "shots/after.png");
        assert_eq!(show_calls[1].1["caption"], "After: Zen Settings header");
        assert_ne!(show_calls[0].1["id"], show_calls[1].1["id"]);
    }

    #[tokio::test]
    async fn show_before_after_respects_design_before_after_setting_toggle() {
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = TempDirGuard(
            std::env::temp_dir().join(format!("harness-settings-test-{}", uuid::Uuid::new_v4())),
        );
        std::fs::create_dir_all(&dir.0).unwrap();

        let world = Arc::new(World::default());
        let origin = Origin {
            chat_id: Some("chat-beta-2".into()),
            device_id: Some("dev-local".into()),
        };

        // Default (missing setting key) enables show_before_after and advertises instructions.
        std::fs::write(dir.0.join("nano-ui-settings.json"), "{}").unwrap();
        let mut t = tools(world.clone(), origin.clone());
        t.settings_dir = Some(dir.0.clone());
        assert!(t.design_before_after_enabled());
        assert!(t.list().iter().any(|d| d.name == "show_before_after"));
        let init_on = crate::jsonrpc::handle_request(&t, json!(1), "initialize", json!({})).await;
        assert!(
            init_on["result"]["instructions"]
                .as_str()
                .unwrap()
                .contains("show_before_after")
        );

        // Explicitly disabling hides the tool, strips prompt guidance, and rejects calls.
        std::fs::write(
            dir.0.join("nano-ui-settings.json"),
            r#"{"designBeforeAfterEnabled":false}"#,
        )
        .unwrap();
        assert!(!t.design_before_after_enabled());
        assert!(t.list().iter().all(|d| d.name != "show_before_after"));
        let init_off = crate::jsonrpc::handle_request(&t, json!(2), "initialize", json!({})).await;
        assert!(
            !init_off["result"]["instructions"]
                .as_str()
                .unwrap()
                .contains("show_before_after")
        );
        let err = t
            .call(
                "show_before_after",
                json!({ "before_path": "b.png", "after_path": "a.png" }),
            )
            .await
            .unwrap_err();
        assert!(err.contains("disabled in Settings"), "{err}");
    }

    #[tokio::test]
    async fn read_only_tools_serialize_read_only_hint_annotations() {
        let world = Arc::new(World::default());
        let origin = Origin {
            chat_id: Some("chat-beta-2".into()),
            device_id: Some("dev-local".into()),
        };
        let t = tools(world, origin);
        let list = serde_json::to_value(t.list()).unwrap();
        let arr = list.as_array().unwrap();
        let expected_ro = [
            "whoami",
            "list_devices",
            "list_projects",
            "list_harnesses",
            "list_models",
            "list_chats",
            "get_chat",
            "read_chat",
            "list_rooms",
            "room_inbox",
            "list_bots",
        ];
        let mut ro_seen = Vec::new();
        for item in arr {
            let name = item["name"].as_str().unwrap();
            if expected_ro.contains(&name) {
                assert_eq!(item["annotations"]["readOnlyHint"], json!(true), "{name}");
                ro_seen.push(name);
            } else {
                assert!(
                    item.get("annotations").is_none(),
                    "unexpected annotations on {name}"
                );
            }
        }
        assert_eq!(ro_seen.len(), expected_ro.len());
    }
}
