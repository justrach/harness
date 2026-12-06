//! harness-rpc — the typed control plane (UiRpc / ControlRpc) over WebSocket + in-memory
//! transports, plus the device-room relay transport ({s,k,to,from} frames — [`device_room`]).
//!
//! Framing: ndjson envelopes, one JSON object per WebSocket text message (or per line on
//! byte transports), matching the shape of harness's Effect RPC without the Effect runtime:
//!
//! - client → server: `{id, method, params}` to invoke, `{id, cancel: true}` to stop a stream;
//! - server → client: `{id, ok}` / `{id, err}` for unary calls,
//!   `{id, item}`* then `{id, done: true}` (or `{id, err}`) for streams.
//!
//! The server dispatches into an [`RpcService`]; the [`RpcClient`] offers `call` and
//! `subscribe`. Both ends run over any pair of string channels, so the in-memory transport
//! ([`memory_client`]) exercises the exact same code path as the WebSocket one.

use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};

mod client;
pub mod git_actions;
pub use git_actions::*;
pub mod github_repository;
pub use github_repository::*;
pub mod device_room;
mod server;
mod ws;

pub use client::{RpcClient, RpcSubscription, connect_ws};
pub use device_room::{
    DeviceFrameHeader, DeviceLink, HostRelay, HostRelayConfig, LinkCache, LinkCacheConfig,
    NudgeHandler, PeerLiveness, PeerLivenessProbe, StaticToken, TokenError, TokenSource,
    decode_device_frame, device_room_ws_url, encode_device_frame,
};
pub use server::{serve_connection, serve_ws_listener};

/// RPC method names — single source of truth for both ends.
/// Full surface: docs/research/feature-inventory.md §2.
pub mod methods {
    pub const WATCH_PREVIEWS: &str = "WatchPreviews";
    pub const LIST_HARNESSES: &str = "ListHarnesses";
    pub const CANCEL_INSTALL: &str = "CancelInstall";
    pub const INSTALL_HARNESS: &str = "InstallHarness";
    /// Flip a harness's enablement on the target device (Settings → Agents);
    /// replies with the device's fresh `ListHarnesses` catalog.
    pub const GET_TITLE_SETTINGS: &str = "GetTitleSettings";
    pub const SET_TITLE_SETTINGS: &str = "SetTitleSettings";
    pub const GENERATE_CUSTOM_THEME: &str = "GenerateCustomTheme";
    pub const GET_GRAFF_DRAFT_SUBAGENTS: &str = "GetGraffDraftSubagents";
    pub const SET_GRAFF_DRAFT_SUBAGENTS: &str = "SetGraffDraftSubagents";
    /// Where graff starts automatic compaction, as a percent of the context
    /// window; `null` is graff's own default (80%).
    pub const GET_GRAFF_COMPACT_AT: &str = "GetGraffCompactAt";
    pub const SET_GRAFF_COMPACT_AT: &str = "SetGraffCompactAt";
    /// Keep the device awake while its agents work. Replies
    /// `{ enabled, supported }`; `supported: false` where the engine cannot
    /// hold a sleep assertion (clients hide the setting there).
    pub const GET_KEEP_AWAKE: &str = "GetKeepAwake";
    pub const SET_KEEP_AWAKE: &str = "SetKeepAwake";
    pub const SET_HARNESS_ENABLED: &str = "SetHarnessEnabled";
    /// The device's default autonomy (`read-only` / `workspace` /
    /// `full-access`), stamped onto every run's sandbox and auto-approve.
    /// Replies `{ autonomy, chosen }`; `chosen: false` is the untouched
    /// full-access fallback existing installs keep.
    pub const GET_AUTONOMY: &str = "GetAutonomy";
    pub const SET_AUTONOMY: &str = "SetAutonomy";
    pub const LIST_MODELS: &str = "ListModels";
    pub const LIST_SKILLS: &str = "ListSkills";
    pub const LIST_COMMANDS: &str = "ListCommands";
    pub const QUEUE_COMMAND: &str = "QueueCommand";
    pub const TAKE_PROJECT_ACTION_SETUP: &str = "TakeProjectActionSetup";
    /// Peer-to-peer delivery fallback: the SENDER's engine forwards a queued
    /// command entry (client-minted id and all) straight over the device-room
    /// link when its chat2 rows can't reach the edge but the host's peer link
    /// is alive. The host claims the id in its processed ledger before
    /// executing, so the doc row arriving later dedupes to a no-op —
    /// exactly-once by construction. Params `{chatId, entry}`.
    pub const RELAY_COMMAND: &str = "RelayCommand";
    /// User-driven delivery retry for a chat with unadopted queued sends:
    /// fresh chat2 socket, host nudge, drain pass, and a new delivery escort
    /// per pending command. Params `{chatId}`; IPC-only.
    pub const RETRY_DELIVERY: &str = "RetryDelivery";
    pub const WATCH_DOC_MESSAGES: &str = "WatchDocMessages";
    /// Explicit user navigation, `{chatId}`. Prioritizes this device's sync
    /// connection; automatic subscriptions and retries must not call it.
    pub const FOCUS_CHAT: &str = "FocusChat";
    /// Messages typed while the agent was busy, held on the chat doc so every
    /// device sees the same queue. `{ chatId }` → `{ items: QueuedMessage[] }`.
    pub const WATCH_QUEUE: &str = "WatchQueue";
    /// Running tools' live output on the chat's host (graff's subagent
    /// logs); never synced. `{ chatId }` → `{ items: ToolProgressItem[] }`.
    pub const WATCH_TOOL_PROGRESS: &str = "WatchToolProgress";
    /// Append to the queue. `{ chatId, text, attachments?, holdForTurnEnd? }` → `{ id }`.
    pub const QUEUE_MESSAGE: &str = "QueueMessage";
    /// Retype a queued message; empty text deletes it.
    /// `{ chatId, id, text }` → `{ changed }`.
    pub const UPDATE_QUEUED_MESSAGE: &str = "UpdateQueuedMessage";
    /// Acquire a host-authoritative edit lease for one queued row.
    pub const BEGIN_QUEUED_MESSAGE_EDIT: &str = "BeginQueuedMessageEdit";
    /// Renew an acquired queue edit lease.
    pub const RENEW_QUEUED_MESSAGE_EDIT: &str = "RenewQueuedMessageEdit";
    /// Commit, cancel, discard, or explicitly release an acquired edit.
    pub const FINISH_QUEUED_MESSAGE_EDIT: &str = "FinishQueuedMessageEdit";
    /// Reorder. `{ chatId, id, toIndex }` → `{ changed }`.
    pub const MOVE_QUEUED_MESSAGE: &str = "MoveQueuedMessage";
    pub const REMOVE_QUEUED_MESSAGE: &str = "RemoveQueuedMessage";
    /// Interrupt whatever is running and send this one. `{ chatId, id }` → `{ sent }`.
    pub const SEND_QUEUED_MESSAGE_NOW: &str = "SendQueuedMessageNow";
    /// Publish a workspace raster image inline in a chat with a live run.
    /// Local-only: the run and its workspace live on this device, so this
    /// method is deliberately NOT in the forwarding allowlist. Params
    /// `{ chatId, id, path, caption? }` → `{ attached, id, name, mimeType }`.
    pub const SHOW_IMAGE: &str = "ShowImage";
    /// Publish bounded inline native visual data into a local live run.
    /// Local-owner only, never forwarded. `{ chatId, id, title, script }`.
    pub const SHOW_VISUAL: &str = "ShowVisual";
    /// Steer this row into the live turn without interrupting it.
    /// `{ chatId, id }` → `{ sent }`.
    pub const STEER_QUEUED_MESSAGE_NOW: &str = "SteerQueuedMessageNow";
    /// Nudge every open room client to verify liveness NOW (window focus,
    /// app foregrounded). No params; IPC-only. Each room ignores the hint
    /// unless it has been broadcast-quiet ≥30s, so this is cheap to spam.
    pub const PROBE_SYNC: &str = "ProbeSync";
    /// Live sync introspection (`harness sync` / debug surfaces): per-room
    /// connection state, last pushed-frame/ack ages, rejoin/probe/resync
    /// counters for the workspace room and every open chat doc. No params;
    /// IPC-only.
    pub const SYNC_STATUS: &str = "SyncStatus";
    /// Pushed edge-connectivity posture (`harness_proto::Connectivity`):
    /// current value first, then every change — the connection pill /
    /// composer-honesty / queued-badge feed. No params; IPC-only.
    pub const WATCH_CONNECTIVITY: &str = "WatchConnectivity";
    /// In-flight queued-attachment transfers (`harness_proto::TransferProgress`
    /// list): current set first, then a fresh snapshot per landed chunk —
    /// the sending thumbnail's percent-ring feed. No params; IPC-only.
    pub const WATCH_TRANSFERS: &str = "WatchTransfers";
    pub const WATCH_CHATS: &str = "WatchChats";
    pub const WATCH_SIDEBAR_PREFERENCES: &str = "WatchSidebarPreferences";
    pub const WATCH_DEVICES: &str = "WatchDevices";
    pub const WATCH_SESSIONS: &str = "WatchSessions";
    /// Spaces registry (device+folder pairs) from the workspace doc.
    pub const WATCH_SPACES: &str = "WatchSpaces";
    /// Entity mutations against the workspace doc (feature-inventory §2 DataRpc).
    /// Params are tagged `{op: createChat|createSpace|renameSpace|deleteSpace|
    /// renameChat|setChatArchived|deleteChat|renameDevice|markChatSeen, …}`.
    pub const MUTATE: &str = "Mutate";
    /// This engine's identity → `{deviceId}` (IPC-only; never relay-forwarded —
    /// the answer is about whichever engine you are directly connected to).
    pub const LOCAL_DEVICE: &str = "LocalDevice";
    /// This engine runtime's fixed device and workspace identity.
    pub const ENGINE_INFO: &str = "EngineInfo";
    /// Readiness barrier for the engine runtime. The call completes once stores
    /// and journals are assembled, or fails with the assembly error.
    pub const ENGINE_READY: &str = "EngineReady";
    /// Ask a headless IPC owner to drain its runtime and exit successfully.
    /// Headed IPC owners do not implement this method: closing another app's
    /// engine behind its windows would leave that process unusable.
    pub const STOP_ENGINE: &str = "StopEngine";
    pub const AUTH_STATUS: &str = "AuthStatus";
    // AuthRpc mutations (feature-inventory §2 AuthRpc; IPC-only).
    pub const SIGN_IN: &str = "SignIn";
    pub const SIGN_IN_HEADLESS: &str = "SignInHeadless";
    pub const COMPLETE_SIGN_IN: &str = "CompleteSignIn";
    pub const SIGN_OUT: &str = "SignOut";
    // "Sign in with Codegraff" (engine codegraff_auth; identity only).
    pub const CODEGRAFF_SIGN_IN: &str = "CodegraffSignIn";
    pub const CODEGRAFF_AUTH_STATUS: &str = "CodegraffAuthStatus";
    pub const CODEGRAFF_USAGE: &str = "CodegraffUsage";
    pub const CODEGRAFF_SIGN_OUT: &str = "CodegraffSignOut";
    /// `{cwd?, limit?}` → conversations from Claude Code, Codex and graff found on this
    /// device that CodeGraff doesn't have yet, newest first.
    pub const EXTERNAL_HISTORY_LIST: &str = "ExternalHistoryList";
    /// `{sessions?: [{source, id}], cwd?}` → import those (or, without `sessions`, every
    /// one the list shows for `cwd`) as chats. Returns `{imported, skipped, errors, chatIds}`.
    pub const EXTERNAL_HISTORY_IMPORT: &str = "ExternalHistoryImport";
    /// `{reference}` → preview a local or archived Codex conversation without importing it.
    pub const CODEX_CONVERSATION_PREVIEW: &str = "CodexConversationPreview";
    /// `{reference, cwd?}` → import a Codex conversation for continuation in graff, or reopen it.
    /// Returns `{chatId, alreadyImported}`.
    pub const CODEX_CONVERSATION_IMPORT: &str = "CodexConversationImport";
    /// The account's recent CodeGraff PR-agent runs (`GET /v1/jobs`).
    pub const CODEGRAFF_JOBS: &str = "CodegraffJobs";
    /// Cancel one PR-agent run (`POST /v1/jobs/:id/cancel`).
    pub const CODEGRAFF_CANCEL_JOB: &str = "CodegraffCancelJob";
    /// The account's cloud sandboxes (`GET /v1/sandboxes`); `enabled: false` hides the card.
    pub const CODEGRAFF_SANDBOXES: &str = "CodegraffSandboxes";
    /// `{size?}` → create the account's CodeGraff cloud sandbox (fleet, persistent, kept running),
    /// `size` a personal size id from the list's `sizes` (default size when absent).
    pub const CODEGRAFF_CREATE_SANDBOX: &str = "CodegraffCreateSandbox";
    /// `{}` → a temporary API/tool sandbox (`auto`, ephemeral, 30 minutes). Fleet first with
    /// Daytona fallback, no CodeGraff device setup, personal size or keep-running renewal.
    pub const CODEGRAFF_CREATE_TEMPORARY_SANDBOX: &str = "CodegraffCreateTemporarySandbox";
    /// `{id, action}` on one sandbox: `start` (wake, kept running), `stop` (pause), `delete`,
    /// or `keep-running-on` / `keep-running-off` (whether the gateway renews its window).
    pub const CODEGRAFF_SANDBOX_ACTION: &str = "CodegraffSandboxAction";
    /// The account's GitHub CI runners (`GET /v1/github/runners`): `null` while signed out,
    /// `{available: false}` from a gateway without them.
    pub const CODEGRAFF_GITHUB_RUNNERS: &str = "CodegraffGithubRunners";
    /// `{action, installationId, …}` on one GitHub installation: `installation` (budgets, max
    /// concurrent jobs), `repo` (`fullName`, `enabled?`, `defaultSize?`) or `disconnect`.
    pub const CODEGRAFF_GITHUB_RUNNER_ACTION: &str = "CodegraffGithubRunnerAction";
    /// Agent rooms: one call to the edge's `/rooms…` or `/room/{id}/…` routes
    /// (`{method, path, query?, body?}` → `{status, body}`), made with the
    /// engine's own sign-in. harness-mcp's room tools compose it.
    pub const ROOM_REQUEST: &str = "RoomRequest";
    // browse Connected apps (engine browse_link; local only).
    pub const BROWSE_LINK_STATUS: &str = "BrowseLinkStatus";
    pub const BROWSE_LINK_PAIR: &str = "BrowseLinkPair";
    pub const BROWSE_LINK_DISCONNECT: &str = "BrowseLinkDisconnect";
    pub const LIST_ORGS: &str = "ListOrgs";
    pub const CREATE_ORG: &str = "CreateOrg";
    pub const SELECT_ORG: &str = "SelectOrg";
    /// One-time local→synced profile import: what's importable (unary).
    pub const LOCAL_IMPORT_STATUS: &str = "LocalImportStatus";
    /// One-time local→synced profile import: run it (stream of progress items).
    pub const IMPORT_LOCAL_WORKSPACE: &str = "ImportLocalWorkspace";
    // Repos / worktrees / folders (ControlRpc, relay-forwardable).
    pub const LIST_REPOS: &str = "ListRepos";
    pub const ADD_REPO: &str = "AddRepo";
    pub const CLONE_REPO: &str = "CloneRepo";
    pub const CREATE_REPO: &str = "CreateRepo";
    pub const LIST_BRANCHES: &str = "ListBranches";
    pub const LIST_REFS: &str = "ListRefs";
    pub const LIST_GIT_HISTORY: &str = "ListGitHistory";
    /// Fuzzy commit-subject / SHA search over the complete public history.
    pub const SEARCH_GIT_HISTORY: &str = "SearchGitHistory";
    /// Resolve hosted profile images for a page of Git commit authors.
    pub const RESOLVE_GIT_AVATARS: &str = "ResolveGitAvatars";
    /// Update remote-tracking refs without changing HEAD, the index, or files.
    pub const FETCH_ALL: &str = "FetchAll";
    pub const SWITCH_REF: &str = "SwitchRef";
    pub const LIST_FOLDERS: &str = "ListFolders";
    /// The device's browse roots: home plus mounted drives/volumes.
    pub const LIST_DRIVES: &str = "ListDrives";
    /// Fuzzy relative-path search rooted in a known chat or space checkout.
    pub const SEARCH_FILES: &str = "SearchFiles";
    // Device-local workspace filesystem operations. All are relay-forwardable;
    // WatchWorkspaceFiles is the only streaming method in this group.
    pub const LIST_WORKSPACE_DIRECTORY: &str = "ListWorkspaceDirectory";
    pub const SEARCH_WORKSPACE_FILES: &str = "SearchWorkspaceFiles";
    pub const READ_WORKSPACE_IMAGE: &str = "ReadWorkspaceImage";
    pub const READ_WORKSPACE_FILE: &str = "ReadWorkspaceFile";
    pub const WRITE_WORKSPACE_FILE: &str = "WriteWorkspaceFile";
    pub const WATCH_WORKSPACE_FILES: &str = "WatchWorkspaceFiles";
    pub const CREATE_WORKTREE: &str = "CreateWorktree";
    pub const DELETE_WORKTREE: &str = "DeleteWorktree";
    /// Land, archive or remove the Graff-owned worktree a chat runs in.
    /// `{ chatId, action: "merge"|"archive"|"remove"|"discard" }` →
    /// `{ outcome: "done"|"kept"|"failed", message }`; on "done" the chat
    /// moves back to the main checkout. Host-only.
    pub const GRAFF_WORKTREE_ACTION: &str = "GraffWorktreeAction";
    // Project Actions are private state on the device that owns the project.
    pub const LIST_PROJECT_ACTIONS: &str = "ListProjectActions";
    pub const UPSERT_PROJECT_ACTION: &str = "UpsertProjectAction";
    pub const DELETE_PROJECT_ACTION: &str = "DeleteProjectAction";
    pub const RUN_PROJECT_ACTION: &str = "RunProjectAction";
    // Terminals (ControlRpc, relay-forwardable; SubscribeTerminal streams).
    pub const OPEN_TERMINAL: &str = "OpenTerminal";
    pub const SUBSCRIBE_TERMINAL: &str = "SubscribeTerminal";
    pub const WRITE_TERMINAL: &str = "WriteTerminal";
    pub const RESIZE_TERMINAL: &str = "ResizeTerminal";
    pub const CLOSE_TERMINAL: &str = "CloseTerminal";
    // iOS Simulators on the target device (ControlRpc, relay-forwardable;
    // WatchSimulatorScreen streams JPEG frames).
    pub const LIST_SIMULATORS: &str = "ListSimulators";
    /// Install the streaming helper: the user's consent step.
    pub const SET_UP_SIMULATORS: &str = "SetUpSimulators";
    pub const BOOT_SIMULATOR: &str = "BootSimulator";
    pub const SHUTDOWN_SIMULATOR: &str = "ShutdownSimulator";
    pub const WATCH_SIMULATOR_SCREEN: &str = "WatchSimulatorScreen";
    pub const SIMULATOR_INPUT: &str = "SimulatorInput";
    // Pages the target device serves on localhost, rendered there by a
    // headless browser (ControlRpc, relay-forwardable). WatchLocalhostPage
    // streams JPEG frames; LocalhostPageInput sends taps, typing and
    // navigation back; ListLocalhostServers lists what answers HTTP there.
    pub const WATCH_LOCALHOST_PAGE: &str = "WatchLocalhostPage";
    pub const LOCALHOST_PAGE_INPUT: &str = "LocalhostPageInput";
    pub const LIST_LOCALHOST_SERVERS: &str = "ListLocalhostServers";
    /// Checkout-diff stream for the target device's chats (DataRpc,
    /// relay-forwardable — diffs are produced where the checkout lives).
    pub const WATCH_CHECKOUT_DIFFS: &str = "WatchCheckoutDiffs";
    pub const WATCH_WORKSPACE_GIT_STATUS: &str = "WatchWorkspaceGitStatus";
    /// Current pull request for one checkout, resolved on the checkout's host device.
    pub const WATCH_CHECKOUT_CHANGE_REQUEST: &str = "WatchCheckoutChangeRequest";
    /// Merge the open pull request a chat's checkout branch has, on the
    /// checkout's host. `{ cwd, branch?, number }` → `ChangeRequestMergeResult`.
    /// The host re-resolves the branch and merges only that open PR.
    pub const MERGE_CHANGE_REQUEST: &str = "MergeChangeRequest";
    pub const GET_CHECKOUT_DIFF: &str = "GetCheckoutDiff";
    /// Permanently restore one chat-owned checkout to its current HEAD and
    /// remove only its untracked, non-ignored paths.
    pub const DISCARD_WORKING_TREE: &str = "DiscardWorkingTree";
    pub const GET_CHECKOUT_GIT_STATE: &str = "GetCheckoutGitState";
    pub const BROWSE_CHECKOUT_GITHUB: &str = "BrowseCheckoutGitHub";
    pub const APPLY_CHECKOUT_GIT_ACTION: &str = "ApplyCheckoutGitAction";
    pub const GET_CHECKOUT_FILE_DIFF_TEXT: &str = "GetCheckoutFileDiffText";
    // Agent accounts (ControlRpc, relay-forwardable — CLI logins are per-device).
    pub const LIST_AGENT_ACCOUNTS: &str = "ListAgentAccounts";
    pub const ACTIVATE_AGENT_ACCOUNT: &str = "ActivateAgentAccount";
    pub const FORGET_AGENT_ACCOUNT: &str = "ForgetAgentAccount";
    pub const START_AGENT_LOGIN: &str = "StartAgentLogin";
    pub const COMPLETE_AGENT_LOGIN: &str = "CompleteAgentLogin";
    pub const POLL_AGENT_LOGIN: &str = "PollAgentLogin";
    pub const CANCEL_AGENT_LOGIN: &str = "CancelAgentLogin";
    // graff's own provider sign-ins (xAI, Kimi, Z.AI; `StartAgentLogin` takes a
    // `provider` for the sign-in itself). Same per-device forwarding.
    pub const LIST_GRAFF_LOGINS: &str = "ListGraffLogins";
    pub const SIGN_OUT_GRAFF_LOGIN: &str = "SignOutGraffLogin";
    // graff's MCP servers on a device (`graff mcp status|reconnect|enable|
    // disable|login`); per-device like the sign-ins above.
    pub const LIST_NATIVE_EXTENSIONS: &str = "ListNativeExtensions";
    pub const INVOKE_NATIVE_EXTENSION: &str = "InvokeNativeExtension";
    pub const LIST_MCP_SERVERS: &str = "ListMcpServers";
    pub const MCP_SERVER_ACTION: &str = "McpServerAction";
    // graff's Bots on a device (`graff bot --user …`): standing roles with
    // their own memory and routines; per-device like the MCP servers.
    pub const BOTS_STATE: &str = "BotsState";
    pub const BOT_DETAIL: &str = "BotDetail";
    pub const BOT_ACTION: &str = "BotAction";
    pub const RUN_BOT: &str = "RunBot";
    // Uploads / attachments (ControlRpc, relay-forwardable — target the chat's host device).
    pub const UPLOAD_CHUNK: &str = "UploadChunk";
    pub const UPLOAD_COMMIT: &str = "UploadCommit";
    pub const READ_ATTACHMENT_CHUNK: &str = "ReadAttachmentChunk";
    /// Lazy full-tool-output fetch from the R2 sidecar by doc-resident ref
    /// (chat2-sync A3). Edge-direct from any device — never relay-forwarded.
    pub const FETCH_TOOL_BLOB: &str = "FetchToolBlob";
    // Updates (ControlRpc, relay-forwardable — a device reports/applies its own
    // binary's update). Stream: current UpdateStatus, then every change.
    pub const UPDATE_STATUS: &str = "UpdateStatus";
    /// Download + apply the newest release on the target device (symlink-managed
    /// installs; the service restart is scheduled after the reply flushes).
    pub const APPLY_UPDATE: &str = "ApplyUpdate";
    /// Run the release check now instead of waiting for its schedule; the
    /// result arrives on the `UpdateStatus` stream.
    pub const CHECK_FOR_UPDATES: &str = "CheckForUpdates";
    /// Request one managed-host update, deferred until no chats or terminals
    /// are active. Never fall back to ApplyUpdate on an older host.
    pub const QUEUE_UPDATE: &str = "QueueUpdate";

    // Independently-installed agent CLI updates (ControlRpc, relay-forwardable).
    pub const WATCH_HARNESS_UPDATES: &str = "WatchHarnessUpdates";
    pub const CHECK_HARNESS_UPDATES: &str = "CheckHarnessUpdates";
    pub const APPLY_HARNESS_UPDATE: &str = "ApplyHarnessUpdate";
    pub const CANCEL_HARNESS_UPDATE: &str = "CancelHarnessUpdate";
    pub const DISMISS_HARNESS_UPDATE: &str = "DismissHarnessUpdate";
    pub const SET_HARNESS_UPDATE_POLICY: &str = "SetHarnessUpdatePolicy";
}

#[derive(Debug, thiserror::Error)]
pub enum RpcError {
    #[error("unknown method: {0}")]
    UnknownMethod(String),
    #[error("bad params: {0}")]
    BadParams(String),
    #[error("{0}")]
    Failed(String),
    #[error("transport: {0}")]
    Transport(String),
    #[error("connection closed")]
    Closed,
}

/// A client-originated frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientFrame {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub params: serde_json::Value,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancel: bool,
}

/// A server-originated frame. Exactly one of `ok` / `err` / `item` / `done` is meaningful.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerFrame {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub err: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub done: bool,
}

/// What a service returns for one invocation.
pub enum RpcReply {
    /// Unary response — sent as `{id, ok}`.
    Value(serde_json::Value),
    /// Pre-serialized unary JSON payload — sent as `{id, ok}` in a single pass.
    Raw(Box<serde_json::value::RawValue>),
    /// Stream — each item sent as `{id, item}`, then `{id, done: true}` when it ends.
    Stream(BoxStream<'static, serde_json::Value>),
    /// Pre-serialized stream items — each sent as `{id, item}` in a single pass.
    StreamRaw(BoxStream<'static, Box<serde_json::value::RawValue>>),
}

impl RpcReply {
    /// Serialize a value directly into a single-pass unary reply.
    pub fn value<T: Serialize>(value: &T) -> Result<Self, RpcError> {
        serde_json::value::to_raw_value(value)
            .map(RpcReply::Raw)
            .map_err(|e| RpcError::Failed(format!("serialize response: {e}")))
    }

    /// Decode a unary reply into a `serde_json::Value` (for direct in-process callers/tests).
    pub fn into_value(self) -> Result<serde_json::Value, RpcError> {
        match self {
            RpcReply::Value(v) => Ok(v),
            RpcReply::Raw(raw) => serde_json::from_str(raw.get())
                .map_err(|e| RpcError::Failed(format!("parse raw response: {e}"))),
            RpcReply::Stream(_) | RpcReply::StreamRaw(_) => {
                Err(RpcError::Failed("expected unary reply, got stream".into()))
            }
        }
    }

    /// Convert a stream reply into a stream of `serde_json::Value` (for direct in-process callers/tests).
    pub fn into_stream(self) -> Result<BoxStream<'static, serde_json::Value>, RpcError> {
        use futures::StreamExt;
        match self {
            RpcReply::Stream(s) => Ok(s),
            RpcReply::StreamRaw(s) => Ok(s
                .filter_map(|raw| async move { serde_json::from_str(raw.get()).ok() })
                .boxed()),
            RpcReply::Value(_) | RpcReply::Raw(_) => {
                Err(RpcError::Failed("expected stream reply, got unary".into()))
            }
        }
    }
}

/// Server-side dispatch: one implementation serves every transport.
#[async_trait]
pub trait RpcService: Send + Sync + 'static {
    async fn handle(&self, method: &str, params: serde_json::Value) -> Result<RpcReply, RpcError>;
}

/// Deserialize typed params out of the envelope's `params` value.
pub fn parse_params<T: serde::de::DeserializeOwned>(
    params: serde_json::Value,
) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|e| RpcError::BadParams(e.to_string()))
}

/// Spawn an in-memory server for `service` and return a connected client.
/// Same envelopes, same dispatch loop as the WebSocket path — the in-process UI
/// transport (ARCHITECTURE §1 "zero serialization shortcuts").
pub fn memory_client(service: Arc<dyn RpcService>) -> RpcClient {
    let (client_out, server_in) = tokio::sync::mpsc::channel::<String>(256);
    let (server_out, client_in) = tokio::sync::mpsc::channel::<String>(256);
    tokio::spawn(serve_connection(service, server_out, server_in));
    RpcClient::new(client_out, client_in)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use std::sync::Mutex;

    struct TestService;

    struct CancelAwareService {
        dropped: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            if let Some(dropped) = self.0.take() {
                let _ = dropped.send(());
            }
        }
    }

    #[async_trait]
    impl RpcService for CancelAwareService {
        async fn handle(
            &self,
            method: &str,
            _params: serde_json::Value,
        ) -> Result<RpcReply, RpcError> {
            if method != methods::WATCH_CHECKOUT_CHANGE_REQUEST && method != "Silent" {
                return Err(RpcError::UnknownMethod(method.into()));
            }
            let guard = DropSignal(self.dropped.lock().unwrap().take());
            let stream = futures::stream::unfold(guard, |guard| async move {
                let item = std::future::pending::<Option<(serde_json::Value, DropSignal)>>().await;
                drop(guard);
                item
            });
            Ok(RpcReply::Stream(stream.boxed()))
        }
    }

    #[async_trait]
    impl RpcService for TestService {
        async fn handle(
            &self,
            method: &str,
            params: serde_json::Value,
        ) -> Result<RpcReply, RpcError> {
            match method {
                "Echo" => Ok(RpcReply::Value(params)),
                "Count" => {
                    let n = params.get("n").and_then(|v| v.as_u64()).unwrap_or(0);
                    Ok(RpcReply::Stream(
                        futures::stream::iter((0..n).map(|i| serde_json::json!(i))).boxed(),
                    ))
                }
                "Never" => Ok(RpcReply::Stream(futures::stream::pending().boxed())),
                "Boom" => Err(RpcError::Failed("boom".into())),
                other => Err(RpcError::UnknownMethod(other.into())),
            }
        }
    }

    #[tokio::test]
    async fn memory_call_stream_and_error() {
        let client = memory_client(Arc::new(TestService));

        let echoed = client
            .call("Echo", serde_json::json!({"x": 1}))
            .await
            .unwrap();
        assert_eq!(echoed, serde_json::json!({"x": 1}));

        let mut items = client
            .subscribe("Count", serde_json::json!({"n": 3}))
            .await
            .unwrap();
        let mut seen = Vec::new();
        while let Some(v) = items.recv().await {
            seen.push(v);
        }
        assert_eq!(
            seen,
            vec![
                serde_json::json!(0),
                serde_json::json!(1),
                serde_json::json!(2)
            ]
        );

        let err = client
            .call("Boom", serde_json::Value::Null)
            .await
            .unwrap_err();
        assert!(matches!(err, RpcError::Failed(m) if m == "boom"));
    }

    /// Tab-freeze regression: a consumer that stops reading one stream must
    /// not stall unary replies or other streams on the same connection.
    #[tokio::test]
    async fn stalled_stream_consumer_does_not_block_calls_or_other_streams() {
        let client = memory_client(Arc::new(TestService));
        let stalled = client
            .subscribe("Count", serde_json::json!({"n": 600}))
            .await
            .unwrap();
        let echoed = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.call("Echo", serde_json::json!("still alive")),
        )
        .await
        .expect("a stalled stream must not block unary calls")
        .unwrap();
        assert_eq!(echoed, serde_json::json!("still alive"));
        let mut other = client
            .subscribe("Count", serde_json::json!({"n": 2}))
            .await
            .unwrap();
        let first = tokio::time::timeout(std::time::Duration::from_secs(2), other.recv())
            .await
            .expect("a stalled stream must not block other streams");
        assert_eq!(first, Some(serde_json::json!(0)));
        drop(stalled);
    }

    /// A consumer that is merely behind still receives every item, in order.
    #[tokio::test]
    async fn backlogged_stream_preserves_order_and_completeness() {
        let client = memory_client(Arc::new(TestService));
        let mut items = client
            .subscribe("Count", serde_json::json!({"n": 900}))
            .await
            .unwrap();
        // Let the producer run well past the consumer queue before reading.
        client
            .call("Echo", serde_json::json!("sync"))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let mut seen = Vec::new();
        while let Some(v) = items.recv().await {
            seen.push(v.as_u64().unwrap());
        }
        assert_eq!(seen, (0..900).collect::<Vec<_>>());
    }

    /// A consumer that never catches up is cut off (and its stream ends) once
    /// its backlog is full, bounding memory without freezing the connection.
    #[tokio::test]
    async fn stuck_stream_is_cancelled_after_its_backlog_fills() {
        let client = memory_client(Arc::new(TestService));
        let mut items = client
            .subscribe("Count", serde_json::json!({"n": 5000}))
            .await
            .unwrap();
        client
            .call("Echo", serde_json::json!("sync"))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let mut seen = Vec::new();
        while let Some(v) = items.recv().await {
            seen.push(v.as_u64().unwrap());
        }
        assert!(seen.len() < 5000, "stuck stream must be cut off");
        assert_eq!(seen, (0..seen.len() as u64).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn checked_stream_acknowledges_support_and_preserves_unknown_method() {
        let client = memory_client(Arc::new(TestService));

        let mut items = client
            .subscribe_checked("Count", serde_json::json!({"n": 1}))
            .await
            .unwrap();
        assert_eq!(items.recv().await, Some(serde_json::json!(0)));
        assert_eq!(items.recv().await, None);

        let error = match client
            .subscribe_checked("FutureStream", serde_json::Value::Null)
            .await
        {
            Ok(_) => panic!("old service must reject unknown stream"),
            Err(error) => error,
        };
        assert!(matches!(error, RpcError::UnknownMethod(method) if method == "FutureStream"));
    }

    #[tokio::test]
    async fn dropping_checked_subscription_cancels_pending_server_stream() {
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let client = memory_client(Arc::new(CancelAwareService {
            dropped: Mutex::new(Some(dropped_tx)),
        }));
        let stream = client
            .subscribe_checked(
                methods::WATCH_CHECKOUT_CHANGE_REQUEST,
                serde_json::Value::Null,
            )
            .await
            .unwrap();

        drop(stream);

        tokio::time::timeout(std::time::Duration::from_secs(1), dropped_rx)
            .await
            .expect("server stream cancelled")
            .expect("drop signal");
    }

    #[tokio::test]
    async fn scoped_subscription_returns_before_first_item_and_cancels_silence() {
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let service = Arc::new(CancelAwareService {
            dropped: Mutex::new(Some(dropped_tx)),
        });
        let client = memory_client(service.clone());
        let stream = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client.subscribe_scoped("Silent", serde_json::Value::Null),
        )
        .await
        .expect("no wait for a first item")
        .unwrap();
        while service.dropped.lock().unwrap().is_some() {
            tokio::task::yield_now().await;
        }
        drop(stream);
        tokio::time::timeout(std::time::Duration::from_secs(1), dropped_rx)
            .await
            .expect("silent server stream cancelled on drop")
            .expect("drop signal");
    }

    #[tokio::test]
    async fn websocket_round_trip() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve_ws_listener(listener, Arc::new(TestService)));

        let client = connect_ws(&format!("ws://127.0.0.1:{port}")).await.unwrap();
        let echoed = client
            .call("Echo", serde_json::json!("hello"))
            .await
            .unwrap();
        assert_eq!(echoed, serde_json::json!("hello"));

        let mut items = client
            .subscribe("Count", serde_json::json!({"n": 2}))
            .await
            .unwrap();
        assert_eq!(items.recv().await, Some(serde_json::json!(0)));
        assert_eq!(items.recv().await, Some(serde_json::json!(1)));
        assert_eq!(items.recv().await, None);
    }

    /// A reply past tungstenite's default 16 MiB frame cap (a long chat's
    /// transcript watch) must arrive, not drop the connection.
    #[tokio::test]
    async fn websocket_carries_messages_past_the_default_frame_cap() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve_ws_listener(listener, Arc::new(TestService)));
        // Multi-byte chars so fragment boundaries land mid-codepoint.
        let big = "é".repeat(9_500_000);

        let client = connect_ws(&format!("ws://127.0.0.1:{port}")).await.unwrap();
        let echoed = client.call("Echo", serde_json::json!(big)).await.unwrap();
        assert_eq!(echoed.as_str().map(str::len), Some(big.len()));
        assert_eq!(client.close_reason(), None);

        // A peer still on tungstenite's default limits (an older app build)
        // reassembles the fragmented reply too.
        use futures::SinkExt;
        use tokio_tungstenite::tungstenite::Message;
        let (mut legacy, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}"))
            .await
            .unwrap();
        let request = serde_json::to_string(&ClientFrame {
            id: 1,
            method: Some("Echo".into()),
            params: serde_json::json!(big),
            cancel: false,
        })
        .unwrap();
        // It sends one unfragmented frame past 16 MiB: the raised cap takes it.
        assert!(request.len() > 16 << 20);
        legacy.send(Message::Text(request)).await.unwrap();
        let reply = loop {
            match legacy.next().await.unwrap().unwrap() {
                Message::Text(text) => break text,
                _ => continue,
            }
        };
        let frame: ServerFrame = serde_json::from_str(&reply).unwrap();
        assert_eq!(
            frame.ok.and_then(|v| v.as_str().map(str::len)),
            Some(big.len())
        );
    }

    /// A transport failure (here, a text frame that isn't UTF-8) fails the
    /// pending call and leaves the reason behind for the caller to report.
    #[tokio::test]
    async fn close_reason_names_a_transport_failure() {
        use futures::SinkExt;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::protocol::frame::Frame;
        use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            // Wait for the request, then answer with bytes no text frame may carry.
            let _ = ws.next().await;
            let bad = Frame::message(vec![0xff, 0xfe], OpCode::Data(Data::Text), true);
            let _ = ws.send(Message::Frame(bad)).await;
            let _ = ws.next().await;
        });

        let client = connect_ws(&format!("ws://127.0.0.1:{port}")).await.unwrap();
        let err = client.call("Echo", serde_json::json!(1)).await.unwrap_err();
        assert!(matches!(err, RpcError::Closed), "{err:?}");
        let reason = client.close_reason().expect("a failed transport says why");
        assert!(reason.starts_with("reading the socket failed"), "{reason}");
    }

    #[tokio::test]
    async fn handshake_with_origin_header_is_rejected() {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve_ws_listener(listener, Arc::new(TestService)));

        // A browser page opening ws://127.0.0.1:{port} always sends Origin;
        // the server must refuse the handshake before serving any RPC.
        let mut req = format!("ws://127.0.0.1:{port}")
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("origin", "https://evil.example".parse().unwrap());
        let result = tokio_tungstenite::connect_async(req).await;
        assert!(
            result.is_err(),
            "handshake carrying an Origin header must be rejected"
        );

        // A native viewport (no Origin) still connects and can call RPC — the
        // reject must not be a blanket denial.
        let client = connect_ws(&format!("ws://127.0.0.1:{port}")).await.unwrap();
        let echoed = client.call("Echo", serde_json::json!("ok")).await.unwrap();
        assert_eq!(echoed, serde_json::json!("ok"));
    }

    #[tokio::test]
    async fn dropping_stream_receiver_cancels_server_side() {
        let client = memory_client(Arc::new(TestService));
        let items = client
            .subscribe("Never", serde_json::Value::Null)
            .await
            .unwrap();
        drop(items);
        // The next unary call still works — the dead stream didn't wedge the connection.
        let echoed = client.call("Echo", serde_json::json!(2)).await.unwrap();
        assert_eq!(echoed, serde_json::json!(2));
    }
}
