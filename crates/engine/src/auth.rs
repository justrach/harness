//! Auth — the engine owns the CodeGraff session for its device (feature-inventory §3.7,
//! ARCHITECTURE §5). Port of harness's `apps/backend/src/auth.ts`.
//!
//! The engine is a public OAuth client. It builds the CodeGraff authorize URL
//! with PKCE and delegates code exchange and refresh to the edge Worker
//! (`/auth/exchange`, `/auth/refresh`).
//!
//! Two modes:
//! - **Dev** (no CodeGraff client id configured, or the edge reports `auth: "dev"`): always
//!   signed in; the bearer IS the configured user id (current M2/M3 behavior).
//! - **CodeGraff**: authorization-code flow. Headed devices use a loopback callback server
//!   on the registered loopback port; headless devices use the paste-code flow (the redirect is the
//!   edge's hosted `/auth/cli/callback` page, which shows `state.code` to paste back via
//!   stdin or the `CompleteSignIn` RPC). The refresh token is persisted 0600 in the data
//!   dir; access tokens are cached with dual-clock expiry (monotonic AND wall, whichever
//!   aged more — see [`AccessEntry`]) and refreshed on demand plus by a background loop,
//!   so the device-room relay and room clients always dial with a live `?token=`, even
//!   on the first redial after a laptop wakes from sleep. A CodeGraff account gets a personal CodeGraff workspace; `SelectOrg`
//!   scopes refresh to that workspace.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use futures::FutureExt;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

use crate::EngineError;
use crate::http_error::describe_http_error;
use harness_rpc::TokenError;

const SIGN_IN_TTL: Duration = Duration::from_secs(15 * 60);
/// Refresh when the cached token has less than this much life left.
const TOKEN_SLACK: Duration = Duration::from_secs(30);
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// How often a signed-out sandbox looks at its token file again.
const SANDBOX_RESIGN_INTERVAL: Duration = Duration::from_secs(5);
const REFRESH_RETRY_BASE: Duration = Duration::from_secs(1);
/// DNS can recover without an OS path event. Keep polling even at the cap.
const REFRESH_RETRY_CAP: Duration = Duration::from_secs(5);

type RefreshFlight =
    futures::future::Shared<futures::future::BoxFuture<'static, Result<Option<String>, String>>>;

#[derive(Default)]
struct RefreshRetry {
    generation: u64,
    failures: u32,
    failure: Option<RefreshFailure>,
    /// The last refresh that failed without an answer (or was spared). Unlike
    /// `failure`, an explicit Retry doesn't clear it: only a success does.
    last_unanswered: Option<UnansweredRefresh>,
    /// A rejection right after unanswered attempts was retried once already.
    rejection_spared: bool,
}

/// Dual-clock timestamp for [`RefreshRetry::last_unanswered`]: monotonic alone
/// freezes across OS suspend (`mach_absolute_time` / `CLOCK_MONOTONIC`), while
/// wall clock alone is vulnerable to backward NTP steps. Taking the larger
/// elapsed duration matches [`AccessEntry`] and [`RefreshFailure`].
#[derive(Clone, Copy)]
struct UnansweredRefresh {
    at: tokio::time::Instant,
    wall: std::time::SystemTime,
}

impl UnansweredRefresh {
    fn now() -> Self {
        Self {
            at: tokio::time::Instant::now(),
            wall: std::time::SystemTime::now(),
        }
    }

    fn elapsed(&self) -> Duration {
        self.elapsed_at(tokio::time::Instant::now(), std::time::SystemTime::now())
    }

    fn elapsed_at(
        &self,
        mono_now: tokio::time::Instant,
        wall_now: std::time::SystemTime,
    ) -> Duration {
        let mono = mono_now.saturating_duration_since(self.at);
        let wall = wall_now.duration_since(self.wall).unwrap_or(Duration::ZERO);
        mono.max(wall)
    }
}

/// How long the edge replays a rotated refresh's answer (`refresh-leeway.ts`
/// `LEEWAY_MS` = 7 days). A rejection within this wall-clock window after an
/// unanswered attempt — including across multi-minute connectivity drops or
/// laptop sleep (#330, #331, codegraff#1612) — gets one retry before sign-out.
const REFRESH_REPLAY_WINDOW: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// A refresh rejection's cause, from the edge's own `{error}` text, as a fixed
/// category: logs name the kind, never the response body (#331).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshRejection {
    /// The edge could not verify the refresh credential at all.
    Invalid,
    /// The credential belongs to another account's workspace.
    Workspace,
    /// The request itself was malformed.
    Malformed,
    /// CodeGraff refused the grant: revoked, or already rotated by an
    /// attempt whose answer never arrived.
    Rejected,
    Unknown,
}

impl RefreshRejection {
    fn from_reason(reason: &str) -> Self {
        match reason {
            "invalid refresh credential" => Self::Invalid,
            "workspace does not belong to this account" => Self::Workspace,
            "missing refreshToken" | "bad request" => Self::Malformed,
            _ if reason.starts_with("CodeGraff rejected the grant") => Self::Rejected,
            _ => Self::Unknown,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Invalid => "invalid",
            Self::Workspace => "workspace",
            Self::Malformed => "malformed",
            Self::Rejected => "rejected",
            Self::Unknown => "unknown",
        }
    }

    /// Retrying cannot change these answers.
    fn definite(self) -> bool {
        matches!(self, Self::Invalid | Self::Workspace | Self::Malformed)
    }
}

struct RefreshFailure {
    message: String,
    at: tokio::time::Instant,
    wall: std::time::SystemTime,
    delay: Duration,
}

impl RefreshFailure {
    fn remaining(&self) -> Duration {
        let wall = self.wall.elapsed().unwrap_or(Duration::ZERO);
        self.delay.saturating_sub(self.at.elapsed().max(wall))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------
// Wire types (feature-inventory §2 AuthRpc)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthUser {
    pub id: String,
    pub email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_scenes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_traits: Option<harness_proto::CardTraits>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrgMembership {
    pub id: String,
    pub organization_id: String,
    pub name: String,
}

/// AuthStatus stream payload (`SignedOut | NeedsOrganization{user} |
/// SignedIn{user, orgId?}`). Serializes as the canonical [`harness_proto::AuthState`]
/// wire shape (`{"state": "signedIn", …}`) so every client parses one form.
#[derive(Debug, Clone, PartialEq)]
pub enum AuthState {
    SignedOut,
    NeedsOrganization {
        user: AuthUser,
    },
    SignedIn {
        user: AuthUser,
        org_id: Option<String>,
    },
}

impl AuthState {
    pub fn is_signed_in(&self) -> bool {
        matches!(self, AuthState::SignedIn { .. })
    }

    pub fn org_id(&self) -> Option<&str> {
        match self {
            AuthState::SignedIn { org_id, .. } => org_id.as_deref(),
            _ => None,
        }
    }

    pub fn user(&self) -> Option<&AuthUser> {
        match self {
            AuthState::SignedIn { user, .. } | AuthState::NeedsOrganization { user } => Some(user),
            AuthState::SignedOut => None,
        }
    }

    /// The proto wire twin — the one shape the engine emits over AuthStatus.
    pub fn to_proto(&self) -> harness_proto::AuthState {
        let profile = |user: &AuthUser| harness_proto::UserProfile {
            id: user.id.clone(),
            email: user.email.clone(),
            name: user.name.clone(),
            avatar_url: user.avatar_url.clone(),
            member_number: user.member_number,
            started_at: user.started_at,
            card_scenes: user.card_scenes,
            card_traits: user.card_traits,
        };
        match self {
            AuthState::SignedOut => harness_proto::AuthState::SignedOut,
            AuthState::NeedsOrganization { user } => harness_proto::AuthState::NeedsOrganization {
                user: profile(user),
            },
            AuthState::SignedIn { user, org_id } => harness_proto::AuthState::SignedIn {
                user: profile(user),
                org_id: org_id.clone(),
            },
        }
    }
}

impl Serialize for AuthState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_proto().serialize(serializer)
    }
}

// ---------------------------------------------------------------------------
// Config + construction
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct AuthConfig {
    /// Edge base URL (`/auth/*` routes).
    pub edge_url: String,
    /// Data dir for the persisted session (`session.json`, 0600).
    pub data_dir: PathBuf,
    /// CodeGraff client id; `None` = dev mode.
    pub codegraff_client_id: Option<String>,
    /// CodeGraff API base (authorize URL host).
    pub codegraff_api_base: String,
    /// Dev-mode bearer/user id (mirrors the old `HARNESS_EDGE_TOKEN` behavior).
    pub dev_user_id: String,
    /// Loopback callback port; `None` = ephemeral.
    pub callback_port: Option<u16>,
    /// A Codegraff cloud sandbox signs in with the lease-bound token its host keeps in this file
    /// (`HARNESS_SANDBOX_TOKEN_FILE`) instead of an OAuth session: no `session.json` is read or
    /// written, and the token is re-read on every refresh so a re-attached token is picked up.
    pub sandbox_token_file: Option<PathBuf>,
    /// The identity the edge vouched for at startup; set by [`Auth::sandbox_session`].
    sandbox_session: Option<SandboxSession>,
}

/// What `POST /auth/sandbox` answered at startup.
#[derive(Debug, Clone)]
pub struct SandboxSession {
    user: AuthUser,
    org_id: Option<String>,
    access_token: String,
}

impl AuthConfig {
    pub fn new(edge_url: impl Into<String>, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            edge_url: edge_url.into(),
            data_dir: data_dir.into(),
            codegraff_client_id: None,
            codegraff_api_base: "https://codegraff.com".into(),
            dev_user_id: "dev-user".into(),
            callback_port: Some(27643),
            sandbox_token_file: None,
            sandbox_session: None,
        }
    }

    /// Carry a startup sign-in made with [`sandbox_sign_in`] into [`Auth::new`].
    pub fn with_sandbox_session(mut self, session: SandboxSession) -> Self {
        self.sandbox_session = Some(session);
        self
    }
}

/// A sandbox token: the host writes `{"apiKey": "cg_lt_…"}` (or `{"token": …}`, or the bare token).
fn read_sandbox_token(path: &std::path::Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let raw = raw.trim();
    let token = match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(value) => value
            .get("apiKey")
            .or_else(|| value.get("token"))
            .and_then(|v| v.as_str())
            .map(str::to_owned)?,
        Err(_) => raw.to_owned(),
    };
    let hex = token.strip_prefix("cg_lt_")?;
    (hex.len() == 48 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then_some(token)
}

/// Ask the edge who this sandbox's token belongs to (`POST /auth/sandbox`). `Ok(None)` when the file
/// holds no token yet; an error is worth retrying (network) or fatal (the edge refused).
pub async fn sandbox_sign_in(
    edge_url: &str,
    token_file: &std::path::Path,
) -> Result<Option<SandboxSession>, EngineError> {
    let Some(token) = read_sandbox_token(token_file) else {
        return Ok(None);
    };
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Reply {
        user: AuthUser,
        org_id: Option<String>,
        access_token: String,
    }
    let http = reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| EngineError::Other(e.to_string()))?;
    let res = http
        .post(format!("{}/auth/sandbox", edge_url.trim_end_matches('/')))
        .json(&serde_json::json!({ "token": token }))
        .send()
        .await
        .map_err(|e| {
            EngineError::Other(format!(
                "could not reach the edge to sign this sandbox in: {}",
                describe_http_error(e)
            ))
        })?;
    if !res.status().is_success() {
        return Err(EngineError::Other(format!(
            "the edge refused this sandbox's token ({})",
            res.status().as_u16()
        )));
    }
    let reply: Reply = res.json().await.map_err(|e| {
        EngineError::Other(format!("malformed sandbox sign-in response: {}", describe_http_error(e)))
    })?;
    Ok(Some(SandboxSession {
        user: reply.user,
        org_id: reply.org_id,
        access_token: reply.access_token,
    }))
}

/// The persisted session (refresh token + user + last org scope).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredSession {
    refresh_token: String,
    user: AuthUser,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    org_id: Option<String>,
}

/// Access-token cache. Expiry ages the token's own lifetime (`exp - iat`) by
/// BOTH clocks, pessimistically. Monotonic alone (`Instant`) freezes across
/// system sleep (macOS `mach_absolute_time` and Linux `CLOCK_MONOTONIC` both
/// exclude suspend), so a laptop waking from hours of sleep presented a
/// wall-expired token that still read "fresh" — every room/relay redial got a
/// 401 with the same stale bearer and sync never recovered (user report).
/// Wall clock alone breaks under skewed device clocks (`exp` vs local time);
/// the elapsed-since-issue reading is skew-immune, and a BACKWARD wall step
/// (NTP correction) degrades harmlessly to the monotonic reading.
struct AccessEntry {
    token: String,
    ttl: Duration,
    got_at: Instant,
    got_wall: std::time::SystemTime,
}

impl AccessEntry {
    fn fresh(token: String) -> Self {
        let ttl = jwt_claims(&token)
            .and_then(|c| match (c.exp, c.iat) {
                (Some(exp), Some(iat)) if exp > iat => {
                    Some(Duration::from_secs((exp - iat) as u64))
                }
                _ => None,
            })
            .unwrap_or(Duration::from_secs(240));
        Self {
            token,
            ttl,
            got_at: Instant::now(),
            got_wall: std::time::SystemTime::now(),
        }
    }

    fn remaining(&self) -> Duration {
        let monotonic = self.got_at.elapsed();
        let wall = std::time::SystemTime::now()
            .duration_since(self.got_wall)
            .unwrap_or(Duration::ZERO);
        self.ttl.saturating_sub(monotonic.max(wall))
    }
}

struct AuthInner {
    config: AuthConfig,
    /// `Some(client_id)` = CodeGraff mode; `None` = dev mode.
    codegraff: Option<String>,
    /// Whether construction loaded a parseable CodeGraff session. This is an
    /// immutable startup fact: refresh or sign-out must not rewrite it.
    loaded_codegraff_session: bool,
    http: reqwest::Client,
    state_tx: watch::Sender<AuthState>,
    token_tx: watch::Sender<u64>,
    stored: Mutex<Option<StoredSession>>,
    access: Mutex<Option<AccessEntry>>,
    /// Pending OAuth states plus the cancellation generation that fences code
    /// exchanges already in flight when sign-out occurs.
    sign_in: Mutex<SignInLifecycle>,
    /// Single-flight refresh: CodeGraff refresh tokens are single-use (rotated per
    /// exchange); two concurrent refreshes would race and could revoke the session.
    refresh_gate: tokio::sync::Mutex<()>,
    refresh_flight: Mutex<Option<RefreshFlight>>,
    /// Failed refreshes are shared across every HTTP/WS token consumer, not
    /// just delayed by the background loop. Resettable without waiting on HTTP.
    refresh_retry: Mutex<RefreshRetry>,
    retry_tx: watch::Sender<u64>,
    /// Loopback callback listener port, bound lazily on the first headed sign-in.
    loopback: tokio::sync::Mutex<Option<u16>>,
}

#[derive(Default)]
struct SignInLifecycle {
    generation: u64,
    pending: HashMap<String, PendingSignIn>,
}

struct PendingSignIn {
    at: Instant,
    verifier: String,
    redirect_uri: String,
}

/// The auth service — cheap to clone by `Arc`.
#[derive(Clone)]
pub struct Auth {
    inner: Arc<AuthInner>,
}

/// Present while this device was signed out by a rejected refresh rather
/// than by the person; the app offers to sign back in until it is gone.
pub fn lost_session_marker(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("signed-out.notice")
}

impl Auth {
    /// Build from config: dev mode unless a CodeGraff client id is configured.
    pub fn new(config: AuthConfig) -> Self {
        let codegraff = config
            .codegraff_client_id
            .clone()
            .filter(|s| !s.trim().is_empty());
        let session_file = config.data_dir.join("session.json");
        let sandbox_token = config
            .sandbox_token_file
            .as_deref()
            .and_then(read_sandbox_token);
        let stored: Option<StoredSession> = if codegraff.is_some() && config.sandbox_token_file.is_some() {
            // A sandbox's identity is its lease token, never a session file.
            config.sandbox_session.as_ref().zip(sandbox_token).map(|(session, token)| StoredSession {
                refresh_token: token,
                user: session.user.clone(),
                org_id: session.org_id.clone(),
            })
        } else if codegraff.is_some() {
            std::fs::read_to_string(&session_file)
                .ok()
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .filter(|session: &StoredSession| {
                    !codegraff.as_deref().is_some_and(|id| id.starts_with("cg_client_"))
                        || session.refresh_token.starts_with("harness_rt_")
                })
        } else {
            None
        };
        let initial = match (&codegraff, &stored) {
            (None, _) => AuthState::SignedIn {
                user: AuthUser {
                    id: config.dev_user_id.clone(),
                    email: config.dev_user_id.clone(),
                    name: None,
                    avatar_url: None,
                    member_number: None,
                    started_at: None,
                    card_scenes: None,
                    card_traits: None,
                },
                org_id: None,
            },
            (Some(_), Some(session)) => state_for(session.user.clone(), session.org_id.clone()),
            (Some(_), None) => AuthState::SignedOut,
        };
        let loaded_codegraff_session = codegraff.is_some() && stored.is_some();
        let initial_access = config
            .sandbox_session
            .as_ref()
            .filter(|_| stored.is_some())
            .map(|session| AccessEntry::fresh(session.access_token.clone()));
        let (state_tx, _) = watch::channel(initial);
        let (token_tx, _) = watch::channel(0);
        let (retry_tx, _) = watch::channel(0);
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("construct CodeGraff auth HTTP client");
        Self {
            inner: Arc::new(AuthInner {
                config,
                codegraff,
                loaded_codegraff_session,
                http,
                state_tx,
                token_tx,
                stored: Mutex::new(stored),
                access: Mutex::new(initial_access),
                sign_in: Mutex::new(SignInLifecycle::default()),
                refresh_gate: tokio::sync::Mutex::new(()),
                refresh_flight: Mutex::new(None),
                refresh_retry: Mutex::new(RefreshRetry::default()),
                retry_tx,
                loopback: tokio::sync::Mutex::new(None),
            }),
        }
    }

    /// Like [`Auth::new`], but a loopback development edge may advertise dev
    /// auth. A remote edge cannot downgrade a CodeGraff session to a dev bearer.
    pub async fn detect(mut config: AuthConfig) -> Self {
        if config.codegraff_client_id.is_some() && is_loopback_http_url(&config.edge_url) {
            #[derive(Deserialize)]
            struct Health {
                auth: Option<String>,
            }
            let url = format!("{}/health", config.edge_url.trim_end_matches('/'));
            let probe = async {
                reqwest::Client::new()
                    .get(&url)
                    .timeout(Duration::from_secs(3))
                    .send()
                    .await
                    .ok()?
                    .json::<Health>()
                    .await
                    .ok()
            };
            if let Some(health) = probe.await
                && health.auth.as_deref() == Some("dev")
            {
                tracing::info!("auth: edge is in dev mode — using dev bearer");
                config.codegraff_client_id = None;
            }
        }
        Self::new(config)
    }

    pub fn codegraff_enabled(&self) -> bool {
        self.inner.codegraff.is_some()
    }

    /// True when construction loaded a parseable persisted CodeGraff session.
    /// The value stays true even if a later refresh revokes that session.
    pub fn loaded_codegraff_session(&self) -> bool {
        self.inner.loaded_codegraff_session
    }

    /// Live auth status (current value + changes).
    pub fn watch_state(&self) -> watch::Receiver<AuthState> {
        self.inner.state_tx.subscribe()
    }

    pub fn state(&self) -> AuthState {
        self.inner.state_tx.borrow().clone()
    }

    /// The signed-in user id — the identity that scopes workspace rooms
    /// (`ws3/{orgId}/{userId}`) and local storage (`orgs/{org}/{user}/`).
    /// Dev mode mirrors the edge's dev-bearer parsing (`user@org` → `user`,
    /// a bare token IS the user id). `None` = signed out (CodeGraff only).
    pub fn user_id(&self) -> Option<String> {
        if self.inner.codegraff.is_none() {
            let dev = &self.inner.config.dev_user_id;
            return Some(dev.split('@').next().unwrap_or(dev).to_string());
        }
        self.state().user().map(|u| u.id.clone())
    }

    /// Current bearer. Network failures preserve the session and return
    /// `TemporarilyUnavailable`; only absent/revoked credentials are `SignedOut`.
    /// Dev mode: the configured user id. CodeGraff: cached access token, refreshed when
    /// it has under 30s left.
    pub async fn access_token(&self) -> Result<String, TokenError> {
        if self.inner.codegraff.is_none() {
            return Ok(self.inner.config.dev_user_id.clone());
        }
        self.ensure_secure_transport()
            .map_err(|e| TokenError::TemporarilyUnavailable(e.to_string()))?;
        if let Some(entry) = &*lock(&self.inner.access)
            && entry.remaining() > TOKEN_SLACK
        {
            return Ok(entry.token.clone());
        }
        let result = self.refresh(None).await;
        // Sign-in/out may replace the session while a shared request is in
        // flight. Report the current credentials, never a discarded response's
        // `None` as a revocation of the replacement session.
        let _session = lock(&self.inner.sign_in);
        if lock(&self.inner.stored).is_none() {
            return Err(TokenError::SignedOut);
        }
        if let Some(entry) = &*lock(&self.inner.access)
            && entry.remaining() > TOKEN_SLACK
        {
            return Ok(entry.token.clone());
        }
        result
            .map_err(|e| TokenError::TemporarilyUnavailable(e.to_string()))?
            .ok_or_else(|| {
                TokenError::TemporarilyUnavailable("session changed during refresh; retry".into())
            })
    }

    /// Allow one fresh attempt after a connectivity hint or an explicit Retry.
    /// Consumers still serialize on the refresh gate and share its outcome.
    pub fn retry_refresh(&self) {
        let mut retry = lock(&self.inner.refresh_retry);
        retry.generation = retry.generation.wrapping_add(1);
        retry.failures = 0;
        retry.failure = None;
        self.inner.retry_tx.send_replace(retry.generation);
    }

    fn reset_refresh_session(&self) {
        let mut retry = lock(&self.inner.refresh_retry);
        retry.generation = retry.generation.wrapping_add(1);
        retry.failures = 0;
        retry.failure = None;
        retry.last_unanswered = None;
        retry.rejection_spared = false;
        self.inner.retry_tx.send_replace(retry.generation);
    }

    /// Sleep-until-near-expiry refresh loop so long-lived dials (relay, rooms) always
    /// have a live token to present on reconnect. No-op task in dev mode.
    pub fn spawn_refresh_loop(&self) -> tokio::task::JoinHandle<()> {
        let auth = self.clone();
        tokio::spawn(async move {
            if auth.inner.codegraff.is_none() {
                return;
            }
            let mut state_rx = auth.watch_state();
            let mut wake = harness_sync::wake::subscribe();
            let mut online = harness_sync::wake::subscribe_online();
            let mut retry_rx = auth.inner.retry_tx.subscribe();
            let mut profile_synced_for: Option<String> = None;
            loop {
                if !state_rx.borrow().is_signed_in() {
                    profile_synced_for = None;
                    if auth.inner.config.sandbox_token_file.is_some() {
                        // A sandbox whose token was refused (paused, re-attached, revoked) signs itself
                        // back in as soon as its file holds a token the edge accepts.
                        tokio::select! {
                            _ = tokio::time::sleep(SANDBOX_RESIGN_INTERVAL) => {
                                if let Err(err) = auth.resign_sandbox().await {
                                    tracing::debug!(error = %err, "auth: sandbox sign-in not ready");
                                }
                            }
                            changed = state_rx.changed() => {
                                if changed.is_err() { return; }
                            }
                        }
                        continue;
                    }
                    if state_rx.changed().await.is_err() {
                        return;
                    }
                    continue;
                }
                let (cached_token, remaining) = lock(&auth.inner.access)
                    .as_ref()
                    .map(|e| (Some(e.token.clone()), e.remaining()))
                    .unwrap_or((None, Duration::ZERO));
                let wait = remaining.saturating_sub(TOKEN_SLACK);
                if wait > Duration::ZERO {
                    if let Some(uid) = auth.state().user().map(|u| u.id.clone())
                        && profile_synced_for.as_deref() != Some(uid.as_str())
                        && let Some(token) = cached_token
                    {
                        profile_synced_for = Some(uid);
                        let auth_bg = auth.clone();
                        tokio::spawn(async move {
                            auth_bg.fetch_member_profile_with_token(&token).await;
                        });
                    }
                    // Re-evaluate at least once a minute rather than parking
                    // on one long timer: tokio timers ride the monotonic
                    // clock, which excludes system suspend — a laptop waking
                    // from sleep would otherwise wait the WHOLE original
                    // duration again before noticing the (wall-expired) token.
                    let wait = wait.min(Duration::from_secs(60));
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => { continue; }
                        changed = state_rx.changed() => {
                            if changed.is_err() { return; }
                            continue;
                        }
                        // Wake: the cached token is almost certainly
                        // wall-expired — refresh NOW so the reconnecting
                        // rooms/relays dial with live credentials instead of
                        // discovering staleness one 401 at a time.
                        _ = wake.recv() => {}
                    }
                }
                if auth.refresh(None).await.is_err() {
                    // A failed refresh is usually the network, not CodeGraff —
                    // retry the moment connectivity returns (online bus)
                    // instead of always waiting out the full pause.
                    while online.try_recv().is_ok() {}
                    let wait = lock(&auth.inner.refresh_retry)
                        .failure
                        .as_ref()
                        .map(RefreshFailure::remaining)
                        .unwrap_or(Duration::ZERO);
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = wake.recv() => { auth.retry_refresh(); }
                        _ = online.recv() => { auth.retry_refresh(); }
                        _ = retry_rx.changed() => {}
                    }
                }
            }
        })
    }

    // -- sign-in flows ------------------------------------------------------

    /// Begin a headed sign-in: returns the AuthKit authorize URL redirecting to our
    /// loopback callback server (bound lazily on the registered loopback port).
    pub async fn start_sign_in(&self) -> Result<String, EngineError> {
        if self.inner.codegraff.is_none() {
            return Ok(String::new()); // dev mode: nothing to do (TS parity)
        }
        self.ensure_secure_transport()?;
        let port = self.ensure_loopback().await?;
        Ok(self.begin_sign_in(&format!("http://127.0.0.1:{port}/callback")))
    }

    /// Begin a headless sign-in: the redirect is the edge's hosted paste-code page —
    /// nothing ever redirects to this machine, so the browser can be anywhere.
    pub fn start_headless_sign_in(&self) -> String {
        if self.inner.codegraff.is_none() {
            return String::new();
        }
        let edge = self.inner.config.edge_url.trim_end_matches('/');
        self.begin_sign_in(&format!("{edge}/auth/cli/callback"))
    }

    /// CodeGraff OAuth codes, refresh credentials, and room bearers must only
    /// travel over TLS. Plain HTTP remains available for an explicitly local
    /// development edge on a numeric loopback address.
    pub fn ensure_secure_transport(&self) -> Result<(), EngineError> {
        if self.inner.codegraff.is_none() {
            return Ok(());
        }
        for (name, raw) in [
            ("CodeGraff edge", self.inner.config.edge_url.as_str()),
            (
                "CodeGraff OAuth",
                self.inner.config.codegraff_api_base.as_str(),
            ),
        ] {
            validate_secure_url(name, raw).map_err(EngineError::Other)?;
        }
        Ok(())
    }

    /// Finish a headless sign-in with the pasted `state.code` string. The state half
    /// must match a sign-in started HERE (same CSRF discipline as the loopback flow).
    pub async fn complete_sign_in(&self, pasted: &str) -> Result<(), EngineError> {
        if self.inner.codegraff.is_none() {
            return Ok(());
        }
        let trimmed = pasted.trim();
        let (state, code) = trimmed.split_once('.').unwrap_or(("", ""));
        if state.is_empty() || code.is_empty() {
            return Err(EngineError::Other(
                "invalid or expired sign-in code — start sign-in again and paste the full code"
                    .into(),
            ));
        }
        let Some((generation, pending)) = self.take_pending(state) else {
            return Err(EngineError::Other(
                "invalid or expired sign-in code — start sign-in again and paste the full code"
                    .into(),
            ));
        };
        let result = self.exchange_code(code, &pending, state).await?;
        self.finish_sign_in(result, generation)
    }

    pub fn sign_out(&self) {
        let mut sign_in = lock(&self.inner.sign_in);
        self.clear_session(&mut sign_in);
        // Chosen, not lost: no "you've been signed out" notice.
        self.set_lost_session(false);
    }

    /// Leave (or clear) the marker the app shows "You've been signed out"
    /// from. A refresh the service rejected signs this device out without the
    /// person asking, and the next launch opens the local workspace: without
    /// the notice that reads as every chat having vanished.
    fn set_lost_session(&self, lost: bool) {
        if self.inner.config.sandbox_token_file.is_some() {
            return;
        }
        let path = lost_session_marker(&self.inner.config.data_dir);
        let outcome = if lost {
            std::fs::write(&path, chrono::Utc::now().to_rfc3339())
        } else {
            match std::fs::remove_file(&path) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
                _ => Ok(()),
            }
        };
        if let Err(err) = outcome {
            tracing::warn!(error = %err, "auth: failed to update the signed-out notice");
        }
    }

    fn clear_session(&self, sign_in: &mut SignInLifecycle) {
        sign_in.generation = sign_in.generation.wrapping_add(1);
        sign_in.pending.clear();
        *lock(&self.inner.stored) = None;
        *lock(&self.inner.access) = None;
        self.reset_refresh_session();
        self.persist::<&StoredSession>(None);
        self.inner.state_tx.send_replace(AuthState::SignedOut);
        self.inner
            .token_tx
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    }

    // -- organizations ------------------------------------------------------

    pub async fn list_orgs(&self) -> Result<Vec<OrgMembership>, EngineError> {
        if self.inner.codegraff.is_none() {
            return Ok(Vec::new());
        }
        #[derive(Deserialize)]
        struct Orgs {
            #[serde(default)]
            orgs: Vec<OrgMembership>,
        }
        let body: Orgs = self
            .authed_json(reqwest::Method::GET, "/auth/orgs", None)
            .await?;
        Ok(body.orgs)
    }

    /// Create an org (the edge makes us its first admin member) and scope to it.
    pub async fn create_org(&self, name: &str) -> Result<(), EngineError> {
        if self.inner.codegraff.is_none() {
            return Ok(());
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Created {
            organization_id: String,
        }
        let created: Created = self
            .authed_json(
                reqwest::Method::POST,
                "/auth/orgs",
                Some(serde_json::json!({ "name": name })),
            )
            .await?;
        self.select_org(&created.organization_id).await
    }

    /// Scope the session to an org: one refresh with `organizationId`; the state follows
    /// the returned token's `org_id` claim.
    pub async fn select_org(&self, organization_id: &str) -> Result<(), EngineError> {
        if self.inner.codegraff.is_none() {
            return Ok(());
        }
        let token = self.refresh(Some(organization_id)).await?;
        let scoped = token
            .as_deref()
            .and_then(jwt_claims)
            .and_then(|c| c.org_id)
            .is_some_and(|org| org == organization_id);
        if !scoped {
            return Err(EngineError::Other(
                "could not switch to that workspace — you may no longer be a member".into(),
            ));
        }
        Ok(())
    }

    // -- internals ----------------------------------------------------------

    fn begin_sign_in(&self, redirect_uri: &str) -> String {
        let state = uuid::Uuid::new_v4().to_string();
        let verifier = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()));
        {
            let mut sign_in = lock(&self.inner.sign_in);
            let cutoff = Instant::now();
            sign_in
                .pending
                .retain(|_, pending| cutoff.duration_since(pending.at) < SIGN_IN_TTL);
            sign_in.pending.insert(state.clone(), PendingSignIn {
                at: cutoff,
                verifier,
                redirect_uri: redirect_uri.to_owned(),
            });
        }
        let client_id = self.inner.codegraff.clone().unwrap_or_default();
        format!(
            "{}/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&scope=openid%20email%20offline_access&state={}&nonce={}&code_challenge={}&code_challenge_method=S256",
            self.inner.config.codegraff_api_base.trim_end_matches('/'),
            url_encode(&client_id),
            url_encode(redirect_uri),
            state,
            state,
            challenge
        )
    }

    /// Consume a pending sign-in state and capture its cancellation generation.
    /// `None` means unknown/expired (CSRF check).
    fn take_pending(&self, state: &str) -> Option<(u64, PendingSignIn)> {
        let mut sign_in = lock(&self.inner.sign_in);
        let now = Instant::now();
        sign_in
            .pending
            .retain(|_, pending| now.duration_since(pending.at) < SIGN_IN_TTL);
        Some((sign_in.generation, sign_in.pending.remove(state)?))
    }

    async fn exchange_code(&self, code: &str, pending: &PendingSignIn, nonce: &str) -> Result<SignInResult, EngineError> {
        self.ensure_secure_transport()?;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct GraffKey {
            api_key: String,
            email: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Exchange {
            user: WireUser,
            access_token: String,
            refresh_token: String,
            /// The graff CLI key the edge minted in this sign-in, when asked.
            #[serde(default)]
            graff_key: Option<GraffKey>,
        }
        // One sign-in covers the app and `graff` in the terminal: a device
        // whose graff has no key asks for one in this exchange.
        let graff = crate::codegraff_auth::CodegraffAuth::shared(&self.inner.config.data_dir);
        let want_graff_key = !graff.has_key();
        let url = format!(
            "{}/auth/exchange",
            self.inner.config.edge_url.trim_end_matches('/')
        );
        let res = self
            .inner
            .http
            .post(&url)
            .json(&serde_json::json!({
                "code": code,
                "codeVerifier": pending.verifier,
                "redirectUri": pending.redirect_uri,
                "nonce": nonce,
                "graffKey": want_graff_key,
                "deviceLabel": gethostname::gethostname().to_string_lossy(),
            }))
            .send()
            .await
            .map_err(|e| {
                EngineError::Other(format!(
                    "the edge is unreachable: {}",
                    describe_http_error(e)
                ))
            })?;
        if !res.status().is_success() {
            return Err(EngineError::Other(format!(
                "sign-in failed during token exchange ({}) — the code may have expired; start again",
                res.status().as_u16()
            )));
        }
        let body: Exchange = res.json().await.map_err(|e| {
            EngineError::Other(format!(
                "malformed exchange response: {}",
                describe_http_error(e)
            ))
        })?;
        if let Some(key) = body.graff_key
            && let Err(err) = graff.adopt_sign_in_key(&key.api_key, key.email).await
        {
            tracing::warn!(error = %err, "couldn't save the graff key from sign-in");
        }
        Ok(SignInResult {
            user: body.user.into_auth_user(None),
            access_token: body.access_token,
            refresh_token: body.refresh_token,
        })
    }

    /// Sign a sandbox back in from its token file (`POST /auth/sandbox`). Does nothing when the file
    /// holds no token or the session is already live.
    pub async fn resign_sandbox(&self) -> Result<(), EngineError> {
        let Some(path) = self.inner.config.sandbox_token_file.clone() else {
            return Ok(());
        };
        if self.state().is_signed_in() {
            return Ok(());
        }
        let Some(session) = sandbox_sign_in(&self.inner.config.edge_url, &path).await? else {
            return Ok(());
        };
        let Some(token) = read_sandbox_token(&path) else {
            return Ok(());
        };
        let org_id = session
            .org_id
            .clone()
            .or_else(|| jwt_claims(&session.access_token).and_then(|c| c.org_id));
        *lock(&self.inner.access) = Some(AccessEntry::fresh(session.access_token));
        *lock(&self.inner.stored) = Some(StoredSession {
            refresh_token: token,
            user: session.user.clone(),
            org_id: org_id.clone(),
        });
        self.reset_refresh_session();
        tracing::info!(email = %session.user.email, "auth: sandbox signed in");
        self.inner
            .state_tx
            .send_replace(state_for(session.user, org_id));
        self.inner
            .token_tx
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
        Ok(())
    }

    fn finish_sign_in(&self, result: SignInResult, generation: u64) -> Result<(), EngineError> {
        // Serialize the final commit with sign-out. A callback can consume its
        // OAuth state and spend time exchanging the code; if cancellation wins
        // during that await, its old generation must never restore credentials.
        let sign_in = lock(&self.inner.sign_in);
        if sign_in.generation != generation {
            return Err(EngineError::Other(
                "sign-in was canceled — start again from CodeGraff".into(),
            ));
        }
        let org_id = jwt_claims(&result.access_token).and_then(|c| c.org_id);
        *lock(&self.inner.access) = Some(AccessEntry::fresh(result.access_token));
        let session = StoredSession {
            refresh_token: result.refresh_token,
            user: result.user.clone(),
            org_id: org_id.clone(),
        };
        self.persist(Some(&session));
        self.set_lost_session(false);
        *lock(&self.inner.stored) = Some(session);
        self.reset_refresh_session();
        tracing::info!(email = %result.user.email, org = org_id.as_deref().unwrap_or("<none>"),
            "auth: signed in");
        self.inner
            .state_tx
            .send_replace(state_for(result.user, org_id));
        self.inner
            .token_tx
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
        Ok(())
    }

    /// Refresh the session (single-flight). `organization_id` migrates the CodeGraff
    /// session to that org; routine refreshes keep the current scope. Returns the new
    /// access token, `None` when signed out / the refresh could not run.
    async fn refresh(&self, organization_id: Option<&str>) -> Result<Option<String>, EngineError> {
        self.ensure_secure_transport()?;
        if organization_id.is_some() {
            return self.refresh_serialized(organization_id).await;
        }
        let flight = {
            let mut active = lock(&self.inner.refresh_flight);
            if let Some(flight) = active.as_ref() {
                flight.clone()
            } else {
                let auth = self.clone();
                // A room's connect timeout must not cancel a rotating refresh
                // token exchange that sibling rooms are also waiting for.
                let task = tokio::spawn(async move {
                    let result = auth
                        .refresh_serialized(None)
                        .await
                        .map_err(|e| e.to_string());
                    *lock(&auth.inner.refresh_flight) = None;
                    result
                });
                let flight = async move {
                    task.await
                        .map_err(|e| format!("refresh task stopped: {e}"))?
                }
                .boxed()
                .shared();
                *active = Some(flight.clone());
                flight
            }
        };
        flight.await.map_err(EngineError::Other)
    }

    async fn refresh_serialized(
        &self,
        organization_id: Option<&str>,
    ) -> Result<Option<String>, EngineError> {
        let _gate = self.inner.refresh_gate.lock().await;
        // Re-check under the gate: the refresh we queued behind may have done the work.
        if organization_id.is_none()
            && let Some(entry) = &*lock(&self.inner.access)
            && entry.remaining() > TOKEN_SLACK
        {
            return Ok(Some(entry.token.clone()));
        }
        let generation = {
            let retry = lock(&self.inner.refresh_retry);
            // An explicit org switch must not reuse another scope's error.
            if organization_id.is_none()
                && let Some(failure) = &retry.failure
                && !failure.remaining().is_zero()
            {
                return Err(EngineError::Other(failure.message.clone()));
            }
            retry.generation
        };
        let result = self.refresh_locked(organization_id).await;
        let mut retry = lock(&self.inner.refresh_retry);
        // A Retry/sign-in/sign-out during the request invalidates its cooldown.
        if organization_id.is_none() {
            match &result {
                Err(_) => retry.last_unanswered = Some(UnansweredRefresh::now()),
                Ok(_) => {
                    retry.last_unanswered = None;
                    retry.rejection_spared = false;
                }
            }
        }
        if retry.generation == generation {
            match &result {
                Err(err) if organization_id.is_none() => {
                    retry.failures = retry.failures.saturating_add(1);
                    let backoff =
                        REFRESH_RETRY_BASE.saturating_mul(1 << (retry.failures - 1).min(8));
                    let jitter =
                        Duration::from_millis(u64::from(uuid::Uuid::new_v4().as_bytes()[0]));
                    let delay = (backoff + jitter).min(REFRESH_RETRY_CAP);
                    tracing::warn!(error = %err, retry_ms = delay.as_millis() as u64,
                        "auth: refresh failed; cooling down");
                    retry.failure = Some(RefreshFailure {
                        message: err.to_string(),
                        at: tokio::time::Instant::now(),
                        wall: std::time::SystemTime::now(),
                        delay,
                    });
                }
                Ok(_) => {
                    retry.failures = 0;
                    retry.failure = None;
                }
                Err(_) => {}
            }
        }
        result
    }

    /// Called only while holding the gate, including org-scoped refreshes.
    async fn refresh_locked(
        &self,
        organization_id: Option<&str>,
    ) -> Result<Option<String>, EngineError> {
        let (generation, refresh_token) = {
            let sign_in = lock(&self.inner.sign_in);
            let mut stored = lock(&self.inner.stored);
            // A re-attached sandbox token replaces the old one in its file; pick it up before asking.
            if let Some(path) = &self.inner.config.sandbox_token_file
                && let Some(token) = read_sandbox_token(path)
                && let Some(session) = stored.as_mut()
            {
                session.refresh_token = token;
            }
            let Some(refresh_token) = stored.as_ref().map(|s| s.refresh_token.clone()) else {
                return Ok(None);
            };
            (sign_in.generation, refresh_token)
        };
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct RefreshBody<'a> {
            refresh_token: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            organization_id: Option<&'a str>,
        }
        let url = format!(
            "{}/auth/refresh",
            self.inner.config.edge_url.trim_end_matches('/')
        );
        let res = self
            .inner
            .http
            .post(&url)
            .json(&RefreshBody {
                refresh_token: &refresh_token,
                organization_id,
            })
            .send()
            .await;
        let res = match res {
            Ok(res) => res,
            Err(err) => {
                // Network failure is transient: keep the session, but surface the
                // error so the background loop applies its retry delay.
                return Err(EngineError::Other(format!(
                    "could not reach the edge during refresh: {}",
                    describe_http_error(err)
                )));
            }
        };
        let status = res.status().as_u16();
        if (400..500).contains(&status) && !matches!(status, 408 | 429) && organization_id.is_none()
        {
            // Timeouts/rate limits are retryable. Other 4xx responses mean a
            // rejected refresh (revoked session, deleted user), which retrying
            // won't fix: degrade to SignedOut so every downstream retry loop
            // quiets down. (Org-switch refreshes are exempt: a 4xx there means
            // "not a member", not a dead session.)
            // The edge's `{error}` names the cause (an invalid credential,
            // CodeGraff's grant refusal, a workspace mismatch), which the
            // status alone cannot tell apart.
            let reason = res
                .json::<serde_json::Value>()
                .await
                .ok()
                .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_owned))
                .unwrap_or_default();
            let kind = RefreshRejection::from_reason(&reason);
            // The lost-answer shape: attempts went unanswered, then the edge
            // rejects the rotated token. Retry once before signing out; a
            // definite cause, or a second rejection, still signs out.
            let spare = !kind.definite() && {
                let mut retry = lock(&self.inner.refresh_retry);
                let recent = retry
                    .last_unanswered
                    .is_some_and(|at| at.elapsed() < REFRESH_REPLAY_WINDOW);
                let spare = recent && !retry.rejection_spared;
                retry.rejection_spared |= spare;
                spare
            };
            let mut sign_in = lock(&self.inner.sign_in);
            if sign_in.generation != generation
                || lock(&self.inner.stored)
                    .as_ref()
                    .is_none_or(|s| s.refresh_token != refresh_token)
            {
                return Ok(None);
            }
            if spare {
                tracing::warn!(
                    status,
                    kind = kind.as_str(),
                    "auth: refresh rejected right after unanswered attempts; retrying once before signing out"
                );
                return Err(EngineError::Other(format!(
                    "refresh rejected ({status}, {}); retrying once",
                    kind.as_str()
                )));
            }
            tracing::warn!(
                status,
                kind = kind.as_str(),
                "auth: refresh rejected — signing out"
            );
            self.clear_session(&mut sign_in);
            self.set_lost_session(true);
            return Ok(None);
        }
        if !res.status().is_success() {
            return Err(EngineError::Other(format!("refresh failed ({status})")));
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Tokens {
            access_token: String,
            refresh_token: String,
        }
        let tokens: Tokens = res.json().await.map_err(|e| {
            EngineError::Other(format!(
                "malformed refresh response: {}",
                describe_http_error(e)
            ))
        })?;
        let sign_in = lock(&self.inner.sign_in);
        if sign_in.generation != generation
            || lock(&self.inner.stored)
                .as_ref()
                .is_none_or(|s| s.refresh_token != refresh_token)
        {
            return Ok(None);
        }
        let org_id = jwt_claims(&tokens.access_token).and_then(|c| c.org_id);
        let entry = AccessEntry::fresh(tokens.access_token.clone());
        tracing::info!(ttl_s = entry.ttl.as_secs(), "auth: access token refreshed");
        *lock(&self.inner.access) = Some(entry);
        let (user, org_changed) = {
            let mut stored = lock(&self.inner.stored);
            match stored.as_mut() {
                Some(session) => {
                    let changed = session.org_id != org_id;
                    session.refresh_token = tokens.refresh_token;
                    session.org_id = org_id.clone();
                    (session.user.clone(), changed)
                }
                None => return Ok(None), // signed out mid-refresh
            }
        };
        self.persist(lock(&self.inner.stored).as_ref());
        if org_changed {
            self.inner.state_tx.send_replace(state_for(user, org_id));
        }
        self.inner
            .token_tx
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
        Ok(Some(tokens.access_token))
    }

    fn session_file(&self) -> PathBuf {
        self.inner.config.data_dir.join("session.json")
    }

    /// Persist (0600) or remove the stored session. Never panics: a disk error degrades
    /// to a logged warning, not a crash mid-refresh.
    fn persist<S: std::borrow::Borrow<StoredSession>>(&self, session: Option<S>) {
        // A sandbox's identity is its lease token: nothing is ever written to (or removed from) disk.
        if self.inner.config.sandbox_token_file.is_some() {
            return;
        }
        let path = self.session_file();
        let outcome = match session {
            Some(session) => serde_json::to_vec(session.borrow())
                .map_err(std::io::Error::other)
                .and_then(|bytes| write_private(&path, &bytes)),
            None => match std::fs::remove_file(&path) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
                _ => Ok(()),
            },
        };
        if let Err(err) = outcome {
            tracing::warn!(error = %err, "auth: failed to persist session");
        }
    }

    async fn authed_json<T: serde::de::DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<T, EngineError> {
        let token = self.access_token().await?;
        let url = format!(
            "{}{}",
            self.inner.config.edge_url.trim_end_matches('/'),
            path
        );
        let mut req = self.inner.http.request(method, &url).bearer_auth(token);
        if let Some(body) = body {
            req = req.json(&body);
        }
        let res = req.send().await.map_err(|e| {
            EngineError::Other(format!(
                "the edge is unreachable: {}",
                describe_http_error(e)
            ))
        })?;
        if !res.status().is_success() {
            return Err(EngineError::Other(format!(
                "workspace request failed ({})",
                res.status().as_u16()
            )));
        }
        res.json::<T>().await.map_err(|e| {
            EngineError::Other(format!("malformed response: {}", describe_http_error(e)))
        })
    }

    // -- loopback callback server ------------------------------------------

    /// Bind the loopback callback listener (idempotent); returns its port.
    async fn ensure_loopback(&self) -> Result<u16, EngineError> {
        let mut slot = self.inner.loopback.lock().await;
        if let Some(port) = *slot {
            return Ok(port);
        }
        let requested = self.inner.config.callback_port.unwrap_or(0);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", requested))
            .await
            .map_err(|e| EngineError::Other(format!("sign-in callback bind failed: {e}")))?;
        let port = listener
            .local_addr()
            .map_err(|e| EngineError::Other(format!("sign-in callback addr: {e}")))?
            .port();
        *slot = Some(port);
        let weak = Arc::downgrade(&self.inner);
        tokio::spawn(loopback_loop(listener, weak));
        tracing::info!(port, "auth: sign-in callback listening");
        Ok(port)
    }

    /// Best-effort refresh of CodeGraff member card fields (`GET /auth/me`).
    /// Failures or 404s never revoke or disrupt the live auth session.
    pub async fn refresh_member_profile(&self) -> Result<(), EngineError> {
        if self.inner.codegraff.is_none() {
            return Ok(());
        }
        let token = self
            .access_token()
            .await
            .map_err(|e| EngineError::Other(e.to_string()))?;
        self.fetch_member_profile_with_token(&token).await;
        Ok(())
    }

    async fn fetch_member_profile_with_token(&self, token: &str) {
        if self.inner.codegraff.is_none() {
            return;
        }
        #[derive(Deserialize)]
        struct MeResponse {
            user: WireUser,
        }
        let url = format!(
            "{}/auth/me",
            self.inner.config.edge_url.trim_end_matches('/')
        );
        let Ok(res) = self.inner.http.get(&url).bearer_auth(token).send().await else {
            return;
        };
        if !res.status().is_success() {
            return;
        }
        let Ok(body) = res.json::<MeResponse>().await else {
            return;
        };
        let updated_pair = {
            let _sign_in = lock(&self.inner.sign_in);
            let mut stored = lock(&self.inner.stored);
            match stored.as_mut() {
                Some(session) if session.user.id == body.user.id => {
                    let prev = session.user.clone();
                    let next = body.user.into_auth_user(Some(&prev.email));
                    let merged = AuthUser {
                        id: next.id,
                        email: next.email,
                        name: next.name.or(prev.name.clone()),
                        avatar_url: next.avatar_url.or(prev.avatar_url.clone()),
                        member_number: next.member_number.or(prev.member_number),
                        started_at: next.started_at.or(prev.started_at),
                        card_scenes: next.card_scenes.or(prev.card_scenes),
                        card_traits: next.card_traits.or(prev.card_traits),
                    };
                    if merged != prev {
                        session.user = merged.clone();
                        Some((merged, session.org_id.clone(), session.clone()))
                    } else {
                        None
                    }
                }
                _ => None,
            }
        };
        let Some((user, org_id, session)) = updated_pair else {
            return;
        };
        self.persist(Some(&session));
        self.inner.state_tx.send_replace(state_for(user, org_id));
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireUser {
    id: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    first_name: Option<String>,
    #[serde(default)]
    last_name: Option<String>,
    #[serde(default)]
    avatar_url: Option<String>,
    #[serde(default)]
    member_number: Option<u64>,
    #[serde(default)]
    started_at: Option<i64>,
    #[serde(default)]
    card_scenes: Option<u32>,
    #[serde(default)]
    card_traits: Option<harness_proto::CardTraits>,
}

impl WireUser {
    fn resolved_name(&self) -> Option<String> {
        if let Some(name) = self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(name.to_owned());
        }
        let joined = [&self.first_name, &self.last_name]
            .into_iter()
            .flatten()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        (!joined.is_empty()).then_some(joined)
    }

    fn into_auth_user(self, fallback_email: Option<&str>) -> AuthUser {
        let name = self.resolved_name();
        let email = self
            .email
            .filter(|s| !s.trim().is_empty())
            .or_else(|| fallback_email.map(str::to_owned))
            .unwrap_or_default();
        AuthUser {
            id: self.id,
            email,
            name,
            avatar_url: self.avatar_url.filter(|s| !s.trim().is_empty()),
            member_number: self.member_number,
            started_at: self.started_at,
            card_scenes: self.card_scenes,
            card_traits: self.card_traits,
        }
    }
}

struct SignInResult {
    user: AuthUser,
    access_token: String,
    refresh_token: String,
}

fn state_for(user: AuthUser, org_id: Option<String>) -> AuthState {
    // Every user must belong to an organization before the product opens up; an org-less
    // session is `NeedsOrganization`, which the UI gates on.
    match org_id {
        Some(org_id) => AuthState::SignedIn {
            user,
            org_id: Some(org_id),
        },
        None => AuthState::NeedsOrganization { user },
    }
}

/// The relay/room token seam: `Auth` IS a [`harness_rpc::TokenSource`], so the host relay
/// and link cache always dial with a fresh bearer after refreshes.
#[async_trait::async_trait]
impl harness_rpc::TokenSource for Auth {
    async fn token(&self) -> Result<String, TokenError> {
        if self.inner.codegraff.is_some() && !self.state().is_signed_in() {
            return Err(TokenError::SignedOut);
        }
        self.access_token().await
    }

    fn subscribe(&self) -> Option<watch::Receiver<u64>> {
        Some(self.inner.token_tx.subscribe())
    }
}

// ---------------------------------------------------------------------------
// Loopback HTTP (hand-rolled: no HTTP server dependency in the engine)
// ---------------------------------------------------------------------------

async fn loopback_loop(listener: tokio::net::TcpListener, inner: Weak<AuthInner>) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            break;
        };
        let Some(inner) = inner.upgrade() else { break };
        tokio::spawn(async move {
            if let Err(err) = handle_loopback_conn(stream, Auth { inner }).await {
                tracing::debug!(error = %err, "auth: callback connection failed");
            }
        });
    }
}

async fn handle_loopback_conn(
    mut stream: tokio::net::TcpStream,
    auth: Auth,
) -> Result<(), std::io::Error> {
    // Read the request head (bounded; we only need the request line).
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    loop {
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut chunk))
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "header read"))??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 16 * 1024 {
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf);
    let request_line = head.lines().next().unwrap_or_default();
    let target = request_line.split_whitespace().nth(1).unwrap_or("");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));

    let (status, body) = if path != "/callback" {
        ("404 Not Found", page("Not found."))
    } else {
        let params: HashMap<String, String> = query
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| (k.to_string(), url_decode(v)))
            .collect();
        let code = params.get("code");
        let state = params.get("state");
        let invalid_callback = || {
            (
                "400 Bad Request",
                page("Invalid or expired sign-in link. Start again from CodeGraff."),
            )
        };
        match (code, state) {
            (Some(code), Some(state)) => match auth.take_pending(state) {
                Some((generation, pending)) => match auth.exchange_code(code, &pending, state).await {
                    Ok(result) => match auth.finish_sign_in(result, generation) {
                        Ok(()) => (
                            "200 OK",
                            page("Signed in. You can close this tab and return to CodeGraff."),
                        ),
                        Err(err) => {
                            tracing::info!(error = %err, "auth: discarded canceled callback exchange");
                            (
                                "409 Conflict",
                                page(
                                    "This sign-in was canceled. Start again from CodeGraff if you still want to enable sync.",
                                ),
                            )
                        }
                    },
                    Err(err) => {
                        tracing::warn!(error = %err, "auth: loopback code exchange failed");
                        (
                            "502 Bad Gateway",
                            page("Sign-in failed during token exchange — check the CodeGraff logs."),
                        )
                    }
                },
                None => invalid_callback(),
            },
            _ => invalid_callback(),
        }
    };
    let response = format!(
        "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

fn page(message: &str) -> String {
    format!("<html><body style='font-family:sans-serif;padding:2rem'>{message}</body></html>")
}

// ---------------------------------------------------------------------------
// Small utilities (JWT claims, base64url, URL encoding, 0600 writes)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct JwtClaims {
    #[serde(default)]
    exp: Option<i64>,
    #[serde(default)]
    iat: Option<i64>,
    #[serde(default)]
    org_id: Option<String>,
}

/// Decode (without verifying — the edge verifies) the JWT payload claims. Total: a
/// malformed token yields `None`, never a panic.
fn jwt_claims(token: &str) -> Option<JwtClaims> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64url_decode(payload)?;
    serde_json::from_slice(&bytes).ok()
}

fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4 + 3);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for byte in input.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => continue,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn url_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(byte) => {
                        out.push(byte);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn is_loopback_http_url(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
}

pub(crate) fn validate_secure_url(name: &str, raw: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(raw).map_err(|_| format!("{name} URL is invalid"))?;
    if url.scheme() == "https" || is_loopback_http_url(raw) {
        Ok(())
    } else {
        Err(format!(
            "{name} must use HTTPS (plain HTTP is allowed only on loopback)"
        ))
    }
}

/// Atomically replace a refresh-credential file, readable only by its owner.
/// A pre-existing symlink is replaced rather than followed.
fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let temp = path.with_file_name(format!(".session-{}.tmp", uuid::Uuid::new_v4().simple()));
        let result = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            std::fs::rename(&temp, path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_rejections_are_categorized_from_the_edge_text() {
        for (reason, kind, definite) in [
            ("invalid refresh credential", "invalid", true),
            (
                "workspace does not belong to this account",
                "workspace",
                true,
            ),
            ("missing refreshToken", "malformed", true),
            ("CodeGraff rejected the grant (400)", "rejected", false),
            ("", "unknown", false),
            ("something new", "unknown", false),
        ] {
            let rejection = RefreshRejection::from_reason(reason);
            assert_eq!(rejection.as_str(), kind, "{reason}");
            assert_eq!(rejection.definite(), definite, "{reason}");
        }
    }

    #[test]
    fn oauth_transport_requires_tls_outside_loopback() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = AuthConfig::new("http://edge.example", dir.path());
        config.codegraff_client_id = Some("cg_client_test".into());
        let auth = Auth::new(config);
        assert!(auth.ensure_secure_transport().is_err());

        let mut local = AuthConfig::new("http://127.0.0.1:8787", dir.path());
        local.codegraff_client_id = Some("cg_client_test".into());
        assert!(Auth::new(local).ensure_secure_transport().is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn private_session_write_replaces_symlink_without_following_it() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::write(&outside, b"unchanged").unwrap();
        let session = dir.path().join("session.json");
        symlink(&outside, &session).unwrap();

        write_private(&session, b"private-token").unwrap();
        assert_eq!(std::fs::read(&outside).unwrap(), b"unchanged");
        assert_eq!(std::fs::read(&session).unwrap(), b"private-token");
        assert!(
            !std::fs::symlink_metadata(&session)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::metadata(&session).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[tokio::test]
    async fn concurrent_dns_failure_is_shared_with_http_and_room_consumers() {
        use crate::http_error::test_support::FailingDns;
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("session.json"),
            r#"{"refreshToken":"refresh-secret","user":{"id":"user_1","email":"u@example.com"},"orgId":"org_1"}"#,
        ).unwrap();
        let mut config = AuthConfig::new("https://edge.invalid", dir.path());
        config.codegraff_client_id = Some("client_test".into());
        let mut auth = Auth::new(config);
        let dns = Arc::new(FailingDns::default());
        Arc::get_mut(&mut auth.inner).unwrap().http = dns.client();

        let barrier = Arc::new(tokio::sync::Barrier::new(20));
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..20 {
            let auth = auth.clone();
            let barrier = barrier.clone();
            tasks.spawn(async move {
                barrier.wait().await;
                auth.access_token().await
            });
        }
        let mut failures = Vec::new();
        while let Some(result) = tasks.join_next().await {
            match result.unwrap() {
                Err(TokenError::TemporarilyUnavailable(reason)) => failures.push(reason),
                other => panic!("DNS failure misclassified: {other:?}"),
            }
        }
        let reason = &failures[0];
        assert!(reason.contains("injected DNS lookup failure"), "{reason}");
        assert!(!reason.contains("refresh-secret"));
        assert!(failures.iter().all(|failure| failure == reason));

        let edge = crate::EdgeConfig::new("https://edge.invalid", Arc::new(auth.clone()));
        assert!(matches!(
            edge.room_url("/registry/org_1/ws").url().await,
            Err(harness_sync::SyncError::TemporarilyUnavailable(message)) if &message == reason
        ));
        assert!(matches!(
            auth.list_orgs().await,
            Err(EngineError::Token(TokenError::TemporarilyUnavailable(message))) if &message == reason
        ));
        assert_eq!(
            dns.calls.load(Ordering::SeqCst),
            1,
            "cooldown must cover all consumers"
        );
        assert!(auth.state().is_signed_in());
        assert!(dir.path().join("session.json").exists());
    }

    #[test]
    fn base64url_round_trips_jwt_payload() {
        let payload = br#"{"exp":100,"iat":40,"org_id":"org_1"}"#;
        // Standard base64url without padding (as JWTs use).
        let encoded = {
            const ALPHABET: &[u8] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
            let mut out = String::new();
            for chunk in payload.chunks(3) {
                let b = [
                    chunk[0],
                    *chunk.get(1).unwrap_or(&0),
                    *chunk.get(2).unwrap_or(&0),
                ];
                let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
                out.push(ALPHABET[(n >> 18) as usize & 63] as char);
                out.push(ALPHABET[(n >> 12) as usize & 63] as char);
                if chunk.len() > 1 {
                    out.push(ALPHABET[(n >> 6) as usize & 63] as char);
                }
                if chunk.len() > 2 {
                    out.push(ALPHABET[n as usize & 63] as char);
                }
            }
            out
        };
        assert_eq!(
            base64url_decode(&encoded).as_deref(),
            Some(payload.as_slice())
        );
        let token = format!("h.{encoded}.sig");
        let claims = jwt_claims(&token).expect("claims decode");
        assert_eq!(claims.exp, Some(100));
        assert_eq!(claims.iat, Some(40));
        assert_eq!(claims.org_id.as_deref(), Some("org_1"));
    }

    #[test]
    fn url_coding_round_trips() {
        let raw = "http://127.0.0.1:1234/callback?x=a b&y=%";
        assert_eq!(url_decode(&url_encode(raw)), raw);
        assert_eq!(url_encode("a b"), "a%20b");
    }

    #[test]
    fn auth_state_serializes_as_proto_shape() {
        let user = AuthUser {
            id: "u1".into(),
            email: "u@x".into(),
            name: None,
            avatar_url: None,
            member_number: None,
            started_at: None,
            card_scenes: None,
            card_traits: None,
        };
        let signed_in = AuthState::SignedIn {
            user: user.clone(),
            org_id: Some("org_1".into()),
        };
        let value = serde_json::to_value(&signed_in).expect("json");
        assert_eq!(
            value,
            serde_json::json!({
                "state": "signedIn",
                "user": {"id": "u1", "email": "u@x", "name": null},
                "orgId": "org_1",
            })
        );
        // The proto type itself round-trips the emitted value.
        let parsed: harness_proto::AuthState = serde_json::from_value(value).expect("proto parse");
        assert!(matches!(parsed, harness_proto::AuthState::SignedIn { .. }));
        assert_eq!(
            serde_json::to_value(AuthState::SignedOut).expect("json"),
            serde_json::json!({"state": "signedOut"})
        );
        assert_eq!(
            serde_json::to_value(AuthState::NeedsOrganization { user }).expect("json"),
            serde_json::json!({
                "state": "needsOrganization",
                "user": {"id": "u1", "email": "u@x", "name": null},
            })
        );
    }

    #[test]
    fn replay_window_survives_extended_outages_and_expires_by_wall_clock_across_sleep() {
        // Multi-minute connectivity drops (> 120s, e.g. 35 min sleep/wake cycles)
        // stay inside the 7-day edge replay window (`refresh-leeway.ts`).
        let unanswered = UnansweredRefresh::now();
        let after_outage = unanswered.elapsed_at(
            unanswered.at + Duration::from_secs(35 * 60),
            unanswered.wall + Duration::from_secs(35 * 60),
        );
        assert_eq!(after_outage, Duration::from_secs(35 * 60));
        assert!(after_outage < REFRESH_REPLAY_WINDOW);

        // When the OS suspends for over 7 days, `tokio::time::Instant` freezes while
        // `SystemTime` advances: wall-clock expiry still ages out the stale attempt.
        let slept_past_window = UnansweredRefresh {
            at: tokio::time::Instant::now(),
            wall: std::time::SystemTime::now() - (REFRESH_REPLAY_WINDOW + Duration::from_secs(1)),
        };
        assert!(slept_past_window.elapsed() >= REFRESH_REPLAY_WINDOW);

        // Backward NTP corrections fall back cleanly to monotonic elapsed time.
        let future_wall = UnansweredRefresh {
            at: tokio::time::Instant::now(),
            wall: std::time::SystemTime::now() + Duration::from_secs(600),
        };
        assert!(future_wall.elapsed() < REFRESH_REPLAY_WINDOW);
    }

    #[tokio::test]
    async fn rejection_after_long_outage_spares_once_until_wall_clock_window_expires() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mode = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_mode = mode.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0_u8; 2048];
                let _ = stream.read(&mut buf).await;
                match server_mode.load(Ordering::SeqCst) {
                    // 0: drop connection without answering (lost rotation answer).
                    0 => drop(stream),
                    // 1: reject rotated credential with 401.
                    1 => {
                        let body = r#"{"error":"CodeGraff rejected the grant (401)"}"#;
                        let resp = format!(
                            "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                    // 2: succeed with a fresh token pair.
                    _ => {
                        let body = r#"{"accessToken":"h.eyJleHAiOjQwMDAwMDAwMDAsImlhdCI6MTAwMCwib3JnX2lkIjoib3JnXzEifQ.s","refreshToken":"harness_rt_fresh"}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                }
            }
        });

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("session.json"),
            r#"{"refreshToken":"harness_rt_initial","user":{"id":"u1","email":"u@example.com"},"orgId":"org_1"}"#,
        )
        .unwrap();
        let mut config = AuthConfig::new(format!("http://127.0.0.1:{port}"), dir.path());
        config.codegraff_client_id = Some("cg_client_test".into());
        config.codegraff_api_base = "https://codegraff.example".into();
        let auth = Auth::new(config);

        // 1) Unanswered refresh (connection dropped mid-flight).
        assert!(matches!(
            auth.access_token().await,
            Err(TokenError::TemporarilyUnavailable(_))
        ));
        // Simulate a 45-minute wall-clock sleep since the unanswered attempt (> old 120s window).
        lock(&auth.inner.refresh_retry).last_unanswered = Some(UnansweredRefresh {
            at: tokio::time::Instant::now(),
            wall: std::time::SystemTime::now() - Duration::from_secs(45 * 60),
        });

        // 2) First 401 after reconnect is spared once, preserving the session.
        mode.store(1, Ordering::SeqCst);
        auth.retry_refresh();
        assert!(matches!(
            auth.access_token().await,
            Err(TokenError::TemporarilyUnavailable(_))
        ));
        assert!(auth.state().is_signed_in());
        assert!(dir.path().join("session.json").exists());

        // 3) Next retry succeeds and clears the unanswered/spared state.
        mode.store(2, Ordering::SeqCst);
        auth.retry_refresh();
        assert!(auth.access_token().await.is_ok());
        assert!(lock(&auth.inner.refresh_retry).last_unanswered.is_none());
        assert!(!lock(&auth.inner.refresh_retry).rejection_spared);

        // 4) If wall clock ages past REFRESH_REPLAY_WINDOW across sleep (even with fresh Instant),
        //    a rejection is no longer treated as a recent replay and signs out immediately.
        *lock(&auth.inner.access) = None;
        lock(&auth.inner.refresh_retry).last_unanswered = Some(UnansweredRefresh {
            at: tokio::time::Instant::now(),
            wall: std::time::SystemTime::now() - (REFRESH_REPLAY_WINDOW + Duration::from_secs(5)),
        });
        mode.store(1, Ordering::SeqCst);
        assert_eq!(auth.access_token().await, Err(TokenError::SignedOut));
        assert_eq!(auth.state(), AuthState::SignedOut);

        server.abort();
    }

    #[test]
    fn auth_state_serializes_member_card_fields_as_camel_case() {
        let user = AuthUser {
            id: "42".into(),
            email: "ada@example.com".into(),
            name: Some("Ada Lovelace".into()),
            avatar_url: Some("https://cdn.example.com/ada.png".into()),
            member_number: Some(12),
            started_at: Some(1_700_000_000),
            card_scenes: Some(20),
            card_traits: Some(harness_proto::CardTraits {
                scene: 3,
                sky: 11,
                enso: 5,
                holo: 2,
                seal: 6,
            }),
        };
        let state = AuthState::SignedIn {
            user,
            org_id: Some("org_42".into()),
        };
        let value = serde_json::to_value(&state).expect("json");
        assert_eq!(
            value,
            serde_json::json!({
                "state": "signedIn",
                "user": {
                    "id": "42",
                    "email": "ada@example.com",
                    "name": "Ada Lovelace",
                    "avatarUrl": "https://cdn.example.com/ada.png",
                    "memberNumber": 12,
                    "startedAt": 1_700_000_000,
                    "cardScenes": 20,
                    "cardTraits": {
                        "scene": 3,
                        "sky": 11,
                        "enso": 5,
                        "holo": 2,
                        "seal": 6,
                    },
                },
                "orgId": "org_42",
            })
        );
        let proto = state.to_proto();
        let round_tripped: harness_proto::AuthState =
            serde_json::from_value(value).expect("proto round-trip");
        assert_eq!(proto, round_tripped);
    }

    #[tokio::test]
    async fn refresh_member_profile_merges_edge_me_and_ignores_errors() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mode = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let mode_bg = mode.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mode_req = mode_bg.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    let (status, body) = match mode_req.load(std::sync::atomic::Ordering::SeqCst) {
                        0 => (
                            "200 OK",
                            r#"{"user":{"id":"user_1","email":"ada@example.com","name":"Ada","avatarUrl":"https://cdn.example/a.png","memberNumber":7,"startedAt":1700000123,"cardScenes":20,"cardTraits":{"scene":4,"sky":9,"enso":2,"holo":1,"seal":5}}}"#,
                        ),
                        _ => ("404 Not Found", r#"{"error":"not_found"}"#),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("session.json"),
            r#"{"refreshToken":"harness_rt_test","user":{"id":"user_1","email":"old@example.com"},"orgId":"org_1"}"#,
        )
        .unwrap();
        let mut cfg = AuthConfig::new(format!("http://127.0.0.1:{port}"), dir.path());
        cfg.codegraff_client_id = Some("cg_client_test".into());
        cfg.codegraff_api_base = "https://codegraff.example".into();
        let auth = Auth::new(cfg);
        *lock(&auth.inner.access) = Some(AccessEntry::fresh("live-access-token".into()));

        auth.refresh_member_profile().await.unwrap();
        let user = auth.state().user().expect("signed in").clone();
        assert_eq!(user.email, "ada@example.com");
        assert_eq!(user.name.as_deref(), Some("Ada"));
        assert_eq!(
            user.avatar_url.as_deref(),
            Some("https://cdn.example/a.png")
        );
        assert_eq!(user.member_number, Some(7));
        assert_eq!(user.started_at, Some(1_700_000_123));
        assert_eq!(user.card_scenes, Some(20));
        assert_eq!(
            user.card_traits,
            Some(harness_proto::CardTraits {
                scene: 4,
                sky: 9,
                enso: 2,
                holo: 1,
                seal: 5,
            })
        );

        // Subsequent 404 from /auth/me must keep the session & member profile intact.
        mode.store(1, std::sync::atomic::Ordering::SeqCst);
        auth.refresh_member_profile().await.unwrap();
        let kept = auth.state().user().expect("still signed in").clone();
        assert_eq!(kept, user);

        server.abort();
    }
}

#[cfg(feature = "preview")]
#[async_trait::async_trait]
impl harness_preview::signaling::TokenSource for Auth {
    async fn token(&self) -> anyhow::Result<String> {
        Ok(self.access_token().await?)
    }
}
