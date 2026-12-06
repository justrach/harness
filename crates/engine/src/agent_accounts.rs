//! AgentAccounts — the Claude Code / Codex / Cursor logins on this device
//! (feature-inventory §3.7 "Agent accounts"; port of harness's `agent-accounts.ts`).
//!
//! Each provider stores exactly one live login:
//!
//! - **Claude Code** — credentials in `~/.claude/.credentials.json`
//!   (`$CLAUDE_CONFIG_DIR` relocates the dir) or, on macOS, the Keychain item
//!   `Claude Code-credentials`; the account identity (`oauthAccount`, `userID`)
//!   lives in `~/.claude.json`.
//! - **Codex** — `$CODEX_HOME/auth.json` (default `~/.codex`): a ChatGPT OAuth
//!   token set (identity inside the `id_token` JWT) or a raw API key.
//! - **Cursor** — `~/.cursor/sdk/auth.json`: the Cursor SDK's credential store
//!   (`StoredSdkCredentials`) holding the named, expiring user API key its
//!   browser login mints. Deliberately SEPARATE from `cursor-agent login`'s
//!   whole-account session tokens, which harness never reads.
//!
//! Claude-swap mechanics:
//!
//! 1. **Detect** the live login of each CLI and auto-snapshot it into a slot
//!    under `{data_dir}/agent-accounts/{harness}/{slotId}.json` — the current
//!    session is always backed up before any swap, and refreshed tokens stay
//!    current.
//! 2. **Swap** (`activate`): overwrite the CLI's credential store (and, for
//!    Claude, merge the identity back into `~/.claude.json`) with a saved slot.
//!    Claude's credential blob is overloaded: `claudeAiOauth` is per-account,
//!    but sibling keys such as `mcpOAuth` are machine-shared MCP/plugin tokens.
//!    Activate splices those live shared fields onto the target login so a
//!    switch does not force every MCP server to re-auth.
//! 3. **Add** (`start_login`…): drive an OAuth flow for a NEW account without
//!    touching the live one. Claude uses the public PKCE code flow (paste-code);
//!    Codex spawns `codex login` against a throwaway `CODEX_HOME` and polls
//!    until its loopback callback lands.
//!
//! Usage probes: all three providers expose the rate-limit view their own CLIs render
//! (`/usage` in Claude Code, `/status` in Codex; Cursor's key has no quota view,
//! so the probe exchanges it for a dashboard session and reads the
//! `GetCurrentPeriodUsage` call the Cursor app itself makes). Unlike harness (fetch on every
//! list, 60s cache), native only hits the network when `force_usage` is set —
//! the default list stays offline-fast and deterministic; the UI passes
//! `forceUsage` on page mount/refresh. Cached results (60s TTL) are served to
//! non-forced lists in between.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64_URL;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use harness_proto::{
    AgentAccount, AgentAccountWarning, AgentAccountsSnapshot, AgentAuthKind, AgentLoginMode,
    AgentLoginPoll, AgentLoginStart, AgentLoginStatus, AgentUsageWindow, CHATGPT_PLAN_CONFIRMATION,
    CHATGPT_PLAN_OFF, GraffLoginProvider, HarnessId,
};

use crate::graff_logins;
use crate::repos::home_dir;
use crate::{EngineError, new_id, now_ms};

// Claude Code's public OAuth client (the one the CLI itself uses for the manual
// "paste the code" flow — no secret involved, PKCE carries the proof).
const CLAUDE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const CLAUDE_REDIRECT: &str = "https://console.anthropic.com/oauth/code/callback";
const CLAUDE_SCOPES: &str = "org:create_api_key user:profile user:inference";
const CLAUDE_TOKEN_URL: &str = "https://console.anthropic.com/v1/oauth/token";
pub(crate) const CLAUDE_PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";
pub(crate) const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
pub(crate) const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
/// The Cursor dashboard's current-period usage RPC (Connect-style POST).
const CURSOR_CURRENT_PERIOD_USAGE: &str = "aiserver.v1.DashboardService/GetCurrentPeriodUsage";
const CURSOR_DEFAULT_BACKEND: &str = "https://api2.cursor.sh";

#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";

// Tests point Claude's OAuth endpoints at a local server (never Anthropic).
// Per thread, like the fake `security`: a `#[tokio::test]` runs on one thread.
#[cfg(test)]
thread_local! {
    static CLAUDE_ENDPOINT_OVERRIDE: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) fn claude_endpoint(url: &'static str) -> String {
    #[cfg(test)]
    if let Some(base) = CLAUDE_ENDPOINT_OVERRIDE.with(|base| base.borrow().clone()) {
        let path = url.splitn(4, '/').nth(3).unwrap_or_default();
        return format!("{base}/{path}");
    }
    url.to_string()
}

/// Claude Code stores these next to `claudeAiOauth` in the same credential
/// blob, but they are machine-shared (MCP server OAuth, plugin secrets) and
/// rotate independently of any account slot. On activate the live copies win.
const CLAUDE_SHARED_CREDENTIAL_KEYS: &[&str] = &[
    "mcpOAuth",
    "mcpOAuthClientConfig",
    "mcpXaaIdp",
    "mcpXaaIdpConfig",
    "pluginSecrets",
];

pub(crate) const USAGE_TTL: Duration = Duration::from_secs(60);
/// An abandoned login flow (dialog dismissed without Cancel) is reaped past this.
const FLOW_TTL: Duration = Duration::from_secs(15 * 60);
/// How long a relayed sign-in may take to finish once its redirect reaches
/// graff: the code exchange, registration and plan check. Inside the
/// forwarding deadline for CompleteAgentLogin.
const RELAY_FINISH_WAIT: Duration = Duration::from_secs(90);
const HTTP_TIMEOUT: Duration = Duration::from_secs(8);

/// Filesystem knobs — env-resolved in production ([`AgentAccountsConfig::detect`]),
/// explicit in tests.
#[derive(Debug, Clone)]
pub struct AgentAccountsConfig {
    /// Engine data dir; slots live under `{data_dir}/agent-accounts/`.
    pub data_dir: PathBuf,
    /// Claude config dir (`$CLAUDE_CONFIG_DIR` or `~/.claude`) — holds `.credentials.json`.
    pub claude_config_dir: PathBuf,
    /// Claude identity file (`~/.claude.json`, or `$CLAUDE_CONFIG_DIR/.claude.json`).
    pub claude_config_file: PathBuf,
    /// Codex home (`$CODEX_HOME` or `~/.codex`) — holds `auth.json`.
    pub codex_home: PathBuf,
    /// The Cursor SDK's credential store (`~/.cursor/sdk/auth.json`): the
    /// named, expiring API key minted by its browser login. SEPARATE from
    /// `cursor-agent login`'s session tokens — deliberately never read.
    pub cursor_sdk_auth_file: PathBuf,
    /// The home dir graff's own sign-ins live under (`~/.xai`, `~/.kimi`,
    /// `~/.zai`), and the home its login child runs with.
    pub graff_home: PathBuf,
}

impl AgentAccountsConfig {
    /// Production resolution: `CLAUDE_CONFIG_DIR` relocates both the Claude config
    /// json and the credentials file; `CODEX_HOME` relocates the Codex auth file.
    pub fn detect(data_dir: &Path) -> Self {
        let env_dir = |name: &str| {
            std::env::var_os(name)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        };
        let claude_dir = env_dir("CLAUDE_CONFIG_DIR");
        let claude_config_file = match &claude_dir {
            Some(dir) => dir.join(".claude.json"),
            None => home_dir().join(".claude.json"),
        };
        Self {
            data_dir: data_dir.to_path_buf(),
            claude_config_dir: claude_dir.unwrap_or_else(|| home_dir().join(".claude")),
            claude_config_file,
            codex_home: env_dir("CODEX_HOME").unwrap_or_else(|| home_dir().join(".codex")),
            cursor_sdk_auth_file: home_dir().join(".cursor").join("sdk").join("auth.json"),
            graff_home: home_dir(),
        }
    }

    fn claude_creds_file(&self) -> PathBuf {
        self.claude_config_dir.join(".credentials.json")
    }

    fn codex_auth_file(&self) -> PathBuf {
        self.codex_home.join("auth.json")
    }

    fn root_dir(&self) -> PathBuf {
        self.data_dir.join("agent-accounts")
    }
}

// ── slot storage ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SlotProfile {
    email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    organization: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plan: Option<String>,
    auth_kind: AgentAuthKind,
}

/// One saved login (`{slotId}.json`), same field surface as harness's slot files.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Slot {
    id: String,
    harness: HarnessId,
    /// The provider-side identity the slot is keyed by (account uuid/email).
    account_key: String,
    profile: SlotProfile,
    /// Claude: the `.credentials.json`/Keychain payload. Codex: `auth.json`.
    credentials: serde_json::Value,
    /// Claude only: `{oauthAccount, userID}` merged into `~/.claude.json` on swap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claude_config: Option<serde_json::Value>,
    saved_at: i64,
    /// First time this account was saved — the STABLE sort key, so switching the
    /// active account (which re-snapshots and bumps `saved_at`) never reorders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_at: Option<i64>,
}

/// A live detection result (before it's persisted into a slot).
#[derive(Debug, Clone)]
struct Detected {
    account_key: String,
    profile: SlotProfile,
    /// `None` ⇒ we know a login exists but couldn't read the secret.
    credentials: Option<serde_json::Value>,
    claude_config: Option<serde_json::Value>,
}

// ── login flows ─────────────────────────────────────────────────────────────

enum LoginFlow {
    Claude {
        verifier: String,
        started_at: Instant,
        /// Started by graff's Claude Agent sign-in because Claude Code had no
        /// login: once this one lands, `graff login claude-agent` runs again.
        then_graff: bool,
    },
    /// A spawned login child polled to completion: `codex login` against a
    /// throwaway `CODEX_HOME`, or the cursor shim's login mode minting into a
    /// throwaway store file. Either way the LIVE login is never touched;
    /// completion is the credential file appearing under `home`.
    Spawned {
        harness: HarnessId,
        /// Only explicit reauthentication replaces the live Codex login.
        reauthenticate: bool,
        /// The login child; monitored (try_wait) + killable from cancel.
        child: Arc<Mutex<Option<harness_adapters::process::Child>>>,
        /// Throwaway credential dir, reclaimed on cancel/completion.
        home: PathBuf,
        started_at: Instant,
        output: Arc<Mutex<String>>,
        /// `Some(code)` once the child exited (`None` code = killed by signal).
        exit: Arc<Mutex<Option<Option<i32>>>>,
    },
    /// a sign-in the engine drives itself (antigravity's acp `authenticate`);
    /// the task reports the browser url and its outcome through `state`.
    Task {
        harness: HarnessId,
        started_at: Instant,
        state: Arc<Mutex<TaskLoginState>>,
        /// aborting drops the sign-in future, which kills its agent child.
        handle: tokio::task::JoinHandle<()>,
    },
    /// `graff login <provider>` against the real home. graff writes the
    /// credential itself, atomically and only on success, so cancelling or a
    /// failed sign-in leaves the current login alone. Finished means the child
    /// exited AND the credential changed (or graff printed its `✓` line):
    /// graff exits 0 even when it refuses.
    Graff {
        provider: String,
        child: Arc<Mutex<Option<harness_adapters::process::Child>>>,
        started_at: Instant,
        output: Arc<Mutex<String>>,
        exit: Arc<Mutex<Option<Option<i32>>>>,
        /// The credential's stamp when the login started.
        before: Option<SystemTime>,
        /// ChatGPT: graff had not registered in the account yet, so this
        /// sign-in is the first (and shows the one-time plan confirmation).
        first_registration: bool,
        /// A ChatGPT sign-in being finished on another device: the only
        /// callback the host will deliver for it.
        relay: Option<graff_logins::ChatgptRelay>,
        /// Anthropic Console: `ant auth login` (run by graff) ends with the
        /// user pasting a code; it is written here.
        stdin: Arc<Mutex<Option<harness_adapters::process::ChildStdin>>>,
    },
}

#[derive(Default)]
struct TaskLoginState {
    url: Option<String>,
    message: Option<String>,
    outcome: Option<Result<(), String>>,
}

impl LoginFlow {
    fn started_at(&self) -> Instant {
        match self {
            LoginFlow::Claude { started_at, .. }
            | LoginFlow::Spawned { started_at, .. }
            | LoginFlow::Task { started_at, .. }
            | LoginFlow::Graff { started_at, .. } => *started_at,
        }
    }

    /// Still waiting on the user: the child has not exited, or the task has no outcome yet.
    fn pending(&self) -> bool {
        match self {
            LoginFlow::Claude { .. } => true,
            LoginFlow::Spawned { exit, .. } | LoginFlow::Graff { exit, .. } => lock(exit).is_none(),
            LoginFlow::Task { state, .. } => lock(state).outcome.is_none(),
        }
    }
}

// ── service ─────────────────────────────────────────────────────────────────

/// Cached usage probe result: the windows (or a remembered miss) + fetch time.
pub(crate) type CachedUsage = (Option<UsageSnapshot>, Instant);

/// One live usage probe: rate-limit windows plus the plan label the provider
/// reported alongside them (Codex's usage endpoint carries a live `plan_type`,
/// which supersedes the login-time JWT claim — plan changes show up here
/// without a re-login). Claude's usage endpoint has no plan field.
#[derive(Clone, Default)]
pub(crate) struct UsageSnapshot {
    pub(crate) windows: Vec<AgentUsageWindow>,
    pub(crate) plan_label: Option<String>,
    pub(crate) prepaid_cents: Option<i64>,
    pub(crate) reset_credits: Option<f64>,
    pub(crate) account: Option<String>,
    pub(crate) display_name: Option<String>,
    pub(crate) organization: Option<String>,
}

struct Inner {
    config: AgentAccountsConfig,
    http: reqwest::Client,
    /// Serializes operations that inspect and then mutate live credential
    /// stores and slots. Without it a concurrent list can snapshot stale
    /// credentials over a freshly signed-in slot, or a switch can race a
    /// removal and sign the wrong live account out.
    ops: tokio::sync::Mutex<()>,
    flows: Mutex<HashMap<String, LoginFlow>>,
    /// Explicit recoveries in progress, one per route and account on this execution host
    /// ([`reauth_route`]): a second viewer (another chat, the phone) attaches to the approval
    /// already waiting instead of starting another and cancelling the first.
    reauth_starts: Mutex<HashMap<String, AgentLoginStart>>,
    /// `"{harness}:{accountKey}"` → cached usage windows.
    usage_cache: Mutex<HashMap<String, CachedUsage>>,
    /// Slots with a token refresh in flight — a second refresh of the same
    /// (commonly single-use) refresh token would revoke the family.
    inflight_refreshes: Mutex<std::collections::HashSet<String>>,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone)]
pub struct AgentAccounts {
    inner: Arc<Inner>,
}

impl AgentAccounts {
    pub fn new(config: AgentAccountsConfig) -> Self {
        // Startup sweep: a previous process that crashed mid-login leaves
        // `.login-<uuid>` throwaway CODEX_HOME dirs — each may hold live OAuth
        // tokens — with no owner to clean them. Reclaim them at boot.
        let root = config.root_dir();
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with(".login-") {
                    let _ = std::fs::remove_dir_all(entry.path());
                }
            }
        }
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            inner: Arc::new(Inner {
                config,
                http,
                ops: tokio::sync::Mutex::new(()),
                flows: Mutex::new(HashMap::new()),
                reauth_starts: Mutex::new(HashMap::new()),
                usage_cache: Mutex::new(HashMap::new()),
                inflight_refreshes: Mutex::new(std::collections::HashSet::new()),
            }),
        }
    }

    // ── list ────────────────────────────────────────────────────────────────

    /// Detect both CLIs, auto-snapshot the live logins, and assemble the view.
    pub async fn list(&self, force_usage: bool) -> Result<AgentAccountsSnapshot, EngineError> {
        let _ops = self.inner.ops.lock().await;
        self.list_locked(force_usage).await
    }

    /// Caller holds [`Inner::ops`].
    async fn list_locked(&self, force_usage: bool) -> Result<AgentAccountsSnapshot, EngineError> {
        if force_usage {
            lock(&self.inner.usage_cache).clear();
        }
        let mut warnings: Vec<AgentAccountWarning> = Vec::new();
        let mut active_keys: HashMap<HarnessId, String> = HashMap::new();
        let mut unreadable: HashMap<HarnessId, Detected> = HashMap::new();

        let (claude, claude_warning) = self.detect_claude().await;
        if let Some(message) = claude_warning {
            warnings.push(AgentAccountWarning {
                harness: HarnessId::ClaudeCode,
                message,
            });
        }
        let live_claude = claude.clone();
        if let Some(detected) = claude {
            active_keys.insert(HarnessId::ClaudeCode, detected.account_key.clone());
            if detected.credentials.is_some() {
                self.snapshot_detected(HarnessId::ClaudeCode, &detected)?;
            } else {
                unreadable.insert(HarnessId::ClaudeCode, detected);
            }
        }
        if let Some(detected) = self.detect_codex() {
            active_keys.insert(HarnessId::Codex, detected.account_key.clone());
            self.snapshot_detected(HarnessId::Codex, &detected)?;
        }
        if let Some(detected) = self.detect_cursor() {
            active_keys.insert(HarnessId::Cursor, detected.account_key.clone());
            self.snapshot_detected(HarnessId::Cursor, &detected)?;
            // The SDK's minted keys expire (90-day default) — an expired live
            // key fails every run with an auth error, so say so up front.
            if !self.cursor_live_usable() {
                warnings.push(AgentAccountWarning {
                    harness: HarnessId::Cursor,
                    message: "The connected Cursor login's API key has expired — connect again."
                        .into(),
                });
            }
        }

        // Stable presentation order: provider, then slot creation order (never
        // active-first — switching must not reshuffle the cards).
        let mut accounts: Vec<AgentAccount> = Vec::new();
        for harness in [HarnessId::ClaudeCode, HarnessId::Codex, HarnessId::Cursor] {
            let active_key = active_keys.get(&harness).cloned();
            let slots = self.read_slots(harness);
            for slot in &slots {
                let active = active_key.as_deref() == Some(slot.account_key.as_str());
                let may_refresh = harness == HarnessId::ClaudeCode
                    && may_refresh_claude_slot(slot, live_claude.as_ref());
                let usage = self
                    .usage_for(harness, slot, may_refresh, force_usage)
                    .await;
                accounts.push(AgentAccount {
                    id: slot.id.clone(),
                    harness,
                    email: Some(slot.profile.email.clone()),
                    // A live plan from the usage probe (Codex `plan_type`)
                    // supersedes the login-time snapshot; fall back to the
                    // snapshot when the probe wasn't forced or failed.
                    plan_label: usage
                        .as_ref()
                        .and_then(|usage| usage.plan_label.clone())
                        .or_else(|| slot.profile.plan.clone()),
                    active,
                    usage_windows: usage.map(|usage| usage.windows).unwrap_or_default(),
                    display_name: slot.profile.display_name.clone(),
                    organization: slot.profile.organization.clone(),
                    auth_kind: Some(slot.profile.auth_kind),
                    switchable: true,
                    saved_at: Some(slot.saved_at),
                });
            }
            // A live login whose credentials we couldn't read has no slot — still
            // show it (active, but not re-activatable until the Keychain relents).
            if let Some(u) = unreadable.get(&harness)
                && !slots.iter().any(|s| s.account_key == u.account_key)
            {
                accounts.push(AgentAccount {
                    id: slot_id_for(harness, &u.account_key),
                    harness,
                    email: Some(u.profile.email.clone()),
                    plan_label: u.profile.plan.clone(),
                    active: true,
                    usage_windows: Vec::new(),
                    display_name: u.profile.display_name.clone(),
                    organization: u.profile.organization.clone(),
                    auth_kind: Some(u.profile.auth_kind),
                    switchable: false,
                    saved_at: None,
                });
            }
        }
        Ok(AgentAccountsSnapshot { accounts, warnings })
    }

    // ── swap ────────────────────────────────────────────────────────────────

    /// Swap the CLI's live login to a saved slot. Detection runs first, so the
    /// CURRENT login is snapshotted into its slot before being overwritten (the
    /// claude-swap trick — a swap never strands the session it replaces).
    pub async fn activate(
        &self,
        harness: HarnessId,
        account_id: &str,
    ) -> Result<AgentAccountsSnapshot, EngineError> {
        let _ops = self.inner.ops.lock().await;
        self.list_locked(false).await?;
        let slot = self
            .read_slots(harness)
            .into_iter()
            .find(|s| s.id == account_id)
            .ok_or_else(|| {
                EngineError::Other(
                    "That saved login no longer exists — refresh and try again.".into(),
                )
            })?;
        match harness {
            HarnessId::ClaudeCode => self.activate_claude(&slot).await?,
            HarnessId::Codex => self.activate_codex(&slot)?,
            HarnessId::Cursor => self.write_cursor_auth(&slot.credentials)?,
            other => {
                return Err(EngineError::Other(format!(
                    "agent accounts are not supported for {other:?}"
                )));
            }
        }
        self.list_locked(false).await
    }

    async fn activate_claude(&self, slot: &Slot) -> Result<(), EngineError> {
        // Slot owns the account login; live owns MCP/plugin OAuth that lives in
        // the same blob. A wholesale replace would restore stale (or empty)
        // mcpOAuth from the target snapshot and force every MCP to re-auth.
        let (live, _) = self.read_claude_credentials().await;
        let credentials = compose_claude_credentials(&slot.credentials, live.as_ref());
        self.write_claude_credentials(&credentials).await?;
        // Merge the identity back into ~/.claude.json — everything else (caches,
        // project history, onboarding flags, mcpServers) is left untouched, which
        // is all Claude Code needs to treat this as a fresh login.
        //
        // GUARD the merge: a parse failure on an EXISTING file means "don't touch
        // it", not "start fresh" — writing only our identity fields would destroy
        // the user's entire Claude config. Only a missing file may start from {}.
        let file = &self.inner.config.claude_config_file;
        let cfg = read_json(file);
        if cfg.is_none() && file.exists() {
            return Err(EngineError::Other(
                "~/.claude.json exists but could not be parsed — not switching to avoid wiping \
                 it. Fix or remove the file and try again."
                    .into(),
            ));
        }
        let mut merged = cfg.unwrap_or_else(|| serde_json::json!({}));
        let map = merged.as_object_mut().ok_or_else(|| {
            EngineError::Other("~/.claude.json is not a JSON object — not switching.".into())
        })?;
        let (oauth_account, user_id) = match &slot.claude_config {
            Some(cc) => (cc.get("oauthAccount").cloned(), cc.get("userID").cloned()),
            None => (None, None),
        };
        map.insert(
            "oauthAccount".into(),
            oauth_account.unwrap_or_else(|| {
                serde_json::json!({
                    "accountUuid": slot.account_key,
                    "emailAddress": slot.profile.email,
                    "organizationName": slot.profile.organization,
                    "displayName": slot.profile.display_name,
                })
            }),
        );
        match user_id.filter(|v| v.is_string()) {
            Some(user_id) => {
                map.insert("userID".into(), user_id);
            }
            None => {
                map.remove("userID");
            }
        }
        // Atomic: Claude Code rewrites this file frequently — a torn write from
        // our side must never be readable as "empty config".
        write_file_atomic(file, merged.to_string().as_bytes(), false)
    }

    fn activate_codex(&self, slot: &Slot) -> Result<(), EngineError> {
        std::fs::create_dir_all(&self.inner.config.codex_home)?;
        let json = serde_json::to_string_pretty(&slot.credentials)
            .map_err(|e| EngineError::Other(format!("serialize codex auth: {e}")))?;
        write_file_atomic(&self.inner.config.codex_auth_file(), json.as_bytes(), true)
    }

    // ── forget ──────────────────────────────────────────────────────────────

    pub async fn forget(
        &self,
        harness: HarnessId,
        account_id: &str,
    ) -> Result<AgentAccountsSnapshot, EngineError> {
        // Reject anything that isn't a slot id (16 lowercase hex) BEFORE touching
        // the filesystem: `account_id` is a raw RPC string that becomes a path,
        // so a crafted id (`../../…`) must never reach `remove_file`.
        if account_id.len() != 16
            || !account_id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(EngineError::Other("Unknown account.".into()));
        }
        let _ops = self.inner.ops.lock().await;
        let snapshot = self.list_locked(false).await?;
        let active = snapshot
            .accounts
            .iter()
            .any(|a| a.harness == harness && a.id == account_id && a.active);
        if active {
            // Removing the live login signs the CLI out: dropping only the
            // slot would re-detect (and re-snapshot) it on the next list, and
            // the only account must stay removable.
            let changed = || {
                EngineError::Other(
                    "The live login changed while it was being removed — refresh and try again."
                        .into(),
                )
            };
            let expected = self.live_account_key(harness).ok_or_else(changed)?;
            if slot_id_for(harness, &expected) != account_id {
                return Err(changed());
            }
            self.sign_out(harness, &expected).await?;
        }
        let file = self.slots_dir(harness)?.join(format!("{account_id}.json"));
        if file.exists() {
            std::fs::remove_file(&file)?;
        }
        self.list_locked(false).await
    }

    /// The live login's account key, from the identity alone (no secret read).
    fn live_account_key(&self, harness: HarnessId) -> Option<String> {
        match harness {
            HarnessId::ClaudeCode => {
                let cfg = read_json(&self.inner.config.claude_config_file)?;
                let oauth = cfg.get("oauthAccount")?;
                str_field(oauth, "accountUuid").or_else(|| str_field(oauth, "emailAddress"))
            }
            HarnessId::Codex => self.detect_codex().map(|d| d.account_key),
            HarnessId::Cursor => self.detect_cursor().map(|d| d.account_key),
            _ => None,
        }
    }

    /// A fresh sign-in replaces the live login when it IS the live account (a
    /// re-login — otherwise the next list would snapshot the old, possibly
    /// revoked, live tokens straight back over the fresh slot) or when there
    /// is no live login at all (nothing to strand; "add" must mean "works").
    /// Any other live login stays untouched — switching remains explicit.
    /// Caller holds [`Inner::ops`].
    async fn adopt_if_live(&self, slot: &Slot) -> Result<(), EngineError> {
        let live = self.live_account_key(slot.harness);
        let usable = match slot.harness {
            HarnessId::Cursor => self.cursor_live_usable(),
            _ => live.is_some(),
        };
        if usable && live.as_deref() != Some(slot.account_key.as_str()) {
            return Ok(());
        }
        match slot.harness {
            HarnessId::ClaudeCode => self.activate_claude(slot).await?,
            HarnessId::Codex => self.activate_codex(slot)?,
            HarnessId::Cursor => self.write_cursor_auth(&slot.credentials)?,
            _ => {}
        }
        Ok(())
    }

    /// Sign the CLI's live login out, so removing its slot sticks. Refuses if
    /// the live login is no longer the one being removed. Caller holds
    /// [`Inner::ops`].
    async fn sign_out(
        &self,
        harness: HarnessId,
        expected_account_key: &str,
    ) -> Result<(), EngineError> {
        let changed = || {
            EngineError::Other(
                "The live login changed while it was being removed — refresh and try again.".into(),
            )
        };
        if self.live_account_key(harness).as_deref() != Some(expected_account_key) {
            return Err(changed());
        }
        match harness {
            HarnessId::ClaudeCode => {
                let (live, warning) = self.read_claude_credentials().await;
                if self.live_account_key(harness).as_deref() != Some(expected_account_key) {
                    return Err(changed());
                }
                if let Some(mut credentials) = live {
                    // Only the account login goes — machine-shared MCP/plugin
                    // OAuth in the same blob stays.
                    if let Some(map) = credentials.as_object_mut() {
                        map.remove("claudeAiOauth");
                    }
                    self.write_claude_credentials(&credentials).await?;
                } else if let Some(warning) = warning {
                    return Err(EngineError::Other(format!(
                        "Couldn't sign Claude out: {warning}"
                    )));
                }
                let file = &self.inner.config.claude_config_file;
                if let Some(mut cfg) = read_json(file)
                    && let Some(map) = cfg.as_object_mut()
                    && map.remove("oauthAccount").is_some()
                {
                    write_file_atomic(file, cfg.to_string().as_bytes(), false)?;
                }
            }
            HarnessId::Codex => remove_if_exists(&self.inner.config.codex_auth_file())?,
            HarnessId::Cursor => remove_if_exists(&self.inner.config.cursor_sdk_auth_file)?,
            _ => {
                return Err(EngineError::Other(
                    "That's the live login — it can't be removed here.".into(),
                ));
            }
        }
        Ok(())
    }

    // ── add-account OAuth flows ─────────────────────────────────────────────

    pub async fn start_login(&self, harness: HarnessId) -> Result<AgentLoginStart, EngineError> {
        self.sweep_flows();
        match harness {
            HarnessId::ClaudeCode => Ok(self.start_claude_login()),
            HarnessId::Codex => self.start_codex_login(false, false).await,
            HarnessId::Cursor => self.start_cursor_login().await,
            HarnessId::Antigravity => Ok(self.start_antigravity_login()),
            other => Err(EngineError::Other(format!(
                "agent logins are not supported for {other:?}"
            ))),
        }
    }

    fn start_claude_login(&self) -> AgentLoginStart {
        self.start_claude_login_then(false)
    }

    fn start_claude_login_then(&self, then_graff: bool) -> AgentLoginStart {
        let login_id = new_id();
        // PKCE: 32 random bytes (two v4 uuids) as the verifier, S256 challenge.
        let raw: Vec<u8> = uuid::Uuid::new_v4()
            .as_bytes()
            .iter()
            .chain(uuid::Uuid::new_v4().as_bytes())
            .copied()
            .collect();
        let verifier = BASE64_URL.encode(&raw);
        let challenge = BASE64_URL.encode(Sha256::digest(verifier.as_bytes()));
        let url = format!(
            "https://claude.ai/oauth/authorize?code=true&client_id={CLAUDE_CLIENT_ID}\
             &response_type=code&redirect_uri={}&scope={}&code_challenge={challenge}\
             &code_challenge_method=S256&state={verifier}",
            urlencode(CLAUDE_REDIRECT),
            urlencode(CLAUDE_SCOPES),
        );
        lock(&self.inner.flows).insert(
            login_id.clone(),
            LoginFlow::Claude {
                verifier,
                started_at: Instant::now(),
                then_graff,
            },
        );
        AgentLoginStart {
            login_id,
            url,
            mode: AgentLoginMode::PasteCode,
            code: None,
        }
    }

    /// Supersede — and reap — any pending spawned flow for `harness` (codex:
    /// `codex login` binds a fixed loopback OAuth port, so a lingering flow
    /// makes every retry exit on EADDRINUSE; cursor: one flow is simply the
    /// sane state).
    fn reap_spawned_flows(&self, harness: HarnessId) {
        let stale: Vec<String> = lock(&self.inner.flows)
            .iter()
            .filter(|(_, f)| {
                matches!(
                    f,
                    LoginFlow::Spawned { harness: h, .. } | LoginFlow::Task { harness: h, .. }
                        if *h == harness
                )
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.cancel_login(&id);
        }
    }

    pub async fn start_codex_reauth(
        &self,
        device_auth: bool,
    ) -> Result<AgentLoginStart, EngineError> {
        let account = self
            .detect_codex()
            .map(|d| d.account_key)
            .unwrap_or_default();
        let route = reauth_route("codex", device_auth, &account);
        if let Some(start) = self.pending_reauth(&route) {
            return Ok(start);
        }
        // Preserve the existing live account before an approved recovery replaces it.
        self.list(false).await?;
        let start = self.start_codex_login(true, device_auth).await?;
        lock(&self.inner.reauth_starts).insert(route, start.clone());
        Ok(start)
    }

    /// Explicit recovery of a graff provider's sign-in (the ChatGPT route): attaches to a recovery
    /// already waiting on this host, else starts one. An ordinary sign-in from Accounts still
    /// supersedes ([`Self::start_graff_login`]). `relay_browser` finishes the ChatGPT sign-in on
    /// the device that asked (a phone), instead of in the host's browser.
    pub async fn start_graff_reauth(
        &self,
        provider: &str,
        relay_browser: bool,
    ) -> Result<AgentLoginStart, EngineError> {
        // graff keeps one registration per provider per home, so the provider names the account.
        let route = reauth_route("graff", relay_browser, provider);
        if let Some(start) = self.pending_reauth(&route) {
            return Ok(start);
        }
        let start = self.start_graff_login_with(provider, relay_browser).await?;
        lock(&self.inner.reauth_starts).insert(route, start.clone());
        Ok(start)
    }

    /// The recovery already waiting for `route`, if its flow is still pending. A finished,
    /// cancelled or expired flow drops out, so the next demand starts a fresh one.
    fn pending_reauth(&self, route: &str) -> Option<AgentLoginStart> {
        self.sweep_flows();
        let start = lock(&self.inner.reauth_starts).get(route).cloned()?;
        let pending = lock(&self.inner.flows)
            .get(&start.login_id)
            .is_some_and(LoginFlow::pending);
        if pending {
            Some(start)
        } else {
            lock(&self.inner.reauth_starts).remove(route);
            None
        }
    }

    async fn start_codex_login(
        &self,
        reauthenticate: bool,
        device_auth: bool,
    ) -> Result<AgentLoginStart, EngineError> {
        self.reap_spawned_flows(HarnessId::Codex);
        let login_id = new_id();
        // A throwaway CODEX_HOME isolates the new login completely — the live
        // ~/.codex session is never touched until the user explicitly switches.
        let home = self
            .inner
            .config
            .root_dir()
            .join(format!(".login-{login_id}"));
        std::fs::create_dir_all(&home)?;
        // Resolve through the harness itself (`CODEX_EXECUTABLE`, PATH, the
        // login-shell snapshot, install dirs — the Windows npm payload
        // included) and compose the same child PATH a chat run gets, so
        // account login never diverges from what the harness can launch.
        let mut command = match harness_adapters::codex::login_command(&home) {
            Ok(command) => command,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&home);
                return Err(EngineError::Other(match err {
                    harness_adapters::HarnessError::NotInstalled(hint) => {
                        format!(
                            "The `codex` CLI was not found on this device — install it first. ({hint})"
                        )
                    }
                    other => format!("Could not resolve the codex CLI for login: {other}"),
                }));
            }
        };
        command
            .stdin(harness_adapters::process::Stdio::null())
            .stdout(harness_adapters::process::Stdio::piped())
            .stderr(harness_adapters::process::Stdio::piped());
        if device_auth {
            command.arg("--device-auth");
        }
        // The CLI opens the authorization tab itself (via the `webbrowser`
        // crate) AND the app opens the page when this start reply lands —
        // users got TWO identical auth.openai.com tabs. `webbrowser` prefers
        // $BROWSER over xdg-open, so a no-op script there keeps the CLI's
        // open quiet; a failed open is advisory to `codex login` (it prints
        // the URL and keeps serving the loopback callback either way).
        #[cfg(unix)]
        if !reauthenticate
            && let Some(noop_browser) = ensure_noop_browser(&self.inner.config.root_dir())
        {
            command.env("BROWSER", noop_browser);
        }
        let child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&home);
                return Err(EngineError::Other(
                    if err.kind() == std::io::ErrorKind::NotFound {
                        "The `codex` CLI was not found on this device — install it first.".into()
                    } else {
                        format!("Could not start codex login: {err}")
                    },
                ));
            }
        };

        // codex prints the authorize URL (to stderr as of 0.142 — scan both
        // streams); grab it so the app can open the single authorization tab
        // (the CLI's own browser-open is suppressed via BROWSER above).
        let (child, output, exit) = wire_login_child(child);
        lock(&self.inner.flows).insert(
            login_id.clone(),
            LoginFlow::Spawned {
                harness: HarnessId::Codex,
                reauthenticate,
                child,
                home,
                started_at: Instant::now(),
                output: output.clone(),
                exit: exit.clone(),
            },
        );
        if device_auth {
            return self
                .await_device_login(&login_id, &output, &exit, crate::device_login::codex_prompt)
                .await;
        }
        let url = if reauthenticate {
            String::new()
        } else {
            await_login_url(&output, &exit, scan_openai_url).await
        };
        Ok(AgentLoginStart {
            login_id,
            url,
            mode: if reauthenticate {
                AgentLoginMode::HostBrowser
            } else {
                AgentLoginMode::Browser
            },
            code: None,
        })
    }

    async fn await_device_login(
        &self,
        login_id: &str,
        output: &Arc<Mutex<String>>,
        exit: &Arc<Mutex<Option<Option<i32>>>>,
        parse: fn(&str, &str) -> Option<AgentLoginStart>,
    ) -> Result<AgentLoginStart, EngineError> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(start) = parse(login_id, &lock(output)) {
                return Ok(start);
            }
            if lock(exit).is_some() || Instant::now() > deadline {
                self.cancel_login(login_id);
                return Err(EngineError::Other(
                    "Device sign-in did not start. Update the agent CLI and enable device-code login in your ChatGPT security settings, then try again.".into(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// antigravity: the acp server's own google sign-in, run when the agent is
    /// turned on rather than mid-chat. the start replies at once because a
    /// first sign-in downloads a large server; polls carry the browser url
    /// once the server prints it.
    fn start_antigravity_login(&self) -> AgentLoginStart {
        self.reap_spawned_flows(HarnessId::Antigravity);
        let login_id = new_id();
        let state = Arc::new(Mutex::new(TaskLoginState::default()));
        #[cfg(unix)]
        let browser = {
            let root = self.inner.config.root_dir();
            std::fs::create_dir_all(&root)
                .ok()
                .and_then(|()| ensure_noop_browser(&root))
        };
        #[cfg(not(unix))]
        let browser = None;
        let task_state = state.clone();
        let handle = tokio::spawn(async move {
            let progress_state = task_state.clone();
            let outcome = harness_adapters::AcpHarness::antigravity()
                .sign_in(browser, move |progress| {
                    let mut state = lock(&progress_state);
                    match progress {
                        harness_adapters::acp::SignInProgress::OpenBrowser(url) => {
                            state.message = Some("Finish signing in in your browser.".into());
                            state.url = Some(url);
                        }
                    }
                })
                .await;
            lock(&task_state).outcome = Some(outcome.map_err(|e| e.to_string()));
        });
        lock(&self.inner.flows).insert(
            login_id.clone(),
            LoginFlow::Task {
                harness: HarnessId::Antigravity,
                started_at: Instant::now(),
                state,
                handle,
            },
        );
        AgentLoginStart {
            login_id,
            url: String::new(),
            mode: AgentLoginMode::Browser,
            code: None,
        }
    }

    /// Cursor: the SDK's own PKCE browser flow, driven through the harness shim
    /// in login mode. The minted key lands in a throwaway store file (never
    /// the live `~/.cursor/sdk/auth.json`), then snapshots into a slot on
    /// poll — mirroring codex's throwaway `CODEX_HOME`.
    async fn start_cursor_login(&self) -> Result<AgentLoginStart, EngineError> {
        self.reap_spawned_flows(HarnessId::Cursor);
        let login_id = new_id();
        let home = self
            .inner
            .config
            .root_dir()
            .join(format!(".login-{login_id}"));
        std::fs::create_dir_all(&home)?;
        let mut cmd = harness_adapters::cursor::login_command(&home.join("auth.json"))
            .await
            .map_err(|e| {
                let _ = std::fs::remove_dir_all(&home);
                EngineError::Other(format!("Could not start the Cursor login: {e}"))
            })?;
        cmd.stdin(harness_adapters::process::Stdio::null())
            .stdout(harness_adapters::process::Stdio::piped())
            .stderr(harness_adapters::process::Stdio::piped());
        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&home);
                return Err(EngineError::Other(format!(
                    "Could not start the Cursor login: {err}"
                )));
            }
        };
        let (child, output, exit) = wire_login_child(child);
        lock(&self.inner.flows).insert(
            login_id.clone(),
            LoginFlow::Spawned {
                harness: HarnessId::Cursor,
                reauthenticate: false,
                child,
                home,
                started_at: Instant::now(),
                output: output.clone(),
                exit: exit.clone(),
            },
        );
        let url = await_login_url(&output, &exit, scan_cursor_url).await;
        Ok(AgentLoginStart {
            login_id,
            url,
            mode: AgentLoginMode::Browser,
            code: None,
        })
    }

    // ── graff's own provider sign-ins (xAI, Kimi, Z.AI) ─────────────────────

    /// graff's sign-in providers on this device, and whether each has a login.
    pub fn list_graff_logins(&self) -> Vec<GraffLoginProvider> {
        graff_logins::list_with_claude_config(
            &self.inner.config.graff_home,
            Some(&self.inner.config.claude_config_file),
        )
    }

    /// graff's sign-in providers with account identity and cached/live usage windows.
    pub async fn list_graff_logins_with_usage(
        &self,
        force_usage: bool,
    ) -> Vec<GraffLoginProvider> {
        crate::graff_usage::list_with_usage(self, force_usage).await
    }

    pub(crate) fn http(&self) -> &reqwest::Client {
        &self.inner.http
    }

    pub(crate) fn config(&self) -> &AgentAccountsConfig {
        &self.inner.config
    }

    pub(crate) fn usage_cache(&self) -> &Mutex<HashMap<String, CachedUsage>> {
        &self.inner.usage_cache
    }

    /// Read-only lookup of a cached Claude Code usage snapshot for `claude-agent`,
    /// never touching Claude Code's single-use refresh token.
    pub(crate) fn cached_claude_usage(&self, account_hint: Option<&str>) -> Option<UsageSnapshot> {
        let cfg = read_json(&self.inner.config.claude_config_file);
        let oauth = cfg.as_ref().and_then(|c| c.get("oauthAccount"));
        let live_email = oauth.and_then(|o| str_field(o, "emailAddress"));
        let key_part = oauth
            .and_then(|o| str_field(o, "accountUuid"))
            .or_else(|| live_email.clone());
        let cache = lock(&self.inner.usage_cache);
        if let Some(part) = key_part
            && account_hint.is_none_or(|hint| {
                live_email
                    .as_deref()
                    .is_some_and(|e| e.eq_ignore_ascii_case(hint))
            })
            && let Some((usage, at)) = cache.get(&format!("claude-code:{part}"))
            && at.elapsed() < USAGE_TTL
        {
            return usage.clone();
        }
        None
    }

    /// Sign out of one graff provider by removing its credential file. A
    /// sign-in still waiting on that provider is dropped first, so it can't
    /// write the credential back after the user asked for it gone.
    ///
    /// ChatGPT signs out through `graff logout chatgpt-new` instead: graff
    /// revokes the session and keeps its app registration and account, so the
    /// next sign-in on this device skips the consent screen. Deleting the
    /// record would leave the session live and register graff again.
    pub async fn sign_out_graff_login(
        &self,
        provider: &str,
    ) -> Result<Vec<GraffLoginProvider>, EngineError> {
        self.reap_graff_flows(provider);
        lock(&self.inner.usage_cache).retain(|k, _| !k.starts_with(&format!("graff:{provider}:")));
        if provider == "chatgpt-new" {
            self.graff_logout(provider).await?;
            return Ok(self.list_graff_logins());
        }
        graff_logins::sign_out(&self.inner.config.graff_home, provider).map_err(|err| {
            EngineError::Other(format!("Could not sign out of {provider}: {err}"))
        })?;
        Ok(self.list_graff_logins())
    }

    /// Run `graff logout <provider>` against this service's graff home.
    async fn graff_logout(&self, provider: &str) -> Result<(), EngineError> {
        let mut command = harness_adapters::graff_logout_command(provider)
            .await
            .map_err(|err| {
                EngineError::Other(match err {
                    harness_adapters::HarnessError::NotInstalled(_) => {
                        "The `graff` CLI was not found on this device.".to_string()
                    }
                    other => format!("Could not resolve the graff CLI to sign out: {other}"),
                })
            })?;
        command.stdin(harness_adapters::process::Stdio::null());
        #[cfg(unix)]
        command.env("HOME", &self.inner.config.graff_home);
        // Revoking is one request to OpenAI; don't hold the RPC forever.
        let output = tokio::time::timeout(Duration::from_secs(30), command.output())
            .await
            .map_err(|_| EngineError::Other("graff did not finish signing out.".into()))?
            .map_err(|err| EngineError::Other(format!("Could not run graff logout: {err}")))?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let signed_out = graff_logins::chatgpt_record(&self.inner.config.graff_home)
            .is_none_or(|record| !record.signed_in);
        if output.status.success() && signed_out {
            Ok(())
        } else {
            Err(EngineError::Other(format!(
                "Could not sign out of ChatGPT: {}",
                graff_logins::failure_message(&text)
            )))
        }
    }

    /// `graff login anthropic`: hand the code Anthropic's page showed to the
    /// waiting `ant auth login`, then wait for graff to report the sign-in.
    /// None when `login_id` is not such a sign-in.
    async fn complete_graff_paste(
        &self,
        login_id: &str,
        code: &str,
    ) -> Option<Result<(), EngineError>> {
        let (stdin, output, exit) = match lock(&self.inner.flows).get(login_id) {
            Some(LoginFlow::Graff {
                provider,
                stdin,
                output,
                exit,
                ..
            }) if provider == "anthropic" => (stdin.clone(), output.clone(), exit.clone()),
            _ => return None,
        };
        let code = code.trim();
        if code.is_empty() {
            return Some(Err(EngineError::Other(
                "That code looks empty — paste the whole code.".into(),
            )));
        }
        let Some(mut pipe) = lock(&stdin).take() else {
            return Some(Err(EngineError::Other(
                "This sign-in attempt expired — start again.".into(),
            )));
        };
        use tokio::io::AsyncWriteExt;
        if let Err(err) = pipe.write_all(format!("{code}\n").as_bytes()).await {
            return Some(Err(EngineError::Other(format!(
                "Could not hand the code to the sign-in: {err}"
            ))));
        }
        let _ = pipe.flush().await;
        drop(pipe);
        let deadline = Instant::now() + Duration::from_secs(45);
        while lock(&exit).is_none() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let text = lock(&output).clone();
        Some(if graff_logins::saw_success(&text) {
            Ok(())
        } else {
            Err(EngineError::Other(graff_logins::failure_message(&text)))
        })
    }

    /// Drop a pending sign-in for one graff provider: two children racing to
    /// write the same credential would confuse both.
    fn reap_graff_flows(&self, provider: &str) {
        let stale: Vec<String> = lock(&self.inner.flows)
            .iter()
            .filter(|(_, f)| matches!(f, LoginFlow::Graff { provider: p, .. } if p == provider))
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.cancel_login(&id);
        }
    }

    /// `graff login <provider>`: graff prints the sign-in link (and, for xAI
    /// and Kimi, a code to confirm), the app shows them, and the flow finishes
    /// when graff writes its credential. graff runs against the real home, so
    /// nothing is imported afterwards, and this service never reads the token.
    /// The home graff runs with on this device (sign-ins, MCP config and caches).
    pub fn graff_home(&self) -> std::path::PathBuf {
        self.inner.config.graff_home.clone()
    }

    pub async fn start_graff_login(&self, provider: &str) -> Result<AgentLoginStart, EngineError> {
        self.start_graff_login_with(provider, false).await
    }

    /// An ordinary graff sign-in finished on the device that asked: Settings
    /// on another computer can't reach this host's browser, whose loopback
    /// callback ChatGPT's sign-in must land on.
    pub async fn start_graff_login_relayed(
        &self,
        provider: &str,
    ) -> Result<AgentLoginStart, EngineError> {
        self.start_graff_login_with(provider, true).await
    }

    async fn start_graff_login_with(
        &self,
        provider: &str,
        relay_browser: bool,
    ) -> Result<AgentLoginStart, EngineError> {
        self.sweep_flows();
        let home = self.inner.config.graff_home.clone();
        if graff_logins::credential_path(&home, provider).is_none() {
            return Err(EngineError::Other(format!(
                "graff can't sign in to {provider} from here"
            )));
        }
        if relay_browser && provider != "chatgpt-new" {
            return Err(EngineError::Other(format!(
                "{provider} sign-in can't be finished on another device"
            )));
        }
        self.reap_graff_flows(provider);
        let root = self.inner.config.root_dir();
        let no_open = std::fs::create_dir_all(&root)
            .ok()
            .and_then(|()| graff_logins::no_open_dir(&root));
        if relay_browser && no_open.is_none() {
            return Err(EngineError::Other(
                "This execution device can't hand its ChatGPT sign-in to another device.".into(),
            ));
        }
        let mut command = harness_adapters::graff_login_command(
            provider,
            // The ChatGPT sign-in opens the host's browser unless another
            // device is finishing it.
            if provider == "chatgpt-new" && !relay_browser {
                None
            } else {
                no_open.as_deref()
            },
        )
        .await
        .map_err(|err| {
            EngineError::Other(match err {
                harness_adapters::HarnessError::NotInstalled(hint) => format!(
                    "The `graff` CLI was not found on this device — install it first. ({hint})"
                ),
                other => format!("Could not resolve the graff CLI for sign-in: {other}"),
            })
        })?;
        let pastes_code = provider == "anthropic";
        command
            .stdin(if pastes_code {
                harness_adapters::process::Stdio::piped()
            } else {
                harness_adapters::process::Stdio::null()
            })
            .stdout(harness_adapters::process::Stdio::piped())
            .stderr(harness_adapters::process::Stdio::piped());
        // graff finds its credential dir from HOME: pin it to the home this
        // service lists and signs out of.
        #[cfg(unix)]
        command.env("HOME", &home);
        let before = graff_logins::credential_stamp(&home, provider);
        let first_registration = provider == "chatgpt-new"
            && !graff_logins::chatgpt_record(&home).is_some_and(|record| record.registered);
        let mut child = command.spawn().map_err(|err| {
            EngineError::Other(if err.kind() == std::io::ErrorKind::NotFound {
                "The `graff` CLI was not found on this device — install it first.".into()
            } else {
                format!("Could not start graff login: {err}")
            })
        })?;
        let stdin = Arc::new(Mutex::new(child.stdin.take()));
        let (child, output, exit) = wire_login_child(child);
        let login_id = new_id();
        lock(&self.inner.flows).insert(
            login_id.clone(),
            LoginFlow::Graff {
                provider: provider.to_string(),
                child,
                started_at: Instant::now(),
                output: output.clone(),
                exit: exit.clone(),
                before,
                first_registration,
                relay: None,
                stdin,
            },
        );
        // graff asks the provider for the link first, which takes longer than
        // a local spawn, and a sign-in without a link can't proceed.
        let deadline = Instant::now() + Duration::from_secs(20);
        if relay_browser {
            // Hand out the page only once graff listens for its callback.
            let relay = loop {
                if let Some(relay) = graff_logins::scan_chatgpt_relay(&lock(&output)) {
                    break relay;
                }
                if lock(&exit).is_some() || Instant::now() > deadline {
                    self.cancel_login(&login_id);
                    return Err(EngineError::Other(
                        "ChatGPT sign-in did not start on the execution device. Update graff there and try again."
                            .into(),
                    ));
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            };
            let url = relay.url.clone();
            if let Some(LoginFlow::Graff { relay: slot, .. }) =
                lock(&self.inner.flows).get_mut(&login_id)
            {
                *slot = Some(relay);
            }
            return Ok(AgentLoginStart {
                login_id,
                url,
                mode: AgentLoginMode::RelayBrowser,
                code: None,
            });
        }
        if provider == "chatgpt-new" {
            loop {
                let waiting = lock(&output).contains("waiting for the sign-in on ");
                if waiting || lock(&exit).is_some() {
                    break;
                }
                if Instant::now() > deadline {
                    self.cancel_login(&login_id);
                    return Err(EngineError::Other(
                        "ChatGPT sign-in did not start on the execution device. Try again there."
                            .into(),
                    ));
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            // Returning authorization URLs can carry id_token_hint. Keep all
            // URLs, callbacks and stdout on the host; its CLI opens the browser.
            return Ok(AgentLoginStart {
                login_id,
                url: String::new(),
                mode: AgentLoginMode::HostBrowser,
                code: None,
            });
        }
        if provider == "claude-agent" {
            // No link to open: graff asks Claude Code (`claude auth status`)
            // whether it is signed in and records the choice; the login
            // itself belongs to `claude`. A refusal is graff's `✗` line.
            while lock(&exit).is_none() {
                if Instant::now() > deadline {
                    self.cancel_login(&login_id);
                    return Err(EngineError::Other(
                        "Claude Code did not answer in time. Check that `claude` runs on this device."
                            .into(),
                    ));
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let text = lock(&output).clone();
            if !graff_logins::saw_success(&text) {
                self.cancel_login(&login_id);
                // No Claude Code login yet: Harness's own Claude Code sign-in
                // makes one, then graff records the choice (complete_login).
                if graff_logins::claude_code_signed_out(&text) {
                    return Ok(self.start_claude_login_then(true));
                }
                return Err(EngineError::Other(graff_logins::failure_message(&text)));
            }
            // Already done: the first poll reports it.
            return Ok(AgentLoginStart {
                login_id,
                url: String::new(),
                mode: AgentLoginMode::Browser,
                code: None,
            });
        }
        let url = loop {
            if let Some(url) = graff_logins::scan_login_url(&lock(&output)) {
                break Some(url);
            }
            if lock(&exit).is_some() || Instant::now() > deadline {
                break None;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let Some(url) = url else {
            let message = {
                let output = lock(&output);
                if output.trim().is_empty() && lock(&exit).is_none() {
                    "graff did not offer a sign-in link in time — check the connection and try again."
                        .to_string()
                } else {
                    graff_logins::failure_message(&output)
                }
            };
            self.cancel_login(&login_id);
            return Err(EngineError::Other(message));
        };
        let code = graff_logins::scan_device_code(&lock(&output));
        Ok(AgentLoginStart {
            login_id,
            url,
            // Anthropic's page shows a code to paste back (CompleteAgentLogin).
            mode: if pastes_code {
                AgentLoginMode::PasteCode
            } else {
                AgentLoginMode::Browser
            },
            code,
        })
    }

    /// poll a graff sign-in; `None` when `login_id` isn't one.
    fn poll_graff_login(&self, login_id: &str) -> Option<AgentLoginPoll> {
        let (provider, exit, output, before, first_registration) =
            match lock(&self.inner.flows).get(login_id) {
                Some(LoginFlow::Graff {
                    provider,
                    exit,
                    output,
                    before,
                    first_registration,
                    ..
                }) => (
                    provider.clone(),
                    exit.clone(),
                    output.clone(),
                    *before,
                    *first_registration,
                ),
                _ => return None,
            };
        let exited = *lock(&exit);
        let Some(code) = exited else {
            return Some(AgentLoginPoll {
                status: AgentLoginStatus::Pending,
                message: None,
                url: None,
            });
        };
        let output = lock(&output).clone();
        // graff exits 0 even when it refuses, so a sign-in only counts when
        // the credential changed (or graff said so).
        let stamp = graff_logins::credential_stamp(&self.inner.config.graff_home, &provider);
        let landed = code == Some(0)
            && if provider == "chatgpt-new" {
                stamp.is_some() && stamp != before && graff_logins::chatgpt_plan_granted(&output)
            } else {
                (stamp.is_some() && stamp != before) || graff_logins::saw_success(&output)
            };
        self.cancel_login(login_id);
        Some(if landed {
            AgentLoginPoll {
                status: AgentLoginStatus::Done,
                // The one-time confirmation OpenAI's guidelines ask for after
                // the first sign-in; returning sign-ins finish quietly.
                message: (provider == "chatgpt-new" && first_registration)
                    .then(|| CHATGPT_PLAN_CONFIRMATION.to_string()),
                url: None,
            }
        } else {
            AgentLoginPoll {
                status: AgentLoginStatus::Error,
                message: Some(if provider == "chatgpt-new" {
                    if graff_logins::chatgpt_plan_denied(&output) {
                        CHATGPT_PLAN_OFF.into()
                    } else {
                        "ChatGPT sign-in did not grant plan access. Sign in again and allow plan usage.".into()
                    }
                } else {
                    graff_logins::failure_message(&output)
                }),
                url: None,
            }
        })
    }

    /// Finish a ChatGPT sign-in another device completed: deliver the redirect
    /// its browser landed on to graff's loopback callback on this host. graff
    /// holds the PKCE verifier, so it alone exchanges the code; polling then
    /// reports the outcome. `None` when `login_id` isn't a relayed sign-in.
    pub async fn complete_relayed_login(
        &self,
        login_id: &str,
        landed: &str,
    ) -> Option<Result<(), EngineError>> {
        let (relay, exit) = match lock(&self.inner.flows).get(login_id) {
            Some(LoginFlow::Graff {
                relay: Some(relay),
                exit,
                ..
            }) => (relay.clone(), exit.clone()),
            Some(LoginFlow::Graff { .. }) => {
                return Some(Err(EngineError::Other(
                    "This sign-in finishes in the execution device's browser.".into(),
                )));
            }
            _ => return None,
        };
        let callback = match graff_logins::relayed_callback(&relay, landed) {
            Ok(callback) => callback,
            Err(message) => return Some(Err(EngineError::Other(message.into()))),
        };
        // Straight to graff's listener: no proxy, and no following a redirect
        // off this machine.
        let client = match reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(RELAY_FINISH_WAIT)
            .build()
        {
            Ok(client) => client,
            Err(err) => return Some(Err(EngineError::Other(err.to_string()))),
        };
        let started = Instant::now();
        // graff answers only after it has exchanged the code with OpenAI
        // (token, registration, plan check), which can outlast a short
        // timeout. Only a refused connection means its listener is gone.
        if let Err(err) = client.get(callback).send().await
            && err.is_connect()
        {
            return Some(Err(EngineError::Other(
                match self.poll_graff_login(login_id) {
                    Some(AgentLoginPoll {
                        status: AgentLoginStatus::Error,
                        message: Some(message),
                        ..
                    }) => format!("The sign-in on the execution device already ended: {message}"),
                    _ => "The execution device is no longer waiting for this sign-in. Start again."
                        .into(),
                },
            )));
        }
        while lock(&exit).is_none() && started.elapsed() < RELAY_FINISH_WAIT {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        // graff's own verdict; still running means it is finishing up and the
        // account list picks the sign-in up when it lands.
        Some(match self.poll_graff_login(login_id) {
            Some(AgentLoginPoll {
                status: AgentLoginStatus::Error,
                message,
                ..
            }) => Err(EngineError::Other(
                message.unwrap_or_else(|| "The sign-in did not finish.".into()),
            )),
            _ => Ok(()),
        })
    }

    /// Exchange the pasted `code#state` for tokens and save the account as a slot
    /// (the live login is untouched — switching is an explicit, separate act).
    pub async fn complete_login(
        &self,
        login_id: &str,
        code: &str,
    ) -> Result<AgentAccountsSnapshot, EngineError> {
        if let Some(done) = self.complete_graff_paste(login_id, code).await {
            done?;
            return self.list(false).await;
        }
        let (verifier, then_graff) = match lock(&self.inner.flows).get(login_id) {
            Some(LoginFlow::Claude {
                verifier,
                then_graff,
                ..
            }) => (verifier.clone(), *then_graff),
            _ => {
                return Err(EngineError::Other(
                    "This sign-in attempt expired — start again.".into(),
                ));
            }
        };
        let (auth_code, state) = match code.trim().split_once('#') {
            Some((c, s)) => (c.to_string(), s.to_string()),
            None => (code.trim().to_string(), verifier.clone()),
        };
        if auth_code.is_empty() {
            return Err(EngineError::Other(
                "That code looks empty — paste the whole code.".into(),
            ));
        }
        let token = self
            .inner
            .http
            .post(claude_endpoint(CLAUDE_TOKEN_URL))
            .json(&serde_json::json!({
                "grant_type": "authorization_code",
                "code": auth_code,
                "state": state,
                "client_id": CLAUDE_CLIENT_ID,
                "redirect_uri": CLAUDE_REDIRECT,
                "code_verifier": verifier,
            }))
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| EngineError::Other(format!("token exchange failed: {e}")))?;
        if !token.status().is_success() {
            let status = token.status();
            let body = token.text().await.unwrap_or_default();
            let excerpt: String = body.chars().take(200).collect();
            return Err(EngineError::Other(format!(
                "Anthropic rejected the code ({status}): {excerpt}"
            )));
        }
        let token: serde_json::Value = token
            .json()
            .await
            .map_err(|e| EngineError::Other(format!("token exchange returned junk: {e}")))?;

        let access_token = str_field(&token, "access_token");
        let refresh_token = str_field(&token, "refresh_token");
        let expires_in = token
            .get("expires_in")
            .and_then(|v| v.as_i64())
            .unwrap_or(3600);
        let (Some(access_token), Some(refresh_token)) = (access_token, refresh_token) else {
            return Err(EngineError::Other(
                "Anthropic returned no usable tokens — try signing in again.".into(),
            ));
        };

        // Best-effort profile fetch — fills in the plan/org the way Claude Code does.
        let profile: Option<serde_json::Value> = match self
            .inner
            .http
            .get(CLAUDE_PROFILE_URL)
            .bearer_auth(&access_token)
            .header("anthropic-beta", "oauth-2025-04-20")
            .send()
            .await
        {
            Ok(res) if res.status().is_success() => res.json().await.ok(),
            _ => None,
        };
        let empty = serde_json::json!({});
        let p_account = profile
            .as_ref()
            .and_then(|p| p.get("account"))
            .unwrap_or(&empty);
        let p_org = profile
            .as_ref()
            .and_then(|p| p.get("organization"))
            .unwrap_or(&empty);
        let t_account = token.get("account").unwrap_or(&empty);
        let t_org = token.get("organization").unwrap_or(&empty);

        let email = str_field(p_account, "email_address")
            .or_else(|| str_field(t_account, "email_address"))
            .ok_or_else(|| {
                EngineError::Other("Could not identify the signed-in account.".into())
            })?;
        let account_uuid = str_field(p_account, "uuid")
            .or_else(|| str_field(t_account, "uuid"))
            .unwrap_or_else(|| email.clone());
        let org_name = str_field(p_org, "name").or_else(|| str_field(t_org, "name"));
        let org_type = str_field(p_org, "organization_type");
        let rate_tier = str_field(p_org, "rate_limit_tier");
        let display_name =
            str_field(p_account, "display_name").or_else(|| str_field(p_account, "full_name"));
        let subscription_type = match org_type.as_deref() {
            Some("claude_max") => Some("max"),
            Some("claude_pro") => Some("pro"),
            Some("claude_team") => Some("team"),
            Some("claude_enterprise") => Some("enterprise"),
            _ => None,
        };

        let scopes: Vec<String> = str_field(&token, "scope")
            .unwrap_or_else(|| CLAUDE_SCOPES.to_string())
            .split(' ')
            .map(str::to_string)
            .collect();
        let mut oauth = serde_json::json!({
            "accessToken": access_token,
            "refreshToken": refresh_token,
            "expiresAt": now_ms() + expires_in * 1000,
            "scopes": scopes,
        });
        if let (Some(sub), Some(map)) = (subscription_type, oauth.as_object_mut()) {
            map.insert("subscriptionType".into(), serde_json::json!(sub));
        }
        let mut oauth_account = serde_json::json!({
            "accountUuid": account_uuid,
            "emailAddress": email,
            "organizationUuid": str_field(p_org, "uuid").or_else(|| str_field(t_org, "uuid")),
            "organizationName": org_name,
            "displayName": display_name,
        });
        if let Some(map) = oauth_account.as_object_mut() {
            if let Some(t) = &org_type {
                map.insert("organizationType".into(), serde_json::json!(t));
            }
            if let Some(t) = &rate_tier {
                map.insert("organizationRateLimitTier".into(), serde_json::json!(t));
            }
        }

        let slot = Slot {
            id: slot_id_for(HarnessId::ClaudeCode, &account_uuid),
            harness: HarnessId::ClaudeCode,
            account_key: account_uuid.clone(),
            profile: SlotProfile {
                email,
                display_name,
                organization: org_name,
                plan: claude_plan(org_type.as_deref(), rate_tier.as_deref()),
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: serde_json::json!({ "claudeAiOauth": oauth }),
            claude_config: Some(serde_json::json!({ "oauthAccount": oauth_account })),
            saved_at: now_ms(),
            created_at: None,
        };
        {
            let _ops = self.inner.ops.lock().await;
            self.write_slot(&slot)?;
            self.adopt_if_live(&slot).await?;
            lock(&self.inner.flows).remove(login_id);
            if !then_graff {
                return self.list_locked(false).await;
            }
        }
        self.record_graff_claude_agent().await?;
        self.list(false).await
    }

    /// Claude Code is signed in now: let graff record its Claude Agent choice.
    async fn record_graff_claude_agent(&self) -> Result<(), EngineError> {
        let mut command = harness_adapters::graff_login_command("claude-agent", None)
            .await
            .map_err(|err| EngineError::Other(format!("Could not run graff: {err}")))?;
        command
            .stdin(harness_adapters::process::Stdio::null())
            .stdout(harness_adapters::process::Stdio::piped())
            .stderr(harness_adapters::process::Stdio::piped());
        #[cfg(unix)]
        command.env("HOME", &self.inner.config.graff_home);
        let output = tokio::time::timeout(Duration::from_secs(30), command.output())
            .await
            .map_err(|_| EngineError::Other("graff did not finish the Claude Agent sign-in.".into()))?
            .map_err(|err| EngineError::Other(format!("Could not run graff login: {err}")))?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if graff_logins::saw_success(&text) {
            Ok(())
        } else {
            Err(EngineError::Other(graff_logins::failure_message(&text)))
        }
    }

    pub async fn poll_login(&self, login_id: &str) -> Result<AgentLoginPoll, EngineError> {
        self.sweep_flows();
        if let Some(poll) = self.poll_task_login(login_id) {
            return Ok(poll);
        }
        if let Some(poll) = self.poll_graff_login(login_id) {
            return Ok(poll);
        }
        let (harness, home, exit, output, reauthenticate) =
            match lock(&self.inner.flows).get(login_id) {
                None => {
                    return Err(EngineError::Other(
                        "This sign-in attempt expired — start again.".into(),
                    ));
                }
                Some(LoginFlow::Claude { .. }) => {
                    return Ok(AgentLoginPoll {
                        status: AgentLoginStatus::Pending,
                        message: None,
                        url: None,
                    });
                }
                Some(LoginFlow::Task { .. }) => unreachable!("task logins poll above"),
                Some(LoginFlow::Graff { .. }) => unreachable!("graff logins poll above"),
                Some(LoginFlow::Spawned {
                    harness,
                    home,
                    exit,
                    output,
                    reauthenticate,
                    ..
                }) => (
                    *harness,
                    home.clone(),
                    exit.clone(),
                    output.clone(),
                    *reauthenticate,
                ),
            };
        let detected = read_json(&home.join("auth.json")).and_then(|auth| match harness {
            HarnessId::Codex => parse_codex_auth(auth),
            HarnessId::Cursor => parse_cursor_auth(auth),
            _ => None,
        });
        if let Some(detected) = detected {
            let _ops = self.inner.ops.lock().await;
            self.snapshot_detected(harness, &detected)?;
            let id = slot_id_for(harness, &detected.account_key);
            if let Some(slot) = self.read_slots(harness).into_iter().find(|s| s.id == id) {
                if reauthenticate && harness == HarnessId::Codex {
                    // Approval explicitly replaces the expired login. Avoid activate(),
                    // which would snapshot the old credentials over this renewed slot.
                    self.activate_codex(&slot)?;
                } else {
                    // Preserve existing connect/same-account re-login semantics.
                    self.adopt_if_live(&slot).await?;
                }
            }
            self.cancel_login(login_id);
            return Ok(AgentLoginPoll {
                status: AgentLoginStatus::Done,
                message: None,
                url: None,
            });
        }
        let exited = *lock(&exit);
        if let Some(code) = exited {
            self.cancel_login(login_id);
            let message = if code == Some(0) {
                "The sign-in finished without credentials.".to_string()
            } else {
                let output = lock(&output);
                // The cursor shim reports failures as a JSONL fatal frame;
                // codex prints plain text. Surface the human part.
                scan_shim_fatal(&output).unwrap_or_else(|| {
                    output
                        .trim()
                        .lines()
                        .last()
                        .unwrap_or("sign-in failed")
                        .to_string()
                })
            };
            return Ok(AgentLoginPoll {
                status: AgentLoginStatus::Error,
                message: Some(message),
                url: None,
            });
        }
        Ok(AgentLoginPoll {
            status: AgentLoginStatus::Pending,
            message: None,
            url: None,
        })
    }

    /// poll an engine-driven sign-in; `None` when `login_id` isn't one.
    fn poll_task_login(&self, login_id: &str) -> Option<AgentLoginPoll> {
        let state = match lock(&self.inner.flows).get(login_id) {
            Some(LoginFlow::Task { state, .. }) => state.clone(),
            _ => return None,
        };
        let poll = {
            let state = lock(&state);
            match &state.outcome {
                None => {
                    return Some(AgentLoginPoll {
                        status: AgentLoginStatus::Pending,
                        message: state.message.clone(),
                        url: state.url.clone(),
                    });
                }
                Some(Ok(())) => AgentLoginPoll {
                    status: AgentLoginStatus::Done,
                    message: None,
                    url: None,
                },
                Some(Err(message)) => AgentLoginPoll {
                    status: AgentLoginStatus::Error,
                    message: Some(message.clone()),
                    url: None,
                },
            }
        };
        lock(&self.inner.flows).remove(login_id);
        Some(poll)
    }

    /// Drop a flow: kill a pending login child (`codex login` holds the fixed
    /// loopback OAuth port; the cursor shim polls Cursor's backend) and
    /// reclaim its throwaway home dir. Idempotent.
    pub fn cancel_login(&self, login_id: &str) {
        let flow = lock(&self.inner.flows).remove(login_id);
        match flow {
            Some(LoginFlow::Spawned { child, home, .. }) => {
                if let Some(c) = lock(&child).as_mut() {
                    let _ = c.start_kill();
                }
                let _ = std::fs::remove_dir_all(&home);
            }
            Some(LoginFlow::Task { handle, .. }) => handle.abort(),
            // graff's credential is written atomically and only on success:
            // killing the child leaves the current login as it was.
            Some(LoginFlow::Graff { child, .. }) => {
                if let Some(c) = lock(&child).as_mut() {
                    let _ = c.start_kill();
                }
            }
            _ => {}
        }
    }

    /// Engine shutdown: kill any in-flight login child so an orphan `codex login`
    /// can't survive the restart and brick the next attempt.
    pub fn shutdown(&self) {
        let ids: Vec<String> = lock(&self.inner.flows).keys().cloned().collect();
        for id in ids {
            self.cancel_login(&id);
        }
    }

    /// Lazy TTL sweep (harness uses a background fiber; native reaps on the next
    /// accounts call — same bound, no standing task).
    fn sweep_flows(&self) {
        let stale: Vec<String> = lock(&self.inner.flows)
            .iter()
            .filter(|(_, f)| f.started_at().elapsed() > FLOW_TTL)
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.cancel_login(&id);
        }
    }

    // ── detection ───────────────────────────────────────────────────────────

    async fn detect_claude(&self) -> (Option<Detected>, Option<String>) {
        let cfg = read_json(&self.inner.config.claude_config_file);
        let Some(oauth) = cfg.as_ref().and_then(|c| c.get("oauthAccount")).cloned() else {
            return (None, None);
        };
        let Some(email) = str_field(&oauth, "emailAddress") else {
            return (None, None);
        };
        let (credentials, warning) = self.read_claude_credentials().await;
        let user_id = cfg.as_ref().and_then(|c| c.get("userID")).cloned();
        let mut claude_config = serde_json::json!({ "oauthAccount": oauth });
        if let (Some(uid), Some(map)) = (user_id, claude_config.as_object_mut())
            && uid.is_string()
        {
            map.insert("userID".into(), uid);
        }
        (
            Some(Detected {
                account_key: str_field(&oauth, "accountUuid").unwrap_or_else(|| email.clone()),
                profile: SlotProfile {
                    email,
                    display_name: str_field(&oauth, "displayName"),
                    organization: str_field(&oauth, "organizationName"),
                    plan: claude_plan(
                        str_field(&oauth, "organizationType").as_deref(),
                        str_field(&oauth, "organizationRateLimitTier").as_deref(),
                    ),
                    auth_kind: AgentAuthKind::Oauth,
                },
                credentials,
                claude_config: Some(claude_config),
            }),
            warning,
        )
    }

    fn detect_codex(&self) -> Option<Detected> {
        read_json(&self.inner.config.codex_auth_file()).and_then(parse_codex_auth)
    }

    fn detect_cursor(&self) -> Option<Detected> {
        read_json(&self.inner.config.cursor_sdk_auth_file).and_then(parse_cursor_auth)
    }

    /// A live cursor login that runs can actually use: present, parseable,
    /// and not past the minted key's expiry.
    fn cursor_live_usable(&self) -> bool {
        read_json(&self.inner.config.cursor_sdk_auth_file)
            .is_some_and(|auth| cursor_key_usable(&auth))
    }

    fn write_cursor_auth(&self, credentials: &serde_json::Value) -> Result<(), EngineError> {
        let file = &self.inner.config.cursor_sdk_auth_file;
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_string_pretty(credentials)
            .map_err(|e| EngineError::Other(format!("serialize cursor auth: {e}")))?;
        write_file_atomic(file, json.as_bytes(), true)
    }

    /// Persist a detected login into its slot (refreshing stored tokens).
    fn snapshot_detected(&self, harness: HarnessId, d: &Detected) -> Result<(), EngineError> {
        let Some(credentials) = &d.credentials else {
            return Ok(());
        };
        self.write_slot(&Slot {
            id: slot_id_for(harness, &d.account_key),
            harness,
            account_key: d.account_key.clone(),
            profile: d.profile.clone(),
            credentials: credentials.clone(),
            claude_config: d.claude_config.clone(),
            saved_at: now_ms(),
            created_at: None,
        })
    }

    // ── Claude credential store (Keychain on macOS, file elsewhere) ─────────

    /// Read the live Claude credentials. `None` payload + warning ⇒ we know a
    /// login exists but couldn't read the secret (Keychain denied us).
    async fn read_claude_credentials(&self) -> (Option<serde_json::Value>, Option<String>) {
        if let Some(creds) = read_json(&self.inner.config.claude_creds_file()) {
            return (Some(creds), None);
        }
        #[cfg(target_os = "macos")]
        {
            return keychain::read_credentials().await;
        }
        #[cfg(not(target_os = "macos"))]
        (None, None)
    }

    async fn write_claude_credentials(
        &self,
        credentials: &serde_json::Value,
    ) -> Result<(), EngineError> {
        let json = credentials.to_string();
        #[cfg(target_os = "macos")]
        {
            // claude-swap's primitive: update the Keychain item in place — but only
            // when no credentials FILE exists (the file wins when present).
            if !self.inner.config.claude_creds_file().exists() {
                match keychain::write_credentials(&json).await {
                    Ok(()) => return Ok(()),
                    Err(err) => {
                        // Claude Code reads the Keychain first and its
                        // credentials file whenever the Keychain holds
                        // nothing. With no item there, the file is Claude
                        // Code's own fallback when the Keychain can't be used
                        // (writes refused, e.g. an engine outside the login
                        // session): a failed write must not leave the CLI
                        // signed out. An item we can't update would shadow
                        // the file, so then say how to recover instead.
                        if keychain::has_item().await {
                            return Err(EngineError::Other(format!(
                                "macOS Keychain wouldn't update the Claude Code login, so it \
                                 can't be switched here. Run `claude` in a terminal and sign \
                                 in with /login, then refresh. ({err})"
                            )));
                        }
                        tracing::warn!(
                            error = %err,
                            "Keychain write failed; using Claude Code's credentials file"
                        );
                    }
                }
            }
        }
        std::fs::create_dir_all(&self.inner.config.claude_config_dir)?;
        // Atomic + owner-only from birth — live tokens.
        write_file_atomic(
            &self.inner.config.claude_creds_file(),
            json.as_bytes(),
            true,
        )
    }

    // ── slot files ──────────────────────────────────────────────────────────

    fn slots_dir(&self, harness: HarnessId) -> Result<PathBuf, EngineError> {
        let dir = self.inner.config.root_dir().join(harness_slug(harness));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn read_slots(&self, harness: HarnessId) -> Vec<Slot> {
        let Ok(dir) = self.slots_dir(harness) else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut slots: Vec<Slot> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            // One malformed slot file must skip THAT slot, not brick the page.
            if let Some(slot) = std::fs::read_to_string(&path)
                .ok()
                .and_then(|raw| serde_json::from_str::<Slot>(&raw).ok())
            {
                slots.push(slot);
            }
        }
        // Creation order — stable across switches (saved_at churns on every
        // auto-snapshot; created_at never does). Slot id breaks creation-time
        // ties: two logins saved in the same millisecond otherwise land in
        // read_dir order, which is filesystem-arbitrary for UUID-named files
        // and reshuffles the page between restarts (issue #161).
        slots.sort_by(|a, b| {
            (a.created_at.unwrap_or(a.saved_at), &a.id)
                .cmp(&(b.created_at.unwrap_or(b.saved_at), &b.id))
        });
        slots
    }

    fn write_slot(&self, slot: &Slot) -> Result<(), EngineError> {
        let file = self
            .slots_dir(slot.harness)?
            .join(format!("{}.json", slot.id));
        let existing: Option<Slot> = std::fs::read_to_string(&file)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok());
        let mut full = slot.clone();
        full.created_at = existing
            .and_then(|e| e.created_at.or(Some(e.saved_at)))
            .or(slot.created_at)
            .or_else(|| {
                // A brand-new slot: stamp it strictly after every sibling, so
                // two logins inside the same millisecond still list in the
                // order they were saved (creation order is the page's sort
                // key; ms-resolution ties otherwise fall to read_dir order).
                let floor = self
                    .read_slots(slot.harness)
                    .iter()
                    .map(|s| s.created_at.unwrap_or(s.saved_at))
                    .max()
                    .map(|newest| newest + 1)
                    .unwrap_or(slot.saved_at);
                Some(floor.max(slot.saved_at))
            });
        let json = serde_json::to_string_pretty(&full)
            .map_err(|e| EngineError::Other(format!("serialize slot: {e}")))?;
        // Atomic + 0600 from birth: tokens must never be world-readable, and a
        // crash mid-write must never leave torn JSON.
        write_file_atomic(&file, json.as_bytes(), true)
    }

    // ── remaining usage ─────────────────────────────────────────────────────

    async fn usage_for(
        &self,
        harness: HarnessId,
        slot: &Slot,
        may_refresh: bool,
        force: bool,
    ) -> Option<UsageSnapshot> {
        let key = format!("{}:{}", harness_slug(harness), slot.account_key);
        if let Some((usage, at)) = lock(&self.inner.usage_cache).get(&key)
            && at.elapsed() < USAGE_TTL
        {
            return usage.clone();
        }
        if !force {
            // Non-forced lists never hit the network (see module docs).
            return None;
        }
        let usage = match harness {
            HarnessId::ClaudeCode => self.claude_usage(slot, may_refresh).await,
            HarnessId::Codex => self.codex_usage(slot).await,
            HarnessId::Cursor => self.cursor_usage(slot).await,
            _ => None,
        };
        lock(&self.inner.usage_cache).insert(key, (usage.clone(), Instant::now()));
        usage
    }

    async fn claude_usage(&self, slot: &Slot, may_refresh: bool) -> Option<UsageSnapshot> {
        let oauth = slot.credentials.get("claudeAiOauth")?;
        let access_token = str_field(oauth, "accessToken")?;
        match self.claude_usage_request(&access_token).await {
            Ok(usage) => usage,
            // The stored expiry metadata can lie (a Claude Code regression
            // wrote `expiresAt: 0` for fresh logins), so probe with the
            // stored token first and rotate the slot-owned pair only after
            // the endpoint actually rejected it, and only when the pair is
            // the slot's alone (see `may_refresh_claude_slot`).
            Err(_) if may_refresh => {
                let fresh = self.refresh_claude_slot(slot).await?;
                self.claude_usage_request(&fresh).await.ok().flatten()
            }
            Err(_) => None,
        }
    }

    /// One usage probe: GET the endpoint and parse windows. `Err` means the
    /// token was rejected (401/403) — the only case worth a refresh.
    async fn claude_usage_request(&self, access_token: &str) -> Result<Option<UsageSnapshot>, ()> {
        let response = self
            .inner
            .http
            .get(claude_endpoint(CLAUDE_USAGE_URL))
            .bearer_auth(access_token)
            .header("anthropic-beta", "oauth-2025-04-20")
            .send()
            .await
            .map_err(|_| ())?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED
            || response.status() == reqwest::StatusCode::FORBIDDEN
        {
            return Err(());
        }
        let body: serde_json::Value = response
            .error_for_status()
            .map_err(|_| ())?
            .json()
            .await
            .map_err(|_| ())?;
        Ok(claude_usage_windows(&body))
    }

    async fn codex_usage(&self, slot: &Slot) -> Option<UsageSnapshot> {
        let tokens = slot.credentials.get("tokens")?;
        // api-key mode has no ChatGPT rate windows.
        let access_token = str_field(tokens, "access_token")?;
        let body: serde_json::Value = self
            .inner
            .http
            .get(CODEX_USAGE_URL)
            .bearer_auth(&access_token)
            .header(
                "chatgpt-account-id",
                str_field(tokens, "account_id").unwrap_or_default(),
            )
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        let rl = body.get("rate_limit")?;
        let mut windows = Vec::new();
        for key in ["primary_window", "secondary_window"] {
            if let Some(w) = rl.get(key)
                && let Some(used) = w.get("used_percent").and_then(|v| v.as_f64())
            {
                let span = w
                    .get("limit_window_seconds")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                windows.push(AgentUsageWindow {
                    label: codex_window_label(span).to_string(),
                    used_fraction: (used / 100.0) as f32,
                    resets_at: parse_when(w.get("reset_at")),
                });
            }
        }
        if windows.is_empty() {
            return None;
        }
        // Live plan ("free"/"plus"/"pro"…) — beats the login-time JWT claim,
        // so a plan change shows up on the next forced refresh without a
        // re-login.
        let plan_label = codex_plan(str_field(&body, "plan_type").as_deref());
        Some(UsageSnapshot {
            windows,
            plan_label,
            ..Default::default()
        })
    }

    async fn cursor_usage(&self, slot: &Slot) -> Option<UsageSnapshot> {
        // The SDK key tracks identity/expiry but has no quota view — the
        // account numbers live on the dashboard API the Cursor app itself
        // calls, reachable with a session minted from the key.
        let api_key = str_field(&slot.credentials, "apiKey")?;
        let backend = str_field(&slot.credentials, "backendUrl")
            .unwrap_or_else(|| CURSOR_DEFAULT_BACKEND.to_string())
            .trim_end_matches('/')
            .to_string();
        let session: serde_json::Value = self
            .inner
            .http
            .post(format!("{backend}/auth/exchange_user_api_key"))
            .bearer_auth(api_key)
            .json(&serde_json::json!({}))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        let access_token = str_field(&session, "accessToken")?;
        let body: serde_json::Value = self
            .inner
            .http
            .post(format!("{backend}/{CURSOR_CURRENT_PERIOD_USAGE}"))
            .bearer_auth(&access_token)
            .header("Connect-Protocol-Version", "1")
            .json(&serde_json::json!({}))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        cursor_usage_window(&body).map(|window| UsageSnapshot {
            windows: vec![window],
            plan_label: None,
            ..Default::default()
        })
    }

    /// Refresh a saved Claude slot's expired access token so its usage stays
    /// queryable. Only for a slot `may_refresh_claude_slot` allows. Single-flight per slot:
    /// OAuth refresh tokens are commonly single-use, and a concurrent second
    /// POST of the same one would revoke the family and brick the slot.
    async fn refresh_claude_slot(&self, slot: &Slot) -> Option<String> {
        if !lock(&self.inner.inflight_refreshes).insert(slot.id.clone()) {
            return None;
        }
        let result = self.refresh_claude_slot_once(slot).await;
        lock(&self.inner.inflight_refreshes).remove(&slot.id);
        result
    }

    async fn refresh_claude_slot_once(&self, slot: &Slot) -> Option<String> {
        let oauth = slot.credentials.get("claudeAiOauth")?.clone();
        let refresh_token = str_field(&oauth, "refreshToken")?;
        let body: serde_json::Value = self
            .inner
            .http
            .post(claude_endpoint(CLAUDE_TOKEN_URL))
            .json(&serde_json::json!({
                "grant_type": "refresh_token",
                "refresh_token": refresh_token,
                "client_id": CLAUDE_CLIENT_ID,
            }))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        let access_token = str_field(&body, "access_token")?;
        let expires_in = body
            .get("expires_in")
            .and_then(|v| v.as_i64())
            .unwrap_or(3600);
        let mut updated = oauth;
        if let Some(map) = updated.as_object_mut() {
            map.insert("accessToken".into(), serde_json::json!(access_token));
            map.insert(
                "refreshToken".into(),
                serde_json::json!(str_field(&body, "refresh_token").unwrap_or(refresh_token)),
            );
            map.insert(
                "expiresAt".into(),
                serde_json::json!(now_ms() + expires_in * 1000),
            );
        }
        let mut refreshed = slot.clone();
        // Keep sibling keys (mcpOAuth, pluginSecrets, …) — rewriting the blob
        // as oauth-only would drop them, and a later activate of this slot
        // would have nothing to merge if live credentials were also empty.
        refreshed.credentials = with_claude_ai_oauth(&slot.credentials, updated);
        refreshed.saved_at = now_ms();
        if let Err(err) = self.write_slot(&refreshed) {
            tracing::warn!(slot = %slot.id, error = %err, "refreshed slot write failed");
        }
        Some(access_token)
    }
}

// ── macOS Keychain (documented here; compiled only on macOS) ────────────────
//
// Claude Code stores its credentials in the login Keychain under the service
// `Claude Code-credentials`, account = the current username. Reads use
// `security find-generic-password` — two-step (existence probe needs no
// authorization, then `-w` for the secret) so a user denial is distinguishable
// from "not logged in". Writes use `add-generic-password -U` (update in place).
// Every call is bounded at 15s: an unanswered Keychain consent dialog blocks
// `security` INDEFINITELY, and this runs on every list.
#[cfg(target_os = "macos")]
mod keychain {
    use super::*;

    const EXEC_TIMEOUT: Duration = Duration::from_secs(15);

    // Tests stand a fake `security` in (never a real Keychain). Per thread:
    // a `#[tokio::test]` runs on one thread, so other tests never see it.
    #[cfg(test)]
    thread_local! {
        pub(super) static SECURITY_OVERRIDE: std::cell::RefCell<Option<std::path::PathBuf>> =
            const { std::cell::RefCell::new(None) };
    }

    fn security_bin() -> std::path::PathBuf {
        #[cfg(test)]
        if let Some(path) = SECURITY_OVERRIDE.with(|path| path.borrow().clone()) {
            return path;
        }
        std::path::PathBuf::from("security")
    }

    async fn exec(args: &[&str]) -> (bool, String, String) {
        let run = tokio::process::Command::new(security_bin())
            .args(args)
            .stdin(std::process::Stdio::null())
            .output();
        match tokio::time::timeout(EXEC_TIMEOUT, run).await {
            Ok(Ok(out)) => (
                out.status.success(),
                String::from_utf8_lossy(&out.stdout).to_string(),
                String::from_utf8_lossy(&out.stderr).to_string(),
            ),
            _ => (false, String::new(), "security timed out".into()),
        }
    }

    fn account() -> String {
        std::env::var("USER").unwrap_or_else(|_| "unknown".into())
    }

    pub(super) async fn read_credentials() -> (Option<serde_json::Value>, Option<String>) {
        let (probe_ok, ..) = exec(&["find-generic-password", "-s", KEYCHAIN_SERVICE]).await;
        if !probe_ok {
            return (None, None);
        }
        let (ok, stdout, _) = exec(&[
            "find-generic-password",
            "-a",
            &account(),
            "-s",
            KEYCHAIN_SERVICE,
            "-w",
        ])
        .await;
        if !ok {
            return (
                None,
                Some(
                    "A Claude Code login exists, but macOS Keychain denied access to it — \
                     approve the prompt (choose “Always Allow”) and refresh to enable switching."
                        .into(),
                ),
            );
        }
        match serde_json::from_str(stdout.trim()) {
            Ok(creds) => (Some(creds), None),
            Err(_) => (
                None,
                Some("The Claude Code Keychain entry could not be parsed.".into()),
            ),
        }
    }

    /// Whether a Claude Code Keychain item exists (no secret is read, so this
    /// needs no authorization).
    pub(super) async fn has_item() -> bool {
        exec(&["find-generic-password", "-s", KEYCHAIN_SERVICE])
            .await
            .0
    }

    pub(super) async fn write_credentials(json: &str) -> Result<(), EngineError> {
        let (ok, _, stderr) = exec(&[
            "add-generic-password",
            "-U",
            "-a",
            &account(),
            "-s",
            KEYCHAIN_SERVICE,
            "-w",
            json,
        ])
        .await;
        if ok {
            Ok(())
        } else {
            Err(EngineError::Other(format!(
                "Keychain write failed: {}",
                if stderr.trim().is_empty() {
                    "unknown error"
                } else {
                    stderr.trim()
                }
            )))
        }
    }
}

// ── helpers ─────────────────────────────────────────────────────────────────

fn harness_slug(harness: HarnessId) -> &'static str {
    match harness {
        HarnessId::ClaudeCode => "claude-code",
        HarnessId::Codex => "codex",
        HarnessId::Cursor => "cursor",
        HarnessId::Devin => "devin",
        HarnessId::Grok => "grok",
        HarnessId::Hermes => "hermes",
        HarnessId::Graff => "graff",
        HarnessId::Pi => "pi",
        HarnessId::Opencode => "opencode",
        HarnessId::Antigravity => "antigravity",
        HarnessId::Exo => "exo",
        HarnessId::Mock => "mock",
    }
}

pub(crate) fn read_json(file: &Path) -> Option<serde_json::Value> {
    let raw = std::fs::read_to_string(file).ok()?;
    serde_json::from_str(&raw)
        .ok()
        .filter(serde_json::Value::is_object)
}

pub(crate) fn str_field(value: &serde_json::Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Decode a JWT payload without verifying — we only mine identity claims from a
/// token the user's own CLI already trusts.
pub(crate) fn jwt_claims(jwt: &str) -> Option<serde_json::Value> {
    let payload = jwt.split('.').nth(1)?;
    let bytes = BASE64_URL
        .decode(payload)
        .or_else(|_| BASE64.decode(payload))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn slot_id_for(harness: HarnessId, account_key: &str) -> String {
    let digest = Sha256::digest(format!("{}:{account_key}", harness_slug(harness)).as_bytes());
    crate::repos::hex(&digest)[..16].to_string()
}

/// Pretty plan label from Claude's org type + rate-limit tier ("Max 20×").
pub(crate) fn claude_plan(org_type: Option<&str>, tier: Option<&str>) -> Option<String> {
    let base = match org_type {
        Some("claude_max") => "Max",
        Some("claude_pro") => "Pro",
        Some("claude_team") => "Team",
        Some("claude_enterprise") => "Enterprise",
        _ => return None,
    };
    // "…_20x" style tiers carry a multiplier suffix.
    let mult = tier.and_then(|t| {
        let stem = t.strip_suffix('x')?;
        let digits: String = stem
            .chars()
            .rev()
            .take_while(char::is_ascii_digit)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let preceded = stem.len() > digits.len()
            && stem.as_bytes().get(stem.len() - digits.len() - 1) == Some(&b'_');
        (!digits.is_empty() && preceded).then_some(digits)
    });
    Some(match mult {
        Some(mult) => format!("{base} {mult}×"),
        None => base.to_string(),
    })
}

pub(crate) fn codex_plan(plan: Option<&str>) -> Option<String> {
    let plan = plan?;
    let mut chars = plan.chars();
    let first = chars.next()?;
    Some(format!(
        "ChatGPT {}{}",
        first.to_uppercase(),
        chars.as_str()
    ))
}

/// Meter label for a Codex rate-limit window from its `limit_window_seconds`:
/// the free tier's window is a 30-day month (2_592_000s), Plus runs a 5-hour
/// primary (~18_000s) with a weekly secondary (604_800s). A bare "> 1 day =
/// week" rule mislabeled the monthly window "Week"; thresholds in seconds
/// leave the middle gaps to the nearest label rather than guessing a plan.
pub(crate) fn codex_window_label(span_seconds: i64) -> &'static str {
    const DAY: i64 = 86_400;
    if span_seconds >= 28 * DAY {
        "Month"
    } else if span_seconds >= 5 * DAY {
        "Week"
    } else {
        "Session"
    }
}

/// Compose a target Claude login with the machine's current shared fields.
///
/// `claudeAiOauth` (and any other slot-owned sibling, including
/// `trustedDeviceToken`) come from `target`. Allowlisted shared keys come
/// from `live`, presence and absence alike — a key the live blob no longer
/// holds is not resurrected from the slot. When there is no live JSON object
/// (or the target is not a Claude OAuth blob), `target` is returned unchanged.
fn compose_claude_credentials(
    target: &serde_json::Value,
    live: Option<&serde_json::Value>,
) -> serde_json::Value {
    let Some(live_obj) = live.and_then(|v| v.as_object()) else {
        return target.clone();
    };
    let Some(target_obj) = target.as_object() else {
        return target.clone();
    };
    if !target_obj.contains_key("claudeAiOauth") {
        return target.clone();
    }
    let unrecognized: Vec<&str> = live_obj
        .keys()
        .map(String::as_str)
        .filter(|key| {
            *key != "claudeAiOauth"
                && *key != "trustedDeviceToken"
                && !CLAUDE_SHARED_CREDENTIAL_KEYS.contains(key)
        })
        .collect();
    if !unrecognized.is_empty() {
        tracing::debug!(
            keys = ?unrecognized,
            "live Claude credentials have sibling keys we don't recognize; treating them as slot-owned"
        );
    }
    let mut composed = serde_json::Map::new();
    for (key, value) in target_obj {
        if !CLAUDE_SHARED_CREDENTIAL_KEYS.contains(&key.as_str()) {
            composed.insert(key.clone(), value.clone());
        }
    }
    for key in CLAUDE_SHARED_CREDENTIAL_KEYS {
        if let Some(value) = live_obj.get(*key) {
            composed.insert((*key).to_string(), value.clone());
        }
    }
    serde_json::Value::Object(composed)
}

/// Replace `claudeAiOauth` without dropping sibling keys on the same blob.
fn with_claude_ai_oauth(
    credentials: &serde_json::Value,
    oauth: serde_json::Value,
) -> serde_json::Value {
    let mut creds = credentials.clone();
    match creds.as_object_mut() {
        Some(map) => {
            map.insert("claudeAiOauth".into(), oauth);
            creds
        }
        None => serde_json::json!({ "claudeAiOauth": oauth }),
    }
}

/// Parse a codex `auth.json` (the live one or a fresh login's).
fn parse_codex_auth(auth: serde_json::Value) -> Option<Detected> {
    if let Some(id_token) = auth
        .get("tokens")
        .and_then(|t| t.get("id_token"))
        .and_then(|v| v.as_str())
    {
        let claims = jwt_claims(id_token).unwrap_or_else(|| serde_json::json!({}));
        let oa = claims
            .get("https://api.openai.com/auth")
            .cloned()
            .unwrap_or_default();
        let email = str_field(&claims, "email")?;
        return Some(Detected {
            account_key: str_field(&oa, "chatgpt_account_id").unwrap_or_else(|| email.clone()),
            profile: SlotProfile {
                email,
                display_name: str_field(&claims, "name"),
                organization: None,
                plan: codex_plan(str_field(&oa, "chatgpt_plan_type").as_deref()),
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: Some(auth),
            claude_config: None,
        });
    }
    let api_key = str_field(&auth, "OPENAI_API_KEY")?;
    let digest = Sha256::digest(api_key.as_bytes());
    let tail: String = api_key
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    Some(Detected {
        account_key: format!("api-key:{}", &crate::repos::hex(&digest)[..12]),
        profile: SlotProfile {
            email: format!("API key ·…{tail}"),
            display_name: None,
            organization: None,
            plan: Some("API key".into()),
            auth_kind: AgentAuthKind::ApiKey,
        },
        credentials: Some(auth),
        claude_config: None,
    })
}

/// ISO string (Claude) or unix seconds (Codex) → timestamp.
/// The Cursor SDK's credential store (`StoredSdkCredentials`, version 1):
/// the named user API key its browser login minted, plus identity/expiry.
fn parse_cursor_auth(auth: serde_json::Value) -> Option<Detected> {
    let api_key = str_field(&auth, "apiKey")?;
    let email = str_field(&auth, "email");
    let account_key = email.clone().unwrap_or_else(|| {
        let digest = Sha256::digest(api_key.as_bytes());
        format!("api-key:{}", &crate::repos::hex(&digest)[..12])
    });
    let expires_at = auth.get("apiKeyExpiresAtMs").and_then(|v| v.as_i64());
    // The key's expiry doubles as the plan chip — with 90-day keys it is the
    // one fact worth showing on the card.
    let plan = expires_at.and_then(|ms| {
        let when = DateTime::<Utc>::from_timestamp_millis(ms)?;
        Some(if ms < now_ms() {
            "Key expired".to_string()
        } else {
            format!("Key expires {}", when.format("%b %-d"))
        })
    });
    Some(Detected {
        account_key,
        profile: SlotProfile {
            email: email.unwrap_or_else(|| {
                let tail: String = api_key
                    .chars()
                    .skip(api_key.len().saturating_sub(4))
                    .collect();
                format!("API key ·…{tail}")
            }),
            display_name: None,
            organization: None,
            plan,
            auth_kind: AgentAuthKind::Oauth,
        },
        credentials: Some(auth),
        claude_config: None,
    })
}

/// Present, parseable, and unexpired — what a run can actually use.
fn cursor_key_usable(auth: &serde_json::Value) -> bool {
    str_field(auth, "apiKey").is_some()
        && auth
            .get("apiKeyExpiresAtMs")
            .and_then(|v| v.as_i64())
            .is_none_or(|ms| ms > now_ms())
}

pub(crate) fn parse_when(value: Option<&serde_json::Value>) -> Option<DateTime<Utc>> {
    match value? {
        serde_json::Value::Number(n) => DateTime::<Utc>::from_timestamp(n.as_i64()?, 0),
        serde_json::Value::String(s) => DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|t| t.with_timezone(&Utc)),
        _ => None,
    }
}

/// Windows from Claude's `/api/oauth/usage`: the 5-hour session and weekly
/// buckets, each a 0-100 `utilization` with an RFC3339 `resets_at`.
/// Whether CodeGraff may spend `slot`'s refresh token to read its usage.
///
/// Claude's refresh tokens are single-use. If CodeGraff spends the one the
/// running CLI also holds, the CLI's next refresh is refused once its access
/// token expires, hours later, and every run fails with "Authentication
/// failed" until someone signs in again. So a slot is refreshed only when the
/// live login is known to be another account holding another token. A live
/// login CodeGraff couldn't read (a `~/.claude.json` caught mid-write, a
/// Keychain that said no) leaves every slot alone, and so does a slot for
/// the live login's email filed under another key.
fn may_refresh_claude_slot(slot: &Slot, live: Option<&Detected>) -> bool {
    let Some(live) = live else {
        return false;
    };
    if slot.account_key == live.account_key
        || slot.profile.email.eq_ignore_ascii_case(&live.profile.email)
    {
        return false;
    }
    let refresh_token = |credentials: &serde_json::Value| {
        credentials
            .get("claudeAiOauth")
            .and_then(|oauth| str_field(oauth, "refreshToken"))
    };
    match (
        refresh_token(&slot.credentials),
        live.credentials.as_ref().and_then(refresh_token),
    ) {
        (Some(slot_token), Some(live_token)) => slot_token != live_token,
        _ => false,
    }
}

pub(crate) fn claude_usage_windows(body: &serde_json::Value) -> Option<UsageSnapshot> {
    let mut windows = Vec::new();
    for (key, label) in [
        ("five_hour", "Session"),
        ("seven_day", "Week"),
        ("seven_day_opus", "Opus"),
        ("seven_day_sonnet", "Sonnet"),
        ("seven_day_haiku", "Haiku"),
        ("fable", "Fable"),
        ("seven_day_fable", "Fable"),
    ] {
        if label == "Fable" && windows.iter().any(|w: &AgentUsageWindow| w.label == "Fable") {
            continue;
        }
        if let Some(w) = body.get(key)
            && let Some(utilization) = w.get("utilization").and_then(|v| v.as_f64())
        {
            windows.push(AgentUsageWindow {
                label: label.to_string(),
                used_fraction: (utilization / 100.0) as f32,
                resets_at: parse_when(w.get("resets_at")),
            });
        }
    }
    (!windows.is_empty()).then_some(UsageSnapshot {
        windows,
        plan_label: None,
        ..Default::default()
    })
}

/// The billing-cycle window from Cursor's `GetCurrentPeriodUsage`. The blended
/// percent is derived from spend/limit in cents: the payload's own
/// `totalPercentUsed` disagrees with the number Cursor's UI narrates ("You've
/// used 72% of your included usage" against `totalSpend`/`limit`, not the
/// precomputed 11.5). proto3 JSON omits zero-valued fields, so an absent
/// `limit` means unusable, not 0% — a synthetic 0% would render a healthy bar
/// for an account whose usage nobody knows.
fn cursor_usage_window(body: &serde_json::Value) -> Option<AgentUsageWindow> {
    let plan = body.get("planUsage")?;
    let limit = plan.get("limit").and_then(|v| v.as_f64())?;
    if limit <= 0.0 {
        return None;
    }
    let used = plan
        .get("totalSpend")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    Some(AgentUsageWindow {
        label: "Month".to_string(),
        used_fraction: (used / limit) as f32,
        resets_at: json_ms(body.get("billingCycleEnd")),
    })
}

/// Unix-millis timestamp arriving as a JSON number or proto3 int64 string.
fn json_ms(value: Option<&serde_json::Value>) -> Option<DateTime<Utc>> {
    let ms = match value? {
        serde_json::Value::Number(n) => n.as_i64()?,
        serde_json::Value::String(s) => s.parse::<i64>().ok()?,
        _ => return None,
    };
    DateTime::<Utc>::from_timestamp_millis(ms)
}

fn scan_openai_url(output: &str) -> Option<String> {
    let start = output.find("https://auth.openai.com/")?;
    let rest = &output[start..];
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

/// Path of the no-op "browser" script `start_codex_login` hands the CLI via
/// `BROWSER` so `codex login` doesn't open a second authorization tab (the
/// app opens the one tab). Unix only — `webbrowser` only consults `BROWSER`
/// on unix; elsewhere the CLI's own open is left as-is.
#[cfg(unix)]
fn ensure_noop_browser(root: &Path) -> Option<PathBuf> {
    const SCRIPT: &str = "#!/bin/sh\nexit 0\n";
    let path = root.join(".noop-browser");
    if std::fs::read_to_string(&path).ok().as_deref() != Some(SCRIPT) {
        std::fs::write(&path, SCRIPT).ok()?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).ok()?;
    }
    Some(path)
}

/// First JSONL frame with the given `ev` in a cursor-shim output accumulator.
fn scan_shim_event(output: &str, ev: &str) -> Option<serde_json::Value> {
    output.lines().find_map(|line| {
        let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
        (v.get("ev").and_then(|e| e.as_str()) == Some(ev)).then_some(v)
    })
}

fn scan_cursor_url(output: &str) -> Option<String> {
    str_field(&scan_shim_event(output, "auth-url")?, "url")
}

fn scan_shim_fatal(output: &str) -> Option<String> {
    str_field(&scan_shim_event(output, "fatal")?, "message")
}

type LoginChildHandles = (
    Arc<Mutex<Option<harness_adapters::process::Child>>>,
    Arc<Mutex<String>>,
    Arc<Mutex<Option<Option<i32>>>>,
);

/// Wire a spawned login child: both pipes accumulate into one output buffer
/// (the URL can land on either stream), and a monitor polls `try_wait` so the
/// child is reaped without owning it — the cancel path needs concurrent kill
/// access.
/// The coalescing key for an explicit recovery on this host: the route (harness, and whether it is
/// device authorization) and the account it renews.
/// `remote` = approved on another device (device code, or a relayed browser
/// sign-in), so it never attaches to a recovery whose browser is on the host.
fn reauth_route(harness: &str, remote: bool, account: &str) -> String {
    format!(
        "{harness}:{}:{account}",
        if remote { "device" } else { "browser" }
    )
}

fn wire_login_child(mut child: harness_adapters::process::Child) -> LoginChildHandles {
    let output = Arc::new(Mutex::new(String::new()));
    for pipe in [
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
    ]
    .into_iter()
    .flatten()
    {
        let sink = output.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut pipe = pipe;
            let mut buf = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                lock(&sink).push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        });
    }
    let child = Arc::new(Mutex::new(Some(child)));
    let exit: Arc<Mutex<Option<Option<i32>>>> = Arc::new(Mutex::new(None));
    {
        let child = child.clone();
        let exit = exit.clone();
        tokio::spawn(async move {
            loop {
                {
                    let mut slot = lock(&child);
                    match slot.as_mut().map(|c| c.try_wait()) {
                        None => break,
                        Some(Ok(Some(status))) => {
                            *lock(&exit) = Some(status.code());
                            *slot = None;
                            break;
                        }
                        Some(Ok(None)) => {}
                        Some(Err(_)) => {
                            *lock(&exit) = Some(None);
                            *slot = None;
                            break;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });
    }
    (child, output, exit)
}

/// Wait briefly for the login child to print its authorize URL (empty when it
/// exits or stays silent past the deadline — the flow still completes via
/// poll; the UI just can't offer an open-browser button).
async fn await_login_url(
    output: &Arc<Mutex<String>>,
    exit: &Arc<Mutex<Option<Option<i32>>>>,
    scan: fn(&str) -> Option<String>,
) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(url) = scan(&lock(output)) {
            break url;
        }
        if lock(exit).is_some() || Instant::now() > deadline {
            break String::new();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Minimal percent-encoding for OAuth query params (matches `encodeURIComponent`
/// for the constant inputs used here).
fn urlencode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 3);
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Atomic write via a same-dir temp file + rename; `secret` = 0600 from birth.
fn remove_if_exists(file: &Path) -> Result<(), EngineError> {
    match std::fs::remove_file(file) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

fn write_file_atomic(file: &Path, bytes: &[u8], secret: bool) -> Result<(), EngineError> {
    let tmp = file.with_extension(format!("tmp-{}", std::process::id()));
    {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        if secret {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = secret;
        let mut handle = options.open(&tmp)?;
        handle.write_all(bytes)?;
    }
    std::fs::rename(&tmp, file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claude_slot(key: &str, email: &str, refresh: &str) -> Slot {
        Slot {
            id: slot_id_for(HarnessId::ClaudeCode, key),
            harness: HarnessId::ClaudeCode,
            account_key: key.into(),
            profile: SlotProfile {
                email: email.into(),
                display_name: None,
                organization: None,
                plan: None,
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: serde_json::json!({
                "claudeAiOauth": { "accessToken": format!("access-{refresh}"), "refreshToken": refresh },
            }),
            claude_config: None,
            saved_at: 0,
            created_at: None,
        }
    }

    fn live_claude(key: &str, email: &str, refresh: Option<&str>) -> Detected {
        let slot = claude_slot(key, email, refresh.unwrap_or_default());
        Detected {
            account_key: slot.account_key,
            profile: slot.profile,
            credentials: refresh.map(|_| slot.credentials),
            claude_config: None,
        }
    }

    /// Spending a refresh token the running CLI also holds signs the CLI out
    /// when its access token next expires, so only a slot that is plainly
    /// another account, with its own token, is ever refreshed.
    #[test]
    fn only_another_accounts_own_token_is_refreshed() {
        let saved = claude_slot("uuid-a", "a@example.com", "token-a");
        let other = live_claude("uuid-b", "b@example.com", Some("token-b"));
        assert!(may_refresh_claude_slot(&saved, Some(&other)));

        for (why, live) in [
            ("live login unreadable", None),
            (
                "same account",
                Some(live_claude("uuid-a", "a@example.com", Some("token-a2"))),
            ),
            (
                "same email, older key",
                Some(live_claude("uuid-a2", "A@example.com", Some("token-a2"))),
            ),
            (
                "same token",
                Some(live_claude("uuid-b", "b@example.com", Some("token-a"))),
            ),
            (
                "live secret unreadable",
                Some(live_claude("uuid-b", "b@example.com", None)),
            ),
        ] {
            assert!(!may_refresh_claude_slot(&saved, live.as_ref()), "{why}");
        }
    }

    /// A stand-in for Claude's OAuth endpoints: usage always answers 401 (an
    /// expired access token) and every token request is counted.
    async fn fake_claude_oauth() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let refreshes = Arc::new(AtomicUsize::new(0));
        let counted = refreshes.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let reply = if request.starts_with(b"POST /v1/oauth/token") {
                    counted.fetch_add(1, Ordering::SeqCst);
                    let body =
                        r#"{"access_token":"fresh","refresh_token":"rotated","expires_in":28800}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .into()
                };
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });
        (base, refreshes)
    }

    /// The daily "Authentication failed": a usage load that caught
    /// `~/.claude.json` mid-write saw no live login, took the saved copy of
    /// it for another account, and spent the refresh token Claude Code
    /// was still holding.
    #[tokio::test]
    async fn usage_never_spends_the_live_logins_refresh_token() {
        use std::sync::atomic::Ordering;
        let (base, refreshes) = fake_claude_oauth().await;
        CLAUDE_ENDPOINT_OVERRIDE.with(|url| *url.borrow_mut() = Some(base));
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let config = AgentAccountsConfig {
            data_dir: home.join("data"),
            claude_config_dir: home.join("claude"),
            claude_config_file: home.join("claude.json"),
            codex_home: home.join("codex"),
            cursor_sdk_auth_file: home.join("cursor.json"),
            graff_home: home.to_path_buf(),
        };
        let accounts = AgentAccounts::new(config.clone());
        let live = claude_slot("uuid-a", "a@example.com", "token-a");
        accounts.write_slot(&live).unwrap();
        std::fs::create_dir_all(&config.claude_config_dir).unwrap();
        std::fs::write(config.claude_creds_file(), live.credentials.to_string()).unwrap();

        // Caught mid-write: Claude Code rewrites this file all the time.
        std::fs::write(&config.claude_config_file, "{\"oauthAccount\": {\"emailAdd").unwrap();
        accounts.list(true).await.unwrap();
        assert_eq!(
            refreshes.load(Ordering::SeqCst),
            0,
            "spent the live login's refresh token"
        );

        // Signed in to another account, the saved one is the slot's alone.
        std::fs::write(
            &config.claude_config_file,
            serde_json::json!({ "oauthAccount": { "accountUuid": "uuid-b", "emailAddress": "b@example.com" } })
                .to_string(),
        )
        .unwrap();
        std::fs::write(
            config.claude_creds_file(),
            serde_json::json!({ "claudeAiOauth": { "accessToken": "access-b", "refreshToken": "token-b" } })
                .to_string(),
        )
        .unwrap();
        accounts.list(true).await.unwrap();
        assert_eq!(
            refreshes.load(Ordering::SeqCst),
            1,
            "another account's slot still refreshes"
        );

        CLAUDE_ENDPOINT_OVERRIDE.with(|url| *url.borrow_mut() = None);
    }

    /// A Keychain the engine can't use (the search and the write both
    /// refused, as from an engine outside the login session) must not leave
    /// Claude Code signed out: the login lands in its credentials file,
    /// Claude Code's own fallback. An item it can't update would shadow that
    /// file, so then it errs with the way out.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn claude_login_falls_back_to_the_file_when_the_keychain_refuses() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let security = home.join("security");
        let item = home.join("item-exists");
        std::fs::write(
            &security,
            format!(
                "#!/bin/sh\n\
                 case \"$1\" in\n\
                 find-generic-password) [ -f '{}' ] && exit 0; exit 44 ;;\n\
                 add-generic-password) echo 'security: SecKeychainItemCreateFromContent (<default>): Unable to obtain authorization for this operation.' >&2; exit 1 ;;\n\
                 esac\nexit 1\n",
                item.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&security, std::fs::Permissions::from_mode(0o755)).unwrap();
        keychain::SECURITY_OVERRIDE.with(|path| *path.borrow_mut() = Some(security));

        let config = AgentAccountsConfig {
            data_dir: home.join("data"),
            claude_config_dir: home.join("claude"),
            claude_config_file: home.join("claude.json"),
            codex_home: home.join("codex"),
            cursor_sdk_auth_file: home.join("cursor.json"),
            graff_home: home.to_path_buf(),
        };
        let accounts = AgentAccounts::new(config.clone());
        let creds =
            serde_json::json!({ "claudeAiOauth": { "accessToken": "a", "refreshToken": "r" } });

        accounts
            .write_claude_credentials(&creds)
            .await
            .expect("falls back to the file");
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(config.claude_creds_file()).unwrap()).unwrap();
        assert_eq!(written, creds);
        assert_eq!(
            std::fs::metadata(config.claude_creds_file())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            accounts.read_claude_credentials().await.0,
            Some(creds.clone())
        );

        std::fs::remove_file(config.claude_creds_file()).unwrap();
        std::fs::write(&item, "").unwrap();
        let err = accounts.write_claude_credentials(&creds).await.unwrap_err();
        assert!(err.to_string().contains("/login"), "{err}");
        assert!(
            !config.claude_creds_file().exists(),
            "no file the Keychain item would shadow"
        );

        keychain::SECURITY_OVERRIDE.with(|path| *path.borrow_mut() = None);
    }

    #[test]
    fn recoveries_only_join_on_the_same_route_and_account() {
        let codex = reauth_route("codex", true, "account-a");
        assert_eq!(codex, reauth_route("codex", true, "account-a"));
        assert_ne!(
            codex,
            reauth_route("codex", true, "account-b"),
            "another account never joins"
        );
        assert_ne!(
            codex,
            reauth_route("codex", false, "account-a"),
            "nor another route"
        );
        assert_ne!(
            reauth_route("graff", false, "chatgpt-new"),
            reauth_route("graff", false, "xai"),
            "each graff provider is its own registration"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_anthropic_console_sign_in_takes_the_pasted_code() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let accounts = AgentAccounts::new(AgentAccountsConfig {
            data_dir: home.join("data"),
            claude_config_dir: home.join("claude"),
            claude_config_file: home.join("claude.json"),
            codex_home: home.join("codex"),
            cursor_sdk_auth_file: home.join("cursor.json"),
            graff_home: home.to_path_buf(),
        });
        // Stands in for `graff login anthropic`: reads the code `ant` asks for.
        let mut command = harness_adapters::process::Command::new("/bin/sh");
        command
            .args(["-c", "read code; echo \"✓ graff will use your Anthropic Console sign-in ($code)\""])
            .stdin(harness_adapters::process::Stdio::piped())
            .stdout(harness_adapters::process::Stdio::piped())
            .stderr(harness_adapters::process::Stdio::piped());
        let mut child = command.spawn().unwrap();
        let stdin = Arc::new(Mutex::new(child.stdin.take()));
        let (child, output, exit) = wire_login_child(child);
        lock(&accounts.inner.flows).insert(
            "fixture".into(),
            LoginFlow::Graff {
                provider: "anthropic".into(),
                child,
                started_at: Instant::now(),
                output: output.clone(),
                exit,
                before: None,
                first_registration: false,
                relay: None,
                stdin,
            },
        );
        assert!(accounts.complete_graff_paste("other", "x").await.is_none());
        accounts
            .complete_graff_paste("fixture", "  pasted-code#state \n")
            .await
            .unwrap()
            .unwrap();
        assert!(lock(&output).contains("(pasted-code#state)"));
        // The code went in once; a second paste has nothing to write to.
        assert!(accounts.complete_graff_paste("fixture", "again").await.unwrap().is_err());
    }

    #[tokio::test]
    async fn reauth_poll_activates_renewed_credentials_without_overwriting_them() {
        for (reauthenticate, same_account) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path();
            let config = AgentAccountsConfig {
                data_dir: home.join("data"),
                claude_config_dir: home.join("claude"),
                claude_config_file: home.join("claude.json"),
                codex_home: home.join("codex"),
                cursor_sdk_auth_file: home.join("cursor.json"),
                graff_home: home.to_path_buf(),
            };
            let live_file = config.codex_auth_file();
            let accounts = AgentAccounts::new(config);
            let claims = BASE64_URL.encode(br#"{"email":"fixture@example.invalid","https://api.openai.com/auth":{"chatgpt_account_id":"same-account"}}"#);
            let auth = |access: &str| serde_json::json!({"tokens":{"id_token":format!("header.{claims}.signature"),"access_token":access,"refresh_token":"fixture-refresh"}});
            let mut old = auth("expired-fixture");
            if !same_account {
                let claims = BASE64_URL.encode(br#"{"email":"other@example.invalid","https://api.openai.com/auth":{"chatgpt_account_id":"other-account"}}"#);
                old["tokens"]["id_token"] = serde_json::json!(format!("header.{claims}.signature"));
            }
            let renewed = auth("renewed-fixture");
            std::fs::create_dir_all(live_file.parent().unwrap()).unwrap();
            std::fs::write(&live_file, old.to_string()).unwrap();
            let temporary = home.join("login");
            std::fs::create_dir_all(&temporary).unwrap();
            std::fs::write(temporary.join("auth.json"), renewed.to_string()).unwrap();
            lock(&accounts.inner.flows).insert(
                "fixture".into(),
                LoginFlow::Spawned {
                    harness: HarnessId::Codex,
                    reauthenticate,
                    child: Arc::new(Mutex::new(None)),
                    home: temporary.clone(),
                    started_at: Instant::now(),
                    output: Arc::default(),
                    exit: Arc::new(Mutex::new(Some(Some(0)))),
                },
            );
            assert_eq!(
                accounts.poll_login("fixture").await.unwrap().status,
                AgentLoginStatus::Done
            );
            assert_eq!(
                read_json(&live_file).unwrap(),
                if reauthenticate || same_account {
                    renewed
                } else {
                    old
                }
            );
            assert!(!temporary.exists());
            assert!(!lock(&accounts.inner.flows).contains_key("fixture"));
        }
    }

    #[test]
    fn plan_labels() {
        assert_eq!(
            claude_plan(Some("claude_max"), Some("default_claude_max_20x")).as_deref(),
            Some("Max 20×")
        );
        assert_eq!(
            claude_plan(Some("claude_pro"), None).as_deref(),
            Some("Pro")
        );
        assert_eq!(
            claude_plan(Some("claude_team"), Some("weird")).as_deref(),
            Some("Team")
        );
        assert_eq!(claude_plan(Some("free"), None), None);
        assert_eq!(codex_plan(Some("plus")).as_deref(), Some("ChatGPT Plus"));
        assert_eq!(codex_plan(Some("free")).as_deref(), Some("ChatGPT Free"));
        assert_eq!(codex_plan(None), None);
    }

    #[test]
    fn codex_window_labels_track_the_window_span() {
        // Codex free tier: one 30-day window (observed live:
        // limit_window_seconds = 2_592_000) — NOT a week.
        assert_eq!(codex_window_label(2_592_000), "Month");
        // Plus: 5-hour primary + weekly secondary.
        assert_eq!(codex_window_label(18_000), "Session");
        assert_eq!(codex_window_label(604_800), "Week");
        // Unknown/absent span falls back to the shortest label.
        assert_eq!(codex_window_label(0), "Session");
    }

    #[test]
    fn claude_usage_windows_map_buckets_and_percent() {
        let body = serde_json::json!({
            "five_hour": { "utilization": 6.0, "resets_at": "2026-04-08T18:59:59Z" },
            "seven_day": { "utilization": 35.0, "resets_at": "2026-04-14T16:59:59Z" },
            "extra_usage": { "is_enabled": true },
        });
        let snapshot = claude_usage_windows(&body).expect("windows");
        assert_eq!(snapshot.plan_label, None);
        let labels: Vec<_> = snapshot.windows.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(labels, ["Session", "Week"]);
        assert!((snapshot.windows[0].used_fraction - 0.06).abs() < 1e-6);
        assert!((snapshot.windows[1].used_fraction - 0.35).abs() < 1e-6);
        assert_eq!(
            snapshot.windows[1].resets_at,
            Some(
                "2026-04-14T16:59:59Z"
                    .parse::<chrono::DateTime<Utc>>()
                    .unwrap()
            )
        );
    }

    #[test]
    fn claude_usage_windows_none_without_any_bucket() {
        // A 200 with only `extra_usage` (no rate windows) is not a snapshot —
        // the UI then says "Usage unavailable" instead of showing nothing.
        assert!(claude_usage_windows(&serde_json::json!({ "extra_usage": {} })).is_none());
        assert!(claude_usage_windows(&serde_json::json!({ "five_hour": {} })).is_none());
    }

    #[test]
    fn claude_usage_windows_include_model_and_deduplicated_fable() {
        let body = serde_json::json!({
            "five_hour": { "utilization": 10.0 },
            "seven_day": { "utilization": 20.0 },
            "seven_day_opus": { "utilization": 30.0 },
            "seven_day_sonnet": { "utilization": 40.0 },
            "seven_day_haiku": { "utilization": 50.0 },
            "fable": { "utilization": 85.0, "resets_at": "2026-04-14T16:59:59Z" },
            "seven_day_fable": { "utilization": 12.0 },
        });
        let snapshot = claude_usage_windows(&body).expect("windows");
        let pairs: Vec<_> = snapshot
            .windows
            .iter()
            .map(|w| (w.label.as_str(), (w.used_fraction * 100.0).round() as i32))
            .collect();
        assert_eq!(
            pairs,
            [
                ("Session", 10),
                ("Week", 20),
                ("Opus", 30),
                ("Sonnet", 40),
                ("Haiku", 50),
                ("Fable", 85),
            ]
        );
    }

    #[test]
    fn cursor_usage_window_derives_percent_from_spend_not_total_percent() {
        // Real payload flavor (observed shape): proto3 JSON with string int64
        // cycle bounds. `totalPercentUsed` (11.53) contradicts the derived
        // 28846/40000 = 72.1% that Cursor's own UI narrates — derive.
        let body = serde_json::json!({
            "billingCycleStart": "1768399334000",
            "billingCycleEnd": "1771077734000",
            "planUsage": {
                "totalSpend": 28846,
                "includedSpend": 23222,
                "bonusSpend": 5624,
                "remaining": 11154,
                "limit": 40000,
                "totalPercentUsed": 11.5384,
            },
            "displayMessage": "You've used 72% of your included usage",
        });
        let window = cursor_usage_window(&body).expect("window");
        assert_eq!(window.label, "Month");
        assert!((window.used_fraction - 0.72115).abs() < 1e-5);
        assert_eq!(
            window.resets_at,
            Some(chrono::DateTime::<Utc>::from_timestamp_millis(1_771_077_734_000).unwrap())
        );
    }

    #[test]
    fn cursor_usage_window_absent_limit_is_unusable_not_zero() {
        // proto3 JSON omits zero-valued fields: an account with no usage-based
        // spend simply lacks `limit` — never render a synthetic 0% bar.
        assert!(cursor_usage_window(&serde_json::json!({ "planUsage": {} })).is_none());
        assert!(cursor_usage_window(&serde_json::json!({ "planUsage": { "limit": 0 } })).is_none());
    }

    #[test]
    fn cursor_usage_window_no_spend_is_zero_percent() {
        let window = cursor_usage_window(&serde_json::json!({
            "billingCycleEnd": 1771077734000i64,
            "planUsage": { "limit": 40000 },
        }))
        .expect("window");
        assert_eq!(window.used_fraction, 0.0);
    }

    #[test]
    fn cursor_auth_parses_and_gates_on_expiry() {
        // The SDK's StoredSdkCredentials shape (credential-store.d.ts, 1.0.28).
        let live = serde_json::json!({
            "version": 1,
            "backendUrl": "https://api2.cursor.sh",
            "apiKey": "key_abc123",
            "apiKeyExpiresAtMs": now_ms() + 86_400_000,
            "email": "dev@example.com",
            "createdAtMs": now_ms() - 1000,
        });
        let detected = parse_cursor_auth(live.clone()).expect("parses");
        assert_eq!(detected.account_key, "dev@example.com");
        assert_eq!(detected.profile.email, "dev@example.com");
        assert_eq!(detected.profile.auth_kind, AgentAuthKind::Oauth);
        assert!(
            detected
                .profile
                .plan
                .as_deref()
                .unwrap()
                .starts_with("Key expires")
        );
        assert!(cursor_key_usable(&live));

        let expired = serde_json::json!({
            "version": 1,
            "apiKey": "key_abc123",
            "apiKeyExpiresAtMs": now_ms() - 1000,
        });
        let detected = parse_cursor_auth(expired.clone()).expect("expired still detects");
        assert_eq!(detected.profile.plan.as_deref(), Some("Key expired"));
        // No email → keyed (and labeled) off the key itself, codex-api-key style.
        assert!(detected.account_key.starts_with("api-key:"));
        assert!(!cursor_key_usable(&expired));

        // No expiry field = never expires.
        assert!(cursor_key_usable(&serde_json::json!({"apiKey": "k"})));
        assert!(parse_cursor_auth(serde_json::json!({"version": 1})).is_none());
    }

    #[test]
    fn cursor_shim_output_scan() {
        let output = concat!(
            "npm warn something unrelated\n",
            "{\"ev\":\"auth-url\",\"url\":\"https://cursor.com/loginDeepControl?challenge=x\"}\n",
        );
        assert_eq!(
            scan_cursor_url(output).as_deref(),
            Some("https://cursor.com/loginDeepControl?challenge=x")
        );
        assert_eq!(scan_cursor_url("no frames here"), None);
        assert_eq!(
            scan_shim_fatal("{\"ev\":\"fatal\",\"message\":\"cursor login failed: boom\"}\n")
                .as_deref(),
            Some("cursor login failed: boom")
        );
    }

    #[test]
    fn openai_url_scan() {
        assert_eq!(
            scan_openai_url("open https://auth.openai.com/authorize?x=1 in your browser\n")
                .as_deref(),
            Some("https://auth.openai.com/authorize?x=1")
        );
        assert_eq!(scan_openai_url("nothing here"), None);
    }

    #[cfg(unix)]
    #[test]
    fn noop_browser_script_is_stable_and_executable() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = ensure_noop_browser(root.path()).expect("script");
        assert!(path.ends_with(".noop-browser"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "#!/bin/sh\nexit 0\n"
        );
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(path.metadata().unwrap().permissions().mode() & 0o111 != 0);
        }
        // A second ensure is idempotent (same path, same content).
        assert_eq!(ensure_noop_browser(root.path()), Some(path));
    }

    #[test]
    fn urlencode_matches_encode_uri_component() {
        assert_eq!(
            urlencode("org:create_api_key user:profile"),
            "org%3Acreate_api_key%20user%3Aprofile"
        );
        assert_eq!(urlencode("https://a/b"), "https%3A%2F%2Fa%2Fb");
    }

    #[test]
    fn compose_claude_credentials_live_mcp_wins_over_stale_slot() {
        let target = serde_json::json!({
            "claudeAiOauth": { "accessToken": "alice" },
            "trustedDeviceToken": "alice-device",
            "mcpOAuth": { "github": { "accessToken": "stale" } },
            "pluginSecrets": { "old": true },
        });
        let live = serde_json::json!({
            "claudeAiOauth": { "accessToken": "bob" },
            "trustedDeviceToken": "bob-device",
            "mcpOAuth": { "github": { "accessToken": "live" } },
            "pluginSecrets": { "live": true },
        });
        let composed = compose_claude_credentials(&target, Some(&live));
        assert_eq!(composed["claudeAiOauth"]["accessToken"], "alice");
        assert_eq!(composed["trustedDeviceToken"], "alice-device");
        assert_eq!(composed["mcpOAuth"]["github"]["accessToken"], "live");
        assert_eq!(composed["pluginSecrets"]["live"], true);
        assert!(composed["pluginSecrets"].get("old").is_none());
    }

    #[test]
    fn compose_claude_credentials_does_not_resurrect_absent_live_mcp() {
        let target = serde_json::json!({
            "claudeAiOauth": { "accessToken": "alice" },
            "mcpOAuth": { "github": { "accessToken": "stale" } },
        });
        let live = serde_json::json!({
            "claudeAiOauth": { "accessToken": "bob" },
        });
        let composed = compose_claude_credentials(&target, Some(&live));
        assert_eq!(composed["claudeAiOauth"]["accessToken"], "alice");
        assert!(composed.get("mcpOAuth").is_none());
    }

    #[test]
    fn compose_claude_credentials_passthrough_without_live_or_oauth() {
        let target = serde_json::json!({
            "claudeAiOauth": { "accessToken": "alice" },
            "mcpOAuth": { "github": { "accessToken": "slot" } },
        });
        assert_eq!(compose_claude_credentials(&target, None), target);

        let api_key = serde_json::json!({ "apiKey": "sk-x" });
        let live = serde_json::json!({
            "claudeAiOauth": { "accessToken": "bob" },
            "mcpOAuth": { "github": { "accessToken": "live" } },
        });
        assert_eq!(
            compose_claude_credentials(&api_key, Some(&live)),
            api_key,
            "opaque/API-key shapes activate verbatim"
        );
    }

    #[test]
    fn with_claude_ai_oauth_keeps_sibling_keys() {
        let creds = serde_json::json!({
            "claudeAiOauth": { "accessToken": "old" },
            "mcpOAuth": { "github": { "accessToken": "keep" } },
        });
        let updated = with_claude_ai_oauth(&creds, serde_json::json!({ "accessToken": "new" }));
        assert_eq!(updated["claudeAiOauth"]["accessToken"], "new");
        assert_eq!(updated["mcpOAuth"]["github"]["accessToken"], "keep");
    }
}
