//! ACP harness: spawns an Agent Client Protocol agent (JSON-RPC 2.0 over
//! stdio, protocol v1) and maps its session updates onto [`AgentEvent`]s.
//!
//! KEPT ONLY for agents built ground-up on ACP: Grok ([`AcpHarness::grok`],
//! `grok agent stdio`), Devin ([`AcpHarness::devin`], `devin acp`) and Hermes
//! ([`AcpHarness::hermes`], `hermes acp`) and Antigravity
//! ([`AcpHarness::antigravity`], `agy acp`, with the pinned legacy
//! `agy_acp_server` archive as a fallback) — and Exo ([`AcpHarness::exo`]) through CodeGraff's
//! own bridge ([`exo_bridge`], `harness exo-acp`), since Exo only exposes its
//! agent-cli socket. Pi, Claude, Codex and Cursor use native drivers
//! ([`crate::PiHarness`], [`crate::ClaudeHarness`], [`crate::CodexHarness`],
//! [`crate::CursorHarness`])
//! after adapter-mediated ACP kept manufacturing done-status bugs the native
//! wires don't have (turn-hold bookkeeping vs the CLI's own eager result).
//!
//! - `initialize` (protocolVersion 1, fs/terminal capabilities declined) →
//!   `session/new`, or `session/load` with a fresh-session fallback when
//!   resuming; replayed history during a load is dropped (the doc already
//!   holds it).
//! - `session/prompt` owns the turn: its response's `stopReason` ends the
//!   turn (`cancelled` → Interrupted, `refusal` → Errored, else Completed).
//! - `session/update` notifications normalize per [`normalize::map_update`].
//! - Permission requests auto-accept with the agent's preferred allow option
//!   (harness sessions run unattended); question-shaped requests block on the
//!   engine's input bridge.
//! - Steering: agents advertising `_session/steering` get mid-turn injection;
//!   others queue steers and deliver them as the next `session/prompt` at the
//!   turn boundary. The session stays parked between turns while the
//!   steering mailbox lives.
//! - Interrupt: `session/cancel`, escalating SIGTERM → SIGKILL; the stream
//!   always ends with `Done { status: Interrupted }`.

mod antigravity_paths;
mod clarification_resume;
mod compaction;
mod devin_models;
mod elicitation;
pub mod exo_bridge;
pub mod graff_accounts;
pub mod graff_bot;
pub mod graff_client;
#[cfg(target_os = "macos")]
mod graff_connections;
mod graff_models;
pub use graff_models::{ModelMismatch, parse_model_mismatch};
pub mod graff_login;
pub mod graff_mcp;
pub mod graff_extensions;
pub mod graff_worktree;
mod normalize;
mod prompt_images;
mod subagent;
mod subagent_devin;
mod subagent_graff;
mod system_message;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use tokio::io::AsyncBufReadExt;
use tokio::sync::mpsc;

use harness_proto::{
    AgentEvent, DoneStatus, HarnessId, Model, ModelOption, ModelOptionChoice, ReasoningLevel,
    RunRequest, SlashCommand, SteeringMode, UserInputAnswer, UserInputQuestion,
};

use crate::jsonrpc::{Incoming, RpcClient};
pub(crate) use crate::process::owned as child;
use crate::process::{Command, Stdio};
use crate::scratch::ScratchDir;
use crate::{Harness, HarnessError, RunControls, Signal, send_signal, shutdown_child};
use child::Child;
use compaction::CompactionTracker;
use normalize::{map_update, parse_commands, preferred_allow_option};
use subagent::SubagentTracker;
use subagent_devin::DevinTracker;
use subagent_graff::GraffTracker;

const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(120);
const DEFAULT_MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);
// The one-file server unpacks on launch. A local cold probe took 1.903s, but
// slower disks need substantially more headroom than the generic 10s budget.
const ANTIGRAVITY_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(90);
/// Per-agent configuration: which binary to spawn and what to tell the picker.
struct AcpAgentSpec {
    id: HarnessId,
    display_name: &'static str,
    /// Binary name searched on PATH (and platform install dirs).
    executable: &'static str,
    /// Env var overriding executable resolution (tests, custom installs).
    env_override: &'static str,
    /// Arguments that put the binary in ACP-serving mode.
    args: &'static [&'static str],
    /// Pinned npm package (`name@version`) installed ONCE into the managed
    /// adapters dir when the binary isn't already present — the launch then
    /// spawns `node <entry>` directly, keeping npm (and every way a user's
    /// npm state can break) out of chat turns. See [`crate::adapter_install`].
    npm_package: Option<&'static str>,
    /// pinned release archive for this platform, installed once into the
    /// managed adapters dir when the binary isn't already present. See
    /// [`crate::archive_install`].
    archive: Option<crate::archive_install::ArchivePin>,
    /// Extra install locations to probe after PATH.
    extra_paths: fn() -> Vec<PathBuf>,
    /// The agent's own CLI binary (`claude`, `codex`, …) — what "installed"
    /// means to the user. Distinct from `executable` where the spawned adapter
    /// wraps the CLI (third-party ACP adapters), and the npx
    /// fallback deliberately doesn't count: npx can fetch an adapter on
    /// demand, but an absent CLI still means no logins/config to drive.
    cli_executable: &'static str,
    /// Extra install locations probed for [`Self::cli_executable`].
    cli_extra_paths: fn() -> Vec<PathBuf>,
    /// Search summary + install hint for the NotInstalled error.
    install_hint: &'static str,
    models: fn() -> Vec<Model>,
    steering_mode: SteeringMode,
    /// Effort ladder surfaced in the picker; applied per session via the
    /// `thought_level` config option (must mirror the registry descriptor).
    reasoning_levels: &'static [ReasoningLevel],
    /// Transform applied to the initial prompt and every steer — Claude's
    /// Ultrathink is a prompt-prefix convention, not an effort flag.
    prompt_transform: fn(Option<ReasoningLevel>, &str) -> String,
    /// Preference-ordered `thought_level` value ids for the run's reasoning
    /// (per-agent clamping, e.g. Claude xhigh→max off the xhigh family). The
    /// first value the agent actually advertises wins.
    effort_values: fn(Option<ReasoningLevel>, Option<&str>) -> Vec<&'static str>,
    /// Levels appended to a DISCOVERED model's non-empty ladder: modes the
    /// wire can't advertise because they aren't `thought_level` values.
    ladder_extras: &'static [ReasoningLevel],
    /// The agent emits `_x.ai/session/prompt_complete` (Grok): treat it as
    /// the AUTHORITATIVE turn end — grok's `session/prompt` RPC can hang
    /// silently after the turn really finished (field reports: total silent
    /// non-response on some machines). The prompt response stays as the
    /// fallback; whichever lands first settles the turn, exactly once.
    prompt_complete_extension: bool,
    /// Bound on prompt-send → FIRST sign of life on the wire. `None`
    /// disables. Grok's healthy runs acknowledge a prompt within
    /// milliseconds (queue bookkeeping precedes any model work), so total
    /// silence past this window is a wedged agent (a stale shared leader,
    /// a dead update check) — surface a visible error chip instead of
    /// indefinite Working.
    prompt_stall: Option<Duration>,
    /// Agent-specific advice appended to the stall error chip: what a wedge
    /// usually means for THIS agent and what the user can check.
    stall_hint: &'static str,
    /// the agent advertises every effort as its own model id (`…-low`,
    /// `…-high`) instead of a `thought_level` option: discovered variants fold
    /// into one row with a ladder, and a run sends the variant for its level.
    effort_in_model_id: bool,
    /// auth method to sign in with when `session/new` answers auth_required —
    /// for agents that expect the client to pick one before the first session.
    auth_method: Option<&'static str>,
    /// folders of `<skill>/SKILL.md` the agent loads itself but never
    /// advertises, listed as slash commands alongside its own.
    skill_dirs: fn() -> Vec<PathBuf>,
    /// advertised commands the picker leaves out.
    hidden_commands: &'static [&'static str],
}

fn identity_transform(_reasoning: Option<ReasoningLevel>, text: &str) -> String {
    text.to_owned()
}

/// PATH + login-shell + extra dirs + node-version-manager scan for a binary.
pub(crate) fn find_on_paths(exe: &str, extra: Vec<PathBuf>) -> Option<PathBuf> {
    crate::executable::find_on_paths(exe, extra)
}

/// Generic effort ladder for agents without their own clamping rules.
fn default_effort_values(
    reasoning: Option<ReasoningLevel>,
    _model: Option<&str>,
) -> Vec<&'static str> {
    let Some(level) = reasoning else {
        return Vec::new();
    };
    match level {
        ReasoningLevel::None => vec!["none", "off"],
        ReasoningLevel::Minimal => vec!["minimal", "low"],
        ReasoningLevel::Low => vec!["low", "minimal"],
        ReasoningLevel::Medium => vec!["medium"],
        ReasoningLevel::High => vec!["high"],
        ReasoningLevel::XHigh => vec!["xhigh", "x-high", "high"],
        ReasoningLevel::Max => vec!["max", "xhigh", "high"],
        ReasoningLevel::Ultra | ReasoningLevel::Ultracode | ReasoningLevel::Ultrathink => {
            vec!["ultra", "max", "high"]
        }
    }
}

fn grok_effort() -> Vec<ReasoningLevel> {
    vec![
        ReasoningLevel::Low,
        ReasoningLevel::Medium,
        ReasoningLevel::High,
        ReasoningLevel::XHigh,
    ]
}

fn grok_static_models() -> Vec<Model> {
    vec![
        Model {
            id: "grok-4.7".into(),
            label: "Grok 4.7".into(),
            description: Some("SpaceXAI's latest frontier model — 500k context".into()),
            reasoning_levels: grok_effort(),
            options: Vec::new(),
            maker: None,
            billing: None,
            context: None,
        },
        Model {
            id: "grok-4.7-build-fast".into(),
            label: "Grok 4.7 Fast".into(),
            description: Some("Fast variant of Grok 4.7".into()),
            reasoning_levels: grok_effort(),
            options: Vec::new(),
            maker: None,
            billing: None,
            context: None,
        },
        Model {
            id: "grok-4.6".into(),
            label: "Grok 4.6".into(),
            description: Some("xAI's coding model — 500k context".into()),
            reasoning_levels: grok_effort(),
            options: Vec::new(),
            maker: None,
            billing: None,
            context: None,
        },
        Model {
            id: "grok-4.5".into(),
            label: "Grok 4.5".into(),
            description: Some("xAI's coding model — 500k context".into()),
            reasoning_levels: grok_effort(),
            options: Vec::new(),
            maker: None,
            billing: None,
            context: None,
        },
    ]
}

fn grok_install_paths() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = crate::executable::home_dir() {
        dirs.push(home.join(".local").join("bin").join("grok"));
        dirs.push(home.join(".grok").join("bin").join("grok"));
        dirs.push(home.join(".npm-global").join("bin").join("grok"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin/grok"));
    dirs.push(PathBuf::from("/usr/local/bin/grok"));
    dirs
}

fn grok_spec() -> AcpAgentSpec {
    AcpAgentSpec {
        id: HarnessId::Grok,
        display_name: "Grok",
        executable: "grok",
        env_override: "GROK_EXECUTABLE",
        // Flag placement verified against grok 1.0.4: `--no-auto-update` is
        // TOP-LEVEL (before the subcommand) and kills the launch-time update
        // check (a silent multi-second network stall); `--no-leader` lives on
        // the `agent` subcommand and starts a fresh agent even when
        // `[cli] use_leader` is set — leader mode ATTACHES `agent stdio` to a
        // shared process via ~/.grok/leader.sock, so a wedged/stale leader
        // (the user's TUI) reads as total silent non-response in harness.
        args: &["--no-auto-update", "agent", "--no-leader", "stdio"],
        // The npm fallback's launcher prefers an existing ~/.grok install and
        // otherwise bootstraps THIS version, which `--no-auto-update` then
        // keeps. 1.0.41 re-verified 2026-09-25 with these exact args:
        // initialize, `grok.com` authenticate, session/new advertising
        // `model` + `reasoning_effort` (category thought_level, xhigh..low).
        npm_package: Some("@xai-official/grok@1.0.41"),
        archive: None,
        extra_paths: grok_install_paths,
        cli_executable: "grok",
        cli_extra_paths: grok_install_paths,
        install_hint: "grok (searched PATH, the login shell's PATH, ~/.local/bin, \
             ~/.grok/bin, ~/.npm-global/bin, /opt/homebrew/bin, /usr/local/bin, and \
             fnm/nvm/volta/pnpm/bun install dirs; install with \
             `curl -fsSL https://x.ai/cli/install.sh | bash` or \
             `npm install -g @xai-official/grok`; set GROK_EXECUTABLE to override)",
        models: grok_static_models,

        // No `_session/steering` extension: steers deliver at turn boundaries.
        steering_mode: SteeringMode::TurnBoundary,
        // Grok Build's advertised efforts (default high); applied through the
        // session's `thought_level` config option.
        reasoning_levels: &[
            ReasoningLevel::Low,
            ReasoningLevel::Medium,
            ReasoningLevel::High,
            ReasoningLevel::XHigh,
        ],
        prompt_transform: identity_transform,
        effort_values: default_effort_values,
        ladder_extras: &[],
        // Verified live (1.0.4): the notification fires with the echoed
        // `_meta.promptId`, just ahead of the RPC response.
        prompt_complete_extension: true,
        prompt_stall: Some(Duration::from_secs(30)),
        stall_hint: "The agent process is likely wedged — a stale shared leader \
             process or a hung startup check; harness launches it with --no-leader \
             and --no-auto-update to avoid both.",
        effort_in_model_id: false,
        // Each stdio spawn is a fresh process. grok.com attaches the existing
        // `grok login` session; it does not open a browser when already signed in.
        auth_method: Some("grok.com"),
        skill_dirs: Vec::new,
        hidden_commands: &[],
    }
}

fn devin_install_paths() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = crate::executable::home_dir() {
        // The official installer's launcher symlink (the binary lives below
        // ~/.local/share/devin/cli/_versions).
        dirs.push(home.join(".local").join("bin").join("devin"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin/devin"));
    dirs.push(PathBuf::from("/usr/local/bin/devin"));
    dirs
}

fn devin_spec() -> AcpAgentSpec {
    AcpAgentSpec {
        id: HarnessId::Devin,
        display_name: "Devin",
        executable: "devin",
        env_override: "DEVIN_EXECUTABLE",
        args: &["acp"],
        // Native ACP server — no adapter package in between.
        npm_package: None,
        archive: None,
        extra_paths: devin_install_paths,
        cli_executable: "devin",
        cli_extra_paths: devin_install_paths,
        install_hint: "devin (searched PATH, the login shell's PATH, ~/.local/bin, \
             /opt/homebrew/bin, and /usr/local/bin; install with \
             `curl -fsSL https://cli.devin.ai/install.sh | bash` or \
             `brew install --cask devin-cli`, then `devin auth login`; set \
             DEVIN_EXECUTABLE to override)",
        // Legacy metadata only: discovery uses `devin models list` because
        // session/new starts with a stale catalog. Effort is baked into ids.
        // These ids were live-verified with CLI 3000.6.14; `swe-1-7-medium`
        // is the session default the server reports.
        models: || {
            vec![
                Model {
                    id: "swe-1-7-medium".into(),
                    label: "SWE-1.7 Medium".into(),
                    description: Some("Devin's default coding model".into()),
                    reasoning_levels: Vec::new(),
                    options: Vec::new(),
                    maker: None,
                    billing: None,
                    context: None,
                },
                Model {
                    id: "claude-fable-5-1-high".into(),
                    label: "Claude Fable 5.1 High".into(),
                    description: Some("Anthropic's frontier model through Devin".into()),
                    reasoning_levels: Vec::new(),
                    options: Vec::new(),
                    maker: None,
                    billing: None,
                    context: None,
                },
                Model {
                    id: "adaptive".into(),
                    label: "Adaptive".into(),
                    description: Some("Devin picks the model per request".into()),
                    reasoning_levels: Vec::new(),
                    options: Vec::new(),
                    maker: None,
                    billing: None,
                    context: None,
                },
            ]
        },
        steering_mode: SteeringMode::TurnBoundary,
        // Effort is encoded in Devin's advertised model ids, not a separate
        // thought_level config option.
        reasoning_levels: &[],
        prompt_transform: identity_transform,
        effort_values: default_effort_values,
        ladder_extras: &[],
        prompt_complete_extension: false,
        prompt_stall: None,
        stall_hint: "The agent process is likely wedged.",
        effort_in_model_id: false,
        auth_method: None,
        skill_dirs: Vec::new,
        hidden_commands: &[],
    }
}

fn hermes_install_paths() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = crate::executable::home_dir() {
        dirs.push(home.join(".local").join("bin").join("hermes"));
        dirs.push(home.join(".hermes").join("bin").join("hermes"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin/hermes"));
    dirs.push(PathBuf::from("/usr/local/bin/hermes"));
    dirs
}

fn hermes_spec() -> AcpAgentSpec {
    AcpAgentSpec {
        id: HarnessId::Hermes,
        display_name: "Hermes",
        executable: "hermes",
        env_override: "HERMES_EXECUTABLE",
        args: &["acp"],
        // Python/uv install — no npm fallback exists.
        npm_package: None,
        archive: None,
        extra_paths: hermes_install_paths,
        cli_executable: "hermes",
        cli_extra_paths: hermes_install_paths,
        install_hint: "hermes (searched PATH, the login shell's PATH, ~/.local/bin, \
             ~/.hermes/bin, /opt/homebrew/bin, /usr/local/bin, and fnm/nvm/volta/pnpm/bun \
             install dirs; install with \
             `curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash`, then \
             `cd ~/.hermes/hermes-agent && uv pip install -e '.[acp]'` for the ACP \
             server; set HERMES_EXECUTABLE to override)",
        // Hermes derives its model list from the providers the user has
        // authenticated (`hermes model`); these are the Nous flagships every
        // portal account gets. Ids the agent doesn't advertise are skipped by
        // the config-option set, falling back to the agent's own default.
        models: || {
            vec![
                Model {
                    id: "hermes-4-405b".into(),
                    label: "Hermes 4 405B".into(),
                    description: Some("Nous Research's hybrid-reasoning flagship".into()),
                    reasoning_levels: Vec::new(),
                    options: Vec::new(),
                    maker: None,
                    billing: None,
                    context: None,
                },
                Model {
                    id: "hermes-4-70b".into(),
                    label: "Hermes 4 70B".into(),
                    description: Some("Faster Hermes 4 — same post-training, 70B".into()),
                    reasoning_levels: Vec::new(),
                    options: Vec::new(),
                    maker: None,
                    billing: None,
                    context: None,
                },
            ]
        },
        // No `_session/steering` extension: steers deliver at turn boundaries.
        steering_mode: SteeringMode::TurnBoundary,
        // Hermes exposes no effort config over ACP today (hybrid reasoning is
        // model-internal); revisit when the adapter advertises a ladder.
        reasoning_levels: &[],
        prompt_transform: identity_transform,
        effort_values: default_effort_values,
        ladder_extras: &[],
        prompt_complete_extension: false,
        prompt_stall: None,
        stall_hint: "The agent process is likely wedged.",
        effort_in_model_id: false,
        auth_method: None,
        skill_dirs: Vec::new,
        hidden_commands: &[],
    }
}

fn graff_install_paths() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    // The app-managed copy (updated in-app) and the one shipped in the
    // bundle; a newer graff elsewhere still wins the version comparison.
    dirs.extend(crate::graff_bundle::managed_path().filter(|path| path.is_file()));
    dirs.extend(crate::graff_bundle::bundled());
    if let Some(home) = crate::executable::home_dir() {
        dirs.push(home.join(".local").join("bin").join("graff"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin/graff"));
    dirs.push(PathBuf::from("/usr/local/bin/graff"));
    dirs
}

fn graff_spec() -> AcpAgentSpec {
    AcpAgentSpec {
        id: HarnessId::Graff,
        display_name: "graff",
        executable: "graff",
        env_override: "GRAFF_EXECUTABLE",
        // CodeGraff handles ACP sessions without an interactive approval UI.
        // Match its auto-accepted permission responses from the first prompt:
        // graff otherwise tells its root agent that write/bash are denied
        // and delegates even though this host would approve the requests.
        args: &["acp", "--yolo"],
        npm_package: None,
        archive: None,
        extra_paths: graff_install_paths,
        cli_executable: "graff",
        cli_extra_paths: graff_install_paths,
        install_hint: "graff (searched PATH, the login shell's PATH, ~/.harness/bin, \
             the app bundle, ~/.local/bin, /opt/homebrew/bin, and /usr/local/bin; \
             install codegraff, then `graff login`; set GRAFF_EXECUTABLE to override)",
        // Graff's vendor model catalog advertises per-seat effort ladders;
        // session effort selection uses the standard ACP thought_level option.
        models: Vec::new,
        steering_mode: SteeringMode::StepBoundary,
        reasoning_levels: &[
            ReasoningLevel::Low,
            ReasoningLevel::Medium,
            ReasoningLevel::High,
            ReasoningLevel::XHigh,
            ReasoningLevel::Max,
            ReasoningLevel::Ultra,
        ],
        prompt_transform: identity_transform,
        effort_values: graff_models::effort_values,
        ladder_extras: &[],
        prompt_complete_extension: false,
        prompt_stall: None,
        stall_hint: "The agent process is likely wedged.",
        effort_in_model_id: false,
        auth_method: None,
        skill_dirs: Vec::new,
        hidden_commands: &[],
    }
}

/// The ACP bridge is CodeGraff itself (`harness exo-acp`), so the only launch
/// candidate is the running app binary — never a test runner or another tool
/// that links this crate.
fn exo_bridge_programs() -> Vec<PathBuf> {
    std::env::current_exe()
        .ok()
        .filter(|exe| exe.file_stem().is_some_and(|stem| stem == "harness"))
        .into_iter()
        .collect()
}

/// CodeGraff's own MCP server (`harness mcp`: agent rooms and chat tools),
/// speaking for the run's chat, as an ACP stdio server entry. Only graff gets
/// it for now: graff trusts client-provided servers without a consent
/// prompt and frames room deliveries as advisory peer mail; other ACP agents
/// would ask the person before every room call.
/// `session/cancel` params. With the engine's reason, `_meta` says whether the
/// user asked (graff blames the user only then, codegraff#1611); without one
/// the cancel stays bare, as before.
fn cancel_params(session_id: &str, reason: Option<&str>) -> Value {
    match reason {
        Some(reason) => json!({
            "sessionId": session_id,
            "_meta": {
                "graff/cancelSource": if crate::interrupt_reason::by_user(reason) { "user" } else { "client" },
                "graff/cancelReason": reason,
            },
        }),
        None => json!({ "sessionId": session_id }),
    }
}

fn harness_mcp_servers(harness: HarnessId, origin: Option<&crate::RunOrigin>) -> Value {
    let (HarnessId::Graff, Some(origin), Some(program)) =
        (harness, origin, exo_bridge_programs().into_iter().next())
    else {
        return json!([]);
    };
    let mut env = vec![json!({ "name": "HARNESS_CHAT_ID", "value": origin.chat_id })];
    if let Ok(port) = std::env::var("HARNESS_IPC_PORT") {
        env.push(json!({ "name": "HARNESS_IPC_PORT", "value": port }));
    }
    json!([{
        "name": "harness",
        "command": program.to_string_lossy(),
        "args": ["mcp"],
        "env": env,
    }])
}

/// Where Exo's setup docs put the `exo-cli` client (`ln -s … ~/bin/exo-cli`).
fn exo_cli_paths() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = crate::executable::home_dir() {
        dirs.push(home.join("bin").join("exo-cli"));
        dirs.push(home.join(".local").join("bin").join("exo-cli"));
    }
    dirs
}

fn exo_spec() -> AcpAgentSpec {
    AcpAgentSpec {
        id: HarnessId::Exo,
        display_name: "Exo",
        // Never on PATH: resolution lands on `exo_bridge_programs`.
        executable: "harness-exo-acp",
        env_override: "EXO_ACP_EXECUTABLE",
        args: &["exo-acp"],
        npm_package: None,
        archive: None,
        extra_paths: exo_bridge_programs,
        // Installed = Exo's agent-cli is set up: its client on PATH, or its
        // socket live (see `AcpHarness::installed`).
        cli_executable: "exo-cli",
        cli_extra_paths: exo_cli_paths,
        install_hint: "Exo's agent-cli adapter (install Exo from \
             https://github.com/exoharness/exo, start it with `./exo.sh --setup agent-cli`, \
             and link `exo/scripts/exo-cli` onto PATH; set EXO_AGENT_CLI_SOCKET if the \
             socket isn't ~/.exo/agent-cli.sock)",
        // Exo picks its model itself (`./exo.sh --model`); the picker shows a
        // single pass-through entry, like pi.
        models: || {
            vec![Model {
                id: "default".into(),
                label: "Exo default".into(),
                description: Some("Runs the model configured in Exo (`./exo.sh --model`)".into()),
                reasoning_levels: Vec::new(),
                options: Vec::new(),
                maker: None,
                billing: None,
                context: None,
            }]
        },
        // One reply per agent-cli exchange: steers queue for the next turn.
        steering_mode: SteeringMode::TurnBoundary,
        reasoning_levels: &[],
        prompt_transform: identity_transform,
        effort_values: default_effort_values,
        ladder_extras: &[],
        prompt_complete_extension: false,
        prompt_stall: None,
        stall_hint: "Check that Exo's stack is running (`./exo.sh`).",
        effort_in_model_id: false,
        auth_method: None,
        skill_dirs: Vec::new,
        hidden_commands: &[],
    }
}

/// google's builds as the acp registry lists them (`antigravity-acp`); `None`
/// on platforms without one, where only an explicit override can launch.
fn antigravity_archive() -> Option<crate::archive_install::ArchivePin> {
    let (url, entry, sha512) = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        (
            "https://dl.google.com/agy-extensions/releases/macos/agy-acp-server-1.2.1-darwin-arm64.zip",
            "agy_acp_server.par",
            "c0049b1f423ffdf0e6a79a6caa104a27b6368522b1eb2c67d9eeed1424af2a07898a66b475b0824a734a0bdd01264473a7d67d1550357a8607fb136507b0afae",
        )
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        (
            "https://dl.google.com/agy-extensions/releases/linux/agy-acp-server-1.2.1-linux-x86_64.zip",
            "agy_acp_server.par",
            "dd9b778479dbfc753661d63ff66a3235e7249e8451af12adc11d26509172de1ff50452c3af57684009bb944314bd587b2be200bab17df743a2706ce4067d6731",
        )
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        (
            "https://dl.google.com/agy-extensions/releases/linux/agy-acp-server-1.2.1-linux-arm64.zip",
            "agy_acp_server.par",
            "d907f928609ff2232bfeeec9177fe925d3e02e1773295cfb30097e5c4e134758021bff916ba5ae2e2e2ff81d374564349f268f92a4577bc88370537011473e29",
        )
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        (
            "https://dl.google.com/agy-extensions/releases/windows/agy-acp-server-1.2.1-windows-x86_64.zip",
            "agy_acp_server.exe",
            "515c0af1d00164ca3a608f4ef04caa4ef8045ffa94a3ef2405c9b43c87c7a74c9f71a232c81917353dc3f2d49b69230f935d2ebfa28f7ee021b5aa088f3fa554",
        )
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        (
            "https://dl.google.com/agy-extensions/releases/windows/agy-acp-server-1.2.1-windows-arm64.zip",
            "agy_acp_server.exe",
            "ae3f4c2d2255c03d4d9548e10a760a107c41c99e4c6c710bd82758791e4fd497b75bdef0cd2cfd7fdff1a5bb2fee7afd81f5d043da92ab52dce5505dd2aa58b3",
        )
    } else {
        return None;
    };
    Some(crate::archive_install::ArchivePin {
        name: "antigravity-acp",
        version: "1.2.1",
        url,
        entry,
        sha512,
    })
}

/// Whether the listing device has a pinned, explicitly installable archive.
pub fn can_install(harness: HarnessId) -> bool {
    harness == HarnessId::Antigravity && antigravity_archive().is_some()
}

/// Only an explicit Settings action may call this installer.
pub async fn install_harness(harness: HarnessId) -> Result<(), HarnessError> {
    let pin = (harness == HarnessId::Antigravity)
        .then(antigravity_archive)
        .flatten()
        .ok_or_else(|| {
            HarnessError::NotInstalled(
                "Set ANTIGRAVITY_ACP_EXECUTABLE to an installed ACP server".into(),
            )
        })?;
    crate::archive_install::ensure_installed(pin, "Antigravity").await?;
    Ok(())
}

/// User-global skill folders the server loads (`resolve_skills_paths`).
/// Shared discovery adds project `.gemini/skills` and `.agents/skills` using
/// the selected session's cwd.
pub(crate) fn antigravity_skill_dirs() -> Vec<PathBuf> {
    antigravity_paths::home()
        .map(|home| {
            vec![
                home.join("config").join("skills"),
                home.join("antigravity-cli").join("skills"),
            ]
        })
        .unwrap_or_default()
}

/// the pinned server keeps accepting `vertex-ai` for the method its
/// `initialize` advertises as `agent-platform`, so a settings file saved under
/// the old name still has to resolve.
const ANTIGRAVITY_AUTH_ALIASES: &[(&str, &str)] = &[("vertex-ai", "agent-platform")];

struct ConfiguredAuthMethod {
    /// what the settings file holds, so an error names what the user wrote.
    configured: String,
    /// the id `initialize` advertises for it.
    canonical: String,
}

impl ConfiguredAuthMethod {
    fn new(configured: String) -> Self {
        let canonical = ANTIGRAVITY_AUTH_ALIASES
            .iter()
            .find(|(alias, _)| *alias == configured)
            .map_or(configured.as_str(), |(_, canonical)| canonical)
            .to_owned();
        Self {
            configured,
            canonical,
        }
    }
}

#[derive(serde::Deserialize)]
struct AntigravitySettings {
    #[serde(default)]
    auth: Option<AntigravityAuthSettings>,
}

#[derive(serde::Deserialize)]
struct AntigravityAuthSettings {
    #[serde(default, rename = "type")]
    method: Option<String>,
}

fn configured_auth_method_in(path: &Path) -> Result<Option<ConfiguredAuthMethod>, HarnessError> {
    let settings = match std::fs::read_to_string(path) {
        Ok(settings) => settings,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(HarnessError::Protocol(format!(
                "could not read Antigravity auth settings at {}: {error}",
                path.display()
            )));
        }
    };
    let settings: AntigravitySettings = deser_hjson::from_str(&settings).map_err(|error| {
        HarnessError::Protocol(format!(
            "could not parse Antigravity auth settings at {}: {error}",
            path.display()
        ))
    })?;
    Ok(settings
        .auth
        .and_then(|auth| auth.method)
        .filter(|method| !method.is_empty())
        .map(ConfiguredAuthMethod::new))
}

fn sign_in_auth_method(
    initialized: &Value,
    default_method: &str,
    configured_method: Option<&ConfiguredAuthMethod>,
) -> Result<String, HarnessError> {
    let available: Vec<&str> = initialized
        .get("authMethods")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(|method| method.get("id").and_then(Value::as_str))
        .collect();
    let selected = configured_method.map_or(default_method, |method| method.canonical.as_str());
    if available.contains(&selected) {
        return Ok(selected.to_owned());
    }
    let (source, named) = match configured_method {
        Some(method) => ("configured", method.configured.as_str()),
        None => ("default", default_method),
    };
    Err(HarnessError::Protocol(format!(
        "Antigravity's {source} auth method {named} is not advertised by the server; available methods: {}",
        available.join(", ")
    )))
}

/// one command per `<dir>/<skill>/SKILL.md`, in folder order and
/// alphabetically within each folder; the first folder wins a repeated name.
fn skill_commands(dirs: &[PathBuf]) -> Vec<SlashCommand> {
    let mut commands: Vec<SlashCommand> = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut skill_files: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path().join("SKILL.md"))
            .filter(|path| path.is_file())
            .collect();
        skill_files.sort();
        for file in skill_files {
            let Some((name, description)) = std::fs::read_to_string(&file)
                .ok()
                .and_then(|text| skill_frontmatter(&text))
            else {
                continue;
            };
            if commands.iter().any(|command| command.name == name) {
                continue;
            }
            commands.push(SlashCommand {
                name,
                description: first_sentence(&description),
                input_hint: None,
            });
        }
    }
    commands
}

/// `name` and `description` from a `SKILL.md` YAML frontmatter block,
/// including folded (`>`) or literal (`|`) multi-line descriptions.
fn skill_frontmatter(text: &str) -> Option<(String, String)> {
    let body = text.trim_start().strip_prefix("---")?;
    let end = body.find("\n---")?;
    let lines: Vec<&str> = body[..end].lines().collect();
    let field = |key: &str| -> Option<String> {
        let index = lines.iter().position(|line| {
            line.strip_prefix(key)
                .is_some_and(|rest| rest.starts_with(':'))
        })?;
        let value = lines[index][key.len() + 1..].trim();
        let value = if matches!(value, "" | ">" | "|" | ">-" | "|-") {
            lines[index + 1..]
                .iter()
                .take_while(|line| line.starts_with(' ') || line.starts_with('\t'))
                .map(|line| line.trim())
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            value.trim_matches(|c| c == '"' || c == '\'').to_owned()
        };
        Some(value)
    };
    let name = field("name").filter(|name| !name.is_empty())?;
    Some((name, field("description").unwrap_or_default()))
}

/// skill descriptions are model-facing paragraphs; a picker row only has room
/// for the opening sentence.
fn first_sentence(text: &str) -> String {
    let text = text.trim();
    match text.find(". ") {
        Some(end) => text[..=end].to_owned(),
        None => text.to_owned(),
    }
}

/// the registry launches linux builds with an empty `--uid`, which keeps a
/// root-started server running as the invoking user.
const ANTIGRAVITY_LINUX_ARGS: &[&str] = &["--uid="];

fn antigravity_spec() -> AcpAgentSpec {
    AcpAgentSpec {
        id: HarnessId::Antigravity,
        display_name: "Antigravity",
        executable: "agy_acp_server",
        env_override: "ANTIGRAVITY_ACP_EXECUTABLE",
        args: if cfg!(target_os = "linux") {
            ANTIGRAVITY_LINUX_ARGS
        } else {
            &[]
        },
        npm_package: None,
        archive: antigravity_archive(),
        extra_paths: Vec::new,
        cli_executable: "agy_acp_server",
        cli_extra_paths: Vec::new,
        install_hint: "Antigravity is not installed: install the agy CLI with ACP support, install the legacy ACP server from Settings, or set ANTIGRAVITY_ACP_EXECUTABLE to either executable",
        models: || {
            use ReasoningLevel::{High, Low, Medium};
            vec![
                Model {
                    id: "gemini-3.7-flash".into(),
                    label: "Gemini 3.7 Flash".into(),
                    description: None,
                    reasoning_levels: vec![Low, Medium, High],
                    options: Vec::new(),
                    maker: None,
                    billing: None,
                    context: None,
                },
                Model {
                    id: "gemini-3.1-pro".into(),
                    label: "Gemini 3.1 Pro".into(),
                    description: None,
                    reasoning_levels: vec![Low, High],
                    options: Vec::new(),
                    maker: None,
                    billing: None,
                    context: None,
                },
            ]
        },
        steering_mode: SteeringMode::TurnBoundary,
        reasoning_levels: &[],
        prompt_transform: identity_transform,
        effort_values: default_effort_values,
        ladder_extras: &[],
        prompt_complete_extension: false,
        prompt_stall: None,
        stall_hint: "The agent process is likely wedged.",
        effort_in_model_id: true,
        // the personal oauth method is only the first-run default; sign-in
        // preserves any method already selected in antigravity's settings.
        auth_method: Some("oauth-personal"),
        skill_dirs: antigravity_skill_dirs,
        hidden_commands: &[],
    }
}

/// how long a sign-in may wait on the browser: the antigravity server gives
/// its loopback redirect 300s, plus room for the token exchange.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(330);
/// sign-out is local credential removal; this bound covers the server's cold
/// start.
const SIGN_OUT_TIMEOUT: Duration = Duration::from_secs(30);

/// milestones of [`AcpHarness::sign_in`] a caller can surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignInProgress {
    /// the server is being downloaded before sign-in can start.
    /// the agent is waiting on the user at this sign-in url.
    OpenBrowser(String),
}

fn sign_in_url(line: &str) -> Option<String> {
    let start = [line.find("https://"), line.find("http://")]
        .into_iter()
        .flatten()
        .min()?;
    let url = line[start..]
        .split_whitespace()
        .next()?
        .trim_end_matches(['.', ',', ';', ')', ']', '}']);
    reqwest::Url::parse(url).ok().map(|url| url.to_string())
}

/// Background-install managed npm adapters for agents whose CLI is present
/// on this device, so a first chat never pays (or trips over) an npm run.
/// Skips agents whose adapter is already resolvable; failures are logged and
/// retried on the next daemon start or blocking launch. A no-op outside a
/// tokio runtime. Archive-distributed servers require explicit installation.
///
/// Returns immediately: the PATH probes wait on the login-shell probe
/// (`shell_env`, an interactive shell start that can take seconds), and the
/// caller is the engine's Ready path, so they run on the blocking pool.
pub fn prewarm_managed_adapters() {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let spawner = handle.clone();
    handle.spawn_blocking(move || prewarm_managed_adapters_on(&spawner));
}

fn prewarm_managed_adapters_on(handle: &tokio::runtime::Handle) {
    for spec in [grok_spec()] {
        let Some(pkg) = spec.npm_package else {
            continue;
        };
        let pin = crate::adapter_install::NpmPin::parse(pkg);
        if find_on_paths(spec.executable, (spec.extra_paths)()).is_some()
            || crate::adapter_install::installed_entry(&pin, spec.executable).is_some()
            || find_on_paths(spec.cli_executable, (spec.cli_extra_paths)()).is_none()
            || crate::adapter_install::find_npm().is_none()
        {
            continue;
        }
        let (bin_name, display_name) = (spec.executable, spec.display_name);
        handle.spawn(async move {
            match crate::adapter_install::ensure_installed(pin, bin_name, display_name).await {
                Ok(entry) => tracing::info!(
                    target: "harness_adapters::adapter_install",
                    adapter = %entry.display(),
                    "prewarmed {display_name} ACP adapter"
                ),
                Err(e) => tracing::warn!(
                    target: "harness_adapters::adapter_install",
                    "prewarm of the {display_name} ACP adapter failed: {e}"
                ),
            }
        });
    }
}

/// A resolved launch: a concrete program, or a managed npm adapter that may
/// still need installing (see [`AcpHarness::resolve_program`]).
enum Launch {
    Program(PathBuf, Vec<String>),
    Managed {
        pin: crate::adapter_install::NpmPin,
        bin_name: &'static str,
        args: Vec<String>,
    },
    Archive {
        pin: crate::archive_install::ArchivePin,
        args: Vec<String>,
    },
}

/// The ACP harness. Construct with [`AcpHarness::grok`]; tests point it at a
/// fake agent with [`AcpHarness::with_executable`].
pub struct AcpHarness {
    spec: AcpAgentSpec,
    graff_draft_subagents: Option<Arc<AtomicBool>>,
    /// Settings → graff's compaction point (percent; 0 = graff's default).
    graff_compact_at: Option<Arc<AtomicU8>>,
    executable: Option<PathBuf>,
    /// Override of the agent's on-disk sessions root (grok's
    /// `~/.grok/sessions`), where subagent transcripts are tailed from.
    sessions_root: Option<PathBuf>,
    /// Grace between `session/cancel` and SIGTERM.
    interrupt_grace: Duration,
    /// Grace between SIGTERM and SIGKILL.
    kill_grace: Duration,
    /// Bound on the initialize → session handshake; a hang past it errors the
    /// run instead of spinning "Working" forever.
    handshake_timeout: Duration,
    /// Bound on the initialize → session/new probe used to populate the model
    /// picker. OpenCode shares this with its real startup budget because both
    /// paths wait for the same plugin-heavy boot.
    model_discovery_timeout: Duration,
    /// Discovery result cache: the advertised commands survive across calls.
    commands: tokio::sync::OnceCell<Vec<SlashCommand>>,
    /// Retain successful catalogs per credential/binary context through outages.
    models_cache: crate::catalog::Catalog,
    workspace_commands: crate::skills::CommandDiscovery,
    devin_models: devin_models::Catalog,
}

impl AcpHarness {
    fn with_spec(spec: AcpAgentSpec) -> Self {
        Self {
            spec,
            graff_draft_subagents: None,
            graff_compact_at: None,
            executable: None,
            sessions_root: None,
            interrupt_grace: Duration::from_secs(2),
            kill_grace: Duration::from_secs(3),
            // Generous: the handshake is local work for every agent
            // (session/load replays from disk), so a hang past this is a
            // wedged agent, not a slow one.
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            model_discovery_timeout: DEFAULT_MODEL_DISCOVERY_TIMEOUT,
            commands: tokio::sync::OnceCell::new(),
            models_cache: crate::catalog::Catalog::default(),
            workspace_commands: crate::skills::CommandDiscovery::default(),
            devin_models: devin_models::Catalog::default(),
        }
    }

    /// Devin (`devin acp`) — Cognition's native ACP server.
    pub fn devin() -> Self {
        Self::with_spec(devin_spec())
    }

    /// Grok Build (`grok agent stdio`) — xAI's native ACP agent.
    pub fn grok() -> Self {
        Self::with_spec(grok_spec())
    }

    /// Hermes Agent (`hermes acp`) — Nous Research's native ACP server.
    pub fn hermes() -> Self {
        Self::with_spec(hermes_spec())
    }

    /// graff (`graff acp`) — codegraff's native ACP server.
    pub fn graff() -> Self {
        Self::with_spec(graff_spec())
    }

    pub fn with_graff_draft_subagents(mut self, enabled: Arc<AtomicBool>) -> Self {
        self.graff_draft_subagents = Some(enabled);
        self
    }

    pub fn with_graff_compact_at(mut self, pct: Arc<AtomicU8>) -> Self {
        self.graff_compact_at = Some(pct);
        self
    }

    /// The compaction point to pass graff, unless the user's own
    /// `GRAFF_COMPACT_PCT` is set (an explicit environment setting wins).
    fn graff_compact_at_env(&self) -> Option<u8> {
        if self.spec.id != HarnessId::Graff || std::env::var_os("GRAFF_COMPACT_PCT").is_some() {
            return None;
        }
        let pct = self.graff_compact_at.as_ref()?.load(Ordering::Relaxed);
        (pct != 0).then_some(pct)
    }

    fn draft_subagents_enabled(&self) -> bool {
        self.spec.id == HarnessId::Graff
            && (graff_draft_subagents_enabled()
                || self
                    .graff_draft_subagents
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Relaxed)))
    }

    /// google antigravity over its acp server (`agy_acp_server`).
    pub fn antigravity() -> Self {
        Self::with_spec(antigravity_spec())
            .with_model_discovery_timeout(ANTIGRAVITY_DISCOVERY_TIMEOUT)
    }

    /// Exo through CodeGraff's ACP bridge onto its agent-cli socket.
    pub fn exo() -> Self {
        Self::with_spec(exo_spec())
    }

    /// sign the agent out with acp `logout`, clearing the credentials its
    /// sign-in stored.
    pub async fn sign_out(&self) -> Result<(), HarnessError> {
        let home = std::env::var("HOME").ok();
        let (_scratch, mut child, _stderr) =
            self.spawn_agent(home.as_deref(), false, &[], None).await?;
        let (client, mut incoming) = match (child.stdin.take(), child.stdout.take()) {
            (Some(stdin), Some(stdout)) => RpcClient::new(stdin, stdout),
            _ => {
                child.shutdown(self.kill_grace).await;
                return Err(HarnessError::Protocol("agent child has no stdio".into()));
            }
        };
        let flow = async {
            client
                .request(
                    "initialize",
                    initialize_params_with_subagents(self.spec.id, self.draft_subagents_enabled()),
                )
                .await?;
            request_draining(&client, &mut incoming, "logout", json!({})).await
        };
        let result = tokio::time::timeout(SIGN_OUT_TIMEOUT, flow).await;
        child.shutdown(self.kill_grace).await;
        match result {
            Ok(outcome) => outcome.map(|_| ()),
            Err(_) => Err(HarnessError::Protocol(format!(
                "{} sign-out did not finish within {}s",
                self.spec.display_name,
                SIGN_OUT_TIMEOUT.as_secs()
            ))),
        }
    }

    /// run the agent's own sign-in outside any chat: install the server if
    /// needed, then `authenticate` with the spec's method. The server opens
    /// the sign-in page through `browser` (`$BROWSER`), so a caller that opens
    /// the reported url itself can pass a no-op to avoid a second tab.
    pub async fn sign_in(
        &self,
        browser: Option<PathBuf>,
        on_progress: impl Fn(SignInProgress) + Send + Sync + 'static,
    ) -> Result<(), HarnessError> {
        let display_name = self.spec.display_name;
        let Some(default_method) = self.spec.auth_method else {
            return Err(HarnessError::Protocol(format!(
                "{display_name} has no sign-in flow"
            )));
        };
        let (exe, args) = self.resolve_program(false).await?;
        let gemini_home = (self.spec.id == HarnessId::Antigravity)
            .then(antigravity_paths::home)
            .transpose()?;
        let configured_method = gemini_home
            .as_ref()
            .map(|home| {
                configured_auth_method_in(&home.join("antigravity-acp").join("settings.json"))
            })
            .transpose()?
            .flatten();
        let mut cmd = Command::new(&exe);
        crate::apply_run_environment(&mut cmd, None);
        cmd.args(args);
        crate::compose_child_path(&mut cmd, &exe);
        self.configure_adapter_environment(&mut cmd, &exe);
        if let Some(home) = std::env::var_os("HOME") {
            cmd.current_dir(home);
        }
        if let Some(home) = gemini_home {
            cmd.env("GEMINI_HOME", home);
        }
        if let Some(browser) = browser {
            cmd.env("BROWSER", browser);
        }
        let scratch = self.adapter_scratch()?;
        if let Some(dir) = &scratch {
            dir.apply(&mut cmd);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = crate::process::retry_busy(|| cmd.spawn()).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                HarnessError::NotInstalled(crate::executable::binary_hint(&exe))
            } else {
                HarnessError::Io(e)
            }
        })?;
        let on_progress = std::sync::Arc::new(on_progress);
        let announced = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        if let Some(stderr) = child.stderr.take() {
            let on_progress = on_progress.clone();
            let announced = announced.clone();
            tokio::spawn(async move {
                let mut lines = tokio::io::BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(target: "harness_adapters::acp", "sign-in stderr: {line}");
                    if let Some(url) = sign_in_url(&line)
                        && !announced.swap(true, std::sync::atomic::Ordering::AcqRel)
                    {
                        on_progress(SignInProgress::OpenBrowser(url));
                    }
                }
            });
        }
        let (client, mut incoming) = match (child.stdin.take(), child.stdout.take()) {
            (Some(stdin), Some(stdout)) => RpcClient::with_stdout_observer(
                stdin,
                stdout,
                Some(Box::new(move |line| {
                    if let Some(url) = sign_in_url(line)
                        && !announced.swap(true, std::sync::atomic::Ordering::AcqRel)
                    {
                        on_progress(SignInProgress::OpenBrowser(url));
                    }
                })),
            ),
            _ => {
                shutdown_child(&mut child, self.kill_grace).await;
                return Err(HarnessError::Protocol("agent child has no stdio".into()));
            }
        };
        let flow = async {
            let initialized = client
                .request(
                    "initialize",
                    initialize_params_with_subagents(self.spec.id, self.draft_subagents_enabled()),
                )
                .await?;
            let method =
                sign_in_auth_method(&initialized, default_method, configured_method.as_ref())?;
            request_draining(
                &client,
                &mut incoming,
                "authenticate",
                json!({ "methodId": method }),
            )
            .await
        };
        let result = tokio::time::timeout(SIGN_IN_TIMEOUT, flow).await;
        shutdown_child(&mut child, self.kill_grace).await;
        match result {
            Ok(outcome) => outcome.map(|_| ()),
            Err(_) => Err(HarnessError::Protocol(format!(
                "{display_name} sign-in did not finish within {} minutes",
                SIGN_IN_TIMEOUT.as_secs() / 60
            ))),
        }
    }

    /// Use a fixed agent binary instead of PATH/known-location resolution.
    pub fn with_executable(mut self, path: impl Into<PathBuf>) -> Self {
        self.executable = Some(path.into());
        self
    }

    /// Test seam: tail subagent transcripts from this sessions root instead
    /// of the agent's real one (`~/.grok/sessions`).
    #[doc(hidden)]
    pub fn with_sessions_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.sessions_root = Some(root.into());
        self
    }

    /// Tune the interrupt→SIGTERM→SIGKILL escalation timing.
    pub fn with_graces(mut self, interrupt_grace: Duration, kill_grace: Duration) -> Self {
        self.interrupt_grace = interrupt_grace;
        self.kill_grace = kill_grace;
        self
    }

    /// Tune the handshake bound (tests shrink it; default 120s).
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Tune the model-probe bound (tests shrink it; OpenCode defaults to the
    /// same five-minute, environment-overridable budget as its real startup).
    #[doc(hidden)]
    pub fn with_model_discovery_timeout(mut self, timeout: Duration) -> Self {
        self.model_discovery_timeout = timeout;
        self
    }

    /// Test seam: the program `run` would spawn (the adapter binary, or —
    /// for a managed npm adapter — its installed entry, else npm as the
    /// installer that would run first).
    #[doc(hidden)]
    pub fn launch_program(&self) -> Result<PathBuf, HarnessError> {
        match self.resolve_launch()? {
            Launch::Program(program, _) => Ok(program),
            Launch::Managed { pin, bin_name, .. } => {
                match crate::adapter_install::installed_entry(&pin, bin_name) {
                    Some(entry) => Ok(entry),
                    None => crate::adapter_install::find_npm()
                        .ok_or_else(|| HarnessError::NotInstalled(self.spec.install_hint.into())),
                }
            }
            Launch::Archive { pin, .. } => crate::archive_install::entry_path(&pin)
                .ok_or_else(|| HarnessError::NotInstalled(self.spec.install_hint.into())),
        }
    }

    /// Resolve what to spawn: an explicit/installed adapter binary, or the
    /// managed install of the spec's pinned npm package. `NotInstalled` only
    /// when neither the binary nor the machinery to install it (npm) exists.
    fn find_server(&self) -> Option<PathBuf> {
        if self.spec.id == HarnessId::Antigravity
            && let Some(cli) = find_on_paths("agy", Vec::new())
        {
            return Some(cli);
        }
        find_on_paths(self.spec.executable, (self.spec.extra_paths)()).or_else(|| {
            if self.spec.id == HarnessId::Antigravity {
                ["agy_acp_server.par", "agy_acp_server.exe"]
                    .into_iter()
                    .find_map(|name| find_on_paths(name, (self.spec.cli_extra_paths)()))
            } else {
                None
            }
        })
    }

    fn launch_args(&self, program: &Path) -> Vec<String> {
        if self.spec.id == HarnessId::Antigravity
            && program
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.eq_ignore_ascii_case("agy") || name.eq_ignore_ascii_case("agy.exe")
                })
        {
            return vec!["acp".into()];
        }
        self.spec.args.iter().map(|arg| arg.to_string()).collect()
    }

    fn resolve_launch(&self) -> Result<Launch, HarnessError> {
        let spec_args: Vec<String> = self.spec.args.iter().map(|a| a.to_string()).collect();
        if let Some(p) = &self.executable {
            return crate::executable::validate_native_override(p).map(|program| {
                let args = self.launch_args(&program);
                Launch::Program(program, args)
            });
        }
        if let Some(p) = std::env::var_os(self.spec.env_override)
            && !p.is_empty()
        {
            return crate::executable::validate_native_override(&PathBuf::from(p)).map(|program| {
                let args = self.launch_args(&program);
                Launch::Program(program, args)
            });
        }
        if let Some(found) = self.find_server() {
            let args = self.launch_args(&found);
            return Ok(Launch::Program(found, args));
        }
        if let Some(pkg) = self.spec.npm_package {
            let pin = crate::adapter_install::NpmPin::parse(pkg);
            if crate::adapter_install::installed_entry(&pin, self.spec.executable).is_some()
                || crate::adapter_install::find_npm().is_some()
            {
                return Ok(Launch::Managed {
                    pin,
                    bin_name: self.spec.executable,
                    args: spec_args,
                });
            }
        }
        if let Some(pin) = self.spec.archive {
            if crate::archive_install::installed_entry(&pin).is_none() {
                return Err(HarnessError::NotInstalled(self.spec.install_hint.into()));
            }
            return Ok(Launch::Archive {
                pin,
                args: spec_args,
            });
        }
        Err(HarnessError::NotInstalled(self.spec.install_hint.into()))
    }

    /// Resolve to a concrete (program, args), running the managed install if
    /// it hasn't completed yet. `block_on_install: false` (discovery paths)
    /// never waits on npm: it kicks the install in the background and errors
    /// out, so a picker open falls back to the static catalog instead of
    /// stalling for however long a 500MB dependency tree takes to land.
    /// Resolve the server, optionally waiting for its managed installation.
    #[doc(hidden)]
    pub async fn resolve_program(
        &self,
        block_on_install: bool,
    ) -> Result<(PathBuf, Vec<String>), HarnessError> {
        match self.resolve_launch()? {
            Launch::Program(program, args) => Ok((program, args)),
            Launch::Managed {
                pin,
                bin_name,
                args,
            } => {
                let entry = match crate::adapter_install::installed_entry(&pin, bin_name) {
                    Some(entry) => entry,
                    None if block_on_install => {
                        crate::adapter_install::ensure_installed(
                            pin,
                            bin_name,
                            self.spec.display_name,
                        )
                        .await?
                    }
                    None => {
                        let display_name = self.spec.display_name;
                        tokio::spawn(async move {
                            if let Err(e) = crate::adapter_install::ensure_installed(
                                pin,
                                bin_name,
                                display_name,
                            )
                            .await
                            {
                                tracing::warn!(
                                    target: "harness_adapters::adapter_install",
                                    "background adapter install failed: {e}"
                                );
                            }
                        });
                        return Err(HarnessError::Protocol(format!(
                            "{} adapter is installing in the background",
                            self.spec.display_name
                        )));
                    }
                };
                let (program, mut node_args) = crate::adapter_install::launch_for_entry(&entry)?;
                node_args.extend(args);
                Ok((program, node_args))
            }
            Launch::Archive { pin, args } => {
                let entry = crate::archive_install::installed_entry(&pin)
                    .ok_or_else(|| HarnessError::NotInstalled(self.spec.install_hint.into()))?;
                Ok((entry, args))
            }
        }
    }

    fn configure_adapter_environment(&self, cmd: &mut Command, executable: &Path) {
        if self.spec.id == HarnessId::Graff {
            // The GUI has already selected this checkout as the session
            // workspace. graff's concurrent-session auto-isolation would
            // silently chdir into a new worktree, then reject session/load's
            // original cwd and split the visible chat from its saved context.
            cmd.env("GRAFF_AUTO_ISOLATE", "0");
            // graff <= 0.0.302.5 sends its Codex WebSocket prewarm without a
            // model; the server rejects it, the first real frame gets no
            // answer, and every new session waits ~7s for the SSE fallback
            // (codegraff#1250). SSE from the start measured ~2.5s to first
            // token vs ~11-14s. An explicit user setting still wins.
            if std::env::var_os("GRAFF_CODEX_WS").is_none() {
                cmd.env("GRAFF_CODEX_WS", "off");
            }
            if self.draft_subagents_enabled() {
                cmd.env("GRAFF_ACP_DRAFT_SUBAGENTS", "1");
            }
            if let Some(pct) = self.graff_compact_at_env() {
                cmd.env("GRAFF_COMPACT_PCT", pct.to_string());
            }
            // Which CodeGraff and which computer sent each gateway request.
            for (key, value) in graff_client::env() {
                cmd.env(key, value);
            }
        }
        if self.spec.id == HarnessId::Antigravity
            && let Some(parent) = executable.parent()
        {
            let sibling = parent.join("localharness_external");
            if sibling.is_file() {
                cmd.env("ANTIGRAVITY_HARNESS_PATH", sibling);
                cmd.env("PYTHONUNBUFFERED", "1");
            }
        }
    }

    fn adapter_scratch(&self) -> Result<Option<ScratchDir>, HarnessError> {
        Ok(matches!(self.resolve_launch()?, Launch::Archive { .. })
            .then(|| ScratchDir::new(self.spec.executable))
            .transpose()?)
    }

    async fn spawn_agent(
        &self,
        cwd: Option<&str>,
        block_on_install: bool,
        extra_args: &[String],
        origin: Option<&crate::RunOrigin>,
    ) -> Result<(Option<ScratchDir>, Child, crate::StderrTail), HarnessError> {
        let (exe, args) = self.resolve_program(block_on_install).await?;
        let mut cmd = Command::new(&exe);
        crate::apply_run_environment(&mut cmd, origin);
        cmd.args(args);
        cmd.args(extra_args);
        child::configure(&mut cmd);
        crate::compose_child_path(&mut cmd, &exe);
        self.configure_adapter_environment(&mut cmd, &exe);
        if let Some(cwd) = cwd.filter(|c| !c.is_empty()) {
            cmd.current_dir(cwd);
        }
        if self.spec.id == HarnessId::Antigravity {
            cmd.env("GEMINI_HOME", antigravity_paths::home()?);
            // Python webbrowser accepts an executable template; never launch a browser here.
            #[cfg(unix)]
            cmd.env("BROWSER", "/usr/bin/true %s");
        }
        let scratch = self.adapter_scratch()?;
        if let Some(dir) = &scratch {
            dir.apply(&mut cmd);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = crate::process::retry_busy(|| cmd.spawn()).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                if let Some(dir) = cwd.filter(|c| !c.is_empty())
                    && !Path::new(dir).exists()
                {
                    return HarnessError::Io(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("Project folder is missing: {dir}"),
                    ));
                }
                HarnessError::NotInstalled(crate::executable::binary_hint(&exe))
            } else {
                HarnessError::Io(e)
            }
        })?;
        let mut child = Child::new(child);
        let stderr_tail = crate::StderrTail::default();
        if let Some(stderr) = child.stderr.take() {
            let tail = stderr_tail.clone();
            tokio::spawn(async move {
                let mut lines = tokio::io::BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(target: "harness_adapters::acp", "stderr: {line}");
                    tail.push(&line);
                }
                tail.close();
            });
        }
        Ok((scratch, child, stderr_tail))
    }

    /// Short-lived discovery run for [`Harness::commands`]: initialize, scan
    /// the response, then try one unauthenticated `session/new` and wait
    /// briefly for `available_commands_update`. Best-effort — an agent that
    /// refuses sessions before login still surfaces whatever the handshake
    /// advertised.
    async fn discover_commands(
        &self,
        cwd: Option<&std::path::Path>,
    ) -> Result<Vec<SlashCommand>, HarnessError> {
        let (_scratch, mut child, _stderr) = self
            .spawn_agent(cwd.and_then(|p| p.to_str()), false, &[], None)
            .await?;
        let (client, mut incoming) = match (child.stdin.take(), child.stdout.take()) {
            (Some(stdin), Some(stdout)) => RpcClient::new(stdin, stdout),
            _ => {
                child.shutdown(self.kill_grace).await;
                return Err(HarnessError::Protocol("agent child has no stdio".into()));
            }
        };
        let discovery = async {
            let init = client
                .request(
                    "initialize",
                    initialize_params_with_subagents(self.spec.id, self.draft_subagents_enabled()),
                )
                .await?;
            let mut commands = scan_available_commands(&init);
            {
                let cwd = cwd
                    .map(std::path::Path::to_path_buf)
                    .unwrap_or_else(crate::executable::home_or_current_dir);
                let session = client
                    .request("session/new", json!({ "cwd": cwd, "mcpServers": [] }))
                    .await;
                if session.is_ok() {
                    // The update usually arrives within milliseconds of the
                    // session response; 2s bounds a quiet agent.
                    let deadline = tokio::time::sleep(Duration::from_secs(2));
                    tokio::pin!(deadline);
                    loop {
                        tokio::select! {
                            inc = incoming.recv() => match inc {
                                Some(Incoming::Notification { method, params })
                                    if method == "session/update" =>
                                {
                                    let update = params.get("update").cloned().unwrap_or(Value::Null);
                                    if update.get("sessionUpdate").and_then(Value::as_str)
                                        == Some("available_commands_update")
                                    {
                                        commands = parse_commands(update.get("availableCommands"));
                                        break;
                                    }
                                }
                                Some(Incoming::Request { id, .. }) => {
                                    client.respond_error(&id, -32601, "unsupported during discovery");
                                }
                                Some(_) => {}
                                None => break,
                            },
                            _ = &mut deadline => break,
                        }
                    }
                }
            }
            Ok::<Vec<SlashCommand>, HarnessError>(commands)
        };
        let result = tokio::time::timeout(self.model_discovery_timeout, discovery).await;
        child.shutdown(self.kill_grace).await;
        match result {
            Ok(inner) => inner,
            Err(_) => Err(HarnessError::Protocol("command discovery timed out".into())),
        }
    }

    /// One short-lived probe for the agent's real model list: initialize →
    /// `session/new`, then read the response's first-class `models`
    /// (SessionModelState) with the `model` config option as fallback. The
    /// wire is the source of truth — the spec's static catalog only enriches
    /// matching entries and names the pick when the agent advertises nothing.
    async fn discover_models(&self) -> Result<Vec<Model>, HarnessError> {
        let (_scratch, mut child, stderr_tail) = self.spawn_agent(None, false, &[], None).await?;
        let (client, mut incoming) = match (child.stdin.take(), child.stdout.take()) {
            (Some(stdin), Some(stdout)) => RpcClient::new(stdin, stdout),
            _ => {
                child.shutdown(self.kill_grace).await;
                return Err(HarnessError::Protocol("agent child has no stdio".into()));
            }
        };
        let discovery = async {
            client
                .request(
                    "initialize",
                    initialize_params_with_subagents(self.spec.id, self.draft_subagents_enabled()),
                )
                .await?;
            // Grok advertises authMethods and rejects session/new until this
            // process calls authenticate — even when `grok login` already succeeded.
            // Failures propagate like every other agent's: the catalog layer
            // then keeps the last good list (or the static one) for transient
            // errors and surfaces sign-in-required, instead of this probe
            // passing the static list off as a live one.
            if self.spec.id == HarnessId::Grok
                && let Some(method) = self.spec.auth_method
            {
                request_draining(
                    &client,
                    &mut incoming,
                    "authenticate",
                    json!({ "methodId": method }),
                )
                .await?;
            }
            let cwd = crate::executable::home_or_current_dir();
            let session = request_draining(
                &client,
                &mut incoming,
                "session/new",
                json!({ "cwd": cwd, "mcpServers": [] }),
            )
            .await?;
            let mut models = models_from_session(&session, &(self.spec.models)());
            // Prompt-convention modes (Claude Ultrathink) extend any real
            // ladder — never an effort-less model's empty one.
            for model in &mut models {
                if !model.reasoning_levels.is_empty() {
                    for extra in self.spec.ladder_extras {
                        if !model.reasoning_levels.contains(extra) {
                            model.reasoning_levels.push(*extra);
                        }
                    }
                }
            }
            if self.spec.effort_in_model_id {
                models = group_effort_variants(models);
            }
            Ok::<Vec<Model>, HarnessError>(models)
        };
        let result = tokio::time::timeout(self.model_discovery_timeout, discovery).await;
        child.shutdown(self.kill_grace).await;
        match result {
            Ok(inner) => inner,
            Err(_) => {
                let mut error = format!(
                    "{} model discovery did not complete within {}s",
                    self.spec.display_name,
                    self.model_discovery_timeout.as_secs()
                );
                if let Some(stderr) = stderr_tail.snapshot() {
                    error.push_str("; stderr: ");
                    error.push_str(&stderr);
                }
                Err(HarnessError::Protocol(error))
            }
        }
    }
}

/// Map an advertised `thought_level` value id onto harness's ladder.
fn reasoning_from_value(value: &str) -> Option<ReasoningLevel> {
    match norm_id(value).as_str() {
        "none" | "off" => Some(ReasoningLevel::None),
        "minimal" => Some(ReasoningLevel::Minimal),
        "low" => Some(ReasoningLevel::Low),
        "medium" => Some(ReasoningLevel::Medium),
        "high" => Some(ReasoningLevel::High),
        "xhigh" => Some(ReasoningLevel::XHigh),
        "max" => Some(ReasoningLevel::Max),
        "ultra" => Some(ReasoningLevel::Ultra),
        "ultracode" => Some(ReasoningLevel::Ultracode),
        "ultrathink" => Some(ReasoningLevel::Ultrathink),
        _ => None,
    }
}

/// Derive the model list a `session/new` response advertises. The `model`
/// config option's choices come FIRST, the legacy first-class `models` state
/// is only a fallback: the org adapters enumerate one `availableModels` entry
/// per model × effort combination on that deprecated surface (Zed dropped it
/// entirely), while their `configOptions` carry base model ids with effort as
/// a separate `thought_level` option. `[1m]`-suffixed long-context variants
/// collapse into the base model's Context Window trait, matching the static
/// catalogs. Traits come off the wire too — every select/boolean config
/// option outside mode/model/thought_level becomes a `ModelOption` — so
/// unmatched models keep fast mode etc.; the catalog only enriches matched
/// ids with label/description/per-model ladders.
fn models_from_session(session_response: &Value, catalog: &[Model]) -> Vec<Model> {
    let config_options = session_response
        .get("configOptions")
        .and_then(Value::as_array)
        .map(|a| a.as_slice())
        .unwrap_or_default();

    let mut ladder: Vec<ReasoningLevel> = config_options
        .iter()
        .find(|o| o.get("category").and_then(Value::as_str) == Some("thought_level"))
        .and_then(|o| o.get("options").and_then(Value::as_array))
        .map(|opts| {
            opts.iter()
                .filter_map(|o| o.get("value").and_then(Value::as_str))
                .filter_map(reasoning_from_value)
                .collect()
        })
        .unwrap_or_default();
    // Agents advertise in either direction (Grok Build: highest first); the
    // effort slider reads lowest to highest.
    ladder.sort_unstable();
    ladder.dedup();
    let wire_options: Vec<ModelOption> = config_options
        .iter()
        .filter_map(trait_from_config_option)
        .collect();

    let exact = |id: &str| catalog.iter().find(|m| norm_id(&m.id) == norm_id(id));
    // Family-alias catalog row: the claude adapter advertises bare aliases
    // (`opus`, `sonnet`, `haiku`) meaning "the current generation" — match
    // them to the first (flagship-ordered) catalog row of that family so
    // the picker shows the curated label/ladder ("Opus 5.5") instead of the
    // terse alias. Alphabetic-only ids ONLY: versioned ids
    // (`gpt-5.2-codex`) must never fuzzy-match a foreign row.
    let alias = |id: &str| {
        let norm = norm_id(id);
        (!norm.is_empty() && norm.chars().all(|c| c.is_ascii_alphabetic()))
            .then(|| catalog.iter().find(|m| norm_id(&m.id).contains(&norm)))
            .flatten()
    };
    let build = |id: &str,
                 name: Option<&str>,
                 description: Option<&str>,
                 options: Vec<ModelOption>|
     -> Model {
        let exact = exact(id);
        let aliased = if exact.is_none() { alias(id) } else { None };
        let known = exact.or(aliased);
        // The wire name wins for real ids; an ALIAS row's terse wire name
        // ("Opus") loses to the curated family label/description.
        Model {
            id: id.to_owned(),
            label: aliased
                .map(|m| m.label.clone())
                .or_else(|| name.map(str::to_owned))
                .or_else(|| known.map(|m| m.label.clone()))
                .unwrap_or_else(|| id.to_owned()),
            description: aliased
                .and_then(|m| m.description.clone())
                .or_else(|| description.map(str::to_owned))
                .or_else(|| known.and_then(|m| m.description.clone())),
            reasoning_levels: match known.filter(|m| !m.reasoning_levels.is_empty()) {
                Some(m) => m.reasoning_levels.clone(),
                None => ladder.clone(),
            },
            options,
            maker: None,
            billing: None,
            context: None,
        }
    };

    let model_select: Vec<&Value> = config_options
        .iter()
        .find(|o| o.get("category").and_then(Value::as_str) == Some("model"))
        .and_then(|o| o.get("options").and_then(Value::as_array))
        .map(|opts| opts.iter().collect())
        .unwrap_or_default();
    if !model_select.is_empty() {
        let raw_ids: Vec<&str> = model_select
            .iter()
            .filter_map(|o| o.get("value").and_then(Value::as_str))
            .collect();
        // `default` is an ALIAS row (Claude Code's "Default (recommended)"),
        // duplicating whichever real model the CLI resolves it to — dropped
        // whenever a real row exists (it read as clutter in the picker, user
        // request). Send-side, a chat that saved `default` still matches the
        // advertised value exactly.
        let has_real = raw_ids.iter().any(|id| norm_id(id) != "default");
        return model_select
            .iter()
            .filter_map(|o| {
                let id = o.get("value").and_then(Value::as_str)?;
                if has_real && norm_id(id) == "default" {
                    return None;
                }
                let name = o.get("name").and_then(Value::as_str);
                let description = o.get("description").and_then(Value::as_str);
                let mut options = wire_options.clone();
                if let Some(base) = strip_context_hint(id) {
                    // A 1M variant with its bare base advertised too folds
                    // into THAT row's Context Window trait (added below).
                    if raw_ids.contains(&base) {
                        return None;
                    }
                    // Orphan 1M variant (`opus[1m]` with no bare `opus` —
                    // the CLI pins the 1M window): present it AS the base
                    // model with the trait defaulting to 1M, instead of a
                    // one-off "Opus (1M context)" row (user request). The
                    // send path recomposes the advertised id via
                    // `pick_model_value`'s compose/family fallback.
                    let mut window = crate::claude::catalog::context_window();
                    window.default_choice = "1m".into();
                    options.push(window);
                    return Some(build(
                        base,
                        name.map(strip_trailing_parenthetical)
                            .filter(|n| !n.is_empty()),
                        description,
                        options,
                    ));
                }
                if raw_ids
                    .iter()
                    .any(|raw| strip_context_hint(raw) == Some(id))
                {
                    options.push(crate::claude::catalog::context_window());
                }
                Some(build(id, name, description, options))
            })
            .collect();
    }

    // Legacy fallback for agents predating session config options. The
    // catalog's own option sets apply here — nothing arrives on the wire.
    session_response
        .get("models")
        .and_then(|m| m.get("availableModels"))
        .and_then(Value::as_array)
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|m| {
            let id = m.get("modelId").and_then(Value::as_str)?;
            Some(build(
                id,
                m.get("name").and_then(Value::as_str),
                m.get("description").and_then(Value::as_str),
                exact(id).map(|k| k.options.clone()).unwrap_or_default(),
            ))
        })
        .collect()
}

/// A session config option surfaced as a Traits-dropdown section. Mode is
/// harness's own (forced to the no-prompts choice), model rides the model rows,
/// and thought_level is the Reasoning ladder — everything else the agent
/// advertises (fast mode, collaboration mode, agent persona, …) passes
/// through. `currentValue` doubles as the default: it is the state the
/// session opens in. Booleans render as an off/on select, mirroring the
/// catalogs (harness never declares the boolean config capability, so adapters
/// send selects, but handle the shape defensively).
fn trait_from_config_option(option: &Value) -> Option<ModelOption> {
    if matches!(
        option.get("category").and_then(Value::as_str),
        Some("mode" | "model" | "thought_level")
    ) {
        return None;
    }
    let id = option.get("id").and_then(Value::as_str)?;
    let label = option.get("name").and_then(Value::as_str).unwrap_or(id);
    match option.get("type").and_then(Value::as_str)? {
        "select" => {
            let choices: Vec<ModelOptionChoice> = option
                .get("options")
                .and_then(Value::as_array)?
                .iter()
                .filter_map(|c| {
                    let id = c.get("value").and_then(Value::as_str)?;
                    Some(ModelOptionChoice {
                        id: id.to_owned(),
                        label: c
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or(id)
                            .to_owned(),
                    })
                })
                .collect();
            let default_choice = option
                .get("currentValue")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| choices.first().map(|c| c.id.clone()))?;
            (choices.len() > 1).then(|| ModelOption {
                id: id.to_owned(),
                label: label.to_owned(),
                choices,
                default_choice,
            })
        }
        "boolean" => Some(ModelOption {
            id: id.to_owned(),
            label: label.to_owned(),
            choices: vec![
                ModelOptionChoice {
                    id: "off".into(),
                    label: "Off".into(),
                },
                ModelOptionChoice {
                    id: "on".into(),
                    label: "On".into(),
                },
            ],
            default_choice: if option.get("currentValue") == Some(&Value::Bool(true)) {
                "on".into()
            } else {
                "off".into()
            },
        }),
        _ => None,
    }
}

#[async_trait]
impl Harness for AcpHarness {
    fn id(&self) -> HarnessId {
        self.spec.id
    }
    fn display_name(&self) -> &str {
        self.spec.display_name
    }
    fn authoritative_prompt_end(&self) -> bool {
        // ACP session/prompt owns the turn until its response. The engine's
        // quiet watchdog must not park a still-pending model request either.
        true
    }

    fn supports_steering(&self) -> bool {
        true
    }
    fn steering_mode(&self) -> SteeringMode {
        self.spec.steering_mode
    }
    fn reasoning_levels(&self) -> &[ReasoningLevel] {
        self.spec.reasoning_levels
    }

    /// The agent's own CLI, not the adapter: `claude` counts as installed even
    /// when `claude-agent-acp` would arrive via npx, and an npx-reachable
    /// adapter does NOT count when the CLI itself is missing. Explicit
    /// executables (tests, `*_EXECUTABLE` overrides) always count.
    fn installed(&self) -> bool {
        // Overrides go through the same validation as `resolve_launch`, so an
        // override that points at nothing reports not-installed instead of an
        // agent that shows up in the composer and then fails to launch.
        if let Some(p) = &self.executable {
            return crate::executable::validate_native_override(p).is_ok();
        }
        if let Some(p) = std::env::var_os(self.spec.env_override)
            && !p.is_empty()
        {
            return crate::executable::validate_native_override(&PathBuf::from(p)).is_ok();
        }
        if self
            .spec
            .archive
            .as_ref()
            .is_some_and(|pin| crate::archive_install::installed_entry(pin).is_some())
        {
            return true;
        }
        if self.spec.id == HarnessId::Antigravity {
            self.find_server().is_some()
        } else if self.spec.id == HarnessId::Exo {
            self.find_server().is_some()
                && (exo_bridge::socket_path().is_some_and(|socket| socket.exists())
                    || find_on_paths(self.spec.cli_executable, (self.spec.cli_extra_paths)())
                        .is_some())
        } else {
            find_on_paths(self.spec.cli_executable, (self.spec.cli_extra_paths)()).is_some()
        }
    }

    /// Devin refreshes through its native catalog command on each request.
    /// Other ACP agents use a fresh session probe, with the spec's static
    /// catalog as fallback when they advertise nothing or probing fails.
    fn model_context(&self) -> Result<Option<crate::ModelContext>, HarnessError> {
        if self.id() == HarnessId::Graff {
            // An OS keychain account cannot be represented by the file/env
            // fingerprint. The engine treats None as a live-only catalog.
            return Ok(None);
        }
        let binary = match self.resolve_launch()? {
            Launch::Program(path, _) => path,
            Launch::Managed { pin, bin_name, .. } => {
                crate::adapter_install::installed_entry(&pin, bin_name)
                    .unwrap_or_else(|| PathBuf::from(format!("{}@{}", pin.name, pin.version)))
            }
            Launch::Archive { pin, .. } => crate::archive_install::installed_entry(&pin)
                .unwrap_or_else(|| PathBuf::from(format!("{}@{}", pin.name, pin.version))),
        };
        let extra = if self.id() == HarnessId::Antigravity {
            let root = antigravity_paths::home()?.join("antigravity-acp");
            vec![
                root.join("settings.json"),
                root.join("oauth_creds.json"),
                root.join("google_accounts.json"),
                root.join("credentials.json"),
                root.join("auth.json"),
            ]
        } else {
            vec![]
        };
        crate::model_context::context(self.id(), &binary, &extra).map(Some)
    }
    fn fallback_models(&self) -> Vec<Model> {
        (self.spec.models)()
    }
    async fn model_catalog(&self, force: bool) -> Result<crate::ModelCatalog, HarnessError> {
        if self.id() == HarnessId::Graff {
            // Graff credentials may live in the OS keychain, which the cache
            // context cannot fingerprint. Never serve another account's rows.
            let (exe, _) = self.resolve_program(false).await?;
            return Ok(crate::ModelCatalog {
                models: graff_models::discover(self, &exe, self.model_discovery_timeout).await?,
                source: "live",
            });
        }
        self.model_context()?.unwrap().log();
        self.models_cache
            .get_with_timeout(
                force,
                self.model_discovery_timeout * 3 + Duration::from_secs(1),
                || self.model_context().map(|c| c.unwrap().key()),
                || async {
                    if self.id() == HarnessId::Devin {
                        let (exe, _) = self.resolve_program(false).await?;
                        self.devin_models
                            .refresh(&exe, self.model_discovery_timeout)
                            .await
                    } else {
                        self.discover_models().await
                    }
                },
            )
            .await
    }
    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        self.resolve_launch()?;
        match self.model_catalog(true).await {
            Ok(catalog) => Ok(catalog.models),
            Err(error)
                if matches!(self.id(), HarnessId::Devin | HarnessId::Graff)
                    || !crate::CatalogFailure::classify(&error).allows_stale() =>
            {
                Err(error)
            }
            Err(error) => {
                tracing::warn!(%error, source = "static", "Model discovery failed");
                Ok(self.fallback_models())
            }
        }
    }

    async fn skills(
        &self,
        cwd: &std::path::Path,
    ) -> Result<Option<Vec<harness_proto::invocation::Skill>>, HarnessError> {
        let (mut skills, commands) = tokio::try_join!(
            crate::skills::discover(self.id(), cwd),
            self.workspace_commands
                .get(cwd, self.discover_commands(Some(cwd))),
        )?;
        crate::skills::attach_advertised_commands(self.id(), &mut skills, &commands);
        Ok(Some(skills))
    }

    async fn commands(&self) -> Result<Vec<SlashCommand>, HarnessError> {
        let discovered = self
            .commands
            .get_or_try_init(|| self.discover_commands(None))
            .await
            .cloned();
        let skills = skill_commands(&(self.spec.skill_dirs)());
        let mut commands = match discovered {
            Ok(commands) => commands,
            Err(_) if !skills.is_empty() => Vec::new(),
            Err(error) => return Err(error),
        };
        commands.retain(|command| !self.spec.hidden_commands.contains(&command.name.as_str()));
        for skill in skills {
            if !commands.iter().any(|command| command.name == skill.name) {
                commands.push(skill);
            }
        }
        Ok(commands)
    }

    async fn commands_for(&self, cwd: &std::path::Path) -> Result<Vec<SlashCommand>, HarnessError> {
        let discovered = self
            .workspace_commands
            .get(cwd, self.discover_commands(Some(cwd)))
            .await;
        let skills = skill_commands(&(self.spec.skill_dirs)());
        let mut commands = match discovered {
            Ok(commands) => commands,
            Err(_) if !skills.is_empty() => Vec::new(),
            Err(error) => return Err(error),
        };
        commands.retain(|command| !self.spec.hidden_commands.contains(&command.name.as_str()));
        for skill in skills {
            if !commands.iter().any(|command| command.name == skill.name) {
                commands.push(skill);
            }
        }
        Ok(commands)
    }

    async fn run(
        &self,
        mut request: RunRequest,
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        let mut launch_args = if self.id() == HarnessId::Graff {
            // Session start is the natural moment for a graff update check;
            // it never blocks and this session keeps the resolved binary.
            crate::graff_bundle::maybe_check_soon();
            crate::codedb_bundle::maybe_check_soon();
            request.model = request
                .model
                .take()
                .map(|id| graff_models::normalize_legacy_id(&id).into_owned());
            graff_models::launch_args(request.model.as_deref())
        } else {
            Vec::new()
        };
        // Graff-owned worktree (WorktreeSpec::agent_name): `-w <name>` from
        // the main checkout makes Graff create or reuse its named tree and
        // run the session there (named trees survive between runs).
        let graff_worktree = (self.id() == HarnessId::Graff)
            .then(|| request.worktree.as_ref().and_then(|spec| spec.agent_name.clone()))
            .flatten()
            .filter(|name| harness_proto::graff_worktree::valid_name(name));
        if let Some(name) = &graff_worktree {
            let (program, _) = self.resolve_program(true).await?;
            let spec = request
                .worktree
                .as_ref()
                .expect("named worktree has a spec");
            // "Send now" and other follow-ups rebuild the request from the
            // re-homed row. Normalize before creation too, never nest a tree
            // inside the chat's existing tree (codegraff#1693).
            request.cwd = harness_proto::graff_worktree::launch_root(&request.cwd).to_owned();
            graff_worktree::ensure_worktree(&program, &request.cwd, name, &spec.base).await?;
            launch_args.extend(["-w".to_owned(), name.clone()]);
        }
        let (scratch, mut child, stderr_tail) = self
            .spawn_agent(
                Some(&request.cwd),
                true,
                &launch_args,
                controls.origin.as_ref(),
            )
            .await?;
        if let Some(name) = &graff_worktree {
            // session/load only accepts the checkout Graff runs in: the tree.
            request.cwd = harness_proto::graff_worktree::GraffWorktree::path_in(&request.cwd, name);
        }
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| HarnessError::Protocol("agent child has no stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| HarnessError::Protocol("agent child has no stdout".into()))?;
        let (client, incoming) = RpcClient::new(stdin, stdout);
        let (event_tx, event_rx) = mpsc::channel::<Result<AgentEvent, HarnessError>>(256);
        tokio::spawn(run_session(Session {
            child,
            scratch,
            client,
            incoming,
            event_tx,
            controls,
            request,
            harness: self.spec.id,
            graff_draft_subagents: self.draft_subagents_enabled(),
            agent_name: self.spec.display_name,
            prompt_transform: self.spec.prompt_transform,
            effort_values: self.spec.effort_values,
            prompt_complete_extension: self.spec.prompt_complete_extension,
            prompt_stall: self.spec.prompt_stall,
            stall_hint: self.spec.stall_hint,
            effort_in_model_id: self.spec.effort_in_model_id,
            auth_method: self.spec.auth_method,
            sessions_root: self.sessions_root.clone(),
            interrupt_grace: self.interrupt_grace,
            kill_grace: self.kill_grace,
            handshake_timeout: self.handshake_timeout,
            stderr_tail,
        }));

        let events = futures::stream::unfold(event_rx, |mut rx| async move {
            rx.recv().await.map(|ev| (ev, rx))
        })
        .boxed();
        Ok(if self.spec.id == HarnessId::Antigravity {
            system_message::strip_system_message_echoes(events)
        } else {
            events
        })
    }
}

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

struct Session {
    child: Child,
    scratch: Option<ScratchDir>,
    client: RpcClient,
    incoming: mpsc::Receiver<Incoming>,
    event_tx: mpsc::Sender<Result<AgentEvent, HarnessError>>,
    controls: RunControls,
    request: RunRequest,
    harness: HarnessId,
    graff_draft_subagents: bool,
    agent_name: &'static str,
    prompt_complete_extension: bool,
    prompt_stall: Option<Duration>,
    stall_hint: &'static str,
    effort_in_model_id: bool,
    auth_method: Option<&'static str>,
    /// Sessions-root override for the subagent transcript tail (tests).
    sessions_root: Option<PathBuf>,
    prompt_transform: fn(Option<ReasoningLevel>, &str) -> String,
    effort_values: fn(Option<ReasoningLevel>, Option<&str>) -> Vec<&'static str>,
    interrupt_grace: Duration,
    kill_grace: Duration,
    handshake_timeout: Duration,
    stderr_tail: crate::StderrTail,
}

fn graff_draft_subagents_enabled() -> bool {
    std::env::var("GRAFF_ACP_DRAFT_SUBAGENTS").is_ok_and(|value| value == "1")
}

fn initialize_params(harness: HarnessId) -> Value {
    initialize_params_with_subagents(harness, graff_draft_subagents_enabled())
}

fn initialize_params_with_subagents(harness: HarnessId, graff_subagents: bool) -> Value {
    let mut capabilities = json!({
        "fs": { "readTextFile": false, "writeTextFile": false },
        "terminal": false,
    });
    if harness == HarnessId::Devin {
        // Devin otherwise exposes only the parent's run_subagent call. This
        // unlocks lifecycle tags plus every nested message, thought, and tool
        // update, all of which DevinTracker can route. Do not advertise the
        // separate subagentControl extension: Harness has no matching UI yet.
        capabilities["_meta"] = json!({ "cognition.ai/subagentSupport": true });
    } else if harness == HarnessId::Graff {
        // graff 0.0.302.6+ sends ask_user as a form elicitation, and answers
        // it at once for clients that don't advertise one.
        capabilities["elicitation"] = elicitation::capability();
        // v1 gates compaction updates behind this (unstable) capability.
        capabilities["session"] = compaction::session_capability();
        if graff_subagents {
            capabilities["subagents"] = json!({});
            capabilities["_meta"] = json!({ "graff/backgroundSubagents": true });
        }
    }
    json!({
        "protocolVersion": 1,
        "clientInfo": {
            "name": "harness",
            "title": "CodeGraff",
            "version": env!("CARGO_PKG_VERSION"),
        },
        // Declined: agents fall back to their own fs/terminal access, which
        // is what harness wants — the working tree is the source of truth for
        // the diff pane, and commands belong to the agent's own sandbox.
        "clientCapabilities": capabilities,
    })
}

/// `initialize._meta.steering.supported` — the `_session/steering` extension
/// both org-maintained adapters advertise (not part of the v1 spec).
fn steering_supported(init: &Value) -> bool {
    init.get("_meta")
        .and_then(|m| m.get("steering"))
        .and_then(|s| s.get("supported"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Depth-limited scan for an `availableCommands` array anywhere in a response
/// (agents differ on where the handshake advertises them: top level, inside
/// `agentCapabilities`, or `_meta`).
fn scan_available_commands(value: &Value) -> Vec<SlashCommand> {
    fn scan(value: &Value, depth: u8) -> Option<&Value> {
        if depth == 0 {
            return None;
        }
        let obj = value.as_object()?;
        if let Some(cmds) = obj.get("availableCommands").filter(|c| c.is_array()) {
            return Some(cmds);
        }
        obj.values().find_map(|v| scan(v, depth - 1))
    }
    parse_commands(scan(value, 4))
}

fn new_message_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Rotate the assistant message id; returns (previous, next).
fn rotate(id: &mut String) -> (String, String) {
    let prev = std::mem::replace(id, new_message_id());
    (prev, id.clone())
}

async fn send(tx: &mpsc::Sender<Result<AgentEvent, HarnessError>>, ev: AgentEvent) -> bool {
    tx.send(Ok(ev)).await.is_ok()
}

/// Normalize an option/model-option id for matching across naming styles
/// (`fastMode` == `fast_mode` == `fast-mode`).
fn norm_id(id: &str) -> String {
    id.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Whether a model id carries the 1M-context hint, in either spelling: the
/// display form `opus[1m]` or the SDK-id form `claude-opus-4-6-1m`.
fn context_hint_1m(id: &str) -> bool {
    id.contains("[1m]") || id.ends_with("-1m")
}

/// The id with a trailing long-context hint removed; `None` when it carries
/// none.
fn strip_context_hint(id: &str) -> Option<&str> {
    id.strip_suffix("[1m]").or_else(|| id.strip_suffix("-1m"))
}

/// A wire display name with its trailing parenthetical removed
/// ("Opus (1M context)" → "Opus") — a folded base row must not keep the
/// variant tag.
fn strip_trailing_parenthetical(name: &str) -> &str {
    match name.rfind(" (") {
        Some(at) if name.ends_with(')') => name[..at].trim_end(),
        _ => name,
    }
}

/// Pick the advertised model value for a requested model id. Agents differ in
/// what they advertise: full ids (`claude-opus-5`), SDK aliases
/// (`opus`, `sonnet`, `haiku` — the claude adapter), and long-context
/// variants in either hint spelling. Exact match first (with the 1M compose
/// when the run selects the 1M window), then a family-token fallback that
/// prefers a variant matching the requested context window.
///
/// Among family matches, graff's provider-qualified values rank: the
/// requested id's own provider first (an explicit `anthropic/...` pick stays
/// Anthropic), then `claude-agent/` (graff's opted-in Claude Agent route,
/// which serves the same model names) ahead of `anthropic/` and the rest.
fn pick_model_value(requested: &str, available: &[&str], context_1m: bool) -> Option<String> {
    if context_1m {
        for composed in [format!("{requested}[1m]"), format!("{requested}-1m")] {
            if available.contains(&composed.as_str()) {
                return Some(composed);
            }
        }
    }
    if available.contains(&requested) {
        return Some(requested.to_owned());
    }
    // Family fallback: "claude-opus-5" → "opus" matches "opus[1m]".
    let family = ["fable", "opus", "sonnet", "haiku", "gpt"]
        .into_iter()
        .find(|f| norm_id(requested).contains(f))?;
    let mut candidates: Vec<&&str> = available
        .iter()
        .filter(|v| norm_id(v).contains(family))
        .collect();
    let requested_provider = requested.split_once('/').map(|(provider, _)| provider);
    candidates.sort_by_key(|v| match v.split_once('/').map(|(provider, _)| provider) {
        Some(provider) if Some(provider) == requested_provider => 0,
        Some("claude-agent") => 1,
        _ => 2,
    });
    candidates
        .iter()
        .find(|v| context_hint_1m(v) == context_1m)
        .or_else(|| candidates.first())
        .map(|v| (**v).to_owned())
}

/// Pick a first-class ACP model switch when the session uses the legacy
/// `models` state instead of a category=model config option. Grok Build 1.0.5
/// has exactly this shape and accepts the selected id through
/// `session/set_model`; treating its advertised models as config options makes
/// the picker look functional while every selection is silently ignored.
///
/// Config options remain preferred when present: org adapters can expose a
/// legacy `models` matrix alongside the canonical base-model config option.
fn first_class_model_change(
    session_response: &Value,
    requested: Option<&str>,
) -> Result<Option<String>, HarnessError> {
    let Some(requested) = requested else {
        return Ok(None);
    };
    let has_model_config = session_response
        .get("configOptions")
        .and_then(Value::as_array)
        .is_some_and(|options| {
            options.iter().any(|option| {
                option.get("type").and_then(Value::as_str) == Some("select")
                    && option.get("category").and_then(Value::as_str) == Some("model")
            })
        });
    if has_model_config {
        return Ok(None);
    }

    let Some(models) = session_response.get("models") else {
        return Ok(None);
    };
    let available: Vec<&str> = models
        .get("availableModels")
        .and_then(Value::as_array)
        .map(|models| models.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|model| model.get("modelId").and_then(Value::as_str))
        .collect();
    if available.is_empty() {
        return Ok(None);
    }
    if !available.contains(&requested) {
        return Err(HarnessError::Protocol(format!(
            "agent does not advertise requested model {requested}; available models: {}",
            available.join(", ")
        )));
    }
    if models.get("currentModelId").and_then(Value::as_str) == Some(requested) {
        return Ok(None);
    }
    Ok(Some(requested.to_owned()))
}

fn validate_config_model_selection(
    session_response: &Value,
    requested: Option<&str>,
    model_options: &serde_json::Map<String, Value>,
) -> Result<(), HarnessError> {
    let Some(requested) = requested else {
        return Ok(());
    };
    let Some(option) = session_response
        .get("configOptions")
        .and_then(Value::as_array)
        .and_then(|options| {
            options.iter().find(|option| {
                option.get("type").and_then(Value::as_str) == Some("select")
                    && option.get("category").and_then(Value::as_str) == Some("model")
            })
        })
    else {
        return Ok(());
    };
    let available: Vec<&str> = option
        .get("options")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(|choice| choice.get("value").and_then(Value::as_str))
        .collect();
    let context_1m = model_options
        .get("contextWindow")
        .and_then(Value::as_str)
        .is_some_and(|window| window.eq_ignore_ascii_case("1m"));
    if pick_model_value(requested, &available, context_1m).is_some() {
        return Ok(());
    }
    Err(HarnessError::Protocol(format!(
        "agent does not advertise requested model {requested}; available models: {}",
        available.join(", ")
    )))
}

fn is_model_config_option(session_response: &Value, config_id: &str) -> bool {
    session_response
        .get("configOptions")
        .and_then(Value::as_array)
        .is_some_and(|options| {
            options.iter().any(|option| {
                option.get("id").and_then(Value::as_str) == Some(config_id)
                    && option.get("category").and_then(Value::as_str) == Some("model")
            })
        })
}

/// The `session/set_config_option` calls a session response's `configOptions`
/// warrant for this run:
/// - the requested model (category `model`; a `contextWindow: "1m"` model
///   option composes the `<model>[1m]` id first, the CLI's own convention),
/// - the effort (category `thought_level`, first advertised value from the
///   spec's preference list),
/// - any remaining `model_options` matched by normalized id — selects take
///   the choice id, booleans take `on`/`true` truthiness (fastMode, thinking).
///
/// Matched against advertised values and skipped when already current. Pure
/// so it's testable; the returned value is the request's flattened `value`
/// payload (select: `{"value": id}`, boolean: `{"type":"boolean","value": b}`).
/// Full-access mode preferences; runs use [`config_option_sets_with_modes`].
#[cfg(test)]
fn config_option_sets(
    session_response: &Value,
    model: Option<&str>,
    efforts: &[&'static str],
    model_options: &serde_json::Map<String, Value>,
) -> Vec<(String, Value)> {
    config_option_sets_with_modes(
        session_response,
        model,
        efforts,
        model_options,
        FULL_ACCESS_MODES,
    )
}

/// The no-prompts session modes, most specific first: the unattended
/// default (full access).
const FULL_ACCESS_MODES: &[&str] = &[
    "bypassPermissions",
    "bypass_permissions",
    "bypass",
    "yolo",
    "agent-full-access",
    "danger-full-access",
    "full-access",
];

/// Read-only session modes: the agent plans and reads, never writes.
const READ_ONLY_MODES: &[&str] = &["plan", "read-only", "read_only", "readOnly", "ask"];

/// Workspace session modes: edits in the workspace go through, anything
/// else asks (claude-agent-acp `acceptEdits`, codex-acp `auto`).
const WORKSPACE_MODES: &[&str] = &[
    "acceptEdits",
    "accept_edits",
    "auto",
    "agent",
    "default",
];

/// The session modes to prefer for the run's autonomy (see
/// [`harness_proto::Autonomy`]): full access unless the engine stamped a
/// restricted level without auto-approve.
fn autonomy_modes(request: &RunRequest) -> &'static [&'static str] {
    use harness_proto::SandboxLevel;
    match (request.auto_approve, request.sandbox) {
        (false, SandboxLevel::ReadOnly) => READ_ONLY_MODES,
        (false, SandboxLevel::WorkspaceWrite) => WORKSPACE_MODES,
        _ => FULL_ACCESS_MODES,
    }
}

/// Whether tool permission requests ask the user (a restricted autonomy)
/// instead of auto-accepting.
fn asks_permission(request: &RunRequest) -> bool {
    !request.auto_approve && request.sandbox != harness_proto::SandboxLevel::DangerFullAccess
}

/// [`config_option_sets`] with the session-mode preference list for the
/// run's autonomy.
fn config_option_sets_with_modes(
    session_response: &Value,
    model: Option<&str>,
    efforts: &[&'static str],
    model_options: &serde_json::Map<String, Value>,
    modes: &[&str],
) -> Vec<(String, Value)> {
    let Some(options) = session_response
        .get("configOptions")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let context_1m = model_options
        .get("contextWindow")
        .and_then(Value::as_str)
        .is_some_and(|w| w.eq_ignore_ascii_case("1m"));
    let mut sets = Vec::new();
    for option in options {
        let Some(config_id) = option.get("id").and_then(Value::as_str) else {
            continue;
        };
        let kind = option.get("type").and_then(Value::as_str).unwrap_or("");
        let category = option.get("category").and_then(Value::as_str);
        let current = option.get("currentValue");
        let available: Vec<&str> = option
            .get("options")
            .and_then(Value::as_array)
            .map(|a| a.as_slice())
            .unwrap_or_default()
            .iter()
            .filter_map(|o| o.get("value").and_then(Value::as_str))
            .collect();

        let wanted: Option<Value> = match (kind, category) {
            ("select", Some("model")) => model
                .and_then(|m| pick_model_value(m, &available, context_1m))
                .map(Value::String),
            // Unattended parity with the retired custom adapters (claude
            // bypassPermissions / codex approvalPolicy never): pick the
            // no-prompts mode when the agent offers one. claude-agent-acp
            // calls it `bypassPermissions`, codex-acp `agent-full-access`
            // (approvalPolicy "never" + danger-full-access sandbox), Devin
            // `bypass`. Cursor instead exposes agent/plan/ask — those arrive
            // as a Traits "Mode" option and win when the run selected one.
            ("select", Some("mode")) if config_id == "mode" => model_options
                .get("mode")
                .and_then(Value::as_str)
                .filter(|c| available.contains(c))
                .map(|c| Value::String(c.to_owned()))
                .or_else(|| {
                    modes
                        .iter()
                        .find(|v| available.contains(*v))
                        .map(|v| Value::String((*v).to_owned()))
                }),
            ("select", Some("thought_level")) => efforts
                .iter()
                .find(|c| available.contains(*c))
                .map(|c| Value::String((*c).to_owned())),
            // Everything else: best-effort match against the run's
            // model-option selections by normalized id.
            _ => model_options.iter().find_map(|(opt_id, choice)| {
                if norm_id(opt_id) != norm_id(config_id) || opt_id == "contextWindow" {
                    return None;
                }
                match kind {
                    "select" => choice
                        .as_str()
                        .filter(|c| available.contains(c))
                        .map(|c| Value::String(c.to_owned())),
                    "boolean" => {
                        let on = choice == &Value::Bool(true)
                            || choice
                                .as_str()
                                .is_some_and(|c| c.eq_ignore_ascii_case("on"));
                        Some(Value::Bool(on))
                    }
                    _ => None,
                }
            }),
        };
        if let Some(value) = wanted
            && current != Some(&value)
        {
            let payload = match value {
                Value::Bool(b) => serde_json::json!({ "type": "boolean", "value": b }),
                other => serde_json::json!({ "value": other }),
            };
            sets.push((config_id.to_owned(), payload));
        }
    }
    sets
}

/// Per-agent subagent correlation: Devin maps tagged ACP updates inline
/// (`cognition.ai/subagent_*` lifecycle on ordinary `session/update`s),
/// Grok tails child transcripts from disk (inert for agents that never
/// emit its `subagent_*` extension). Both produce the same
/// [`AgentEvent::Subagent`] contract.
enum SubagentObserver {
    Devin(DevinTracker),
    Graff(GraffTracker),
    Grok(SubagentTracker),
}

impl SubagentObserver {
    fn observe(&mut self, update: &Value) {
        match self {
            SubagentObserver::Devin(_) => {}
            SubagentObserver::Graff(_) => {}
            SubagentObserver::Grok(tracker) => tracker.observe(update),
        }
    }

    fn finish_open(&mut self, status: DoneStatus) -> Vec<AgentEvent> {
        match self {
            SubagentObserver::Devin(tracker) => tracker.finish_open(status),
            SubagentObserver::Graff(tracker) => tracker.finish_open(status),
            SubagentObserver::Grok(_) => Vec::new(),
        }
    }
}

/// The events of one notification, session-filtered. `session/update` maps
/// per [`map_update`]; `_x.ai/session_notification` is grok's extension
/// channel — same `{sessionId, update}` envelope, but its updates (the
/// `subagent_*` lifecycle) render nothing directly. The subagent tracker sees
/// both first (spawn/finished correlation + transcript tails); its tagged
/// events flow from its own tasks, not this return value.
fn session_update_events(
    method: &str,
    params: &Value,
    session_id: &str,
    subagents: &mut SubagentObserver,
    trackers: &mut SessionTrackers,
) -> Vec<AgentEvent> {
    let SessionTrackers { effort, compaction } = trackers;
    let update_session = params.get("sessionId").and_then(Value::as_str);
    let update = params.get("update").unwrap_or(&Value::Null);
    if let SubagentObserver::Graff(tracker) = subagents {
        if method == "graff/subagent_event" {
            return tracker.map_background(params);
        }
        if method == "session/update" {
            let events = tracker.map(update_session, update);
            if update_session != Some(session_id) {
                return events;
            }
            if update.get("sessionUpdate").and_then(Value::as_str) == Some("subagent_update") {
                return events;
            }
            let mut events = events;
            events.extend(compaction.observe(update));
            if let Some(change) = effort.observe(update) {
                events.push(change);
            }
            return events;
        }
    }
    if update_session != Some(session_id) {
        return Vec::new();
    }
    let mut events = match method {
        "session/update" => match subagents {
            SubagentObserver::Devin(tracker) => tracker.map(update),
            _ => {
                subagents.observe(update);
                map_update(update)
            }
        },
        "_x.ai/session_notification" => {
            subagents.observe(update);
            Vec::new()
        }
        "_codegraff/usage" => graff_accounts::usage_events(params),
        _ => Vec::new(),
    };
    if method == "session/update" {
        events.extend(compaction.observe(update));
        if let Some(change) = effort.observe(update) {
            events.push(change);
        }
    }
    events
}

/// Per-session state the `session/update` mapping keeps across frames.
#[derive(Default)]
struct SessionTrackers {
    effort: EffortTracker,
    compaction: CompactionTracker,
}

/// Codegraff's Jev result announces a pending choice; the config update is
/// the confirmation that it actually changed the session's effort. Generic
/// ACP config changes are deliberately not attributed to Jev.
#[derive(Default)]
struct EffortTracker {
    current: Option<String>,
    pending_jev: Option<String>,
    jev_calls: std::collections::HashSet<String>,
}

fn thought_level_value(options: &Value) -> Option<&str> {
    options
        .as_array()?
        .iter()
        .find(|option| option.get("category").and_then(Value::as_str) == Some("thought_level"))?
        .get("currentValue")?
        .as_str()
}

fn is_thought_level_config_option(response: &Value, id: &str) -> bool {
    response
        .get("configOptions")
        .and_then(Value::as_array)
        .is_some_and(|options| {
            options.iter().any(|option| {
                option.get("id").and_then(Value::as_str) == Some(id)
                    && option.get("category").and_then(Value::as_str) == Some("thought_level")
            })
        })
}

impl EffortTracker {
    fn finish_turn(&mut self) {
        self.pending_jev = None;
        self.jev_calls.clear();
    }

    fn observe(&mut self, update: &Value) -> Option<AgentEvent> {
        match update.get("sessionUpdate").and_then(Value::as_str)? {
            "tool_call" if update.get("title").and_then(Value::as_str) == Some("jev_effort") => {
                if let Some(id) = update.get("toolCallId").and_then(Value::as_str) {
                    self.jev_calls.insert(id.to_owned());
                }
                None
            }
            "tool_call_update"
                if update.get("status").and_then(Value::as_str) == Some("completed") =>
            {
                let id = update.get("toolCallId")?.as_str()?;
                if !self.jev_calls.remove(id) {
                    return None;
                }
                let output = update
                    .get("content")?
                    .as_array()?
                    .iter()
                    .filter_map(|part| part.get("content")?.get("text")?.as_str())
                    .find_map(|text| {
                        text.strip_prefix("reasoning effort selected: ")?
                            .split_once(';')
                            .map(|(choice, _)| choice.trim().to_owned())
                    });
                self.pending_jev = output;
                None
            }
            "tool_call_update"
                if update.get("status").and_then(Value::as_str) == Some("failed") =>
            {
                if let Some(id) = update.get("toolCallId").and_then(Value::as_str) {
                    self.jev_calls.remove(id);
                }
                None
            }
            "config_option_update" => {
                let options = update.get("configOptions")?;
                let next = thought_level_value(options)?;
                let binary = options.as_array().is_some_and(|options| {
                    options.iter().any(|option| {
                        option.get("category").and_then(Value::as_str) == Some("thought_level")
                            && option.get("options").and_then(Value::as_array).is_some_and(
                                |choices| {
                                    choices.len() == 2
                                        && choices.iter().any(|choice| {
                                            choice.get("value").and_then(Value::as_str)
                                                == Some("none")
                                        })
                                        && choices.iter().any(|choice| {
                                            choice.get("value").and_then(Value::as_str)
                                                == Some("high")
                                        })
                                },
                            )
                    })
                });
                let previous = self.current.replace(next.to_owned());
                if previous.as_deref() == Some(next) {
                    return None;
                }
                // Only emit when a successful Jev result chose this value.
                if self.pending_jev.take().as_deref() != Some(next) {
                    return None;
                }
                Some(AgentEvent::EffortChanged {
                    previous,
                    current: next.to_owned(),
                    binary,
                })
            }
            _ => None,
        }
    }
}

/// Per-turn token usage from a settled `session/prompt` response, when the
/// adapter attaches it (tolerant of both field spellings; absent → nothing).
/// The save a turn's session now lives in, when graff reports one that is not
/// the connection's session id: `/resume` moves the live session onto another
/// save while the connection keeps routing by its original id. The engine
/// resumes from `Done.session_id`, so a restart loads the save the
/// conversation continued in rather than the one handed out at session/new.
fn durable_session_id(res: &Result<Value, HarnessError>, session_id: &str) -> String {
    res.as_ref()
        .ok()
        .and_then(|resp| resp.get("_meta")?.get("graff/durableSessionId")?.as_str())
        .filter(|id| !id.is_empty())
        .unwrap_or(session_id)
        .to_owned()
}

fn usage_from_response(res: &Result<Value, HarnessError>) -> Option<AgentEvent> {
    let resp = res.as_ref().ok()?;
    // Grok settles usage on the response `_meta` (inputTokens/outputTokens —
    // verified live, 1.0.4); adapters used a first-class `usage` object.
    let usage = resp.get("usage").or_else(|| resp.get("_meta"))?;
    let count = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| usage.get(*k))
            .and_then(Value::as_u64)
    };
    let input = count(&["inputTokens", "input_tokens"]);
    let output = count(&["outputTokens", "output_tokens"]);
    (input.is_some() || output.is_some()).then(|| AgentEvent::Usage {
        input_tokens: input.unwrap_or(0),
        output_tokens: output.unwrap_or(0),
    })
}

/// Map a finished `session/prompt` result to the run's terminal status.
fn stop_outcome(
    res: &Result<Value, HarnessError>,
    interrupted: bool,
) -> (DoneStatus, Option<String>) {
    if interrupted {
        return (DoneStatus::Interrupted, None);
    }
    match res {
        Ok(resp) => match resp.get("stopReason").and_then(Value::as_str) {
            Some("cancelled") => match clarification_resume::cancellation_error(resp) {
                Some(message) => (DoneStatus::Errored, Some(message)),
                None => (DoneStatus::Interrupted, None),
            },
            Some("error") => (
                DoneStatus::Errored,
                Some("The agent failed to complete the turn.".to_owned()),
            ),
            Some("refusal") => (
                DoneStatus::Errored,
                Some("The agent refused to continue.".to_owned()),
            ),
            // end_turn / max_tokens / max_turn_requests: the turn ended;
            // partial output is already in the doc.
            _ => (DoneStatus::Completed, None),
        },
        Err(e) => (DoneStatus::Errored, Some(e.to_string())),
    }
}

/// One turn: `session/prompt` whose response (the `stopReason`) ends it.
/// `prompt_id` (agents with the prompt-complete extension) rides `_meta` so
/// the `_x.ai/session/prompt_complete` notification can be matched exactly —
/// grok echoes it back (verified live, 1.0.4). `images` is the agent's
/// `promptCapabilities.image`: attachments then ride as `image` blocks on
/// every turn, not just the first — `extra` plus the text's path refs, read
/// only when `allowed` (engine-resolved uploads) names them.
fn prompt_turn(
    client: RpcClient,
    session_id: String,
    text: String,
    extra: Vec<String>,
    allowed: Vec<String>,
    images: bool,
    prompt_id: Option<String>,
    harness: HarnessId,
) -> BoxFuture<'static, Result<Value, HarnessError>> {
    Box::pin(async move {
        // A room delivery's tag line becomes `_meta["harness/room"]`, so the
        // agent can tell another agent's post from the user's words.
        let (text, room) = harness_proto::room_delivery::lift(&text);
        let (text, command) = if harness == HarnessId::Graff {
            let (text, selected) = harness_proto::invocation::graff_command_prompt(&text);
            // Room deliveries are advisory, never the user's completion acceptance.
            (text, Some(selected && room.is_none()))
        } else {
            (text, None)
        };
        let prompt = prompt_images::prompt_blocks(text, &extra, &allowed, images).await;
        let mut params = json!({
            "sessionId": session_id,
            "prompt": prompt,
        });
        if let Some(id) = prompt_id {
            params["_meta"] = json!({ "promptId": id, "requestId": id });
        }
        if let Some(room) = room {
            params["_meta"]["harness/room"] = room;
        }
        if let Some(command) = command {
            params["_meta"]["harness/command"] = command.into();
        }
        client.request("session/prompt", params).await
    })
}

/// `session/new`'s `mcpServers`: Harness's own stdio servers (`base`, from
/// [`harness_mcp_servers`]) and then the run's HTTP servers (the browse
/// relay), the latter only for an agent that advertised
/// `agentCapabilities.mcpCapabilities.http`.
fn session_mcp_servers(base: Value, init: &Value, servers: &[crate::McpServer]) -> Value {
    let mut all = match base {
        Value::Array(entries) => entries,
        _ => Vec::new(),
    };
    let http = init
        .pointer("/agentCapabilities/mcpCapabilities/http")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !http {
        if !servers.is_empty() {
            tracing::debug!(target: "harness_adapters::acp", "agent takes no HTTP MCP servers; skipping {}", servers.len());
        }
        return Value::Array(all);
    }
    all.extend(servers.iter().map(|server| {
        json!({
            "type": "http",
            "name": server.name,
            "url": server.url,
            "headers": server
                .headers
                .iter()
                .map(|(name, value)| json!({ "name": name, "value": value }))
                .collect::<Vec<_>>(),
        })
    }));
    Value::Array(all)
}

/// Whether the agent takes ACP `image` prompt blocks.
fn accepts_images(init: &Value) -> bool {
    init.pointer("/agentCapabilities/promptCapabilities/image")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Answer a server→client request. Permission requests are auto-accepted with
/// the agent's preferred allow option — parity with the claude harness's
/// bypassPermissions and the codex harness's approvalPolicy "never" (harness
/// sessions run unattended). Form elicitations outside a live turn cancel.
/// Everything else (fs, terminal) was declined at initialize, so a stray
/// request gets method-not-found rather than wedging the agent.
fn handle_server_request(
    client: &RpcClient,
    id: Value,
    method: &str,
    params: &Value,
) -> Vec<AgentEvent> {
    match method {
        "session/request_permission" => {
            let options: Vec<Value> = params
                .get("options")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            match preferred_allow_option(&options) {
                Some(option_id) => client.respond(
                    &id,
                    json!({ "outcome": { "outcome": "selected", "optionId": option_id } }),
                ),
                None => client.respond(&id, json!({ "outcome": { "outcome": "cancelled" } })),
            }
            Vec::new()
        }
        "elicitation/create" => {
            client.respond(&id, elicitation::cancel());
            Vec::new()
        }
        _ => {
            tracing::debug!(target: "harness_adapters::acp", "unhandled server request: {method}");
            client.respond_error(&id, -32601, &format!("unsupported method: {method}"));
            Vec::new()
        }
    }
}

type RequestInputFn = Box<
    dyn Fn(Vec<UserInputQuestion>) -> tokio::sync::oneshot::Receiver<Vec<UserInputAnswer>>
        + Send
        + Sync,
>;

/// A permission request is a QUESTION (not a tool permission) when any of
/// its options lacks an allow/reject kind — that's how the agent relays
/// user-facing choices (Claude's AskUserQuestion arrives this way through
/// the adapter). Every option carrying an allow/reject kind means a real
/// tool permission, which auto-accepts (unattended parity); kinds may
/// legitimately repeat — codex sends two `allow_always` options ("Allow for
/// Session" and a prefix-rule amendment) on every exec approval.
fn is_user_question(options: &[Value]) -> bool {
    options.iter().any(|option| {
        !matches!(
            option.get("kind").and_then(Value::as_str),
            Some("allow_once" | "allow_always" | "reject_once" | "reject_always")
        )
    })
}

/// The live-run request handler: tool permissions auto-accept like
/// [`handle_server_request`], but question-shaped requests block on the
/// engine's input bridge (in a subtask so the message loop keeps flowing)
/// and answer with the option whose name matches the chosen label. A dropped
/// resolver degrades to `cancelled` — never a silent allow.
fn handle_server_request_live(
    client: &RpcClient,
    id: Value,
    method: &str,
    params: &Value,
    request_input: &std::sync::Arc<RequestInputFn>,
    session_id: &str,
    answered: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ask_permission: bool,
) -> Vec<AgentEvent> {
    if params
        .get("sessionId")
        .and_then(Value::as_str)
        .is_some_and(|id| id != session_id)
    {
        let cancelled = if method == "elicitation/create" {
            elicitation::cancel()
        } else {
            json!({"outcome": {"outcome": "cancelled"}})
        };
        client.respond(&id, cancelled);
        return Vec::new();
    }
    if method == "elicitation/create" {
        return ask_elicitation(client, id, params, request_input, answered);
    }
    if method != "session/request_permission" {
        return handle_server_request(client, id, method, params);
    }
    let options: Vec<Value> = params
        .get("options")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !is_user_question(&options) {
        if ask_permission {
            return ask_permission_yes_no(client, id, params, options, request_input);
        }
        return handle_server_request(client, id, method, params);
    }
    let names: Vec<String> = options
        .iter()
        .map(|o| {
            o.get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    let question = UserInputQuestion {
        id: new_message_id(),
        header: "Agent question".into(),
        question: params
            .get("toolCall")
            .and_then(|t| t.get("title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .unwrap_or("The agent needs your input.")
            .to_owned(),
        options: names.clone(),
        prefill: None,
        multiline: false,
        multi_select: false,
    };
    let client = client.clone();
    let request_input = std::sync::Arc::clone(request_input);
    tokio::spawn(async move {
        let answers = (request_input)(vec![question.clone()])
            .await
            .unwrap_or_default();
        let picked = answers
            .iter()
            .find(|a| a.question_id == question.id)
            .and_then(|a| a.labels.first())
            .and_then(|label| {
                options
                    .iter()
                    .find(|o| o.get("name").and_then(Value::as_str) == Some(label.as_str()))
            })
            .and_then(|o| o.get("optionId").and_then(Value::as_str));
        match picked {
            Some(option_id) => client.respond(
                &id,
                json!({ "outcome": { "outcome": "selected", "optionId": option_id } }),
            ),
            None => client.respond(&id, json!({ "outcome": { "outcome": "cancelled" } })),
        }
    });
    Vec::new()
}

/// A tool permission under a restricted autonomy: ask the user yes/no (in a
/// subtask so the message loop keeps flowing). Yes picks the agent's allow
/// option for this one call, No its reject option; a dropped resolver
/// cancels, never a silent allow.
fn ask_permission_yes_no(
    client: &RpcClient,
    id: Value,
    params: &Value,
    options: Vec<Value>,
    request_input: &std::sync::Arc<RequestInputFn>,
) -> Vec<AgentEvent> {
    let title = params
        .get("toolCall")
        .and_then(|t| t.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty());
    let question = UserInputQuestion {
        id: new_message_id(),
        header: "Approve tool".into(),
        question: match title {
            Some(title) => format!("The agent wants to run: {title}. Allow it?"),
            None => "The agent wants to use a tool. Allow it?".into(),
        },
        options: vec!["Yes".into(), "No".into()],
        prefill: None,
        multiline: false,
        multi_select: false,
    };
    let client = client.clone();
    let request_input = std::sync::Arc::clone(request_input);
    tokio::spawn(async move {
        let answers = (request_input)(vec![question.clone()])
            .await
            .unwrap_or_default();
        let outcome = permission_outcome(&question, &answers, &options);
        client.respond(&id, json!({ "outcome": outcome }));
    });
    Vec::new()
}

/// The `outcome` for a yes/no permission answer: the allow option (once
/// before always) on Yes, the reject option on No, cancelled otherwise.
fn permission_outcome(
    question: &UserInputQuestion,
    answers: &[UserInputAnswer],
    options: &[Value],
) -> Value {
    let label = answers
        .iter()
        .find(|a| a.question_id == question.id)
        .and_then(|a| a.labels.first());
    let kinds: &[&str] = match label {
        Some(l) if l.eq_ignore_ascii_case("yes") => &["allow_once", "allow_always"],
        Some(l) if l.eq_ignore_ascii_case("no") => &["reject_once", "reject_always"],
        _ => &[],
    };
    kinds
        .iter()
        .find_map(|kind| {
            options
                .iter()
                .find(|o| o.get("kind").and_then(Value::as_str) == Some(*kind))
        })
        .and_then(|o| o.get("optionId").and_then(Value::as_str))
        .map(|option_id| json!({ "outcome": "selected", "optionId": option_id }))
        .unwrap_or_else(|| json!({ "outcome": "cancelled" }))
}

/// Show a form elicitation on the engine's input bridge (in a subtask so the
/// message loop keeps flowing) and answer with the user's values. A form we
/// can't show cancels at once, so the agent never waits on it.
fn ask_elicitation(
    client: &RpcClient,
    id: Value,
    params: &Value,
    request_input: &std::sync::Arc<RequestInputFn>,
    answered: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Vec<AgentEvent> {
    let Some(form) = elicitation::form(params, new_message_id) else {
        client.respond(&id, elicitation::cancel());
        return Vec::new();
    };
    let client = client.clone();
    let request_input = std::sync::Arc::clone(request_input);
    let answered = std::sync::Arc::clone(answered);
    tokio::spawn(async move {
        let answers = (request_input)(form.questions()).await.unwrap_or_default();
        let response = form.response(&answers);
        if response.get("action").and_then(Value::as_str) == Some("accept") {
            answered.store(true, std::sync::atomic::Ordering::Release);
        }
        client.respond(&id, response);
    });
    Vec::new()
}

/// `session/new`. Agents that sign in from Settings never start a browser
/// sign-in mid-chat; an auth_required answer points the user there instead.
async fn new_session(
    client: &RpcClient,
    incoming: &mut mpsc::Receiver<Incoming>,
    params: Value,
    agent_name: &str,
    signs_in_from_settings: bool,
) -> Result<Value, HarnessError> {
    match request_draining(client, incoming, "session/new", params).await {
        Err(error @ HarnessError::ReauthRequired { .. }) => Err(error),
        Err(error) if signs_in_from_settings && is_auth_required(&error) => {
            Err(HarnessError::Protocol(format!(
                "{agent_name} isn't signed in. Use Settings → Agents → Sign in."
            )))
        }
        other => other,
    }
}

/// acp reserves -32000 for auth_required.
fn is_auth_required(error: &HarnessError) -> bool {
    matches!(error, HarnessError::Protocol(message) if message.contains("(code -32000)"))
}

const EFFORT_SUFFIXES: [(&str, &str, ReasoningLevel); 3] = [
    ("-low", " (Low)", ReasoningLevel::Low),
    ("-medium", " (Medium)", ReasoningLevel::Medium),
    ("-high", " (High)", ReasoningLevel::High),
];

/// one picker row: either a single advertised model, or the effort variants
/// of one model with the id the agent advertises for each level.
struct EffortGroup<'a> {
    id: String,
    label: &'a str,
    variants: Vec<(ReasoningLevel, &'a str)>,
}

/// group advertised `(id, name)` choices by their display name. antigravity
/// names every effort variant "<model> (Low|Medium|High)", but its ids don't
/// always follow (a signed-in account pairs `gemini-3.1-pro-low` with
/// `gemini-pro-agent` for High), so the name is the only reliable key. A
/// group's id is a variant id minus its level suffix, falling back to the
/// first variant's id; ids come from the wire alone, so discovery and run
/// time derive the same one.
fn effort_groups<'a>(
    choices: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<EffortGroup<'a>> {
    let mut groups: Vec<EffortGroup<'a>> = Vec::new();
    for (id, name) in choices {
        let variant = EFFORT_SUFFIXES.iter().find_map(|(_, label_suffix, level)| {
            name.strip_suffix(label_suffix).map(|base| (base, *level))
        });
        let Some((base, level)) = variant else {
            groups.push(EffortGroup {
                id: id.to_owned(),
                label: name,
                variants: Vec::new(),
            });
            continue;
        };
        match groups
            .iter_mut()
            .find(|group| !group.variants.is_empty() && group.label == base)
        {
            Some(group) => group.variants.push((level, id)),
            None => groups.push(EffortGroup {
                id: String::new(),
                label: base,
                variants: vec![(level, id)],
            }),
        }
    }
    for group in groups.iter_mut().filter(|group| !group.variants.is_empty()) {
        group.id = group
            .variants
            .iter()
            .find_map(|(_, id)| {
                EFFORT_SUFFIXES
                    .iter()
                    .find_map(|(id_suffix, _, _)| id.strip_suffix(id_suffix))
            })
            .unwrap_or(group.variants[0].1)
            .to_owned();
        group.variants.sort_by_key(|(level, _)| *level);
    }
    groups
}

/// fold effort variants into one row whose ladder lists the levels offered;
/// models without a level in their name pass through.
fn group_effort_variants(models: Vec<Model>) -> Vec<Model> {
    let groups = effort_groups(models.iter().map(|m| (m.id.as_str(), m.label.as_str())));
    groups
        .iter()
        .filter_map(|group| {
            let Some((_, first_id)) = group.variants.first() else {
                return models.iter().find(|m| m.id == group.id).cloned();
            };
            let first = models.iter().find(|m| m.id == *first_id)?;
            Some(Model {
                id: group.id.clone(),
                label: group.label.to_owned(),
                // variant descriptions only restate their thinking level
                description: None,
                reasoning_levels: group.variants.iter().map(|(level, _)| *level).collect(),
                options: first.options.clone(),
                maker: None,
                billing: None,
                context: None,
            })
        })
        .collect()
}

/// the advertised variant id for a grouped model: the picked level when the
/// model offers it, else its strongest level. Ids the agent already
/// advertises (chats saved with a full variant id) pass through untouched.
fn effort_variant_id(
    session_response: &Value,
    model: &str,
    reasoning: Option<ReasoningLevel>,
) -> String {
    let choices: Vec<(&str, &str)> = session_response
        .get("configOptions")
        .and_then(Value::as_array)
        .and_then(|options| {
            options
                .iter()
                .find(|o| o.get("category").and_then(Value::as_str) == Some("model"))
        })
        .and_then(|o| o.get("options").and_then(Value::as_array))
        .map(|choices| {
            choices
                .iter()
                .filter_map(|c| {
                    let id = c.get("value").and_then(Value::as_str)?;
                    Some((id, c.get("name").and_then(Value::as_str).unwrap_or(id)))
                })
                .collect()
        })
        .unwrap_or_default();
    if choices.iter().any(|(id, _)| *id == model) {
        return model.to_owned();
    }
    let groups = effort_groups(choices);
    let Some(group) = groups.iter().find(|group| group.id == model) else {
        return model.to_owned();
    };
    let offered = |level: ReasoningLevel| {
        group
            .variants
            .iter()
            .find(|(variant_level, _)| *variant_level == level)
            .map(|(_, id)| (*id).to_owned())
    };
    reasoning
        .and_then(offered)
        .or_else(|| {
            [
                ReasoningLevel::High,
                ReasoningLevel::Medium,
                ReasoningLevel::Low,
            ]
            .into_iter()
            .find_map(offered)
        })
        .unwrap_or_else(|| model.to_owned())
}

/// Await a setup request while draining incoming messages, so a `session/load`
/// whose replay outruns the incoming channel's capacity can't deadlock the
/// reader. Replayed `session/update`s are dropped (the doc already holds the
/// history); server requests are answered.
async fn request_draining(
    client: &RpcClient,
    incoming: &mut mpsc::Receiver<Incoming>,
    method: &'static str,
    params: Value,
) -> Result<Value, HarnessError> {
    request_draining_for_session(client, incoming, method, params, None).await
}

/// Setup calls such as graff/models and a /model command may receive session
/// metadata after session/load's response. Retain only the requested session's
/// bounded metadata while continuing to discard replayed transcript content.
async fn request_draining_for_session(
    client: &RpcClient,
    incoming: &mut mpsc::Receiver<Incoming>,
    method: &'static str,
    params: Value,
    session_id: Option<&str>,
) -> Result<Value, HarnessError> {
    let loading_session = matches!(method, "session/new" | "session/load");
    let requested_session = params
        .get("sessionId")
        .and_then(Value::as_str)
        .or(session_id)
        .map(str::to_owned);
    let retain_metadata = loading_session || session_id.is_some();
    let mut metadata = VecDeque::new();
    let mut handle_incoming = |inc| match inc {
        Incoming::Request { id, method, params } => {
            if method == "session/request_permission"
                && params.get("sessionId").and_then(Value::as_str) != requested_session.as_deref()
            {
                client.respond(&id, json!({"outcome": {"outcome": "cancelled"}}));
            } else {
                handle_server_request(client, id, &method, &params);
            }
        }
        Incoming::Notification { method, params }
            if retain_metadata
                && method == "session/update"
                && matches!(
                    params["update"]["sessionUpdate"].as_str(),
                    Some(
                        "config_option_update"
                            | "available_commands_update"
                            | "current_mode_update"
                    )
                ) =>
        {
            if metadata.len() == 32 {
                metadata.pop_front();
            }
            metadata.push_back(params);
        }
        _ => {}
    };
    let mut fut = prompt_like_request(client.clone(), method, params);
    let res = loop {
        tokio::select! {
            res = &mut fut => break res,
            inc = incoming.recv() => match inc {
                Some(inc) => handle_incoming(inc),
                None => {
                    return Err(HarnessError::Protocol(format!(
                        "{method}: agent exited during setup"
                    )));
                }
            },
        }
    };
    // Responses resolve through the pending map, not the incoming queue, so
    // replay updates the reader forwarded BEFORE the response line may still
    // sit in the buffer — flush them now or they'd leak into the live turn.
    while let Ok(inc) = incoming.try_recv() {
        handle_incoming(inc);
    }
    // Keep config refreshes even when they race the session response. They
    // are session state, not replayed transcript, and dropping them can lose
    // the only notification advertising a newly released Devin model.
    res.map(|mut response| {
        let id = response
            .get("sessionId")
            .and_then(Value::as_str)
            .or(requested_session.as_deref());
        let id = id.map(str::to_owned);
        for params in metadata {
            if params["sessionId"].as_str() != id.as_deref() {
                continue;
            }
            let update = &params["update"];
            match update["sessionUpdate"].as_str() {
                Some("config_option_update") if update["configOptions"].is_array() => {
                    response["configOptions"] = update["configOptions"].clone();
                }
                Some("available_commands_update") if update["availableCommands"].is_array() => {
                    response["availableCommands"] = update["availableCommands"].clone();
                }
                Some("current_mode_update") if update["currentModeId"].is_string() => {
                    if !response["modes"].is_object() {
                        response["modes"] = json!({});
                    }
                    response["modes"]["currentModeId"] = update["currentModeId"].clone();
                }
                _ => {}
            }
        }
        response
    })
}

fn prompt_like_request(
    client: RpcClient,
    method: &'static str,
    params: Value,
) -> BoxFuture<'static, Result<Value, HarnessError>> {
    Box::pin(async move { client.request(method, params).await })
}

/// Track tools to avoid prompting into an unowned self-continued turn.
fn track_open_tools(ev: &AgentEvent, open_tools: &mut std::collections::HashSet<String>) {
    match ev {
        AgentEvent::ToolCall { id, .. } => {
            open_tools.insert(id.clone());
        }
        AgentEvent::ToolResult { id, .. } => {
            open_tools.remove(id);
        }
        _ => {}
    }
}

/// A mid-turn `_session/steering` call. `idleBehavior: promptRequired`
/// covers the turn-ended race: the agent hands the text back instead of
/// firing an untracked turn.
fn steering_call_future(
    client: &RpcClient,
    session_id: &str,
    text: &str,
) -> BoxFuture<'static, Result<Value, HarnessError>> {
    let params = json!({
        "sessionId": session_id,
        "prompt": [{ "type": "text", "text": text }],
        "_meta": { "steering": { "idleBehavior": "promptRequired" } },
    });
    prompt_like_request(client.clone(), "_session/steering", params)
}

/// The per-run event loop: one task multiplexing agent messages, the pending
/// turn, the steering mailbox, the interrupt token, and consumer liveness.
async fn run_session(session: Session) {
    let Session {
        // Locals drop in reverse binding order: reap the child before cleanup.
        scratch: _scratch,
        mut child,
        client,
        mut incoming,
        event_tx,
        controls,
        request,
        harness,
        graff_draft_subagents,
        agent_name,
        prompt_complete_extension,
        prompt_stall,
        stall_hint,
        effort_in_model_id,
        auth_method,
        sessions_root,
        prompt_transform,
        effort_values,
        interrupt_grace,
        kill_grace,
        handshake_timeout,
        stderr_tail,
    } = session;
    let ask_permission = asks_permission(&request);
    let RunControls {
        request_input,
        mut steering,
        interrupt,
        origin,
        mcp_servers,
    } = controls;
    let origin_chat = origin.as_ref().map(|o| o.chat_id.clone());
    let request_input = std::sync::Arc::new(request_input);
    let mut clarification = clarification_resume::State::default();

    // ---- handshake + session (interruptible) ------------------------------
    let setup = async {
        let init = client
            .request(
                "initialize",
                initialize_params_with_subagents(harness, graff_draft_subagents),
            )
            .await?;
        if harness == HarnessId::Grok
            && let Some(method) = auth_method
        {
            request_draining(
                &client,
                &mut incoming,
                "authenticate",
                json!({ "methodId": method }),
            )
            .await
            .map_err(|_| {
                HarnessError::Protocol(format!(
                    "{agent_name} isn't signed in. Use Settings → Agents → Sign in."
                ))
            })?;
        }
        let steer_ext = steering_supported(&init);
        let images_supported = accepts_images(&init);
        let init_commands = scan_available_commands(&init);

        let session_params = json!({
            "cwd": request.cwd,
            "mcpServers": session_mcp_servers(
                harness_mcp_servers(harness, origin.as_ref()),
                &init,
                &mcp_servers,
            ),
        });
        let (session_id, mut session_response) = if let Some(resume) = &request.resume {
            let mut load = session_params.clone();
            load["sessionId"] = Value::String(resume.clone());
            match request_draining(&client, &mut incoming, "session/load", load).await {
                Ok(resp) => (resume.clone(), resp),
                Err(e) if auth_method.is_some() && is_auth_required(&e) => {
                    return Err(HarnessError::Protocol(format!(
                        "{agent_name} isn't signed in. Use Settings → Agents → Sign in."
                    )));
                }
                Err(e) if harness == HarnessId::Graff => {
                    // Never send a retry without its native conversation context
                    // or replace the stored reference with an empty session.
                    return Err(HarnessError::Protocol(format!(
                        "{agent_name} could not restore the previous session; your message was \
                         not sent and the previous session reference was kept. Restore the \
                         saved session and retry, or explicitly start a new chat without the \
                         previous context. Restore error: {e}"
                    )));
                }
                // Other agents retain their missing/foreign-session fallback.
                Err(e) => {
                    tracing::debug!(
                        target: "harness_adapters::acp",
                        "session/load failed (starting fresh): {e}"
                    );
                    let _ = send(&event_tx, AgentEvent::Error {
                        message: format!("{agent_name} could not restore session {resume}; starting a new session without the previous context: {e}"),
                    }).await;
                    let new = new_session(
                        &client,
                        &mut incoming,
                        session_params.clone(),
                        agent_name,
                        auth_method.is_some(),
                    )
                    .await?;
                    (
                        new.get("sessionId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        new,
                    )
                }
            }
        } else {
            let new = new_session(
                &client,
                &mut incoming,
                session_params,
                agent_name,
                auth_method.is_some(),
            )
            .await?;
            (
                new.get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                new,
            )
        };
        if session_id.is_empty() {
            return Err(HarnessError::Protocol(
                "session/new returned no sessionId".into(),
            ));
        }
        if harness == HarnessId::Graff
            && request.resume.is_some()
            && let Some(model) = request.model.as_deref()
            && model.contains('/')
        {
            // session/load restores the saved provider/model, superseding
            // --model. Do not send a turn on a route other than the picker.
            #[cfg(target_os = "macos")]
            graff_connections::ensure_resumed_model(
                &client,
                &mut incoming,
                &session_id,
                &mut session_response,
                &init_commands,
                model,
            )
            .await?;
            #[cfg(not(target_os = "macos"))]
            {
                let catalog =
                    request_draining(&client, &mut incoming, "graff/models", json!({})).await?;
                graff_models::verify_resumed_model(&catalog, model)?;
            }
        }
        let mut devin_selection = None;
        if harness == HarnessId::Devin
            && let Some(model) = request.model.as_deref()
        {
            devin_selection = Some(
                devin_models::wait_for_model(
                    &client,
                    &mut incoming,
                    &session_id,
                    &mut session_response,
                    model,
                )
                .await?,
            );
        }
        // ACP has had two model-selection surfaces. Newer config-option agents
        // use category=model below; Grok Build currently advertises only the
        // first-class `models` state and requires `session/set_model`. Other
        // ACP clients follow the same split. Unlike the best-effort auxiliary options,
        // an explicit model switch is strict: prompting with a different
        // model than the picker shows is worse than surfacing the RPC error.
        let devin_configured = if harness == HarnessId::Devin
            && let (Some(selection), Some(requested)) = (&devin_selection, request.model.as_deref())
        {
            devin_models::configure_model(
                &client,
                &mut incoming,
                &session_id,
                &mut session_response,
                requested,
                selection,
            )
            .await?
        } else {
            false
        };
        let requested_model: Option<String> = if devin_configured {
            None
        } else {
            match request.model.as_deref() {
                Some(model) if effort_in_model_id => Some(effort_variant_id(
                    &session_response,
                    model,
                    request.reasoning,
                )),
                model => model.map(str::to_owned),
            }
        };
        if harness == HarnessId::Antigravity {
            validate_config_model_selection(
                &session_response,
                requested_model.as_deref(),
                &request.model_options,
            )?;
        }
        if let Some(model) =
            first_class_model_change(&session_response, requested_model.as_deref())?
        {
            request_draining(
                &client,
                &mut incoming,
                "session/set_model",
                json!({
                    "sessionId": session_id,
                    "modelId": model,
                }),
            )
            .await
            .map_err(|error| {
                HarnessError::Protocol(format!("agent rejected model switch to {model}: {error}"))
            })?;
        }
        // Apply the run's model + effort + model options through the
        // session's advertised config options. Best-effort for effort and
        // traits: a rejected auxiliary set is logged and the agent default
        // runs.
        if harness == HarnessId::Graff {
            graff_models::validate_effort(&session_response, request.reasoning)?;
        }
        let efforts = if devin_configured
            && devin_selection
                .as_ref()
                .is_some_and(|selection| selection.thought_level.is_some())
        {
            Vec::new()
        } else {
            effort_values(request.reasoning, request.model.as_deref())
        };
        let session_commands = scan_available_commands(&session_response);
        let init_commands = if session_commands.is_empty() {
            init_commands
        } else {
            session_commands
        };
        let options_snapshot = session_response;
        let mut initial_effort =
            thought_level_value(&options_snapshot["configOptions"]).map(str::to_owned);
        for (config_id, payload) in config_option_sets_with_modes(
            &options_snapshot,
            requested_model.as_deref(),
            &efforts,
            &request.model_options,
            autonomy_modes(&request),
        ) {
            if devin_configured
                && config_id == "speed"
                && devin_selection
                    .as_ref()
                    .is_some_and(|selection| selection.speed.is_some())
            {
                continue;
            }
            let mut params = serde_json::Map::new();
            params.insert("sessionId".into(), session_id.clone().into());
            params.insert("configId".into(), config_id.clone().into());
            if let Some(payload) = payload.as_object() {
                for (k, v) in payload {
                    params.insert(k.clone(), v.clone());
                }
            }
            let set_result = request_draining(
                &client,
                &mut incoming,
                "session/set_config_option",
                Value::Object(params),
            )
            .await;
            if harness == HarnessId::Graff
                && request.reasoning.is_some()
                && graff_models::is_thought_option(&options_snapshot, &config_id)
            {
                let response = set_result.map_err(|error| {
                    HarnessError::Protocol(format!(
                        "graff rejected requested thought level: {error}"
                    ))
                })?;
                graff_models::verify_effort_set(
                    &response,
                    graff_models::effort_name(request.reasoning.unwrap()),
                )?;
                continue;
            }
            if let Err(e) = set_result {
                if matches!(harness, HarnessId::Antigravity | HarnessId::Devin)
                    && requested_model.is_some()
                    && is_model_config_option(&options_snapshot, &config_id)
                {
                    return Err(HarnessError::Protocol(format!(
                        "agent rejected requested model {}: {e}",
                        requested_model.as_deref().unwrap_or_default()
                    )));
                }
                tracing::debug!(
                    target: "harness_adapters::acp",
                    "session/set_config_option {config_id}={payload} rejected (agent default runs): {e}"
                );
            } else if is_thought_level_config_option(&options_snapshot, &config_id) {
                initial_effort = payload
                    .get("value")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
        }
        // Graff reports the checkout it runs the session in; the engine
        // re-homes the chat there so later runs, resumes and panels follow.
        let session_cwd = (harness == HarnessId::Graff)
            .then(|| graff_worktree::session_cwd(&options_snapshot))
            .flatten();
        Ok::<(String, bool, Vec<SlashCommand>, Option<String>, Option<String>, bool), HarnessError>((
            session_id,
            steer_ext,
            init_commands,
            initial_effort,
            session_cwd,
            images_supported,
        ))
    };
    let (session_id, steer_ext, init_commands, initial_effort, session_cwd, images_supported) = tokio::select! {
        res = tokio::time::timeout(handshake_timeout, setup) => {
            let res = res.unwrap_or_else(|_| {
                // A hung handshake (agent waiting on a login it can never
                // get, a wedged adapter) used to spin "Working" forever —
                // the false "thinking for 2+ minutes then nothing" class of
                // report. Bound it and say what was reached.
                Err(HarnessError::Protocol(format!(
                    "{agent_name} did not complete the ACP handshake within {}s \
                     (the agent may be waiting for a login — try running it once \
                     in a terminal)",
                    handshake_timeout.as_secs()
                )))
            });
            match res {
                Ok(v) => v,
                Err(e) => {
                    if let HarnessError::ReauthRequired { provider } = &e {
                        let _ = send(&event_tx, AgentEvent::ReauthRequired { provider: *provider }).await;
                        let _ = send(&event_tx, AgentEvent::Done {
                            status: DoneStatus::Errored,
                            result: None,
                            error: None,
                            session_id: None,
                        }).await;
                        child.shutdown(kill_grace).await;
                        return;
                    }
                    // A child that dies before the handshake used to surface only
                    // the RPC-side symptom ("transport closed") — its exit status
                    // and stderr, both already in hand, were dropped, leaving
                    // startup crashes undiagnosable (user report). When the child
                    // is already gone, give the reader task a beat to drain the
                    // pipe, then append the crash text; the Done carrying it is
                    // journaled, so the cause survives for later inspection. A
                    // still-live child (the timeout) contributes its stderr tail.
                    let error = match child.try_wait() {
                        Ok(Some(status)) => {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            format!(
                                "{e}; {}",
                                crate::crash_message(agent_name, Some(status), &stderr_tail)
                            )
                        }
                        _ => match stderr_tail.snapshot() {
                            Some(tail) => format!("{e}; stderr: {tail}"),
                            None => e.to_string(),
                        },
                    };
                    tracing::warn!(target: "harness_adapters::acp", %error, "agent setup failed");
                    let _ = event_tx
                        .send(Ok(AgentEvent::Done {
                            status: DoneStatus::Errored,
                            result: None,
                            error: Some(error),
                            session_id: None,
                        }))
                        .await;
                    child.shutdown(kill_grace).await;
                    return;
                }
            }
        },
        _ = interrupt.cancelled() => {
            let _ = event_tx
                .send(Ok(AgentEvent::Done {
                    status: DoneStatus::Interrupted,
                    result: None,
                    error: None,
                    session_id: None,
                }))
                .await;
            child.shutdown(kill_grace).await;
            return;
        }
    };

    let mut assistant_message_id = new_message_id();
    if !send(
        &event_tx,
        AgentEvent::SessionStarted {
            harness,
            model: request.model.clone().unwrap_or_default(),
            tools: Vec::new(),
            cwd: session_cwd.unwrap_or_else(|| request.cwd.clone()),
            session_id: session_id.clone(),
            assistant_message_id: assistant_message_id.clone(),
        },
    )
    .await
    {
        child.shutdown(kill_grace).await;
        return;
    }
    if !init_commands.is_empty()
        && !send(
            &event_tx,
            AgentEvent::AvailableCommands {
                commands: init_commands,
            },
        )
        .await
    {
        child.shutdown(kill_grace).await;
        return;
    }

    // Subagent correlation + transcript tails: Devin carries nested updates
    // on ACP itself; everything else gets the Grok tracker (inert without
    // Grok's subagent lifecycle extension).
    let mut subagents = if harness == HarnessId::Devin {
        SubagentObserver::Devin(DevinTracker::default())
    } else if harness == HarnessId::Graff && graff_draft_subagents {
        SubagentObserver::Graff(GraffTracker::new(session_id.clone()))
    } else {
        SubagentObserver::Grok(SubagentTracker::new(
            session_id.clone(),
            event_tx.clone(),
            sessions_root,
        ))
    };
    let mut trackers = SessionTrackers {
        effort: EffortTracker {
            current: initial_effort,
            ..Default::default()
        },
        ..Default::default()
    };

    // ---- main loop --------------------------------------------------------
    // Prompt-completion settlement state (the prompt-complete extension):
    // one prompt is outstanding at a time, identified by `current_prompt_id`;
    // settled ids are remembered so a STALE `prompt_complete` (a late replay
    // of an already-settled prompt) can never settle a newer turn.
    let mut prompt_seq: u64 = 1;
    let mut current_prompt_id = prompt_complete_extension.then(|| format!("harness-p{prompt_seq}"));
    let mut completed_prompts: VecDeque<String> = VecDeque::new();
    // `HARNESS_ACP_PROMPT_STALL_MS` overrides the spec's bound; 0 disables.
    let prompt_stall: Option<Duration> = match std::env::var("HARNESS_ACP_PROMPT_STALL_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        Some(0) => None,
        Some(ms) => Some(Duration::from_millis(ms)),
        None => prompt_stall,
    };
    let mut prompt_stall_deadline: Option<tokio::time::Instant> =
        prompt_stall.map(|d| tokio::time::Instant::now() + d);
    // Engine-resolved uploads this run may inline: the request's, plus each
    // steer's as it arrives. Paths only written in prompt text are never read.
    let mut allowed_images: Vec<String> = request.attachments.clone();
    let mut turn: Option<BoxFuture<'static, Result<Value, HarnessError>>> = Some({
        prompt_turn(
            client.clone(),
            session_id.clone(),
            prompt_transform(request.reasoning, &request.prompt),
            request.attachments.clone(),
            allowed_images.clone(),
            images_supported,
            current_prompt_id.clone(),
            harness,
        )
    });
    // Steers waiting for the turn boundary (agents without the extension, or
    // extension steers that lost the turn-end race).
    let mut queued_steers: VecDeque<String> = VecDeque::new();
    // The in-flight `_session/steering` call (text + response future), plus
    // followers awaiting their turn. Polled from the main select so the loop
    // keeps draining `incoming` while the agent responds — awaiting inline
    // deadlocks against a full incoming channel when the agent floods
    // updates (the reader blocks on the channel and never parses the
    // steering response).
    let mut steering_call: Option<(String, BoxFuture<'static, Result<Value, HarnessError>>)> = None;
    let mut steer_backlog: VecDeque<String> = VecDeque::new();
    let mut steering_open = true;
    let mut interrupted = false;
    let mut interrupt_sent = false;
    let mut done_current = false;
    // graff produced output while no prompt of ours was outstanding: a turn
    // it started itself (a background subagent or peer message woke the
    // parent). Its only end is `gui_turn_end` (#276); any Done clears it.
    let mut autonomous_turn = false;
    let mut done_after_interrupt = false;
    let mut escalation_target = None;
    let mut escalation_deadline = None;
    let mut escalation_signal = Signal::Term;
    // Starved-turn recovery (2026-08-12 stuck-Working incident): a
    // `session/prompt` sent while the agent runs a SELF-CONTINUED turn (a
    // background-task re-invocation no prompt started) starves —
    // claude-agent-acp does not track turns it did not start, so the merged
    // turn's result is never attributed to the pending prompt (reproduced
    // against 0.66.0; the prompt's TEXT still reaches the model, queued by
    // the CLI). The tell is protocol evidence, not timing: a steering call
    // answered `promptRequired`/`noRunningTurn` while OUR prompt is
    // outstanding means the adapter has no turn that could ever settle it.
    // A short grace covers the true turn-end race (its response lands within
    // milliseconds); past it, the dead prompt is closed out with a Done and
    // the queued steer is promoted to a fresh turn.
    const STARVE_GRACE: Duration = Duration::from_secs(2);
    let mut starve_deadline: Option<tokio::time::Instant> = None;
    // Silence is not a turn boundary: completed tools, text, and usage may
    // all precede a slow model request. Keep the prompt future alive until
    // its response (or an authoritative completion extension) arrives.
    // HARNESS_ACP_QUIET_SETTLE_MS is intentionally no longer honored (#296).
    let mut last_update_at = tokio::time::Instant::now();
    let mut open_tools: std::collections::HashSet<String> = std::collections::HashSet::new();
    // PREVENTION, ahead of all the recovery above: never send a
    // `session/prompt` into a session that is visibly mid SELF-CONTINUED
    // turn — that prompt's reply is what the adapter drops (the verified
    // starve). Visibly busy = an open tool call, or stream traffic within
    // BUSY_RECENT, with no prompt of ours outstanding. The message waits
    // (rechecked every BUSY_RECHECK) until the agent goes quiet, then goes
    // out as the next prompt. It never cancels the unowned turn: that was
    // Zed's discipline, but it killed the agent's own work every time a
    // message (typed, or another chat's `send_message`) arrived mid-turn.
    // The settle layers below remain for the notification race a client
    // cannot see coming.
    // Graff needs none of this: a prompt sent into its self-continued turn
    // (a background subagent finishing wakes the parent) waits for that turn's
    // `gui_turn_end` and then gets its own response (verified live, graff
    // 0.0.302.18). Its background subagents also stream `graff/subagent_event`
    // frames, which would read as busy for as long as a child runs.
    let defer_into_busy = harness != HarnessId::Graff;
    const BUSY_RECENT: Duration = Duration::from_secs(3);
    const BUSY_RECHECK: Duration = Duration::from_millis(500);
    let mut busy_defer_deadline: Option<tokio::time::Instant> = None;

    let mut child_exit = None;
    let mut exit_drain_deadline = None;
    'main: loop {
        tokio::select! {
            status = child.wait(), if child_exit.is_none() => {
                escalation_deadline = None;
                child_exit = Some(status.ok());
                child.request_group_shutdown();
                // Descendants can hold stdout open after an adapter crash.
                // Drain already-written frames, but never wait on them forever.
                exit_drain_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(200));
            },
            _ = tokio::time::sleep_until(exit_drain_deadline.unwrap_or_else(tokio::time::Instant::now)),
                if exit_drain_deadline.is_some() => break 'main,

            res = async { turn.as_mut().expect("guarded by if").await }, if turn.is_some() => {
                turn = None;
                // A request failed by the reader's EOF cleanup is a crash. A
                // reauth error is the agent's own answer, and the agent may
                // exit right after sending it, so it still ends the turn below.
                if res.is_err()
                    && !matches!(&res, Err(HarnessError::ReauthRequired { .. }))
                    && client.is_closed()
                {
                    break 'main;
                }
                starve_deadline = None;
                prompt_stall_deadline = None;
                if let Some(id) = current_prompt_id.take() {
                    completed_prompts.push_back(id);
                    while completed_prompts.len() > 32 {
                        completed_prompts.pop_front();
                    }
                }
                // Settle an in-flight `_session/steering` call BEFORE closing
                // the turn: its response rides the same stdout as the prompt
                // response, so by now it is (nearly always) already parsed —
                // the select just hadn't polled it yet. Deciding it here keeps
                // the ordering deterministic: an injection that landed in this
                // turn emits its Steered boundary now, ahead of the drained
                // tail and the Done (a Steered AFTER Done re-armed the
                // consumer with no next turn — the stranded-Working bug); a
                // rejected/unsettled call redelivers as the next turn. The
                // timeout guards the flooded-incoming edge (reader blocked on
                // a full channel never parses the response): past it the call
                // is abandoned and the steer redelivered.
                if let Some((text, mut fut)) = steering_call.take() {
                    clarification.steer();
                    let outcome = match tokio::time::timeout(
                        Duration::from_millis(1000),
                        &mut fut,
                    )
                    .await
                    {
                        Ok(Ok(resp)) => resp
                            .get("outcome")
                            .and_then(Value::as_str)
                            .unwrap_or("injected")
                            .to_owned(),
                        Ok(Err(_)) | Err(_) => "promptRequired".to_owned(),
                    };
                    if interrupted {
                        // Winding down; abandoned like any queued steer.
                    } else if outcome != "promptRequired" {
                        let (prev, next) = rotate(&mut assistant_message_id);
                        if !send(
                            &event_tx,
                            AgentEvent::Steered {
                                assistant_message_id: Some(prev),
                                next_assistant_message_id: Some(next),
                            },
                        )
                        .await
                        {
                            break 'main;
                        }
                    } else {
                        queued_steers.push_back(text);
                    }
                    // Followers waiting on the settled call have no live turn
                    // to inject into anymore: boundary delivery.
                    while let Some(next_text) = steer_backlog.pop_front() {
                        queued_steers.push_back(next_text);
                    }
                }
                // Updates streamed before the prompt response are already
                // queued in stdout order — fold them into the turn before
                // closing it (responses bypass the incoming queue).
                let mut consumer_gone = false;
                while let Ok(inc) = incoming.try_recv() {
                    match inc {
                        Incoming::Notification { method, params } => {
                            let events =
                                session_update_events(&method, &params, &session_id, &mut subagents, &mut trackers);
                            for ev in events {
                                clarification.observe(&ev);
                                if !send(&event_tx, ev).await {
                                    consumer_gone = true;
                                    break;
                                }
                            }
                        }
                        Incoming::Request { id, method, params } => {
                            for ev in handle_server_request_live(
                                &client,
                                id,
                                &method,
                                &params,
                                &request_input,
                                &session_id,
                                &clarification.answered,
                                ask_permission,
                            ) {
                                if !send(&event_tx, ev).await {
                                    consumer_gone = true;
                                    break;
                                }
                            }
                        }
                        _ => {}
                    }
                    if consumer_gone {
                        break;
                    }
                }
                if consumer_gone {
                    break 'main;
                }
                if interrupt.is_cancelled() {
                    interrupted = true;
                }
                if clarification.take_retry(
                    &res, interrupted,
                    !queued_steers.is_empty() || !steer_backlog.is_empty() || !steering.is_empty(),
                ) {
                    if !send(&event_tx, AgentEvent::TextDelta {
                        text: clarification_resume::NOTICE.into(),
                    }).await {
                        break 'main;
                    }
                    open_tools.clear();
                    last_update_at = tokio::time::Instant::now();
                    prompt_seq += 1;
                    current_prompt_id = prompt_complete_extension.then(|| format!("harness-p{prompt_seq}"));
                    prompt_stall_deadline = prompt_stall.map(|d| tokio::time::Instant::now() + d);
                    turn = Some(prompt_turn(
                        client.clone(), session_id.clone(), clarification_resume::PROMPT.into(),
                        Vec::new(), allowed_images.clone(), images_supported, current_prompt_id.clone(), harness,
                    ));
                    continue 'main;
                }
                let (prev, _next) = rotate(&mut assistant_message_id);
                if !send(
                    &event_tx,
                    AgentEvent::AssistantMessageCompleted { assistant_message_id: prev },
                )
                .await
                {
                    break 'main;
                }
                // Per-turn token usage, when the adapter settles the prompt
                // with it (claude-agent-acp and codex-acp both do).
                if let Some(usage) = usage_from_response(&res)
                    && !send(&event_tx, usage).await
                {
                    break 'main;
                }
                let (status, mut error) = stop_outcome(&res, interrupted);
                if !interrupted {
                    if let Err(HarnessError::ReauthRequired { provider }) = &res {
                        if !send(&event_tx, AgentEvent::ReauthRequired { provider: *provider }).await {
                            break 'main;
                        }
                        error = None;
                    } else if auth_method.is_some() && res.as_ref().is_err_and(is_auth_required) {
                        error = Some(format!("{agent_name} isn't signed in. Use Settings → Agents → Sign in."));
                    }
                }
                trackers.effort.finish_turn();
                done_current = true;
                autonomous_turn = false;
                if interrupted {
                    done_after_interrupt = true;
                }
                if !send(
                    &event_tx,
                    AgentEvent::Done {
                        status,
                        result: None,
                        error,
                        session_id: Some(durable_session_id(&res, &session_id)),
                    },
                )
                .await
                {
                    break 'main;
                }
                if interrupted || res.is_err() {
                    break 'main;
                }
                // Persistent session: a queued steer becomes the next turn;
                // otherwise stay alive for the mailbox — the caller owns
                // teardown (mirrors the codex harness).
                if let Some(text) = queued_steers.pop_front() {
                    let (prev, next) = rotate(&mut assistant_message_id);
                    if !send(
                        &event_tx,
                        AgentEvent::Steered {
                            assistant_message_id: Some(prev),
                            next_assistant_message_id: Some(next),
                        },
                    )
                    .await
                    {
                        break 'main;
                    }
                    done_current = false;
                    open_tools.clear();
                    last_update_at = tokio::time::Instant::now();
                    prompt_seq += 1;
                    current_prompt_id =
                        prompt_complete_extension.then(|| format!("harness-p{prompt_seq}"));
                    prompt_stall_deadline =
                        prompt_stall.map(|d| tokio::time::Instant::now() + d);
                    turn = Some(prompt_turn(
                        client.clone(),
                        session_id.clone(),
                        text,
                        Vec::new(),
                        allowed_images.clone(),
                        images_supported,
                        current_prompt_id.clone(),
                        harness,
                    ));
                } else if !steering_open {
                    break 'main;
                }
            },

            inc = incoming.recv() => match inc {
                Some(Incoming::Notification { method, params }) => {
                    if params.get("sessionId").and_then(Value::as_str).is_some_and(|id| id != session_id) {
                        continue;
                    }
                    last_update_at = tokio::time::Instant::now();
                    // Wire traffic is a sign of life for the prompt-stall
                    // watchdog — EXCEPT session boilerplate: opencode emits
                    // available_commands_update right after session/new on
                    // every session, including ones whose provider is down
                    // (where it then retries the provider stream forever
                    // with nothing further on the wire — verified live,
                    // 1.18.18). One such frame must not disarm the watchdog
                    // for the whole turn; only turn progress counts.
                    let boilerplate = method == "_codegraff/usage"
                        || (method == "session/update"
                            && matches!(
                                params
                                    .get("update")
                                    .and_then(|u| u.get("sessionUpdate"))
                                    .and_then(Value::as_str),
                                Some("available_commands_update")
                                    | Some("config_option_update")
                                    | Some("current_mode_update")
                            ));
                    if !boilerplate {
                        prompt_stall_deadline = None;
                    }
                    // `_x.ai/session/prompt_complete` — the AUTHORITATIVE
                    // turn end for agents advertising it (grok): the
                    // `session/prompt` RPC can hang after the turn really
                    // finished. Settle through the SAME response arm by
                    // swapping the in-flight future for the synthesized
                    // response; the abandoned RPC future drains in the
                    // background and its late result is discarded. Guards:
                    // session match, an outstanding prompt, and an exact
                    // prompt-id match (a stale replay of an already-settled
                    // prompt must never settle a newer turn; grok echoes the
                    // `_meta.promptId` we mint — verified live, 1.0.4).
                    if prompt_complete_extension
                        && method == "_x.ai/session/prompt_complete"
                        && !interrupted
                        && turn.is_some()
                        && params.get("sessionId").and_then(Value::as_str)
                            == Some(session_id.as_str())
                    {
                        let pid = params
                            .get("promptId")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let stale = pid.as_deref().is_some_and(|p| {
                            completed_prompts.iter().any(|c| c == p)
                        }) || (pid.is_some() && pid != current_prompt_id);
                        if !stale {
                            let stop = params
                                .get("stopReason")
                                .and_then(Value::as_str)
                                .unwrap_or("end_turn")
                                .to_owned();
                            if let Some(old) = turn.take() {
                                tokio::spawn(async move {
                                    let _ = old.await;
                                });
                            }
                            turn = Some(Box::pin(async move {
                                Ok(json!({ "stopReason": stop }))
                            }));
                        }
                    }
                    // graff ends a turn it started itself with `gui_turn_end`
                    // (ACP v1): no `session/prompt` of ours is outstanding,
                    // so the response arm can never settle it (#276). While
                    // a prompt of ours IS outstanding, graff answers that
                    // prompt after the end and its response settles the
                    // turn, so the notification is ignored here; one with no
                    // agent-started output since the last Done is stale.
                    let update_kind = (method == "session/update")
                        .then(|| {
                            params
                                .get("update")
                                .and_then(|u| u.get("sessionUpdate"))
                                .and_then(Value::as_str)
                        })
                        .flatten();
                    if harness == HarnessId::Graff && update_kind == Some("gui_turn_end") {
                        if turn.is_none() && autonomous_turn && !interrupted {
                            let stop = params
                                .get("update")
                                .and_then(|u| u.get("stopReason"))
                                .and_then(Value::as_str)
                                .unwrap_or("end_turn");
                            let (status, error) =
                                stop_outcome(&Ok(json!({ "stopReason": stop })), false);
                            let (prev, _next) = rotate(&mut assistant_message_id);
                            if !send(
                                &event_tx,
                                AgentEvent::AssistantMessageCompleted { assistant_message_id: prev },
                            )
                            .await
                            {
                                break 'main;
                            }
                            trackers.effort.finish_turn();
                            open_tools.clear();
                            done_current = true;
                            autonomous_turn = false;
                            if !send(
                                &event_tx,
                                AgentEvent::Done {
                                    status,
                                    result: None,
                                    error,
                                    session_id: Some(session_id.clone()),
                                },
                            )
                            .await
                            {
                                break 'main;
                            }
                        }
                        continue;
                    }
                    if harness == HarnessId::Graff
                        && turn.is_none()
                        && method == "session/update"
                        && !boilerplate
                    {
                        autonomous_turn = true;
                    }
                    // Other notifications (other sessions, agent noise) are
                    // tolerated by design.
                    let events =
                        session_update_events(&method, &params, &session_id, &mut subagents, &mut trackers);
                    for ev in events {
                        clarification.observe(&ev);
                        track_open_tools(&ev, &mut open_tools);
                        if !send(&event_tx, ev).await {
                            break 'main;
                        }
                    }
                }
                Some(Incoming::Request { id, method, params }) => {
                    prompt_stall_deadline = None;
                    for ev in handle_server_request_live(
                        &client,
                        id,
                        &method,
                        &params,
                        &request_input,
                        &session_id,
                        &clarification.answered,
                        ask_permission,
                    ) {
                        if !send(&event_tx, ev).await {
                            break 'main;
                        }
                    }
                }
                Some(Incoming::Eof) | None => {
                    // The turn ends via a request RESPONSE, which races EOF
                    // through a different channel than notifications: an agent
                    // exiting right after its final response must read as a
                    // clean finish, not a crash. The response (if any) is
                    // already resolved by the reader before it sends Eof.
                    // Only a RESOLVED response is a clean finish; a request
                    // failed by the reader's EOF cleanup falls through to the
                    // crash-message bookkeeping below (stderr tail intact).
                    if let Some(mut fut) = turn.take()
                        && let Ok(res) =
                            tokio::time::timeout(Duration::from_millis(50), &mut fut).await
                        && (res.is_ok() || matches!(&res, Err(HarnessError::ReauthRequired { .. })))
                    {
                        let (prev, _next) = rotate(&mut assistant_message_id);
                        let _ = send(
                            &event_tx,
                            AgentEvent::AssistantMessageCompleted { assistant_message_id: prev },
                        )
                        .await;
                        if let Some(usage) = usage_from_response(&res) {
                            let _ = send(&event_tx, usage).await;
                        }
                        let (status, mut error) = stop_outcome(&res, interrupted);
                        if !interrupted && let Err(HarnessError::ReauthRequired { provider }) = &res {
                            let _ = send(&event_tx, AgentEvent::ReauthRequired { provider: *provider }).await;
                            error = None;
                        }
                        trackers.effort.finish_turn();
                        done_current = true;
                        if interrupted {
                            done_after_interrupt = true;
                        }
                        let _ = send(
                            &event_tx,
                            AgentEvent::Done {
                                status,
                                result: None,
                                error,
                                session_id: Some(durable_session_id(&res, &session_id)),
                            },
                        )
                        .await;
                    }
                    break 'main;
                }
            },

            res = async { steering_call.as_mut().expect("guarded by if").1.as_mut().await },
                if steering_call.is_some() =>
            {
                let (text, _) = steering_call.take().expect("guarded by if");
                let outcome = match &res {
                    Ok(resp) => resp
                        .get("outcome")
                        .and_then(Value::as_str)
                        .unwrap_or("injected")
                        .to_owned(),
                    Err(e) => {
                        tracing::debug!(
                            target: "harness_adapters::acp",
                            "_session/steering failed (redelivering): {e}"
                        );
                        // Failed calls redeliver like a lost turn-end race.
                        "promptRequired".to_owned()
                    }
                };
                if interrupted {
                    // The run is winding down; the steer is abandoned like
                    // any queued steer at interrupt.
                } else if outcome != "promptRequired" {
                    // Injected into a live turn → a Steered boundary. But if
                    // the turn ended while the call was in flight, the
                    // injection was consumed by THAT turn — its output
                    // already streamed and the turn's Done already closed the
                    // segment. Emitting Steered after that Done re-armed the
                    // consumer (parked session → Working) with no next turn
                    // and no Done ever coming — the stranded-Working /
                    // eternal-timer bug. Post-turn: nothing left to do.
                    if turn.is_some() {
                        // The injection proves the turn is LIVE: any settle
                        // deadline armed by an earlier noRunningTurn reply
                        // is no longer valid.
                        starve_deadline = None;
                        // Pre-injection updates can still sit in `incoming`
                        // (responses bypass that queue): drain them into the
                        // CURRENT segment first, or text the agent streamed
                        // before the injection landed folds after the split —
                        // the transcript attributes it to the reply-to-steer.
                        let mut consumer_gone = false;
                        while let Ok(inc) = incoming.try_recv() {
                            match inc {
                                Incoming::Notification { method, params } => {
                                    let events =
                                        session_update_events(&method, &params, &session_id, &mut subagents, &mut trackers);
                                    for ev in events {
                                        clarification.observe(&ev);
                                        if !send(&event_tx, ev).await {
                                            consumer_gone = true;
                                            break;
                                        }
                                    }
                                }
                                Incoming::Request { id, method, params } => {
                                    for ev in handle_server_request_live(
                                        &client,
                                        id,
                                        &method,
                                        &params,
                                        &request_input,
                                &session_id,
                                &clarification.answered,
                                ask_permission,
                                    ) {
                                        if !send(&event_tx, ev).await {
                                            consumer_gone = true;
                                            break;
                                        }
                                    }
                                }
                                _ => {}
                            }
                            if consumer_gone {
                                break;
                            }
                        }
                        if consumer_gone {
                            break 'main;
                        }
                        let (prev, next) = rotate(&mut assistant_message_id);
                        if !send(
                            &event_tx,
                            AgentEvent::Steered {
                                assistant_message_id: Some(prev),
                                next_assistant_message_id: Some(next),
                            },
                        )
                        .await
                        {
                            break 'main;
                        }
                    }
                } else if turn.is_some() {
                    // Raced the turn end: redeliver at the boundary the
                    // loop is about to hit. `noRunningTurn` is stronger —
                    // the adapter says nothing is running while our prompt
                    // is still outstanding: the starved-turn signature. Arm
                    // the grace deadline; if the prompt's response does not
                    // land first, the recovery arm below settles the dead
                    // turn and promotes this steer.
                    if res
                        .as_ref()
                        .ok()
                        .and_then(|r| r.get("reason"))
                        .and_then(Value::as_str)
                        == Some("noRunningTurn")
                    {
                        tracing::warn!(
                            target: "harness_adapters::acp",
                            "steering answered noRunningTurn with a prompt \
                             outstanding; arming starved-turn recovery"
                        );
                        starve_deadline =
                            Some(tokio::time::Instant::now() + STARVE_GRACE);
                    }
                    queued_steers.push_back(text);
                } else {
                    // The turn ended while the call was in flight and its
                    // boundary already passed — the steer becomes the next
                    // turn directly.
                    let (prev, next) = rotate(&mut assistant_message_id);
                    if !send(
                        &event_tx,
                        AgentEvent::Steered {
                            assistant_message_id: Some(prev),
                            next_assistant_message_id: Some(next),
                        },
                    )
                    .await
                    {
                        break 'main;
                    }
                    done_current = false;
                    open_tools.clear();
                    last_update_at = tokio::time::Instant::now();
                    prompt_seq += 1;
                    current_prompt_id =
                        prompt_complete_extension.then(|| format!("harness-p{prompt_seq}"));
                    prompt_stall_deadline =
                        prompt_stall.map(|d| tokio::time::Instant::now() + d);
                    turn = Some(prompt_turn(
                        client.clone(),
                        session_id.clone(),
                        text,
                        Vec::new(),
                        allowed_images.clone(),
                        images_supported,
                        current_prompt_id.clone(),
                        harness,
                    ));
                }
                while let Some(next_text) = steer_backlog.pop_front() {
                    if turn.is_some() && !interrupted {
                        let fut = steering_call_future(&client, &session_id, &next_text);
                        steering_call = Some((next_text, fut));
                        break;
                    }
                    // No live turn to inject into: boundary delivery.
                    queued_steers.push_back(next_text);
                }
            },

            // Deferred steer recheck (see BUSY_RECENT/BUSY_RECHECK above):
            // while the self-continued turn is still busy, keep waiting;
            // once it has gone quiet, the queued steer becomes a fresh
            // prompt on a now-idle agent.
            _ = tokio::time::sleep_until(
                busy_defer_deadline.unwrap_or_else(tokio::time::Instant::now)
            ), if busy_defer_deadline.is_some() && !interrupted => {
                busy_defer_deadline = None;
                if turn.is_none()
                    && !queued_steers.is_empty()
                    && (!open_tools.is_empty() || last_update_at.elapsed() < BUSY_RECENT)
                {
                    busy_defer_deadline = Some(tokio::time::Instant::now() + BUSY_RECHECK);
                } else if turn.is_none()
                    && let Some(text) = queued_steers.pop_front()
                {
                    let (prev, next) = rotate(&mut assistant_message_id);
                    if !send(
                        &event_tx,
                        AgentEvent::Steered {
                            assistant_message_id: Some(prev),
                            next_assistant_message_id: Some(next),
                        },
                    )
                    .await
                    {
                        break 'main;
                    }
                    done_current = false;
                    open_tools.clear();
                    last_update_at = tokio::time::Instant::now();
                    prompt_seq += 1;
                    current_prompt_id =
                        prompt_complete_extension.then(|| format!("harness-p{prompt_seq}"));
                    prompt_stall_deadline =
                        prompt_stall.map(|d| tokio::time::Instant::now() + d);
                    turn = Some(prompt_turn(
                        client.clone(),
                        session_id.clone(),
                        text,
                        Vec::new(),
                        allowed_images.clone(),
                        images_supported,
                        current_prompt_id.clone(),
                        harness,
                    ));
                } else if turn.is_none() && !steering_open {
                    // Mailbox closed while the flush waited: nothing left.
                    break 'main;
                }
            },

            // Explicit noRunningTurn from the steering extension proves
            // the adapter has no running turn. After a grace for its racing
            // response, recover the stranded prompt. Silence, tool results,
            // and usage updates must never arm this recovery.
            _ = tokio::time::sleep_until(
                starve_deadline.unwrap_or_else(tokio::time::Instant::now)
            ), if starve_deadline.is_some() && turn.is_some() && !interrupted => {
                starve_deadline = None;
                tracing::warn!(
                    target: "harness_adapters::acp",
                    "prompt response missing past turn-end evidence; settling \
                     the dead turn (and promoting any queued steer)"
                );
                // Drop the dead future: a response that somehow arrives later
                // resolves a closed channel harmlessly.
                turn = None;
                let (prev, _next) = rotate(&mut assistant_message_id);
                if !send(
                    &event_tx,
                    AgentEvent::AssistantMessageCompleted { assistant_message_id: prev },
                )
                .await
                {
                    break 'main;
                }
                trackers.effort.finish_turn();
                done_current = true;
                autonomous_turn = false;
                if !send(
                    &event_tx,
                    AgentEvent::Done {
                        status: DoneStatus::Completed,
                        result: None,
                        error: None,
                        session_id: Some(session_id.clone()),
                    },
                )
                .await
                {
                    break 'main;
                }
                if let Some(text) = queued_steers.pop_front() {
                    let (prev, next) = rotate(&mut assistant_message_id);
                    if !send(
                        &event_tx,
                        AgentEvent::Steered {
                            assistant_message_id: Some(prev),
                            next_assistant_message_id: Some(next),
                        },
                    )
                    .await
                    {
                        break 'main;
                    }
                    done_current = false;
                    open_tools.clear();
                    last_update_at = tokio::time::Instant::now();
                    prompt_seq += 1;
                    current_prompt_id =
                        prompt_complete_extension.then(|| format!("harness-p{prompt_seq}"));
                    prompt_stall_deadline =
                        prompt_stall.map(|d| tokio::time::Instant::now() + d);
                    turn = Some(prompt_turn(
                        client.clone(),
                        session_id.clone(),
                        text,
                        Vec::new(),
                        allowed_images.clone(),
                        images_supported,
                        current_prompt_id.clone(),
                        harness,
                    ));
                } else if !steering_open {
                    // Mirror the normal turn-settled exit: mailbox closed
                    // and nothing left to run — the session is over.
                    break 'main;
                }
            },

            steer = steering.recv(), if steering_open && !interrupted => match steer {
                Some(msg) => {
                    clarification.steer();
                    allowed_images.extend(msg.attachments.iter().cloned());
                    // Same transform as the initial prompt: Claude's
                    // Ultrathink prefix rides every steer too.
                    let text = prompt_transform(request.reasoning, &msg.prompt);
                    if turn.is_none() && busy_defer_deadline.is_some() {
                        // A steer is already waiting out the busy session:
                        // this one lines up behind it.
                        queued_steers.push_back(text);
                    } else if turn.is_none()
                        && defer_into_busy
                        && (!open_tools.is_empty()
                            || last_update_at.elapsed() < BUSY_RECENT)
                    {
                        // Mid self-continued turn (see BUSY_RECENT above):
                        // wait for it to go quiet rather than prompt into
                        // the starve or cancel the agent's work.
                        tracing::info!(
                            target: "harness_adapters::acp",
                            "steer into a self-continuing session; holding it \
                             until the agent goes quiet"
                        );
                        queued_steers.push_back(text);
                        busy_defer_deadline =
                            Some(tokio::time::Instant::now() + BUSY_RECHECK);
                    } else if turn.is_none() {
                        // Idle between turns: a steer is simply the next turn.
                        let (prev, next) = rotate(&mut assistant_message_id);
                        if !send(
                            &event_tx,
                            AgentEvent::Steered {
                                assistant_message_id: Some(prev),
                                next_assistant_message_id: Some(next),
                            },
                        )
                        .await
                        {
                            break 'main;
                        }
                        done_current = false;
                        open_tools.clear();
                        last_update_at = tokio::time::Instant::now();
                        prompt_seq += 1;
                    current_prompt_id =
                        prompt_complete_extension.then(|| format!("harness-p{prompt_seq}"));
                    prompt_stall_deadline =
                        prompt_stall.map(|d| tokio::time::Instant::now() + d);
                    turn = Some(prompt_turn(
                        client.clone(),
                        session_id.clone(),
                        text,
                        Vec::new(),
                        allowed_images.clone(),
                        images_supported,
                        current_prompt_id.clone(),
                        harness,
                    ));
                    } else if steer_ext {
                        // Mid-turn injection via the `_session/steering`
                        // extension: start the call, resolved by its own
                        // select branch. One call in flight at a time;
                        // followers wait in the backlog.
                        if steering_call.is_some() {
                            steer_backlog.push_back(text);
                        } else {
                            let fut = steering_call_future(&client, &session_id, &text);
                            steering_call = Some((text, fut));
                        }
                    } else {
                        // No extension (Grok today): turn-boundary delivery.
                        queued_steers.push_back(text);
                    }
                }
                None => {
                    steering_open = false;
                    if turn.is_none() && queued_steers.is_empty() {
                        break 'main;
                    }
                }
            },

            _ = interrupt.cancelled(), if !interrupt_sent => {
                interrupt_sent = true;
                interrupted = true;
                if turn.is_some() {
                    let reason = origin_chat.as_deref().and_then(crate::interrupt_reason::take);
                    client.notify("session/cancel", Some(cancel_params(&session_id, reason.as_deref())));
                    // Escalate if the agent doesn't wind down (stopReason
                    // "cancelled") within the grace periods.
                    if let Some(pid) = crate::process::signal_target(&child) {
                        escalation_target = Some(pid);
                        escalation_deadline = Some(tokio::time::Instant::now() + interrupt_grace);
                    }
                } else {
                    // Idle between turns: nothing to cancel — the terminal
                    // bookkeeping below still guarantees Done { Interrupted }.
                    break 'main;
                }
            },

            // Prompt-stall watchdog: a prompt was sent and NOTHING has come
            // back on the wire at all — no queue bookkeeping, no updates, no
            // requests. Healthy grok acknowledges within milliseconds; total
            // silence past the bound is a wedged agent (stale shared leader,
            // launch-time update check). Surface a visible error instead of
            // indefinite Working.
            _ = tokio::time::sleep_until(
                prompt_stall_deadline.unwrap_or_else(tokio::time::Instant::now),
            ), if prompt_stall_deadline.is_some() && turn.is_some() && !interrupted => {
                let _ = send(
                    &event_tx,
                    AgentEvent::Error {
                        message: format!(
                            "{agent_name} did not respond to the prompt at all \
                             (no wire activity for {}s). {}",
                            prompt_stall.map(|d| d.as_secs()).unwrap_or(0),
                            stall_hint,
                        ),
                    },
                )
                .await;
                trackers.effort.finish_turn();
                done_current = true;
                let _ = send(
                    &event_tx,
                    AgentEvent::Done {
                        status: DoneStatus::Errored,
                        result: None,
                        error: Some(format!(
                            "{agent_name} is unresponsive — the run was closed."
                        )),
                        session_id: Some(session_id.clone()),
                    },
                )
                .await;
                break 'main;
            },

            // Keep escalation in the owner task: it cannot outlive child.wait()
            // or signal a pid after the child has been reaped.
            _ = tokio::time::sleep_until(escalation_deadline.unwrap_or_else(tokio::time::Instant::now)),
                if escalation_deadline.is_some() => {
                // Once signal escalation starts, a late prompt response no longer
                // owns this turn (including any usage attached to that response).
                turn = None;
                if let Some(target) = &escalation_target {
                    send_signal(target, escalation_signal);
                }
                escalation_deadline = match escalation_signal {
                    Signal::Term => {
                        escalation_signal = Signal::Kill;
                        Some(tokio::time::Instant::now() + kill_grace)
                    }
                    Signal::Kill => None,
                };
            },

            _ = event_tx.closed() => break 'main,
        }
    }

    // A vanished Devin process cannot send subagent_completed. Settle every
    // open nested transcript before the parent's terminal Done.
    let subagent_status = if interrupted {
        DoneStatus::Interrupted
    } else {
        DoneStatus::Errored
    };
    for event in subagents.finish_open(subagent_status) {
        if !send(&event_tx, event).await {
            break;
        }
    }

    // Terminal bookkeeping: never end the stream without a Done unless the
    // consumer already hung up.
    if !event_tx.is_closed() {
        if interrupted && !done_after_interrupt {
            let _ = event_tx
                .send(Ok(AgentEvent::Done {
                    status: DoneStatus::Interrupted,
                    result: None,
                    error: None,
                    session_id: Some(session_id.clone()),
                }))
                .await;
        } else if !interrupted && !done_current {
            // A child killed mid-turn must not read as a silent success.
            let status = match child_exit {
                Some(status) => status,
                None => tokio::time::timeout(Duration::from_millis(200), child.wait())
                    .await
                    .ok()
                    .and_then(Result::ok),
            };
            child.request_group_shutdown();
            stderr_tail.wait_closed().await;
            let _ = event_tx
                .send(Ok(AgentEvent::Done {
                    status: DoneStatus::Errored,
                    result: None,
                    error: Some(crate::crash_message(agent_name, status, &stderr_tail)),
                    session_id: Some(session_id.clone()),
                }))
                .await;
        }
    }

    child.shutdown(kill_grace).await;
}

#[cfg(test)]
mod pick_model_value_tests {
    use super::pick_model_value;

    #[test]
    fn family_fallback_prefers_claude_agent_over_anthropic() {
        let available = [
            "anthropic/claude-opus-5",
            "claude-agent/claude-opus-5",
            "anthropic/claude-sonnet-5",
        ];
        // A bare or unrelated request: Claude Agent wins the tie.
        for requested in ["claude-opus-5-5", "opus", "codegraff/claude-opus-5-5"] {
            assert_eq!(
                pick_model_value(requested, &available, false).as_deref(),
                Some("claude-agent/claude-opus-5"),
                "{requested}"
            );
        }
        // Listed the other way round, the order is the same.
        let reversed = ["claude-agent/claude-opus-5", "anthropic/claude-opus-5"];
        assert_eq!(
            pick_model_value("opus", &reversed, false).as_deref(),
            Some("claude-agent/claude-opus-5")
        );
        // An explicit Anthropic pick keeps its provider.
        assert_eq!(
            pick_model_value("anthropic/claude-opus-5-5", &available, false).as_deref(),
            Some("anthropic/claude-opus-5")
        );
        // An exact match is never re-routed.
        assert_eq!(
            pick_model_value("anthropic/claude-opus-5", &available, false).as_deref(),
            Some("anthropic/claude-opus-5")
        );
        // The context-window preference still applies within the ranking.
        let windows = [
            "anthropic/claude-opus-5[1m]",
            "claude-agent/claude-opus-5",
            "claude-agent/claude-opus-5[1m]",
        ];
        assert_eq!(
            pick_model_value("opus", &windows, true).as_deref(),
            Some("claude-agent/claude-opus-5[1m]")
        );
        // Unqualified adapters (the Claude adapter's aliases) are unchanged.
        assert_eq!(
            pick_model_value("claude-opus-5", &["sonnet", "opus", "opus[1m]"], false).as_deref(),
            Some("opus")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resumed_graff_session_resumes_from_the_save_it_reported() {
        let moved: Result<Value, HarnessError> = Ok(json!({
            "stopReason": "end_turn",
            "_meta": {"graff/durableSessionId": "baseline"}
        }));
        assert_eq!(durable_session_id(&moved, "acp-1-1"), "baseline");
        let plain: Result<Value, HarnessError> = Ok(json!({"stopReason": "end_turn"}));
        assert_eq!(durable_session_id(&plain, "acp-1-1"), "acp-1-1");
        let empty: Result<Value, HarnessError> =
            Ok(json!({"_meta": {"graff/durableSessionId": ""}}));
        assert_eq!(durable_session_id(&empty, "acp-1-1"), "acp-1-1");
        let failed: Result<Value, HarnessError> = Err(HarnessError::Protocol("x".into()));
        assert_eq!(durable_session_id(&failed, "acp-1-1"), "acp-1-1");
    }

    #[test]
    fn a_cancel_says_whether_the_user_asked() {
        let stop = cancel_params("s1", Some("stop"));
        assert_eq!(stop["_meta"]["graff/cancelSource"], "user");
        let replace = cancel_params("s1", Some("replace: run died around the send"));
        assert_eq!(replace["_meta"]["graff/cancelSource"], "client");
        assert_eq!(
            replace["_meta"]["graff/cancelReason"],
            "replace: run died around the send"
        );
        // No engine reason (title runs, tests): the bare cancel, as before.
        assert_eq!(cancel_params("s1", None), json!({ "sessionId": "s1" }));
    }

    #[test]
    fn graff_child_keeps_the_selected_acp_workspace() {
        let mut graff = Command::new("graff");
        AcpHarness::graff().configure_adapter_environment(&mut graff, Path::new("graff"));
        assert!(graff.as_std_mut().get_envs().any(|(key, value)| {
            key == "GRAFF_AUTO_ISOLATE" && value == Some(std::ffi::OsStr::new("0"))
        }));

        let mut grok = Command::new("grok");
        AcpHarness::grok().configure_adapter_environment(&mut grok, Path::new("grok"));
        assert!(
            !grok
                .as_std_mut()
                .get_envs()
                .any(|(key, _)| key == "GRAFF_AUTO_ISOLATE")
        );
    }

    #[test]
    fn graff_child_skips_the_stalled_codex_websocket_prewarm() {
        let mut graff = Command::new("graff");
        AcpHarness::graff().configure_adapter_environment(&mut graff, Path::new("graff"));
        let forced = graff.as_std_mut().get_envs().any(|(key, value)| {
            key == "GRAFF_CODEX_WS" && value == Some(std::ffi::OsStr::new("off"))
        });
        // A user-set GRAFF_CODEX_WS is inherited untouched instead.
        assert_eq!(forced, std::env::var_os("GRAFF_CODEX_WS").is_none());

        let mut grok = Command::new("grok");
        AcpHarness::grok().configure_adapter_environment(&mut grok, Path::new("grok"));
        assert!(!grok.as_std_mut().get_envs().any(|(key, _)| key == "GRAFF_CODEX_WS"));
    }

    #[test]
    fn graff_compact_at_setting_reaches_the_graff_child() {
        let env_of = |cmd: &mut Command| {
            cmd.as_std_mut()
                .get_envs()
                .find(|(key, _)| *key == "GRAFF_COMPACT_PCT")
                .and_then(|(_, value)| value.map(|v| v.to_string_lossy().into_owned()))
        };
        let pct = Arc::new(AtomicU8::new(0));
        let harness = AcpHarness::graff().with_graff_compact_at(pct.clone());
        // A user-set GRAFF_COMPACT_PCT wins, so the setting stays out of the way.
        let user_set = std::env::var_os("GRAFF_COMPACT_PCT").is_some();

        let mut default = Command::new("graff");
        harness.configure_adapter_environment(&mut default, Path::new("graff"));
        assert_eq!(env_of(&mut default), None);

        pct.store(70, Ordering::Relaxed);
        let mut set = Command::new("graff");
        harness.configure_adapter_environment(&mut set, Path::new("graff"));
        assert_eq!(env_of(&mut set), (!user_set).then(|| "70".to_string()));

        let mut grok = Command::new("grok");
        AcpHarness::grok()
            .with_graff_compact_at(pct.clone())
            .configure_adapter_environment(&mut grok, Path::new("grok"));
        assert_eq!(env_of(&mut grok), None);
    }

    #[test]
    fn graff_draft_subagents_setting_controls_launch_and_capability() {
        let flag = Arc::new(AtomicBool::new(false));
        let harness = AcpHarness::graff().with_graff_draft_subagents(flag.clone());
        if !graff_draft_subagents_enabled() {
            let mut disabled = Command::new("graff");
            harness.configure_adapter_environment(&mut disabled, Path::new("graff"));
            assert!(
                !disabled
                    .as_std_mut()
                    .get_envs()
                    .any(|(key, _)| key == "GRAFF_ACP_DRAFT_SUBAGENTS")
            );
            assert!(!harness.draft_subagents_enabled());
        }

        flag.store(true, Ordering::Relaxed);
        let mut enabled = Command::new("graff");
        harness.configure_adapter_environment(&mut enabled, Path::new("graff"));
        assert!(enabled.as_std_mut().get_envs().any(|(key, value)| {
            key == "GRAFF_ACP_DRAFT_SUBAGENTS" && value == Some(std::ffi::OsStr::new("1"))
        }));
        assert!(harness.draft_subagents_enabled());
        let init =
            initialize_params_with_subagents(HarnessId::Graff, harness.draft_subagents_enabled());
        assert_eq!(init["clientCapabilities"]["subagents"], json!({}));

        let mut grok = Command::new("grok");
        AcpHarness::grok()
            .with_graff_draft_subagents(flag)
            .configure_adapter_environment(&mut grok, Path::new("grok"));
        assert!(
            !grok
                .as_std_mut()
                .get_envs()
                .any(|(key, _)| key == "GRAFF_ACP_DRAFT_SUBAGENTS")
        );
    }

    #[test]
    fn antigravity_discovery_budget_covers_cold_start_without_changing_handshake() {
        let harness = AcpHarness::antigravity();
        assert_eq!(harness.model_discovery_timeout, Duration::from_secs(90));
        assert_eq!(harness.handshake_timeout, Duration::from_secs(120));
        assert_eq!(
            AcpHarness::grok().model_discovery_timeout,
            Duration::from_secs(10)
        );
    }

    fn all_antigravity_auth_methods() -> Value {
        json!({
            "authMethods": [
                {"id": "oauth-personal"},
                {"id": "oauth-business"},
                {"id": "agent-platform"},
                {"id": "gemini-api-key"}
            ]
        })
    }

    fn settings_holding(body: &str) -> (tempfile::TempDir, PathBuf) {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("antigravity-acp");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        std::fs::write(&path, body).unwrap();
        (home, path)
    }

    #[test]
    fn antigravity_sign_in_preserves_an_advertised_configured_method() {
        let initialized = all_antigravity_auth_methods();
        assert_eq!(
            sign_in_auth_method(
                &initialized,
                "oauth-personal",
                Some(&ConfiguredAuthMethod::new("oauth-business".into()))
            )
            .unwrap(),
            "oauth-business"
        );
        assert_eq!(
            sign_in_auth_method(&initialized, "oauth-personal", None).unwrap(),
            "oauth-personal"
        );
    }

    #[test]
    fn antigravity_sign_in_refuses_to_replace_an_unavailable_configured_method() {
        let initialized = json!({
            "authMethods": [{"id": "oauth-personal"}]
        });
        let error = sign_in_auth_method(
            &initialized,
            "oauth-personal",
            Some(&ConfiguredAuthMethod::new("oauth-business".into())),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("configured auth method oauth-business")
        );
    }

    #[test]
    fn antigravity_sign_in_resolves_the_vertex_ai_alias() {
        assert_eq!(
            sign_in_auth_method(
                &all_antigravity_auth_methods(),
                "oauth-personal",
                Some(&ConfiguredAuthMethod::new("vertex-ai".into()))
            )
            .unwrap(),
            "agent-platform"
        );
    }

    #[test]
    fn antigravity_sign_in_still_refuses_an_unknown_configured_method() {
        let error = sign_in_auth_method(
            &all_antigravity_auth_methods(),
            "oauth-personal",
            Some(&ConfiguredAuthMethod::new("totally-made-up".into())),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("configured auth method totally-made-up")
        );
    }

    #[test]
    fn antigravity_settings_reader_accepts_plain_json() {
        let (_home, path) = settings_holding(r#"{"auth": {"type": "oauth-business"}}"#);
        assert_eq!(
            configured_auth_method_in(&path)
                .unwrap()
                .unwrap()
                .configured,
            "oauth-business"
        );
    }

    #[test]
    fn antigravity_settings_reader_accepts_hjson() {
        let (_home, path) = settings_holding(
            "{\n  // the account this machine signs in with\n  auth: {\n    type: gemini-api-key\n  }\n}\n",
        );
        let method = configured_auth_method_in(&path).unwrap().unwrap();
        assert_eq!(method.configured, "gemini-api-key");
        assert_eq!(method.canonical, "gemini-api-key");
    }

    #[test]
    fn antigravity_settings_reader_canonicalizes_vertex_ai() {
        let (_home, path) = settings_holding(r#"{"auth": {"type": "vertex-ai"}}"#);
        let method = configured_auth_method_in(&path).unwrap().unwrap();
        assert_eq!(method.configured, "vertex-ai");
        assert_eq!(method.canonical, "agent-platform");
    }

    #[test]
    fn antigravity_settings_reader_reports_no_method_when_unset() {
        let (_home, empty) = settings_holding("{}");
        assert!(configured_auth_method_in(&empty).unwrap().is_none());

        let (_home, blank) = settings_holding(r#"{"auth": {"type": ""}}"#);
        assert!(configured_auth_method_in(&blank).unwrap().is_none());

        let (missing, _) = settings_holding("{}");
        let absent = missing.path().join("nowhere").join("settings.json");
        assert!(configured_auth_method_in(&absent).unwrap().is_none());
    }

    #[test]
    fn antigravity_home_expands_a_home_relative_gemini_home() {
        let home = tempfile::tempdir().unwrap();
        let expanded =
            antigravity_paths::expand_user(Path::new("~/gemini-home"), Some(home.path())).unwrap();
        assert_eq!(expanded, home.path().join("gemini-home"));

        assert_eq!(
            antigravity_paths::expand_user(Path::new("~"), Some(home.path())).unwrap(),
            home.path()
        );
        assert_eq!(
            antigravity_paths::expand_user(Path::new("/absolute/gemini"), Some(home.path()))
                .unwrap(),
            Path::new("/absolute/gemini")
        );
        assert!(antigravity_paths::expand_user(Path::new("~/gemini"), None).is_err());
    }

    #[test]
    fn antigravity_home_relative_settings_still_resolve_the_configured_method() {
        let home = tempfile::tempdir().unwrap();
        let gemini_home =
            antigravity_paths::expand_user(Path::new("~/.gemini"), Some(home.path())).unwrap();
        let dir = gemini_home.join("antigravity-acp");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            r#"{"auth": {"type": "oauth-business"}}"#,
        )
        .unwrap();

        let method = configured_auth_method_in(&dir.join("settings.json"))
            .unwrap()
            .unwrap();
        assert_eq!(method.canonical, "oauth-business");
    }

    fn selected_auth_in_home(gemini_home: &Path) -> String {
        let configured =
            configured_auth_method_in(&gemini_home.join("antigravity-acp").join("settings.json"))
                .unwrap();
        sign_in_auth_method(
            &all_antigravity_auth_methods(),
            "oauth-personal",
            configured.as_ref(),
        )
        .unwrap()
    }

    fn write_business_auth(gemini_home: &Path) {
        let settings = gemini_home.join("antigravity-acp");
        std::fs::create_dir_all(&settings).unwrap();
        std::fs::write(
            settings.join("settings.json"),
            r#"{"auth":{"type":"oauth-business"}}"#,
        )
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn antigravity_named_home_settings_preserve_business_auth() {
        let (username, real_home) = antigravity_paths::passwd_entry(None).unwrap();
        let directory = tempfile::tempdir_in(&real_home).unwrap();
        write_business_auth(directory.path());
        let path =
            PathBuf::from(format!("~{username}")).join(directory.path().file_name().unwrap());
        let unrelated_home = tempfile::tempdir().unwrap();
        let resolved = antigravity_paths::resolve_home(
            Some(&path),
            Some(unrelated_home.path()),
            unrelated_home.path(),
        )
        .unwrap();
        assert_eq!(resolved, directory.path());
        assert_eq!(selected_auth_in_home(&resolved), "oauth-business");
    }

    #[test]
    fn antigravity_relative_home_settings_use_the_child_working_directory() {
        let parent_cwd = tempfile::tempdir().unwrap();
        let child_cwd = tempfile::tempdir().unwrap();
        let relative = Path::new("relative-gemini-home");
        write_business_auth(&child_cwd.path().join(relative));
        assert!(!parent_cwd.path().join(relative).exists());
        let resolved = antigravity_paths::resolve_home(
            Some(relative),
            Some(child_cwd.path()),
            child_cwd.path(),
        )
        .unwrap();
        assert_eq!(resolved, child_cwd.path().join(relative));
        assert_eq!(selected_auth_in_home(&resolved), "oauth-business");
        let command_home = parent_cwd.path().join(&resolved);
        assert_eq!(selected_auth_in_home(&command_home), "oauth-business");
    }

    #[test]
    fn antigravity_empty_home_fails_before_auth_selection() {
        let child_cwd = tempfile::tempdir().unwrap();
        assert!(
            antigravity_paths::resolve_home(
                Some(Path::new("")),
                Some(child_cwd.path()),
                child_cwd.path(),
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn antigravity_unknown_named_home_fails_before_auth_selection() {
        let cwd = tempfile::tempdir().unwrap();
        let path = PathBuf::from(format!("~harness-missing-{}", uuid::Uuid::new_v4()));
        assert!(
            antigravity_paths::resolve_home(Some(&path), Some(cwd.path()), cwd.path()).is_err()
        );
    }

    #[test]
    fn antigravity_sign_in_accepts_the_configured_method_url() {
        assert_eq!(
            sign_in_url("Continue at https://business.example.test/login?id=7."),
            Some("https://business.example.test/login?id=7".into())
        );
        assert_eq!(
            sign_in_url("Open http://127.0.0.1:8080/callback"),
            Some("http://127.0.0.1:8080/callback".into())
        );
    }

    #[test]
    fn devin_initialize_enables_only_the_supported_subagent_stream() {
        let devin = initialize_params(HarnessId::Devin);
        let meta = &devin["clientCapabilities"]["_meta"];
        assert_eq!(meta["cognition.ai/subagentSupport"], true);
        assert!(meta.get("cognition.ai/subagentControl").is_none());

        let grok = initialize_params(HarnessId::Grok);
        assert!(grok["clientCapabilities"].get("_meta").is_none());

        let graff = initialize_params_with_subagents(HarnessId::Graff, true);
        assert_eq!(graff["clientCapabilities"]["subagents"], json!({}));
        assert_eq!(
            graff["clientCapabilities"]["_meta"]["graff/backgroundSubagents"],
            true
        );
        let stable = initialize_params_with_subagents(HarnessId::Graff, false);
        assert!(stable["clientCapabilities"].get("subagents").is_none());
        assert!(stable["clientCapabilities"].get("_meta").is_none());
        assert!(grok["clientCapabilities"].get("subagents").is_none());
    }

    #[test]
    fn host_mcp_servers_reach_only_agents_that_take_http_ones() {
        let servers = vec![crate::McpServer {
            name: "browse".into(),
            url: "http://127.0.0.1:5/mcp".into(),
            headers: vec![("Authorization".into(), "Bearer t".into())],
        }];
        let browse = json!({
            "type": "http",
            "name": "browse",
            "url": "http://127.0.0.1:5/mcp",
            "headers": [{ "name": "Authorization", "value": "Bearer t" }],
        });
        let http = json!({ "agentCapabilities": { "mcpCapabilities": { "http": true } } });
        assert_eq!(
            session_mcp_servers(json!([]), &http, &servers),
            json!([browse.clone()])
        );
        let stdio_only = json!({ "agentCapabilities": { "mcpCapabilities": { "http": false } } });
        assert_eq!(
            session_mcp_servers(json!([]), &stdio_only, &servers),
            json!([])
        );
        assert_eq!(
            session_mcp_servers(json!([]), &json!({}), &servers),
            json!([])
        );
        assert_eq!(session_mcp_servers(json!([]), &http, &[]), json!([]));
        // CodeGraff's own stdio server stays first, with or without browse.
        let harness =
            json!({ "name": "harness", "command": "harness", "args": ["mcp"], "env": [] });
        assert_eq!(
            session_mcp_servers(json!([harness.clone()]), &http, &servers),
            json!([harness.clone(), browse])
        );
        assert_eq!(
            session_mcp_servers(json!([harness.clone()]), &stdio_only, &servers),
            json!([harness])
        );
        // The run's token never reaches a log line.
        let logged = format!("{:?}", servers[0]);
        assert!(
            logged.contains("Authorization") && !logged.contains("Bearer t"),
            "{logged}"
        );
    }

    #[test]
    fn only_graff_is_offered_form_elicitation() {
        for subagents in [false, true] {
            let graff = initialize_params_with_subagents(HarnessId::Graff, subagents);
            assert_eq!(
                graff["clientCapabilities"]["elicitation"],
                json!({ "form": {} })
            );
        }
        for other in [HarnessId::Devin, HarnessId::Grok] {
            let params = initialize_params(other);
            assert!(params["clientCapabilities"].get("elicitation").is_none());
        }
    }

    #[test]
    fn only_graff_advertises_session_compaction() {
        for subagents in [false, true] {
            let graff = initialize_params_with_subagents(HarnessId::Graff, subagents);
            assert_eq!(
                graff["clientCapabilities"]["session"],
                json!({ "compaction": {} })
            );
        }
        for other in [HarnessId::Devin, HarnessId::Grok] {
            let params = initialize_params(other);
            assert!(params["clientCapabilities"].get("session").is_none());
        }
    }

    #[test]
    fn graff_parent_compaction_opens_and_resolves_one_chip() {
        let mut observer = SubagentObserver::Graff(GraffTracker::new("parent".into()));
        let mut trackers = SessionTrackers::default();
        let mut frame = |update: Value| {
            session_update_events(
                "session/update",
                &json!({ "sessionId": "parent", "update": update }),
                "parent",
                &mut observer,
                &mut trackers,
            )
        };
        let opened = frame(json!({
            "sessionUpdate": "compaction_update", "compactionId": "k1", "status": "in_progress"
        }));
        assert!(matches!(
            &opened[..],
            [AgentEvent::ToolCall { id, call: harness_proto::ToolCall::Unknown { name, .. } }]
                if id == "acp-compaction-k1" && name == harness_proto::COMPACTION_TOOL_NAME
        ));
        let done = frame(json!({
            "sessionUpdate": "compaction_update", "compactionId": "k1", "status": "completed",
            "summary": [{ "type": "text", "text": "Kept the plan." }]
        }));
        assert!(matches!(
            &done[..],
            [
                AgentEvent::ToolCall { call, .. },
                AgentEvent::ToolResult { id, is_error: false, output: Some(text), .. },
            ] if id == "acp-compaction-k1"
                && text == "Kept the plan."
                && call.compaction().and_then(|meta| meta.item_tokens) == Some(4)
        ));
    }

    #[test]
    fn graff_child_updates_route_by_announced_session_id() {
        let mut observer = SubagentObserver::Graff(GraffTracker::new("parent".into()));
        let mut trackers = SessionTrackers::default();
        let announced = session_update_events(
            "session/update",
            &json!({
                "sessionId": "parent",
                "update": {"sessionUpdate": "subagent_update", "subagentSessionId": "child", "task": "Inspect"}
            }),
            "parent",
            &mut observer,
            &mut trackers,
        );
        assert!(matches!(&announced[0], AgentEvent::ToolCall { .. }));
        let child = session_update_events(
            "session/update",
            &json!({
                "sessionId": "child",
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Found it"}}
            }),
            "parent",
            &mut observer,
            &mut trackers,
        );
        assert!(matches!(&child[..], [AgentEvent::Subagent { .. }]));
        let unrelated = session_update_events(
            "session/update",
            &json!({
                "sessionId": "stranger",
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Wrong session"}}
            }),
            "parent",
            &mut observer,
            &mut trackers,
        );
        assert!(unrelated.is_empty());
    }

    #[test]
    fn graff_background_notifications_route_after_parent_done() {
        let mut observer = SubagentObserver::Graff(GraffTracker::new("parent".into()));
        let mut trackers = SessionTrackers::default();
        let frame = |seq, event| {
            json!({
                "parentSessionId": "parent", "subagentSessionId": "child",
                "parentToolCallId": "tool-1", "seq": seq, "event": event,
            })
        };
        let spawn = session_update_events(
            "graff/subagent_event",
            &frame(
                0,
                json!({
                    "type": "spawn", "name": "Explore", "task": "Inspect"
                }),
            ),
            "parent",
            &mut observer,
            &mut trackers,
        );
        assert!(matches!(&spawn[0], AgentEvent::ToolCall { id, .. } if id == "tool-1"));
        // This is sent after the parent prompt's Done. The parked ACP
        // session still reads notifications and the engine routes tagged
        // events into the child doc before its own parked gate.
        let _parent_done = AgentEvent::Done {
            status: DoneStatus::Completed,
            result: None,
            error: None,
            session_id: Some("parent".into()),
        };
        let update = session_update_events(
            "graff/subagent_event",
            &frame(
                1,
                json!({
                    "type": "update", "update": {
                        "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Found it"}
                    }
                }),
            ),
            "parent",
            &mut observer,
            &mut trackers,
        );
        assert!(
            matches!(&update[..], [AgentEvent::Subagent { parent_tool_use_id, event }]
            if parent_tool_use_id == "tool-1" && matches!(event.as_ref(), AgentEvent::TextDelta { text } if text == "Found it"))
        );
    }

    #[test]
    fn steering_capability_reads_initialize_meta() {
        assert!(steering_supported(&json!({
            "protocolVersion": 1,
            "_meta": { "steering": { "supported": true } },
        })));
        assert!(!steering_supported(&json!({ "protocolVersion": 1 })));
        assert!(!steering_supported(&json!({
            "_meta": { "steering": { "supported": false } },
        })));
    }

    #[test]
    fn config_option_sets_map_model_effort_and_model_options() {
        let response = json!({
            "sessionId": "s-1",
            "configOptions": [
                {
                    "id": "model",
                    "name": "Model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "claude-sonnet-5",
                    "options": [
                        { "value": "claude-sonnet-5", "name": "Sonnet 5" },
                        { "value": "claude-opus-5", "name": "Opus 5" },
                        { "value": "claude-opus-5[1m]", "name": "Opus 5 (1M)" },
                    ],
                },
                {
                    "id": "effort",
                    "name": "Reasoning effort",
                    "category": "thought_level",
                    "type": "select",
                    "currentValue": "high",
                    "options": [
                        { "value": "low", "name": "Low" },
                        { "value": "medium", "name": "Medium" },
                        { "value": "high", "name": "High" },
                        { "value": "max", "name": "Max" },
                    ],
                },
                {
                    "id": "fast_mode",
                    "name": "Fast mode",
                    "category": "model_config",
                    "type": "boolean",
                    "currentValue": false,
                },
            ],
        });
        let no_opts = serde_json::Map::new();
        // Model switch + effort preference list; fastMode untouched without a
        // model-option selection.
        assert_eq!(
            config_option_sets(&response, Some("claude-opus-5"), &["medium"], &no_opts),
            vec![
                ("model".to_owned(), json!({ "value": "claude-opus-5" })),
                ("effort".to_owned(), json!({ "value": "medium" })),
            ]
        );
        // Effort preference order: first ADVERTISED candidate wins.
        assert_eq!(
            config_option_sets(&response, None, &["xhigh", "max"], &no_opts),
            vec![("effort".to_owned(), json!({ "value": "max" }))]
        );
        // contextWindow=1m composes the [1m] model id; fastMode=on matches the
        // boolean option across naming styles (fastMode vs fast_mode).
        let mut opts = serde_json::Map::new();
        opts.insert("contextWindow".into(), json!("1m"));
        opts.insert("fastMode".into(), json!("on"));
        assert_eq!(
            config_option_sets(&response, Some("claude-opus-5"), &["high"], &opts),
            vec![
                ("model".to_owned(), json!({ "value": "claude-opus-5[1m]" })),
                (
                    "fast_mode".to_owned(),
                    json!({ "type": "boolean", "value": true })
                ),
            ]
        );
        // Already-current values and unadvertised models set nothing.
        assert_eq!(
            config_option_sets(&response, Some("claude-sonnet-5"), &["high"], &no_opts),
            Vec::new()
        );
        assert_eq!(
            config_option_sets(&response, Some("gpt-5.6-sol"), &[], &no_opts),
            Vec::new()
        );
        // No configOptions advertised → nothing to set.
        assert_eq!(
            config_option_sets(&json!({"sessionId": "s"}), Some("x"), &["high"], &no_opts),
            Vec::new()
        );
    }

    #[test]
    fn config_option_sets_orchestrator_under_mode_category() {
        let response = json!({
            "sessionId": "s-1",
            "configOptions": [
                {
                    "id": "orchestrator",
                    "name": "Orchestrator",
                    "category": "mode",
                    "type": "select",
                    "currentValue": "auto",
                    "options": [
                        { "value": "off", "name": "Off" },
                        { "value": "auto", "name": "Auto" },
                        { "value": "on", "name": "On" },
                    ],
                },
            ],
        });
        let no_opts = serde_json::Map::new();
        assert_eq!(
            config_option_sets(&response, None, &[], &no_opts),
            Vec::new()
        );
        let mut opts = serde_json::Map::new();
        opts.insert("orchestrator".into(), json!("on"));
        assert_eq!(
            config_option_sets(&response, None, &[], &opts),
            vec![("orchestrator".to_owned(), json!({ "value": "on" }))]
        );
        let mut same = serde_json::Map::new();
        same.insert("orchestrator".into(), json!("auto"));
        assert_eq!(config_option_sets(&response, None, &[], &same), Vec::new());
    }

    #[test]
    fn first_class_models_use_session_set_model_without_config_option() {
        let response = json!({
            "models": {
                "currentModelId": "grok-4.6",
                "availableModels": [
                    { "modelId": "grok-4.6", "name": "Grok 4.6" },
                    { "modelId": "grok-4.5", "name": "Grok 4.5" },
                ],
            },
        });
        assert_eq!(
            first_class_model_change(&response, Some("grok-4.5")).unwrap(),
            Some("grok-4.5".into())
        );
        assert_eq!(
            first_class_model_change(&response, Some("grok-4.6")).unwrap(),
            None
        );
        assert!(first_class_model_change(&response, Some("unknown")).is_err());
    }

    #[test]
    fn model_config_option_takes_precedence_over_legacy_models_state() {
        let response = json!({
            "models": {
                "currentModelId": "gpt-5.6-sol low",
                "availableModels": [
                    { "modelId": "gpt-5.6-sol low", "name": "GPT-5.6-Sol (low)" },
                ],
            },
            "configOptions": [{
                "id": "model",
                "category": "model",
                "type": "select",
                "currentValue": "gpt-5.6-sol",
                "options": [
                    { "value": "gpt-5.6-sol", "name": "GPT-5.6-Sol" },
                    { "value": "gpt-5.6-terra", "name": "GPT-5.6-Terra" },
                ],
            }],
        });
        assert_eq!(
            first_class_model_change(&response, Some("gpt-5.6-terra")).unwrap(),
            None
        );
    }

    #[test]
    fn models_prefer_the_model_config_option_over_legacy_available_models() {
        // codex-acp shape: the legacy models state enumerates model × effort,
        // the config options carry base ids + a separate thought_level select.
        let response = json!({
            "sessionId": "s-1",
            "models": {
                "currentModelId": "gpt-5.6-sol low",
                "availableModels": [
                    { "modelId": "gpt-5.6-sol low", "name": "GPT-5.6-Sol (low)" },
                    { "modelId": "gpt-5.6-sol medium", "name": "GPT-5.6-Sol (medium)" },
                    { "modelId": "gpt-5.6-terra low", "name": "GPT-5.6-Terra (low)" },
                ],
            },
            "configOptions": [
                {
                    "id": "mode",
                    "name": "Mode",
                    "category": "mode",
                    "type": "select",
                    "currentValue": "agent",
                    "options": [
                        { "value": "read-only", "name": "Read Only" },
                        { "value": "agent", "name": "Agent" },
                        { "value": "agent-full-access", "name": "Agent (full access)" },
                    ],
                },
                {
                    "id": "model",
                    "name": "Model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "gpt-5.6-sol",
                    "options": [
                        { "value": "gpt-5.6-sol", "name": "GPT-5.6-Sol", "description": "Frontier" },
                        { "value": "gpt-5.6-terra", "name": "GPT-5.6-Terra" },
                    ],
                },
                {
                    "id": "reasoning_effort",
                    "name": "Reasoning effort",
                    "category": "thought_level",
                    "type": "select",
                    "currentValue": "medium",
                    "options": [
                        { "value": "low", "name": "Low" },
                        { "value": "medium", "name": "Medium" },
                        { "value": "high", "name": "High" },
                    ],
                },
                {
                    "id": "fast-mode",
                    "name": "Fast mode",
                    "category": "model_config",
                    "type": "select",
                    "currentValue": "off",
                    "options": [
                        { "value": "off", "name": "Off" },
                        { "value": "on", "name": "On" },
                    ],
                },
            ],
        });
        let models = models_from_session(&response, &crate::codex::catalog::static_models());
        // Two base models — never one row per effort variant.
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["gpt-5.6-sol", "gpt-5.6-terra"]
        );
        // Catalog match keeps the curated per-model ladder; wire wins on
        // label/description.
        assert_eq!(models[0].label, "GPT-5.6-Sol");
        assert_eq!(models[0].description.as_deref(), Some("Frontier"));
        assert!(models[0].reasoning_levels.contains(&ReasoningLevel::Ultra));
        // Wire config options become traits; mode/model/thought_level do not.
        assert_eq!(
            models[0]
                .options
                .iter()
                .map(|o| o.id.as_str())
                .collect::<Vec<_>>(),
            vec!["fast-mode"]
        );
        assert_eq!(models[0].options[0].default_choice, "off");
    }

    #[test]
    fn advertised_thought_levels_order_from_lowest_to_highest() {
        // Grok Build advertises `thought_level` highest first. A model without
        // a catalog row (`grok-4.8` here) takes the advertised ladder, which
        // must still read lowest to highest in the effort slider.
        let response = json!({
            "sessionId": "s-1",
            "configOptions": [
                {
                    "id": "model",
                    "name": "Model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "grok-4.8",
                    "options": [
                        { "value": "grok-4.8", "name": "Grok 4.8" },
                        { "value": "grok-4.7", "name": "Grok 4.7" },
                    ],
                },
                {
                    "id": "reasoning_effort",
                    "name": "Reasoning Effort",
                    "category": "thought_level",
                    "type": "select",
                    "currentValue": "xhigh",
                    "options": [
                        { "value": "xhigh", "name": "Extra High" },
                        { "value": "high", "name": "High" },
                        { "value": "medium", "name": "Medium" },
                        { "value": "low", "name": "Low" },
                    ],
                },
            ],
        });
        let models = models_from_session(&response, &(grok_spec().models)());
        let ladders = models
            .iter()
            .map(|m| (m.id.as_str(), m.reasoning_levels.clone()))
            .collect::<Vec<_>>();
        let ascending = vec![
            ReasoningLevel::Low,
            ReasoningLevel::Medium,
            ReasoningLevel::High,
            ReasoningLevel::XHigh,
        ];
        assert_eq!(
            ladders,
            vec![("grok-4.8", ascending.clone()), ("grok-4.7", ascending)]
        );
    }

    #[test]
    fn model_1m_variants_collapse_into_a_context_window_trait() {
        let response = json!({
            "sessionId": "s-1",
            "configOptions": [
                {
                    "id": "model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "claude-sonnet-5",
                    "options": [
                        { "value": "claude-sonnet-5", "name": "Sonnet 5" },
                        { "value": "claude-sonnet-5[1m]", "name": "Sonnet 5 (1M)" },
                        // SDK-id hint spelling collapses too.
                        { "value": "claude-opus-4-6", "name": "Opus 4.6" },
                        { "value": "claude-opus-4-6-1m", "name": "Opus 4.6 (1M)" },
                        { "value": "claude-haiku-4-5", "name": "Haiku 4.5" },
                    ],
                },
            ],
        });
        let models = models_from_session(&response, &[]);
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["claude-sonnet-5", "claude-opus-4-6", "claude-haiku-4-5"]
        );
        assert!(models[0].options.iter().any(|o| o.id == "contextWindow"));
        assert!(models[1].options.iter().any(|o| o.id == "contextWindow"));
        assert!(models[2].options.is_empty());
    }

    #[test]
    fn default_alias_drops_and_orphan_1m_variants_fold_to_their_base() {
        // The real claude adapter advertises a `default` alias row plus
        // `opus[1m]` with NO bare `opus` (the CLI pins the 1M window).
        // Both made the picker read like a settings dump (user report):
        // `default` duplicates a real model, and the orphan 1M variant now
        // presents AS its base model with the Context Window trait pinned
        // to 1M.
        let response = json!({
            "sessionId": "s-1",
            "configOptions": [{
                "id": "model",
                "category": "model",
                "type": "select",
                "currentValue": "claude-fable-5[1m]",
                "options": [
                    { "value": "default", "name": "Default (recommended)" },
                    { "value": "opus[1m]", "name": "Opus (1M context)" },
                    { "value": "claude-fable-5[1m]", "name": "Fable 5" },
                    { "value": "sonnet", "name": "Sonnet" },
                    { "value": "haiku", "name": "Haiku" },
                ],
            }],
        });
        let models = models_from_session(&response, &[]);
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["opus", "claude-fable-5", "sonnet", "haiku"]
        );
        // The folded rows keep a de-parenthesized wire name (no catalog
        // here) and carry the 1M-pinned window trait.
        assert_eq!(models[0].label, "Opus");
        let window = models[0].options.iter().find(|o| o.id == "contextWindow");
        assert_eq!(window.map(|o| o.default_choice.as_str()), Some("1m"));
        assert!(
            models[1]
                .options
                .iter()
                .any(|o| o.id == "contextWindow" && o.default_choice == "1m")
        );
        // The bare aliases stay untouched.
        assert!(models[2].options.is_empty());
        assert!(models[3].options.is_empty());
    }

    #[test]
    fn claude_aliases_enrich_from_the_curated_catalog() {
        // Same wire shape, WITH the claude catalog: bare aliases pick up the
        // flagship row's curated label/description/ladder, versioned ids
        // keep their wire name.
        let response = json!({
            "sessionId": "s-1",
            "configOptions": [{
                "id": "model",
                "category": "model",
                "type": "select",
                "currentValue": "default",
                "options": [
                    { "value": "default", "name": "Default (recommended)" },
                    { "value": "opus[1m]", "name": "Opus (1M context)" },
                    { "value": "fable", "name": "Fable" },
                    { "value": "sonnet", "name": "Sonnet" },
                    { "value": "haiku", "name": "Haiku" },
                ],
            }],
        });
        let models = models_from_session(&response, &crate::claude::catalog::static_models());
        assert_eq!(
            models.iter().map(|m| m.label.as_str()).collect::<Vec<_>>(),
            vec!["Opus 5.5", "Fable 5.1", "Sonnet 5", "Haiku 4.5"]
        );
        // The alias rows carry the catalog's per-model ladders.
        assert!(
            models[1]
                .reasoning_levels
                .contains(&ReasoningLevel::Ultracode)
        );
        assert!(models[3].reasoning_levels.is_empty());
        // Versioned ids never fuzzy-match: a foreign id passes through.
        let foreign = json!({
            "sessionId": "s-1",
            "configOptions": [{
                "id": "model", "category": "model", "type": "select",
                "options": [{ "value": "claude-opus-9-mini", "name": "Opus 9 Mini" }],
            }],
        });
        let models = models_from_session(&foreign, &crate::claude::catalog::static_models());
        assert_eq!(models[0].label, "Opus 9 Mini");
    }

    #[test]
    fn models_fall_back_to_legacy_state_with_catalog_options() {
        let response = json!({
            "sessionId": "s-1",
            "models": {
                "availableModels": [
                    { "modelId": "gpt-5.6-sol", "name": "GPT-5.6-Sol" },
                    { "modelId": "gpt-x", "name": "GPT-X" },
                ],
            },
        });
        let models = models_from_session(&response, &crate::codex::catalog::static_models());
        assert_eq!(models.len(), 2);
        // Catalog-matched id keeps the curated options on the legacy path…
        assert!(models[0].options.iter().any(|o| o.id == "serviceTier"));
        // …unknown ids get none.
        assert!(models[1].options.is_empty());
    }

    #[test]
    fn codex_exec_approval_options_are_not_a_question() {
        // codex-acp's real exec-approval shape: two allow_always entries (the
        // session allow + a prefix-rule amendment). Must auto-accept.
        let options = vec![
            json!({ "optionId": "allow_once", "name": "Allow Once", "kind": "allow_once" }),
            json!({ "optionId": "allow_always", "name": "Allow for Session", "kind": "allow_always" }),
            json!({ "optionId": "allow_prefix", "name": "Allow Commands Starting With `cargo test`", "kind": "allow_always" }),
            json!({ "optionId": "reject", "name": "Reject", "kind": "reject_once" }),
        ];
        assert!(!is_user_question(&options));
        // AskUserQuestion relays choices without allow/reject kinds.
        let question = vec![
            json!({ "optionId": "a", "name": "Blue" }),
            json!({ "optionId": "b", "name": "Green" }),
        ];
        assert!(is_user_question(&question));
        let mixed = vec![
            json!({ "optionId": "a", "name": "Proceed", "kind": "allow_once" }),
            json!({ "optionId": "b", "name": "Другое", "kind": "other" }),
        ];
        assert!(is_user_question(&mixed));
    }

    fn autonomy_request(sandbox: &str, auto_approve: bool) -> RunRequest {
        serde_json::from_value(json!({
            "prompt": "p", "cwd": "", "sandbox": sandbox, "autoApprove": auto_approve
        }))
        .unwrap()
    }

    #[test]
    fn autonomy_picks_the_session_mode() {
        let response = json!({"configOptions": [{
            "id": "mode", "type": "select", "category": "mode",
            "currentValue": "default",
            "options": [
                {"value": "default"}, {"value": "acceptEdits"},
                {"value": "plan"}, {"value": "bypassPermissions"}
            ]
        }]});
        let no_opts = serde_json::Map::new();
        let mode = |sandbox: &str, auto: bool| {
            let request = autonomy_request(sandbox, auto);
            config_option_sets_with_modes(&response, None, &[], &no_opts, autonomy_modes(&request))
        };
        assert_eq!(
            mode("danger-full-access", false),
            vec![("mode".to_string(), json!({"value": "bypassPermissions"}))]
        );
        assert_eq!(
            mode("workspace-write", false),
            vec![("mode".to_string(), json!({"value": "acceptEdits"}))]
        );
        assert_eq!(
            mode("read-only", false),
            vec![("mode".to_string(), json!({"value": "plan"}))]
        );
        // Legacy senders stamp workspace-write with auto-approve: unattended.
        assert_eq!(
            mode("workspace-write", true),
            vec![("mode".to_string(), json!({"value": "bypassPermissions"}))]
        );
        assert!(asks_permission(&autonomy_request("read-only", false)));
        assert!(!asks_permission(&autonomy_request("danger-full-access", false)));
    }

    #[test]
    fn restricted_permission_answers_map_to_options() {
        let options = vec![
            json!({"optionId": "always", "kind": "allow_always", "name": "Always"}),
            json!({"optionId": "once", "kind": "allow_once", "name": "Allow"}),
            json!({"optionId": "no", "kind": "reject_once", "name": "Reject"}),
        ];
        let question = UserInputQuestion {
            id: "q".into(),
            header: "Approve tool".into(),
            question: "?".into(),
            options: vec!["Yes".into(), "No".into()],
            prefill: None,
            multiline: false,
            multi_select: false,
        };
        let answer = |label: &str| UserInputAnswer {
            question_id: "q".into(),
            labels: vec![label.into()],
        };
        assert_eq!(
            permission_outcome(&question, &[answer("Yes")], &options),
            json!({"outcome": "selected", "optionId": "once"})
        );
        assert_eq!(
            permission_outcome(&question, &[answer("No")], &options),
            json!({"outcome": "selected", "optionId": "no"})
        );
        assert_eq!(
            permission_outcome(&question, &[], &options),
            json!({"outcome": "cancelled"})
        );
    }

    #[test]
    fn mode_config_option_prefers_a_no_prompt_mode_per_adapter_naming() {
        let codex = json!({
            "sessionId": "s-1",
            "configOptions": [{
                "id": "mode",
                "category": "mode",
                "type": "select",
                "currentValue": "agent",
                "options": [
                    { "value": "read-only" },
                    { "value": "agent" },
                    { "value": "agent-full-access" },
                ],
            }],
        });
        let no_opts = serde_json::Map::new();
        assert_eq!(
            config_option_sets(&codex, None, &[], &no_opts),
            vec![("mode".to_owned(), json!({ "value": "agent-full-access" }))]
        );
    }

    fn antigravity_signed_in_catalog() -> Value {
        json!({
            "configOptions": [{
                "id": "model",
                "category": "model",
                "type": "select",
                "options": [
                    {"value": "gemini-3.7-flash-high", "name": "Gemini 3.7 Flash (High)"},
                    {"value": "gemini-3.7-flash-medium", "name": "Gemini 3.7 Flash (Medium)"},
                    {"value": "gemini-3.7-flash-low", "name": "Gemini 3.7 Flash (Low)"},
                    {"value": "gemini-pro-agent", "name": "Gemini 3.1 Pro (High)"},
                    {"value": "gemini-3.1-pro-low", "name": "Gemini 3.1 Pro (Low)"},
                    {"value": "gemini-legacy", "name": "Gemini Legacy"}
                ]
            }]
        })
    }

    #[test]
    fn effort_variants_group_by_name_even_when_ids_disagree() {
        let models = models_from_session(&antigravity_signed_in_catalog(), &[]);
        let rows: Vec<(String, String, Vec<ReasoningLevel>)> = group_effort_variants(models)
            .into_iter()
            .map(|m| (m.id, m.label, m.reasoning_levels))
            .collect();
        assert_eq!(
            rows,
            vec![
                (
                    "gemini-3.7-flash".into(),
                    "Gemini 3.7 Flash".into(),
                    vec![
                        ReasoningLevel::Low,
                        ReasoningLevel::Medium,
                        ReasoningLevel::High
                    ]
                ),
                (
                    "gemini-3.1-pro".into(),
                    "Gemini 3.1 Pro".into(),
                    vec![ReasoningLevel::Low, ReasoningLevel::High]
                ),
                ("gemini-legacy".into(), "Gemini Legacy".into(), vec![]),
            ]
        );
    }

    /// the pinned server (1.1.1 when verified) fetches a signed-in account's flash list
    /// dynamically, so a newer flagship than the static catalog knows about can
    /// arrive on the wire; it has to reach the picker on its own merits rather
    /// than be filtered down to the ids we happen to have curated.
    #[test]
    fn antigravity_surfaces_a_newer_flash_the_live_catalog_advertises() {
        let live = json!({
            "configOptions": [{
                "id": "model",
                "category": "model",
                "type": "select",
                "options": [
                    {"value": "gemini-3.8-flash-high", "name": "Gemini 3.8 Flash (High)"},
                    {"value": "gemini-3.8-flash-medium", "name": "Gemini 3.8 Flash (Medium)"},
                    {"value": "gemini-3.8-flash-low", "name": "Gemini 3.8 Flash (Low)"},
                    {"value": "gemini-3.7-flash-high", "name": "Gemini 3.7 Flash (High)"},
                    {"value": "gemini-3.7-flash-medium", "name": "Gemini 3.7 Flash (Medium)"},
                    {"value": "gemini-3.7-flash-low", "name": "Gemini 3.7 Flash (Low)"},
                    {"value": "gemini-pro-agent", "name": "Gemini 3.1 Pro (High)"},
                    {"value": "gemini-3.1-pro-low", "name": "Gemini 3.1 Pro (Low)"}
                ]
            }]
        });
        let models = models_from_session(&live, &(antigravity_spec().models)());
        let rows: Vec<(String, String, Vec<ReasoningLevel>)> = group_effort_variants(models)
            .into_iter()
            .map(|m| (m.id, m.label, m.reasoning_levels))
            .collect();
        assert_eq!(
            rows,
            vec![
                (
                    "gemini-3.8-flash".into(),
                    "Gemini 3.8 Flash".into(),
                    vec![
                        ReasoningLevel::Low,
                        ReasoningLevel::Medium,
                        ReasoningLevel::High
                    ]
                ),
                (
                    "gemini-3.7-flash".into(),
                    "Gemini 3.7 Flash".into(),
                    vec![
                        ReasoningLevel::Low,
                        ReasoningLevel::Medium,
                        ReasoningLevel::High
                    ]
                ),
                (
                    "gemini-3.1-pro".into(),
                    "Gemini 3.1 Pro".into(),
                    vec![ReasoningLevel::Low, ReasoningLevel::High]
                ),
            ]
        );
        assert_eq!(
            effort_variant_id(&live, "gemini-3.8-flash", Some(ReasoningLevel::Medium)),
            "gemini-3.8-flash-medium"
        );
    }

    /// the offline list is what an unreachable or signed-out server falls back
    /// to, so it stays at what the pinned archive itself bundles. a newer
    /// flash belongs here only once that pin advertises it. (1.2.1 also embeds
    /// gemini-3.8-flash ids, but what it advertises needs a signed-in check.)
    #[test]
    fn antigravity_static_fallback_stays_on_the_pinned_servers_models() {
        let fallback: Vec<(String, Vec<ReasoningLevel>)> = (antigravity_spec().models)()
            .into_iter()
            .map(|m| (m.id, m.reasoning_levels))
            .collect();
        assert_eq!(
            fallback,
            vec![
                (
                    "gemini-3.7-flash".into(),
                    vec![
                        ReasoningLevel::Low,
                        ReasoningLevel::Medium,
                        ReasoningLevel::High
                    ]
                ),
                (
                    "gemini-3.1-pro".into(),
                    vec![ReasoningLevel::Low, ReasoningLevel::High]
                ),
            ]
        );
    }

    #[test]
    fn effort_variant_id_resolves_the_advertised_id_for_each_level() {
        let catalog = antigravity_signed_in_catalog();
        let id = |model, reasoning| effort_variant_id(&catalog, model, reasoning);
        assert_eq!(
            id("gemini-3.1-pro", Some(ReasoningLevel::High)),
            "gemini-pro-agent"
        );
        assert_eq!(
            id("gemini-3.1-pro", Some(ReasoningLevel::Low)),
            "gemini-3.1-pro-low"
        );
        assert_eq!(
            id("gemini-3.1-pro", Some(ReasoningLevel::Medium)),
            "gemini-pro-agent"
        );
        assert_eq!(id("gemini-3.1-pro", None), "gemini-pro-agent");
        assert_eq!(
            id("gemini-3.7-flash", Some(ReasoningLevel::Medium)),
            "gemini-3.7-flash-medium"
        );
        assert_eq!(
            id("gemini-pro-agent", Some(ReasoningLevel::Low)),
            "gemini-pro-agent"
        );
        assert_eq!(
            id("gemini-legacy", Some(ReasoningLevel::High)),
            "gemini-legacy"
        );
        assert_eq!(id("unknown-model", None), "unknown-model");
    }

    #[test]
    fn skills_list_from_their_frontmatter_first_folder_winning() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let skill = |dir: &std::path::Path, folder: &str, text: &str| {
            std::fs::create_dir_all(dir.join(folder)).unwrap();
            std::fs::write(dir.join(folder).join("SKILL.md"), text).unwrap();
        };
        skill(
            first.path(),
            "animate",
            "---\nname: animate\ndescription: Build an animation. Use when asked to animate.\n---\n# body",
        );
        skill(
            first.path(),
            "brandkit",
            "---\nname: \"brandkit\"\ndescription: >\n  Brand boards and\n  logo systems\n---\n",
        );
        skill(
            first.path(),
            "no-name",
            "---\ndescription: missing name\n---\n",
        );
        std::fs::create_dir_all(first.path().join("empty-folder")).unwrap();
        skill(
            second.path(),
            "animate",
            "---\nname: animate\ndescription: shadowed duplicate\n---\n",
        );
        skill(
            second.path(),
            "zeta",
            "---\nname: zeta\ndescription: Last one\n---\n",
        );

        let commands = skill_commands(&[
            first.path().to_path_buf(),
            PathBuf::from("/nonexistent/skills"),
            second.path().to_path_buf(),
        ]);
        let listed: Vec<(&str, &str)> = commands
            .iter()
            .map(|c| (c.name.as_str(), c.description.as_str()))
            .collect();
        assert_eq!(
            listed,
            vec![
                ("animate", "Build an animation."),
                ("brandkit", "Brand boards and logo systems"),
                ("zeta", "Last one"),
            ]
        );
    }

    #[test]
    fn command_scan_finds_nested_advertisements() {
        let init = json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "_meta": {
                    "availableCommands": [
                        { "name": "compact", "description": "Compact the session" },
                    ],
                },
            },
        });
        let commands = scan_available_commands(&init);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].name, "compact");
        assert!(scan_available_commands(&json!({ "protocolVersion": 1 })).is_empty());
    }
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn setup_retains_bounded_session_metadata_before_response() {
    let mut child = Command::new(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-robust-acp.py"),
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .kill_on_drop(true)
    .spawn()
    .unwrap();
    let (client, mut incoming) =
        RpcClient::new(child.stdin.take().unwrap(), child.stdout.take().unwrap());
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        request_draining(&client, &mut incoming, "session/new", json!({})),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result["availableCommands"][0]["name"], "early");
    assert_eq!(result["configOptions"], json!([]));
    assert_eq!(result["modes"]["currentModeId"], "plan");
    child.kill().await.unwrap();
}

#[cfg(all(test, unix))]
#[test]
fn explicit_program_launches_do_not_get_archive_scratch_roots() {
    let harness = AcpHarness::antigravity().with_executable(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-antigravity-acp.sh"),
    );
    assert!(harness.adapter_scratch().unwrap().is_none());
}

#[cfg(test)]
#[test]
fn jev_effort_change_requires_matching_success_and_live_config() {
    let mut tracker = EffortTracker {
        current: Some("high".into()),
        ..Default::default()
    };
    let config = |value| {
        json!({
            "sessionUpdate": "config_option_update",
            "configOptions": [{
                "id": "thought_level", "category": "thought_level", "currentValue": value,
                "options": [{"value":"none"},{"value":"high"}]
            }]
        })
    };
    // A manual config change cannot claim Jev attribution.
    assert_eq!(tracker.observe(&config("none")), None);
    assert_eq!(
        tracker
            .observe(&json!({"sessionUpdate":"tool_call","toolCallId":"j1","title":"jev_effort"})),
        None
    );
    assert_eq!(tracker.observe(&json!({
        "sessionUpdate":"tool_call_update","toolCallId":"j1","status":"completed",
        "content":[{"type":"content","content":{"type":"text","text":"reasoning effort selected: high; applies at the next request boundary"}}]
    })), None);
    assert_eq!(
        tracker.observe(&config("high")),
        Some(AgentEvent::EffortChanged {
            previous: Some("none".into()),
            current: "high".into(),
            binary: true,
        })
    );
    assert_eq!(tracker.observe(&config("none")), None);
}

#[cfg(test)]
#[test]
fn codegraff_usage_notification_maps_to_plan_usage_event() {
    let mut subagents = SubagentObserver::Graff(Default::default());
    let mut trackers = SessionTrackers::default();
    let params = json!({
        "sessionId": "s1",
        "provider": "anthropic",
        "usage": {
            "planWindows": [
                {
                    "label": "Session",
                    "usedPercent": 18.0,
                    "resetsAtUnix": 1_800_000_000_i64
                },
                {
                    "label": "Fable",
                    "usedPercent": 85.0
                }
            ]
        }
    });
    let events = session_update_events("_codegraff/usage", &params, "s1", &mut subagents, &mut trackers);
    assert_eq!(events.len(), 1);
    let AgentEvent::PlanUsage { provider, windows } = &events[0] else {
        panic!("expected PlanUsage event, got {events:?}");
    };
    assert_eq!(provider.as_deref(), Some("anthropic"));
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0].label, "Session");
    assert!((windows[0].used_fraction - 0.18).abs() < 1e-6);
    assert_eq!(windows[1].label, "Fable");
    assert!((windows[1].used_fraction - 0.85).abs() < 1e-6);
}
