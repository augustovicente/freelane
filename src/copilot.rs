//! GitHub Copilot credentials.
//!
//! GitHub's OAuth token is normally exchanged for a short-lived Copilot API
//! token. The exchange is only available to Copilot clients, and on individual
//! plans the API accepts the GitHub token directly, so both paths are handled
//! here. The derived credential is cached in memory only; it is never written
//! to the database, rendered in health output, or logged.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::Value;

use crate::clock::{self, Clock};
use crate::model::{UpstreamModel, parse_model_list};
use crate::provider::{MonthlyQuota, UpstreamError};
use crate::secret::Secret;

/// Refresh five minutes before expiry: a stale token used to surface as a
/// `401` in the middle of a stream, which is the worst possible moment.
pub const REFRESH_MARGIN_MS: i64 = 5 * 60 * 1_000;
/// The exchange response normally carries a ~30 minute token. When the account
/// uses its GitHub token directly there is no exchanged expiry, so cache it for
/// the same window and let a `401` force a fresh look.
pub const DIRECT_TOKEN_TTL_MS: i64 = 30 * 60 * 1_000;

pub const DEFAULT_EXCHANGE_URL: &str = "https://api.github.com/copilot_internal/v2/token";
pub const DEFAULT_USER_URL: &str = "https://api.github.com/copilot_internal/user";
pub const DEFAULT_API_BASE: &str = "https://api.githubcopilot.com";

/// The identity headers the Copilot endpoint accepts.
///
/// Verified against the live endpoint on 2026-12-07: `/models` answered with
/// `Authorization: Bearer <github oauth token>` plus this set. `vscode-chat`
/// with `vscode/1.104.1` and `copilot-chat/0.48.1` is the identity the API
/// accepts; the GitHub API version is required for the mint endpoint.
const COPILOT_IDENTITY_HEADERS: &[(&str, &str)] = &[
    ("Copilot-Integration-Id", "vscode-chat"),
    ("Editor-Version", "vscode/1.104.1"),
    ("Editor-Plugin-Version", "copilot-chat/0.48.1"),
    ("X-GitHub-Api-Version", "2025-04-01"),
    ("User-Agent", "GitHubCopilotChat/0.48.1"),
];

/// The verified identity header set, shared with the provider transport.
pub fn identity_headers() -> impl Iterator<Item = (&'static str, &'static str)> {
    COPILOT_IDENTITY_HEADERS.iter().copied()
}

#[derive(Debug, Clone)]
pub struct CopilotEndpoints {
    pub exchange_url: String,
    pub user_url: String,
    /// Fallback API host. The account's `/user` response normally supplies the
    /// authoritative host; this is only used when it does not.
    pub api_base: String,
}

impl Default for CopilotEndpoints {
    fn default() -> Self {
        Self {
            exchange_url: DEFAULT_EXCHANGE_URL.to_owned(),
            user_url: DEFAULT_USER_URL.to_owned(),
            api_base: DEFAULT_API_BASE.to_owned(),
        }
    }
}

impl CopilotEndpoints {
    /// Environment overrides keep tests local and let an enterprise user point
    /// at their own host without a rebuild.
    pub fn from_env() -> Self {
        let mut endpoints = Self::default();
        if let Ok(value) = std::env::var("LANEMUX_COPILOT_EXCHANGE_URL") {
            if !value.trim().is_empty() {
                endpoints.exchange_url = value.trim().to_owned();
            }
        }
        if let Ok(value) = std::env::var("LANEMUX_COPILOT_USER_URL") {
            if !value.trim().is_empty() {
                endpoints.user_url = value.trim().to_owned();
            }
        }
        if let Ok(value) = std::env::var("LANEMUX_COPILOT_BASE_URL") {
            if !value.trim().is_empty() {
                endpoints.api_base = value.trim().trim_end_matches('/').to_owned();
            }
        }
        endpoints
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopilotSource {
    /// A short-lived Copilot token minted by the exchange endpoint.
    Exchanged,
    /// The account's GitHub token is itself accepted as the API credential.
    Direct,
}

impl CopilotSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exchanged => "exchanged",
            Self::Direct => "direct",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopilotQuota {
    pub limit: Option<u64>,
    pub remaining: Option<u64>,
    pub reset_at: Option<i64>,
    pub unlimited: bool,
}

/// A final credential rejection observed at the Copilot boundary. The message
/// is the provider's own body text, redacted and truncated; it never contains
/// the GitHub token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialRejection {
    pub at: i64,
    pub status: u16,
    pub message: String,
}

/// One cached Copilot credential. Deliberately has no `Debug` that could print
/// the token; the custom implementation below redacts it.
#[derive(Clone)]
pub struct CopilotToken {
    token: Secret,
    expires_at: i64,
    refresh_at: i64,
    sku: Option<String>,
    chat_enabled: bool,
    api_base: Option<String>,
    quota: Option<CopilotQuota>,
    source: CopilotSource,
}

impl CopilotToken {
    pub fn source(&self) -> CopilotSource {
        self.source
    }

    pub fn expires_at(&self) -> i64 {
        self.expires_at
    }

    pub fn refresh_at(&self) -> i64 {
        self.refresh_at
    }

    pub fn sku(&self) -> Option<&str> {
        self.sku.as_deref()
    }

    pub fn chat_enabled(&self) -> bool {
        self.chat_enabled
    }

    pub fn api_base(&self) -> Option<&str> {
        self.api_base.as_deref()
    }

    pub fn quota(&self) -> Option<CopilotQuota> {
        self.quota
    }

    /// The only place the credential is allowed to leave this module.
    pub(crate) fn expose(&self) -> &str {
        self.token.expose()
    }

    /// The same tail mask `init` uses for API keys, for diagnostics.
    pub fn masked(&self) -> String {
        mask_tail(self.token.expose())
    }
}

impl fmt::Debug for CopilotToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CopilotToken")
            .field("token", &"<redacted>")
            .field("source", &self.source)
            .field("expires_at", &self.expires_at)
            .field("refresh_at", &self.refresh_at)
            .field("sku", &self.sku)
            .field("chat_enabled", &self.chat_enabled)
            .field("api_base", &self.api_base)
            .field("quota", &self.quota)
            .finish()
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum CopilotError {
    #[error("no Copilot Chat entitlement on this account ({detail})")]
    NoEntitlement { detail: String },

    #[error(
        "the Copilot token exchange is not available for this GitHub client; see docs/PROVIDERS.md#github-copilot ({detail})"
    )]
    ExchangeUnavailable { detail: String },

    #[error("GitHub Copilot token exchange failed: {detail}")]
    Exchange { detail: String },

    #[error("GitHub Copilot network error: {detail}")]
    Network { detail: String },
}

impl CopilotError {
    /// Map into the provider error table. Exchange failures are credential
    /// failures, not transient network blips.
    pub fn into_upstream(self) -> UpstreamError {
        match self {
            Self::Network { detail } => UpstreamError::Network { message: detail },
            Self::NoEntitlement { .. }
            | Self::ExchangeUnavailable { .. }
            | Self::Exchange { .. } => UpstreamError::Auth {
                message: self.to_string(),
            },
        }
    }
}

#[derive(Debug, Clone)]
struct UserInfo {
    chat_enabled: bool,
    sku: Option<String>,
    plan: Option<String>,
    api_base: Option<String>,
    quota: Option<CopilotQuota>,
}

impl UserInfo {
    fn detail(&self) -> String {
        match (&self.sku, &self.plan) {
            (Some(sku), Some(plan)) => format!("sku {sku}, plan {plan}"),
            (Some(sku), None) => format!("sku {sku}"),
            (None, Some(plan)) => format!("plan {plan}"),
            (None, None) => "no plan reported".to_owned(),
        }
    }
}

/// An in-memory Copilot credential cache. Cloned cheaply through an `Arc`.
pub struct CopilotAuth {
    github_token: Secret,
    client: reqwest::Client,
    clock: Arc<dyn Clock>,
    endpoints: CopilotEndpoints,
    cache: RwLock<Option<Arc<CopilotToken>>>,
    /// Serializes exchanges so a burst of requests mints one token, not ten.
    exchange_lock: tokio::sync::Mutex<()>,
    exchange_attempts: AtomicU64,
    refreshes: AtomicU64,
    /// Off by default: using the GitHub token as the API credential presents
    /// it as the VS Code Copilot client, which is the owner's ToS decision.
    direct_token_fallback: bool,
    available: std::sync::atomic::AtomicBool,
    warned: std::sync::atomic::AtomicBool,
    last_rejection: RwLock<Option<CredentialRejection>>,
}

impl CopilotAuth {
    pub fn new(github_token: Secret, client: reqwest::Client, clock: Arc<dyn Clock>) -> Self {
        Self::with_endpoints(github_token, client, clock, CopilotEndpoints::from_env())
    }

    pub fn with_endpoints(
        github_token: Secret,
        client: reqwest::Client,
        clock: Arc<dyn Clock>,
        endpoints: CopilotEndpoints,
    ) -> Self {
        Self::with_endpoints_and_fallback(github_token, client, clock, endpoints, false)
    }

    pub fn with_endpoints_and_fallback(
        github_token: Secret,
        client: reqwest::Client,
        clock: Arc<dyn Clock>,
        endpoints: CopilotEndpoints,
        direct_token_fallback: bool,
    ) -> Self {
        Self {
            github_token,
            client,
            clock,
            endpoints,
            cache: RwLock::new(None),
            exchange_lock: tokio::sync::Mutex::new(()),
            exchange_attempts: AtomicU64::new(0),
            refreshes: AtomicU64::new(0),
            direct_token_fallback,
            available: std::sync::atomic::AtomicBool::new(true),
            warned: std::sync::atomic::AtomicBool::new(false),
            last_rejection: RwLock::new(None),
        }
    }

    pub fn direct_token_fallback(&self) -> bool {
        self.direct_token_fallback
    }

    pub fn is_available(&self) -> bool {
        self.available.load(Ordering::SeqCst)
    }

    /// Record the final `401`/`402`/`403` a caller saw on the Copilot API.
    /// Only the provider's body text is kept, redacted; the credential is never
    /// part of this value.
    pub fn record_rejection(&self, status: StatusCode, body: &str) {
        if !matches!(
            status,
            StatusCode::UNAUTHORIZED | StatusCode::PAYMENT_REQUIRED | StatusCode::FORBIDDEN
        ) {
            return;
        }
        let message = redact_rejection(&self.github_token, body, status);
        *self.last_rejection.write().expect("copilot rejection lock") = Some(CredentialRejection {
            at: self.clock.now_ms(),
            status: status.as_u16(),
            message,
        });
    }

    pub fn last_rejection(&self) -> Option<CredentialRejection> {
        self.last_rejection
            .read()
            .expect("copilot rejection lock")
            .clone()
    }

    /// Called once at startup when the opt-in fallback is enabled. The warning
    /// names every identity header, because this is the part a user must
    /// knowingly accept.
    pub fn announce_direct_fallback(&self) {
        if !self.direct_token_fallback || self.warned.swap(true, Ordering::SeqCst) {
            return;
        }
        let identity = COPILOT_IDENTITY_HEADERS
            .iter()
            .map(|(name, value)| format!("{name}: {value}"))
            .collect::<Vec<_>>()
            .join(", ");
        tracing::warn!(
            "Copilot direct-token fallback is enabled: requests present the GitHub credential with the VS Code Copilot identity ({identity}). This is a terms-of-service judgement; disable direct_token_fallback unless you accept it."
        );
    }

    pub fn cached(&self) -> Option<Arc<CopilotToken>> {
        self.cache.read().expect("copilot cache lock").clone()
    }

    pub fn exchange_attempts(&self) -> u64 {
        self.exchange_attempts.load(Ordering::SeqCst)
    }

    pub fn refreshes(&self) -> u64 {
        self.refreshes.load(Ordering::SeqCst)
    }

    /// A token usable right now. If the cached one is inside the five-minute
    /// refresh window, refresh before the request; if the refresh fails but the
    /// old token has not expired, keep serving with it.
    pub async fn token(&self) -> Result<Arc<CopilotToken>, CopilotError> {
        if let Some(cached) = self.fresh_cached() {
            return Ok(cached);
        }
        self.refresh(false).await
    }

    /// Used after a `401`: the cached token is no longer trusted, so mint a
    /// replacement immediately rather than waiting for the margin.
    pub async fn force_refresh(&self) -> Result<Arc<CopilotToken>, CopilotError> {
        self.refresh(true).await
    }

    /// Proactive refresh used by the background task and by callers that only
    /// care that the cache is current.
    pub async fn refresh_if_needed(&self) -> Result<(), CopilotError> {
        if self.fresh_cached().is_some() {
            return Ok(());
        }
        self.refresh(false).await.map(|_| ())
    }

    /// The expiry of the current credential, for `init` and `doctor`.
    pub fn note(&self) -> Option<String> {
        let token = self.cached()?;
        let label = match token.source() {
            CopilotSource::Exchanged => "Copilot token",
            CopilotSource::Direct => "direct credential (client identity assumed: vscode-chat)",
        };
        let plan = token.sku().unwrap_or("unknown plan");
        let quota = token
            .quota()
            .and_then(|quota| quota.remaining)
            .map(|remaining| format!(", chat {remaining} left"))
            .unwrap_or_default();
        Some(format!(
            "{label} expires {} ({plan}{quota})",
            clock::iso_utc(token.expires_at())
        ))
    }

    /// The monthly window the exchange reported, if any.
    pub fn monthly_quota(&self) -> Option<MonthlyQuota> {
        let token = self.cached()?;
        let quota = token.quota()?;
        if quota.unlimited {
            return None;
        }
        let limit = quota.limit?;
        let not_before = self.clock.now_ms();
        Some(MonthlyQuota {
            limit,
            used: limit.saturating_sub(quota.remaining.unwrap_or(limit)),
            reset_at: quota
                .reset_at
                .filter(|reset| *reset > not_before)
                .unwrap_or_else(|| clock::next_month_start_ms(not_before)),
        })
    }

    /// Turn a `403` into the specific failure it represents: an entitlement
    /// problem has a ten-minute breaker; a spent monthly allowance should keep
    /// the provider out until reset.
    pub fn classify_error(&self, status: StatusCode, body: &str) -> Option<UpstreamError> {
        if status != StatusCode::FORBIDDEN {
            return None;
        }
        let lower = body.to_ascii_lowercase();
        let monthly = [
            "quota",
            "allowance",
            "monthly",
            "exceeded",
            "rate limit",
            "limit reached",
        ]
        .iter()
        .any(|needle| lower.contains(needle));

        if monthly {
            let now = self.clock.now_ms();
            let reset_at = self
                .cached()
                .and_then(|token| token.quota())
                .and_then(|quota| quota.reset_at)
                .filter(|reset| *reset > now);
            let retry_after = reset_at
                .map(|reset| Duration::from_millis((reset - now).max(1_000) as u64))
                .or_else(|| Some(Duration::from_secs(24 * 60 * 60)));
            let message = match reset_at {
                Some(reset) => format!(
                    "Copilot monthly allowance exhausted; resets {}",
                    clock::iso_utc(reset)
                ),
                None => "Copilot monthly allowance exhausted; reset date unknown".to_owned(),
            };
            return Some(UpstreamError::Quota {
                message,
                retry_after,
            });
        }

        Some(UpstreamError::Auth {
            message: format!(
                "no Copilot Chat entitlement on this account ({})",
                truncate(body, 240)
            ),
        })
    }

    /// Refresh five minutes before expiry, on a background task. The task is
    /// started by `serve`, not by tests, so fixtures stay deterministic.
    pub fn start_background_refresh(self: &Arc<Self>) {
        self.announce_direct_fallback();
        let auth = self.clone();
        tokio::spawn(async move {
            loop {
                let wait_ms = auth.next_refresh_wait_ms();
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                if let Err(error) = auth.refresh(false).await {
                    tracing::warn!(%error, "copilot token refresh failed; will retry");
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
            }
        });
    }

    fn next_refresh_wait_ms(&self) -> u64 {
        let now = self.clock.now_ms();
        let refresh_at = self
            .cached()
            .map(|token| token.refresh_at())
            .unwrap_or_else(|| now + 60_000);
        (refresh_at - now).max(1_000) as u64
    }

    fn fresh_cached(&self) -> Option<Arc<CopilotToken>> {
        let now = self.clock.now_ms();
        let cached = self.cached()?;
        (now < cached.refresh_at()).then_some(cached)
    }

    async fn refresh(&self, force: bool) -> Result<Arc<CopilotToken>, CopilotError> {
        let _guard = self.exchange_lock.lock().await;
        let now = self.clock.now_ms();

        if !force {
            if let Some(cached) = self.fresh_cached() {
                return Ok(cached);
            }
        }

        let previous = self.cached();
        match self.fetch(now).await {
            Ok(token) => {
                let token = Arc::new(token);
                *self.cache.write().expect("copilot cache lock") = Some(token.clone());
                self.refreshes.fetch_add(1, Ordering::SeqCst);
                tracing::debug!(
                    source = token.source().as_str(),
                    expires_at = token.expires_at(),
                    token = %token.masked(),
                    "copilot credential refreshed"
                );
                Ok(token)
            }
            Err(error) => {
                // A failed proactive refresh must not throw away a token that
                // is still inside its lifetime; the next request can still use
                // it, and the retry path is the one that must be loud.
                if !force {
                    if let Some(previous) = previous {
                        if now < previous.expires_at() {
                            tracing::warn!(%error, "copilot token refresh failed; keeping current token");
                            return Ok(previous);
                        }
                    }
                }
                *self.cache.write().expect("copilot cache lock") = None;
                Err(error)
            }
        }
    }

    async fn fetch(&self, now: i64) -> Result<CopilotToken, CopilotError> {
        self.exchange_attempts.fetch_add(1, Ordering::SeqCst);
        let (status, body) = self.get(&self.endpoints.exchange_url).await?;
        if status.is_success() {
            let user = self.fetch_user().await.ok().flatten();
            let token = self.parse_exchange(&body, now, user)?;
            self.available.store(true, Ordering::SeqCst);
            return Ok(token);
        }

        // The exchange is only available to Copilot clients. `/user` is on the
        // GitHub API, not the account API host, so asking it whether Chat is
        // enabled does not touch the Copilot endpoint. Using the GitHub token
        // as the Copilot API credential, however, presents it as the VS Code
        // Copilot client; that is opt-in and never implicit.
        let user = self.fetch_user().await;
        match user {
            Ok(Some(user)) if !user.chat_enabled => {
                self.available.store(false, Ordering::SeqCst);
                Err(CopilotError::NoEntitlement {
                    detail: user.detail(),
                })
            }
            Ok(Some(user)) if self.direct_token_fallback => Ok(CopilotToken {
                token: self.github_token.clone(),
                expires_at: now + DIRECT_TOKEN_TTL_MS,
                refresh_at: now + DIRECT_TOKEN_TTL_MS - REFRESH_MARGIN_MS,
                sku: user.sku,
                chat_enabled: true,
                api_base: Some(
                    user.api_base
                        .unwrap_or_else(|| self.endpoints.api_base.clone()),
                ),
                quota: user.quota,
                source: CopilotSource::Direct,
            }),
            Ok(Some(user)) => {
                self.available.store(false, Ordering::SeqCst);
                Err(CopilotError::ExchangeUnavailable {
                    detail: format!(
                        "{}; set `direct_token_fallback = true` only if you accept presenting the credential as the VS Code Copilot client",
                        user.detail()
                    ),
                })
            }
            Ok(None) => {
                self.available.store(false, Ordering::SeqCst);
                Err(CopilotError::ExchangeUnavailable {
                    detail: format!(
                        "HTTP {} from {}; the account endpoint did not report entitlement",
                        status.as_u16(),
                        self.endpoints.exchange_url
                    ),
                })
            }
            Err(error) => Err(error),
        }
    }

    fn parse_exchange(
        &self,
        body: &str,
        now: i64,
        user: Option<UserInfo>,
    ) -> Result<CopilotToken, CopilotError> {
        let value: Value = serde_json::from_str(body).map_err(|error| CopilotError::Exchange {
            detail: format!("exchange returned invalid JSON: {error}"),
        })?;

        if value.get("chat_enabled").and_then(Value::as_bool) == Some(false)
            || user.as_ref().is_some_and(|user| !user.chat_enabled)
        {
            let detail = user
                .as_ref()
                .filter(|user| !user.chat_enabled)
                .map(UserInfo::detail)
                .unwrap_or_else(|| "chat disabled by the account".to_owned());
            return Err(CopilotError::NoEntitlement { detail });
        }

        let token = value
            .get("token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| CopilotError::Exchange {
                detail: "exchange response did not contain a token".to_owned(),
            })?;

        let refresh_in = value
            .get("refresh_in")
            .and_then(as_i64)
            .filter(|seconds| *seconds > 0)
            .unwrap_or(1_800);
        let expires_at = value
            .get("expires_at")
            .and_then(as_i64)
            .filter(|seconds| *seconds > 0)
            .map(seconds_to_ms)
            .unwrap_or(now + refresh_in * 1_000);

        // Some accounts report an expiry in the past because their clock is
        // ahead. Anchor to `refresh_in` instead of minting an already-stale
        // token, as the VS Code client does.
        let expires_at = expires_at.max(now + refresh_in * 1_000);

        let sku = value
            .get("sku")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| user.as_ref().and_then(|user| user.sku.clone()));
        let api_base = value
            .pointer("/endpoints/api")
            .and_then(Value::as_str)
            .map(|base| base.trim_end_matches('/').to_owned())
            .or_else(|| user.as_ref().and_then(|user| user.api_base.clone()))
            .or_else(|| Some(self.endpoints.api_base.clone()));
        let quota =
            parse_limited_quota(&value).or_else(|| user.as_ref().and_then(|user| user.quota));

        Ok(CopilotToken {
            token: Secret::new(token),
            expires_at,
            refresh_at: (expires_at - REFRESH_MARGIN_MS).max(now + 60_000),
            sku,
            chat_enabled: true,
            api_base,
            quota,
            source: CopilotSource::Exchanged,
        })
    }

    async fn fetch_user(&self) -> Result<Option<UserInfo>, CopilotError> {
        let (status, body) = self.get(&self.endpoints.user_url).await?;
        if !status.is_success() {
            return Ok(None);
        }
        let value: Value = serde_json::from_str(&body).map_err(|error| CopilotError::Exchange {
            detail: format!("user endpoint returned invalid JSON: {error}"),
        })?;
        let chat_enabled = value
            .get("chat_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let quota = value.pointer("/quota_snapshots/chat").and_then(parse_quota);
        Ok(Some(UserInfo {
            chat_enabled,
            sku: value
                .get("access_type_sku")
                .and_then(Value::as_str)
                .map(str::to_owned),
            plan: value
                .get("copilot_plan")
                .and_then(Value::as_str)
                .map(str::to_owned),
            api_base: value
                .pointer("/endpoints/api")
                .and_then(Value::as_str)
                .map(|base| base.trim_end_matches('/').to_owned()),
            quota,
        }))
    }

    async fn get(&self, url: &str) -> Result<(StatusCode, String), CopilotError> {
        let mut request = self
            .client
            .get(url)
            .timeout(Duration::from_secs(12))
            .header("Accept", "application/json")
            .header(
                "Authorization",
                format!("token {}", self.github_token.expose()),
            );
        for (name, value) in COPILOT_IDENTITY_HEADERS {
            request = request.header(*name, *value);
        }
        let response = request
            .send()
            .await
            .map_err(|error| CopilotError::Network {
                detail: format!("GET {url}: {error}"),
            })?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|error| CopilotError::Network {
                detail: format!("GET {url}: could not read body: {error}"),
            })?;
        Ok((status, body))
    }
}

/// Filter a Copilot `/models` body by what the account can actually use.
///
/// The endpoint is already entitlement-scoped, but it also lists disabled
/// policy entries and non-chat models. The gateway only speaks
/// `/chat/completions`, so a model without that endpoint cannot serve a turn.
pub fn filter_entitled_models(body: &str) -> Result<Vec<UpstreamModel>, String> {
    let value: Value = serde_json::from_str(body).map_err(|error| error.to_string())?;
    let array = value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.get("models").and_then(Value::as_array))
        .or_else(|| value.as_array())
        .ok_or_else(|| "expected an object with `data` or a bare array".to_owned())?;

    let kept = array
        .iter()
        .filter(|model| model_is_usable(model))
        .cloned()
        .collect::<Vec<_>>();
    let filtered = serde_json::json!({ "data": kept });
    parse_model_list(&filtered.to_string())
}

fn model_is_usable(model: &Value) -> bool {
    if model.pointer("/policy/state").and_then(Value::as_str) == Some("disabled") {
        return false;
    }
    if let Some(kind) = model.pointer("/capabilities/type").and_then(Value::as_str) {
        if !kind.eq_ignore_ascii_case("chat") {
            return false;
        }
    }
    if let Some(endpoints) = model.get("supported_endpoints").and_then(Value::as_array) {
        return endpoints
            .iter()
            .filter_map(Value::as_str)
            .any(|endpoint| endpoint == "/chat/completions");
    }
    true
}

fn parse_quota(value: &Value) -> Option<CopilotQuota> {
    let remaining = value.get("quota_remaining").and_then(as_u64);
    let limit = value
        .get("entitlement")
        .and_then(as_u64)
        .or_else(|| value.get("quota_limit").and_then(as_u64))
        .or(remaining);
    let unlimited = value
        .get("unlimited")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reset_at = value
        .get("quota_reset_at")
        .and_then(as_i64)
        .filter(|seconds| *seconds > 0)
        .map(seconds_to_ms)
        .or_else(|| {
            value
                .get("quota_reset_date")
                .and_then(Value::as_str)
                .and_then(parse_date_ms)
        });
    if remaining.is_none() && limit.is_none() && !unlimited {
        return None;
    }
    Some(CopilotQuota {
        limit,
        remaining,
        reset_at,
        unlimited,
    })
}

fn parse_limited_quota(value: &Value) -> Option<CopilotQuota> {
    let chat = value
        .pointer("/limited_user_quotas/chat")
        .or_else(|| value.pointer("/quota_snapshots/chat"))?;
    parse_quota(chat)
}

fn parse_date_ms(value: &str) -> Option<i64> {
    let mut parts = value.trim().split('-');
    let year = parts.next()?.parse::<i64>().ok()?;
    let month = parts.next()?.parse::<i64>().ok()?;
    let day = parts.next()?.parse::<i64>().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some(clock::days_from_civil(year, month, day) * 86_400_000)
}

fn seconds_to_ms(seconds: i64) -> i64 {
    if seconds > 10_000_000_000 {
        seconds
    } else {
        seconds * 1_000
    }
}

fn as_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|number| i64::try_from(number).ok()))
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

fn as_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|number| u64::try_from(number).ok()))
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

fn redact_rejection(token: &Secret, body: &str, status: StatusCode) -> String {
    let trimmed = body.trim();
    let text = if trimmed.is_empty() {
        status
            .canonical_reason()
            .unwrap_or("credential rejected")
            .to_owned()
    } else {
        trimmed.to_owned()
    };
    let redacted = if token.expose().is_empty() {
        text
    } else {
        text.replace(token.expose(), &mask_tail(token.expose()))
    };
    truncate(&redacted, 600)
}

fn mask_tail(value: &str) -> String {
    let characters = value.chars().collect::<Vec<_>>();
    if characters.len() <= 4 {
        "****".to_owned()
    } else {
        let tail = characters[characters.len() - 4..]
            .iter()
            .collect::<String>();
        format!("…{tail}")
    }
}

fn truncate(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_owned();
    }
    value.chars().take(limit).collect::<String>() + "…"
}
