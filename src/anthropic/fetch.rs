//! Stitches together: read creds → maybe-refresh → GET usage → cache result.
//!
//! Mirrors claudebar:402-491 — the lock + refresh + fetch state machine.

use std::time::Duration;

use chrono::Utc;

use crate::cache::{Cache, LockGuard, acquire_lock_async};
use crate::error::{AppError, Result};
use crate::usage::AnthropicSnapshot;

use super::creds::{self, OauthCreds};
use super::oauth;
use super::types::UsageResponse;

pub const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
pub const USAGE_BETA_HEADER: &str = "oauth-2025-04-20";
/// The usage endpoint rate-limits hard unless the request carries a Claude Code
/// `User-Agent`. The exact patch version isn't validated, so a stable recent
/// `claude-code/<version>` (what the official client sends) is fine.
pub const USAGE_USER_AGENT: &str = "claude-code/2.1.183";
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const REFRESH_TIMEOUT: Duration = Duration::from_secs(25);
const LOCK_TIMEOUT: Duration = Duration::from_secs(45);

/// Endpoints (parameterized for tests).
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub usage: String,
    pub token: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            usage: USAGE_URL.into(),
            token: oauth::TOKEN_URL.into(),
        }
    }
}

/// What we ultimately hand back to the renderer.
/// This vendor's [`Outcome`](crate::outcome::Outcome) — the shared shape,
/// specialised to its snapshot.
pub type FetchOutcome = crate::outcome::Outcome<AnthropicSnapshot>;

/// High-level entry point. Reads creds, refreshes if needed, fetches usage,
/// writes back the cache, and returns the snapshot — falling back to cache on
/// failure. All under a flock so multi-monitor Waybar instances coexist.
pub async fn fetch_snapshot(
    client: &reqwest::Client,
    creds_target: &creds::CredsTarget,
    cache: &Cache,
    endpoints: &Endpoints,
    cache_ttl: Duration,
) -> Result<FetchOutcome> {
    fetch_snapshot_as(
        client,
        creds_target,
        Owner::Unchecked,
        cache,
        endpoints,
        cache_ttl,
    )
    .await
}

/// What a managed account's entry reports when the credential in its slot was
/// issued to someone else. The popover classifies it by "belongs to another
/// account".
pub const WRONG_ACCOUNT_MESSAGE: &str =
    "the Claude Code login saved for this account belongs to another account";

/// What an entry with no reading to fall back on reports when its saved
/// login changed during a refresh. The popover shows it as a diagnosis, under
/// "Couldn't update": it names no sign-in and no connection problem.
pub const LOGIN_CHANGED_MESSAGE: &str = "the saved login changed while its token was being renewed; it is read again on the next update";

/// What an entry with no reading to fall back on reports while an account
/// operation keeps the credential lock. The popover shows it as a diagnosis,
/// under "Couldn't update": it names no sign-in and no connection problem.
pub const CREDENTIALS_BUSY_MESSAGE: &str = "the saved logins are held by an account operation that has not finished; this account is read again on the next update";

/// The same refusal for a credential that does not say whose it is. The
/// popover classifies it by "does not say which account".
pub const UNIDENTIFIED_ACCOUNT_MESSAGE: &str =
    "the Claude Code login saved for this account does not say which account it belongs to";

/// What a named account nobody has identified reports instead of usage. The
/// popover classifies it by "no recorded identity".
pub const UNRECORDED_ACCOUNT_MESSAGE: &str = "this account has no recorded identity, so the Claude Code login saved for it cannot be checked";

/// Whose login an entry may show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner<'a> {
    /// The default login or a Desktop profile: whoever is signed in there.
    Unchecked,
    /// A named account, by the id its credential has to carry.
    Account(&'a str),
    /// A named account nobody has identified yet: nothing saved for it can be
    /// proven its own.
    Unrecorded,
}

/// [`fetch_snapshot`] for an entry that is one known account (`owner`).
/// A credential not proven to be that account's is refused before the cache is
/// read or the token refreshed, so the entry never shows another account's
/// usage.
pub async fn fetch_snapshot_as(
    client: &reqwest::Client,
    creds_target: &creds::CredsTarget,
    owner: Owner<'_>,
    cache: &Cache,
    endpoints: &Endpoints,
    cache_ttl: Duration,
) -> Result<FetchOutcome> {
    fetch_within(
        client,
        creds_target,
        owner,
        cache,
        endpoints,
        cache_ttl,
        LOCK_TIMEOUT,
    )
    .await
}

/// [`fetch_snapshot_as`] with the wait for the credential lock given, so a
/// held lock can be tested without waiting out [`LOCK_TIMEOUT`].
async fn fetch_within(
    client: &reqwest::Client,
    creds_target: &creds::CredsTarget,
    owner: Owner<'_>,
    cache: &Cache,
    endpoints: &Endpoints,
    cache_ttl: Duration,
    credential_lock_wait: Duration,
) -> Result<FetchOutcome> {
    let result = fetch_locked(
        client,
        creds_target,
        owner,
        cache,
        endpoints,
        cache_ttl,
        credential_lock_wait,
    )
    .await;
    if let Ok(outcome) = &result {
        remember_plan(cache, &outcome.snapshot.plan);
    }
    result
}

/// The plan each cache's last returned reading came with, by cache lock path.
///
/// WHY: the plan is read from the credential, and [`credentials_busy`] has to
/// show a reading without reading one. In memory only: after a restart there
/// is nothing to show until the first fetch gets through.
static PLANS: std::sync::Mutex<std::collections::BTreeMap<std::path::PathBuf, String>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn remember_plan(cache: &Cache, plan: &str) {
    if let Ok(mut plans) = PLANS.lock() {
        plans.insert(cache.lock_path(), plan.to_string());
    }
}

/// The last reading of an entry whose credential lock an account operation
/// would not let go of, typically a switch waiting on a Keychain prompt.
///
/// The credential is not read here, so the reading is shown only when
/// `tied_to_an_account` says the cache can hold no one else's.
fn credentials_busy(cache: &Cache, tied_to_an_account: bool) -> Result<FetchOutcome> {
    let busy = || AppError::Other(CREDENTIALS_BUSY_MESSAGE.into());
    let plan = PLANS
        .lock()
        .ok()
        .and_then(|plans| plans.get(&cache.lock_path()).cloned());
    match plan {
        Some(plan) if tied_to_an_account => {
            with_oauth_plan(&plan, fallback_to_cache_silent(cache, plan.clone(), busy()))
        }
        _ => Err(busy()),
    }
}

/// Whether an entry's cache can only hold readings of one account: a named
/// account whose identity is known, checked before every write to its cache,
/// or a Desktop profile, cached under its account's own id.
///
/// WHY: the default login's cache follows the slot, not an account. While a
/// switch holds the lock, its last reading is the outgoing account's.
fn tied_to_an_account(target: &creds::CredsTarget, owner: Owner<'_>) -> bool {
    matches!(owner, Owner::Account(_)) || matches!(target, creds::CredsTarget::Desktop(_))
}

async fn fetch_locked(
    client: &reqwest::Client,
    creds_target: &creds::CredsTarget,
    owner: Owner<'_>,
    cache: &Cache,
    endpoints: &Endpoints,
    cache_ttl: Duration,
    credential_lock_wait: Duration,
) -> Result<FetchOutcome> {
    cache.ensure_dir()?;
    let _lock = acquire_lock_async(&cache.lock_path(), LOCK_TIMEOUT).await?;
    // Desktop snapshots and account switching can mutate the same rotating
    // credential. Hold their shared lock from source resolution through any
    // refresh write-back; the live config source is read-only but also uses the
    // lock so it cannot be read halfway through our own switch transaction.
    let credential_lock = match acquire_credential_lock(creds_target, credential_lock_wait).await {
        Ok(lock) => lock,
        // WHY: the lock is held, not broken. The error read as a connection
        // problem, and the numbers on the card were still this account's.
        Err(error) if crate::cache::is_lock_timeout(&error) => {
            return credentials_busy(cache, tied_to_an_account(creds_target, owner));
        }
        Err(error) => return Err(error),
    };

    // Fast path: cache is fresh, no work needed. We still need creds for the
    // plan label though, so read them either way. `resolve` also reports where
    // the creds actually came from (file vs macOS Keychain) so the refresh
    // write-back follows the same source instead of forking a stale copy.
    let (mut creds, creds_source) = creds::resolve(creds_target)?;
    if owner == Owner::Unrecorded {
        return Err(AppError::Credentials(UNRECORDED_ACCOUNT_MESSAGE.into()));
    }
    if let Owner::Account(expected) = owner {
        let named = creds.claude_ai_oauth.account_uuid.as_deref();
        match named.filter(|uuid| !uuid.is_empty()) {
            Some(actual) if actual == expected => {}
            Some(_) => return Err(AppError::Credentials(WRONG_ACCOUNT_MESSAGE.into())),
            None => return Err(AppError::Credentials(UNIDENTIFIED_ACCOUNT_MESSAGE.into())),
        }
    }
    let plan_label = creds.claude_ai_oauth.plan_label();

    // Corrupt fresh cache falls through to a live fetch rather than returning
    // an all-zero snapshot labelled "Unknown".
    if let Some(bytes) = cache.fresh_payload(cache_ttl)?
        && let Ok(outcome) = reuse_cache(bytes, plan_label.clone(), cache, false)
    {
        return Ok(outcome);
    }

    // Maybe refresh.
    let now = Utc::now().timestamp();
    let stale_token = oauth::needs_refresh(creds.claude_ai_oauth.expires_at_secs(), now);
    let have_refresh = oauth::can_refresh(&creds.claude_ai_oauth.refresh_token);
    if stale_token && !have_refresh {
        // No refresh token to refresh with — the Claude Code client owns token
        // rotation (trusted-device flow) and leaves `refreshToken` empty. Don't
        // POST an empty grant (the token endpoint answers 400 "Invalid request
        // format" and we'd cache a zeroed snapshot). Also clear any stale
        // token-endpoint error from older builds, then continue with the current
        // access token: only the real usage request decides whether to fall
        // back to cache.
        cache.clear_last_error();
    } else if stale_token {
        let refreshed = tokio::time::timeout(
            REFRESH_TIMEOUT,
            oauth::refresh(
                client,
                &endpoints.token,
                &creds.claude_ai_oauth.refresh_token,
            ),
        )
        .await;
        let grant_refused = matches!(&refreshed, Ok(Err(e)) if e.grant_refused());
        match refreshed.map(|r| r.map_err(oauth::RefreshError::into_app_error)) {
            Ok(Ok(rr)) => {
                creds.claude_ai_oauth.access_token = rr.access_token;
                // A rotated refresh token exists *only* in memory until it is
                // persisted. If the server rotated it and the write-back fails,
                // the old token on disk is already spent: the next run cannot
                // refresh and the user is silently logged out. That is a hard
                // failure, not a best-effort detail.
                let started_from = creds.claude_ai_oauth.refresh_token.clone();
                let rotated = rr.refresh_token.is_some();
                if let Some(new_rt) = rr.refresh_token {
                    creds.claude_ai_oauth.refresh_token = new_rt;
                }
                creds.claude_ai_oauth.expires_at_ms =
                    Utc::now().timestamp_millis() + (rr.expires_in as i64) * 1000;
                match creds::write_back_to(&creds_source, &creds.claude_ai_oauth, &started_from) {
                    Ok(creds::WriteBack::Saved) => {}
                    // WHY: a sign-in or an account switch stored a login after
                    // this one was read. That login is the current one and the
                    // next update reads it. Asking for a new sign-in here would
                    // be wrong, and so would usage read with tokens that are no
                    // longer the stored ones.
                    Ok(creds::WriteBack::LoginChanged) => {
                        let changed = AppError::Other(LOGIN_CHANGED_MESSAGE.into());
                        // The last reading of a cache that follows the slot
                        // may be the replaced login's, and so may the plan.
                        if !tied_to_an_account(creds_target, owner) {
                            return Err(changed);
                        }
                        return with_oauth_plan(
                            &plan_label,
                            fallback_to_cache_silent(cache, plan_label.clone(), changed),
                        );
                    }
                    Err(e) if rotated => {
                        let note = cache.write_last_error(0, &rotated_token_lost_message(&e));
                        note_refused_snapshot(cache, &creds_source);
                        return with_oauth_plan(
                            &plan_label,
                            handle_auth_failure(cache, plan_label.clone(), Some(note), refused()),
                        );
                    }
                    // When only the access token changed, a failed write loses
                    // nothing — the next run just refreshes again — so carry on.
                    Err(_) => {}
                }
            }
            Ok(Err(AppError::Http { status, body })) => {
                let (note, original) = if oauth::ends_the_session(status, &body) {
                    // The popover reads the note under a cached reading.
                    (format!("{NEW_SIGN_IN} ({body})"), refused())
                } else if crate::error::is_outage(status) {
                    (body, unreachable())
                } else {
                    (body.clone(), AppError::Http { status, body })
                };
                let note = cache.write_last_error(status, &note);
                if grant_refused {
                    note_refused_snapshot(cache, &creds_source);
                }
                return with_oauth_plan(
                    &plan_label,
                    handle_auth_failure(cache, plan_label.clone(), Some(note), original),
                );
            }
            Ok(Err(e)) if e.is_transient() => {
                return with_oauth_plan(
                    &plan_label,
                    handle_auth_failure(cache, plan_label.clone(), None, unreachable()),
                );
            }
            Ok(Err(e)) => {
                let note = cache.write_last_error(0, &e.to_string());
                return with_oauth_plan(
                    &plan_label,
                    handle_auth_failure(cache, plan_label.clone(), Some(note), e),
                );
            }
            Err(_elapsed) => {
                return with_oauth_plan(
                    &plan_label,
                    handle_auth_failure(cache, plan_label.clone(), None, unreachable()),
                );
            }
        }
    }

    // Usage fetches do not mutate credentials and should not make an account
    // switch wait on the network once refresh/write-back is complete.
    drop(credential_lock);

    // Fetch usage.
    match tokio::time::timeout(
        HTTP_TIMEOUT,
        fetch_usage(client, &endpoints.usage, &creds.claude_ai_oauth),
    )
    .await
    {
        Ok(Ok(bytes)) => {
            cache
                .write_payload(&bytes)
                .map_err(|e| attach_plan(&plan_label, e))?;
            let snap = parse_payload(&bytes, plan_label.clone())
                .map_err(|e| attach_plan(&plan_label, e))?;
            Ok(crate::outcome::Outcome::fresh(snap))
        }
        Ok(Err(AppError::Http { status, body })) => {
            cache.mark_stale();
            let last_error = Some(cache.write_last_error(status, &body));
            with_oauth_plan(
                &plan_label,
                fallback_to_cache(
                    cache,
                    plan_label.clone(),
                    last_error,
                    AppError::Http { status, body },
                ),
            )
        }
        Ok(Err(e)) if e.is_transient() => {
            // Reuse cache silently; no last_error write.
            with_oauth_plan(
                &plan_label,
                fallback_to_cache_silent(cache, plan_label.clone(), e),
            )
        }
        Ok(Err(e)) => {
            cache.mark_stale();
            let last_error = Some(cache.write_last_error(0, &e.to_string()));
            with_oauth_plan(
                &plan_label,
                fallback_to_cache(cache, plan_label.clone(), last_error, e),
            )
        }
        Err(_elapsed) => with_oauth_plan(
            &plan_label,
            fallback_to_cache_silent(
                cache,
                plan_label.clone(),
                AppError::Transport("usage request timed out".into()),
            ),
        ),
    }
}

async fn acquire_credential_lock(
    target: &creds::CredsTarget,
    timeout: Duration,
) -> Result<Option<LockGuard>> {
    let lock = credential_lock(target, || super::cli_account::home_claude_json().ok());
    acquire(lock, timeout).await
}

async fn acquire(lock: Option<CredentialLock>, timeout: Duration) -> Result<Option<LockGuard>> {
    match lock {
        Some(CredentialLock::Desktop(path)) => acquire_lock_async(&path, timeout).await.map(Some),
        Some(CredentialLock::Cli(path)) => {
            tokio::task::spawn_blocking(move || super::cli_account::lock_for_fetch(&path, timeout))
                .await
                .map_err(|e| AppError::Other(format!("credential lock task failed: {e}")))?
                .map(Some)
        }
        None => Ok(None),
    }
}

/// Which lock guards a credential against a concurrent account switch.
#[derive(Debug, PartialEq, Eq)]
enum CredentialLock {
    /// The Desktop profile store's own lock.
    Desktop(std::path::PathBuf),
    /// The CLI slots' lock, taken behind the switch queue.
    Cli(std::path::PathBuf),
}

/// The lock that guards `target`. `home` resolves the home `.claude.json`,
/// beside which the CLI switch lock lives.
fn credential_lock(
    target: &creds::CredsTarget,
    home: impl FnOnce() -> Option<std::path::PathBuf>,
) -> Option<CredentialLock> {
    match target {
        creds::CredsTarget::Desktop(desktop) => desktop
            .coordination_lock()
            .map(|path| CredentialLock::Desktop(path.to_path_buf())),
        // The CLI's own slots. An account switch moves them under this lock;
        // without it a refresh in flight wrote one account's new tokens into
        // a slot the switch had just given to another.
        creds::CredsTarget::Default(_) | creds::CredsTarget::Named { .. } => {
            home().map(|home| CredentialLock::Cli(super::cli_account::switch_lock_path(&home)))
        }
        creds::CredsTarget::Explicit(_) => None,
    }
}

fn reuse_cache(
    bytes: Vec<u8>,
    plan_label: String,
    cache: &Cache,
    stale: bool,
) -> Result<FetchOutcome> {
    let snap = parse_payload(&bytes, plan_label)?;
    Ok(crate::outcome::Outcome::cached(snap, cache, stale))
}

fn fallback_to_cache(
    cache: &Cache,
    plan_label: String,
    last_error: Option<(u16, String)>,
    original: AppError,
) -> Result<FetchOutcome> {
    crate::outcome::fallback(cache, last_error, original, |bytes| {
        parse_payload(bytes, plan_label)
    })
}

fn fallback_to_cache_silent(
    cache: &Cache,
    plan_label: String,
    original: AppError,
) -> Result<FetchOutcome> {
    crate::outcome::fallback(cache, None, original, |bytes| {
        parse_payload(bytes, plan_label)
    })
}

/// Recorded when the server rotated the refresh token and the write-back
/// failed. Like every sign-in message, it names no terminal command: this app
/// has no terminal flow, and the popover classifies it by "refresh token is
/// lost".
fn rotated_token_lost_message(err: &AppError) -> String {
    format!(
        "refreshed token could not be saved ({err}); the rotated refresh token is \
         lost, so a new Claude Code sign-in is needed"
    )
}

/// Record that this Desktop snapshot's refresh token is spent, so a colliding
/// CLI entry can take its label back (`core::entries`). Keyed by the blob that
/// was read: a recapture that lands meanwhile is a different generation and is
/// not condemned. Other credential sources have no such fallback.
fn note_refused_snapshot(cache: &Cache, source: &creds::CredsSource) {
    if let creds::CredsSource::Desktop(writeback) = source
        && let Some(fingerprint) = writeback.snapshot_fingerprint()
    {
        cache.mark_auth_rejected(fingerprint);
    }
}

const NEW_SIGN_IN: &str = "a new Claude Code sign-in is needed";

/// The one place a *synthesized* error beats the original: the refresh failed,
/// and saying a new Claude Code sign-in is needed tells the user what to do
/// about it, which the underlying OAuth error does not.
fn refused() -> AppError {
    AppError::Credentials(format!("token refresh failed; {NEW_SIGN_IN}"))
}

fn unreachable() -> AppError {
    AppError::Transport("no cache and refresh failed transiently".into())
}

/// `note` is what this failure left in the cache, if it did: the file may keep
/// an older one when it cannot be written.
fn handle_auth_failure(
    cache: &Cache,
    plan_label: String,
    note: Option<(u16, String)>,
    original: AppError,
) -> Result<FetchOutcome> {
    crate::outcome::fallback(cache, note, original, |bytes| {
        parse_payload(bytes, plan_label)
    })
}

fn parse_payload(bytes: &[u8], plan_label: String) -> Result<AnthropicSnapshot> {
    let resp: UsageResponse = serde_json::from_slice(bytes)?;
    Ok(resp.into_snapshot(plan_label))
}

/// Keep the OAuth plan on a failed fetch so a 401/429 card can still name
/// Max/Pro. "Unknown" is the empty-subscription fallback and is not a plan.
fn attach_plan(plan_label: &str, err: AppError) -> AppError {
    let name = plan_label.trim();
    if name.is_empty() || name.eq_ignore_ascii_case("unknown") {
        err
    } else {
        err.with_plan(format!("Claude {name}"))
    }
}

fn with_oauth_plan<T>(plan_label: &str, result: Result<T>) -> Result<T> {
    result.map_err(|err| attach_plan(plan_label, err))
}

async fn fetch_usage(client: &reqwest::Client, url: &str, creds: &OauthCreds) -> Result<Vec<u8>> {
    let resp = client
        .get(url)
        .header("Authorization", format!("Bearer {}", creds.access_token))
        .header("anthropic-beta", USAGE_BETA_HEADER)
        // These four headers are exactly what the endpoint accepts — the
        // `User-Agent` is load-bearing (without it the endpoint 429s hard).
        .header("User-Agent", USAGE_USER_AGENT)
        .header("Content-Type", "application/json")
        .send()
        .await?;

    let status = resp.status();
    let bytes = crate::vendor::read_body_capped(resp, crate::vendor::MAX_BODY_BYTES).await?;

    if status.is_success() {
        // Validate it's a usage shape — keep claudebar's "must have five_hour"
        // sanity check (claudebar:385).
        let _: UsageResponse = serde_json::from_slice(&bytes)
            .map_err(|e| AppError::Schema(format!("usage response unparseable: {e}")))?;
        Ok(bytes.to_vec())
    } else {
        let body = String::from_utf8_lossy(&bytes).into_owned();
        let msg =
            oauth::parse_error_body(&body).unwrap_or_else(|| body.chars().take(200).collect());
        Err(AppError::Http {
            status: status.as_u16(),
            body: msg,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::{NamedTempFile, TempDir};

    /// The message lands in `.last_error` and reaches the popover as the
    /// card's warning. The app has no terminal flow, so it may not tell the
    /// user to run anything, and it must keep the phrase the popover uses to
    /// file it under "Sign-in expired".
    #[test]
    fn rotated_token_lost_message_names_no_terminal_command() {
        let msg = rotated_token_lost_message(&AppError::Other("disk full".into()));
        for forbidden in ["`", "Run ", "run ", "terminal", "login --", "config.toml"] {
            assert!(!msg.contains(forbidden), "{msg:?} contains {forbidden:?}");
        }
        assert!(msg.contains("disk full"), "{msg}");
        assert!(msg.contains("refresh token is lost"), "{msg}");
        assert!(msg.contains("Claude Code sign-in"), "{msg}");
    }

    fn future_creds() -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        // Expires 1 hour from now → no refresh needed in tests.
        let expires_ms = (Utc::now().timestamp_millis()) + 3_600_000;
        let s = format!(
            r#"{{"claudeAiOauth":{{
                "accessToken":"AT","refreshToken":"RT",
                "expiresAt": {expires_ms},
                "subscriptionType":"max","rateLimitTier":"default_claude_max_5x"
            }}}}"#
        );
        f.write_all(s.as_bytes()).unwrap();
        f.flush().unwrap();
        f
    }

    /// Expired access token AND an empty `refreshToken` — the trusted-device
    /// shape recent Claude Code builds leave in the shared credential blob.
    fn expired_creds_no_refresh() -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        let expires_ms = (Utc::now().timestamp_millis()) - 3_600_000; // 1h ago
        let s = format!(
            r#"{{"claudeAiOauth":{{
                "accessToken":"AT","refreshToken":"",
                "expiresAt": {expires_ms},
                "subscriptionType":"max","rateLimitTier":"default_claude_max_5x"
            }}}}"#
        );
        f.write_all(s.as_bytes()).unwrap();
        f.flush().unwrap();
        f
    }

    fn cache_fixture() -> (TempDir, Cache) {
        cache_fixture_named("anthropic")
    }

    fn cache_fixture_named(name: &str) -> (TempDir, Cache) {
        let td = TempDir::new().unwrap();
        let cache = Cache::at(td.path().join(name));
        cache.ensure_dir().unwrap();
        (td, cache)
    }

    #[tokio::test]
    async fn desktop_refresh_waits_for_the_account_switch_lock() {
        let tmp = TempDir::new().unwrap();
        let lock_path = tmp.path().join(".account-switch.lock");
        let held = crate::cache::acquire_lock(&lock_path, Duration::from_secs(1)).unwrap();
        let desktop = crate::anthropic::desktop_creds::source_for(
            &tmp.path().join("config.json"),
            &tmp.path().join("profile"),
            false,
            [0; 16],
        )
        .with_coordination_lock(lock_path);
        let target = creds::CredsTarget::Desktop(desktop);

        let waiter = tokio::spawn(async move {
            acquire_credential_lock(&target, Duration::from_secs(2))
                .await
                .unwrap()
                .is_some()
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished(), "refresh bypassed the switch lock");

        drop(held);
        assert!(waiter.await.unwrap());
    }

    /// A Desktop snapshot whose access token has expired, so the fetch must
    /// refresh it first.
    fn expired_desktop_snapshot(root: &std::path::Path) -> creds::CredsTarget {
        let key = crate::safe_storage::derive_key(b"test-secret");
        let plain = serde_json::json!({
            "client:org:https://api.anthropic.com:user:inference user:profile": {
                "token": "access-token-fixture",
                "refreshToken": "refresh-token-fixture",
                "expiresAt": Utc::now().timestamp_millis() - 3_600_000,
            }
        });
        let profile = root.join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(
            profile.join("config-tokenCacheV2"),
            crate::safe_storage::encrypt(&key, &serde_json::to_vec(&plain).unwrap()),
        )
        .unwrap();
        creds::CredsTarget::Desktop(crate::anthropic::desktop_creds::source_for(
            &root.join("config.json"),
            &profile,
            false,
            key,
        ))
    }

    fn the_fingerprint(target: &creds::CredsTarget) -> String {
        let creds::CredsTarget::Desktop(source) = target else {
            unreachable!()
        };
        let (_, writeback) = source.read().unwrap();
        writeback.snapshot_fingerprint().unwrap().to_string()
    }

    #[tokio::test]
    async fn only_a_refused_grant_marks_the_desktop_snapshot() {
        let refused = r#"{"error":"invalid_grant","error_description":"Refresh token expired"}"#;
        for (status, body, marks) in [
            (400, refused, true),
            (401, refused, true),
            (
                400,
                r#"{"error":"invalid_request","error_description":"Invalid request format"}"#,
                false,
            ),
            (403, "<html>Forbidden</html>", false),
            (429, refused, false),
            (503, "upstream unavailable", false),
        ] {
            let mut server = mockito::Server::new_async().await;
            server
                .mock("POST", "/token")
                .with_status(status)
                .with_body(body)
                .create_async()
                .await;
            let tmp = TempDir::new().unwrap();
            let target = expired_desktop_snapshot(tmp.path());
            let (_td, cache) = cache_fixture();
            let endpoints = Endpoints {
                usage: format!("{}/api/oauth/usage", server.url()),
                token: format!("{}/token", server.url()),
            };

            let result = fetch_snapshot(
                &reqwest::Client::new(),
                &target,
                &cache,
                &endpoints,
                Duration::from_secs(60),
            )
            .await;

            assert!(
                result.is_err(),
                "{status}: no cache, so the failure surfaces"
            );
            let expected = marks.then(|| the_fingerprint(&target));
            assert_eq!(
                cache.auth_rejected_fingerprint(),
                expected,
                "{status} {body}"
            );
        }
    }

    /// The server rotated the refresh token but the snapshot could not be
    /// rewritten: the token still on disk is spent. Without a rotation the
    /// old token stays good, so the same write failure must not mark it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_lost_rotated_token_marks_the_snapshot_and_an_unrotated_one_does_not() {
        use std::os::unix::fs::PermissionsExt;

        for (rotated, marks) in [(true, true), (false, false)] {
            let refresh_body = if rotated {
                r#"{"access_token":"new-at","refresh_token":"new-rt","expires_in":3600}"#
            } else {
                r#"{"access_token":"new-at","expires_in":3600}"#
            };
            let mut server = mockito::Server::new_async().await;
            server
                .mock("POST", "/token")
                .with_status(200)
                .with_body(refresh_body)
                .create_async()
                .await;
            server
                .mock("GET", "/api/oauth/usage")
                .with_status(200)
                .with_body(r#"{"five_hour":{"utilization":7},"seven_day":{"utilization":3}}"#)
                .create_async()
                .await;
            let tmp = TempDir::new().unwrap();
            let target = expired_desktop_snapshot(tmp.path());
            let before = the_fingerprint(&target);
            let expected = marks.then(|| before.clone());
            let profile = tmp.path().join("profile");
            std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o555)).unwrap();
            let (_td, cache) = cache_fixture();
            let endpoints = Endpoints {
                usage: format!("{}/api/oauth/usage", server.url()),
                token: format!("{}/token", server.url()),
            };

            let result = fetch_snapshot(
                &reqwest::Client::new(),
                &target,
                &cache,
                &endpoints,
                Duration::from_secs(60),
            )
            .await;
            std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o755)).unwrap();

            assert_eq!(the_fingerprint(&target), before, "the write-back must fail");
            assert_eq!(result.is_ok(), !rotated, "rotated={rotated}");
            assert_eq!(
                cache.auth_rejected_fingerprint(),
                expected,
                "rotated={rotated}"
            );
        }
    }

    #[tokio::test]
    async fn corrupt_fresh_cache_refetches_instead_of_showing_unknown() {
        // `reuse_cache` used to swallow a parse failure into an all-zero
        // snapshot labelled "Unknown" and serve it for the rest of the TTL —
        // a fabricated reading presented as current.
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/api/oauth/usage")
            .with_status(200)
            .with_body(r#"{"five_hour":{"utilization":42},"seven_day":{"utilization":15}}"#)
            .create_async()
            .await;

        let (_td, cache) = cache_fixture();
        cache.write_payload(b"{ truncated").unwrap();

        let creds = future_creds();
        let client = reqwest::Client::new();
        let endpoints = Endpoints {
            usage: format!("{}/api/oauth/usage", server.url()),
            token: format!("{}/token", server.url()),
        };
        // A long TTL: the payload IS fresh, it is simply unusable.
        let outcome = fetch_snapshot(
            &client,
            &creds::CredsTarget::Explicit(creds.path().to_path_buf()),
            &cache,
            &endpoints,
            Duration::from_secs(3600),
        )
        .await
        .unwrap();
        assert_eq!(outcome.snapshot.session.utilization_pct, 42);
        assert_ne!(outcome.snapshot.plan, "Unknown");
        assert!(!outcome.stale);
    }

    #[tokio::test]
    async fn a_credential_issued_to_another_account_reports_no_usage() {
        // The entry is `uuid-work`; its slot holds `uuid-personal`'s login and
        // its cache holds a fresh reading. Neither may be shown as `work`'s.
        let (_td, cache) = cache_fixture();
        cache
            .write_payload(br#"{"five_hour":{"utilization":42},"seven_day":{"utilization":15}}"#)
            .unwrap();
        let mut creds = NamedTempFile::new().unwrap();
        creds
            .write_all(
                br#"{"claudeAiOauth":{"accessToken":"AT","refreshToken":"RT",
                    "expiresAt":99999999999999,"accountUuid":"uuid-personal"}}"#,
            )
            .unwrap();
        creds.flush().unwrap();
        let target = creds::CredsTarget::Explicit(creds.path().to_path_buf());
        let client = reqwest::Client::new();
        let endpoints = Endpoints {
            usage: "http://localhost:1/should-not-be-called".into(),
            token: "http://localhost:1/should-not-be-called".into(),
        };
        let fetch = |account: Owner<'static>| {
            fetch_snapshot_as(
                &client,
                &target,
                account,
                &cache,
                &endpoints,
                Duration::from_secs(3600),
            )
        };

        let error = fetch(Owner::Account("uuid-work")).await.unwrap_err();
        assert!(error.to_string().contains(WRONG_ACCOUNT_MESSAGE), "{error}");

        // Its own account, and an entry tied to no account, read as before.
        for account in [Owner::Account("uuid-personal"), Owner::Unchecked] {
            let outcome = fetch(account).await.unwrap();
            assert_eq!(outcome.snapshot.session.utilization_pct, 42);
        }
    }

    #[test]
    fn the_cli_slots_are_read_under_the_account_switch_lock() {
        let home = || Some(std::path::PathBuf::from("/fixture-home/.claude.json"));
        let switch_lock = Some(CredentialLock::Cli(
            crate::anthropic::cli_account::switch_lock_path(std::path::Path::new(
                "/fixture-home/.claude.json",
            )),
        ));

        let default = creds::CredsTarget::Default("/fixture-home/.claude/c.json".into());
        let named = creds::CredsTarget::Named {
            path: "/accounts/work/.credentials.json".into(),
            config_dir: "/accounts/work".into(),
        };
        assert_eq!(credential_lock(&default, home), switch_lock);
        assert_eq!(credential_lock(&named, home), switch_lock);
        // A file the user pointed at is no slot a switch moves.
        let explicit = creds::CredsTarget::Explicit("/elsewhere/c.json".into());
        assert_eq!(credential_lock(&explicit, home), None);
        // Without a home there is no lock to take, and the fetch goes on.
        assert_eq!(credential_lock(&default, || None), None);
        // The Desktop store has its own lock and no queue.
        let desktop_lock = std::path::PathBuf::from("/profiles/.account-switch.lock");
        let desktop = creds::CredsTarget::Desktop(
            crate::anthropic::desktop_creds::source_for(
                std::path::Path::new("/profiles/config.json"),
                std::path::Path::new("/profiles/work"),
                false,
                [0; 16],
            )
            .with_coordination_lock(desktop_lock.clone()),
        );
        assert_eq!(
            credential_lock(&desktop, home),
            Some(CredentialLock::Desktop(desktop_lock))
        );
    }

    #[tokio::test]
    async fn a_cli_refresh_lines_up_behind_a_waiting_switch() {
        // The switch holds the queue while it waits; the fetch must not reach
        // the credential lock, free as it is, until the queue lets it through.
        let tmp = TempDir::new().unwrap();
        let lock_path = tmp.path().join(".ai-usagebar-account-switch.lock");
        let queue = crate::cache::acquire_lock(
            &tmp.path().join(".ai-usagebar-account-switch.queue"),
            Duration::from_secs(1),
        )
        .unwrap();

        let waiter = tokio::spawn(async move {
            acquire(Some(CredentialLock::Cli(lock_path)), Duration::from_secs(2))
                .await
                .unwrap()
                .is_some()
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!waiter.is_finished(), "the fetch went around the queue");

        drop(queue);
        assert!(waiter.await.unwrap());
    }

    /// A Desktop account whose credential lock lives at `lock_path`. The
    /// profile itself is never read: these fetches stop at the lock.
    fn desktop_behind(lock_path: &std::path::Path) -> creds::CredsTarget {
        let root = lock_path.parent().unwrap();
        creds::CredsTarget::Desktop(
            crate::anthropic::desktop_creds::source_for(
                &root.join("config.json"),
                &root.join("profile"),
                false,
                [0; 16],
            )
            .with_coordination_lock(lock_path.to_path_buf()),
        )
    }

    #[tokio::test]
    async fn a_held_credential_lock_shows_the_last_reading_instead_of_an_error() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/api/oauth/usage")
            .with_status(200)
            .with_body(r#"{"five_hour":{"utilization":50},"seven_day":{"utilization":25}}"#)
            .create_async()
            .await;
        let client = reqwest::Client::new();
        let endpoints = Endpoints {
            usage: format!("{}/api/oauth/usage", server.url()),
            token: format!("{}/token", server.url()),
        };
        // A real fetch leaves this cache its reading and the plan it came with.
        let (_td, cache) = cache_fixture();
        let login = future_creds();
        fetch_snapshot(
            &client,
            &creds::CredsTarget::Explicit(login.path().to_path_buf()),
            &cache,
            &endpoints,
            Duration::ZERO,
        )
        .await
        .unwrap();

        // An account switch waiting on the user keeps the lock.
        let tmp = TempDir::new().unwrap();
        let lock_path = tmp.path().join(".account-switch.lock");
        let _switch = crate::cache::acquire_lock(&lock_path, Duration::from_secs(1)).unwrap();
        let target = desktop_behind(&lock_path);
        let wait = Duration::from_millis(200);
        let started = std::time::Instant::now();

        let outcome = fetch_within(
            &client,
            &target,
            Owner::Unchecked,
            &cache,
            &endpoints,
            Duration::ZERO,
            wait,
        )
        .await
        .unwrap();

        assert!(
            started.elapsed() >= wait,
            "the fetch did not wait for the lock"
        );
        assert_eq!(outcome.snapshot.session.utilization_pct, 50);
        assert_eq!(outcome.snapshot.plan, "Max 5x");
        assert!(outcome.stale);
        assert_eq!(cache.read_last_error(), None);

        // A reading that is gone leaves the plan on the message.
        cache.forget_after_fetch();
        let error = fetch_within(
            &client,
            &target,
            Owner::Unchecked,
            &cache,
            &endpoints,
            Duration::ZERO,
            wait,
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains(CREDENTIALS_BUSY_MESSAGE),
            "{error}"
        );
        assert_eq!(error.plan(), Some("Claude Max 5x"));

        // An entry with no reading yet says what is going on.
        let (_empty_td, empty) = cache_fixture_named("anthropic-empty");
        let error = fetch_within(
            &client,
            &target,
            Owner::Unchecked,
            &empty,
            &endpoints,
            Duration::ZERO,
            wait,
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains(CREDENTIALS_BUSY_MESSAGE),
            "{error}"
        );

        // A lock that cannot even be created is a different failure and keeps
        // its own error, reading or no reading.
        let blocker = tmp.path().join("a-file");
        std::fs::write(&blocker, b"").unwrap();
        let unreachable = desktop_behind(&blocker.join("nested").join(".account-switch.lock"));
        let error = fetch_within(
            &client,
            &unreachable,
            Owner::Unchecked,
            &cache,
            &endpoints,
            Duration::ZERO,
            wait,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, AppError::Io { .. }), "{error}");
    }

    #[test]
    fn only_a_cache_tied_to_one_account_stands_in_for_a_held_lock() {
        let desktop = desktop_behind(std::path::Path::new("/profiles/.account-switch.lock"));
        let default = creds::CredsTarget::Default("/home/.claude/c.json".into());
        let named = creds::CredsTarget::Named {
            path: "/accounts/work/.credentials.json".into(),
            config_dir: "/accounts/work".into(),
        };

        assert!(tied_to_an_account(&desktop, Owner::Unchecked));
        assert!(tied_to_an_account(&named, Owner::Account("uuid-work")));
        // The default login follows the slot, and a label with no known
        // identity is not checked against anything.
        assert!(!tied_to_an_account(&default, Owner::Unchecked));
        assert!(!tied_to_an_account(&named, Owner::Unrecorded));
    }

    /// A refresh of `uuid-work`'s login during which a sign-in as
    /// `signed_in_as` lands in the credential file. Whatever the card shows,
    /// the new login is untouched, nothing is recorded against the account and
    /// no usage is read with tokens that are no longer the stored ones.
    async fn refresh_interrupted_by_a_sign_in(
        signed_in_as: &str,
        owner: Owner<'_>,
    ) -> Result<FetchOutcome> {
        let new_login = format!(
            r#"{{"claudeAiOauth":{{"accessToken":"signed-in-at","refreshToken":"signed-in-rt","expiresAt":99999999999999,"accountUuid":"{signed_in_as}"}}}}"#
        );
        let (_dir, path) = crate::cache::closed_temp_file(
            "creds.json",
            Some(
                r#"{"claudeAiOauth":{"accessToken":"old-at","refreshToken":"old-rt","expiresAt":1,"accountUuid":"uuid-work"}}"#,
            ),
        );
        let mut server = mockito::Server::new_async().await;
        // The token endpoint stands in for the moment the sign-in lands.
        let stored = path.clone();
        let written = new_login.clone();
        server
            .mock("POST", "/token")
            .with_status(200)
            .with_body_from_request(move |_| {
                std::fs::write(&stored, &written).unwrap();
                br#"{"access_token":"new-at","refresh_token":"new-rt","expires_in":3600}"#.to_vec()
            })
            .create_async()
            .await;
        let usage = server
            .mock("GET", "/api/oauth/usage")
            .expect(0)
            .create_async()
            .await;
        let (_td, cache) = cache_fixture();
        cache
            .write_payload(br#"{"five_hour":{"utilization":42},"seven_day":{"utilization":15}}"#)
            .unwrap();
        let endpoints = Endpoints {
            usage: format!("{}/api/oauth/usage", server.url()),
            token: format!("{}/token", server.url()),
        };

        let result = fetch_snapshot_as(
            &reqwest::Client::new(),
            &creds::CredsTarget::Explicit(path.clone()),
            owner,
            &cache,
            &endpoints,
            Duration::ZERO,
        )
        .await;

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            new_login,
            "{signed_in_as}"
        );
        assert_eq!(cache.read_last_error(), None);
        usage.assert_async().await;
        result
    }

    #[tokio::test]
    async fn a_sign_in_during_a_refresh_is_left_alone_and_asks_for_nothing() {
        // To another account, or to the same one again: either is a login
        // this refresh did not start from. The card keeps its last reading.
        for signed_in_as in ["uuid-personal", "uuid-work"] {
            let outcome =
                refresh_interrupted_by_a_sign_in(signed_in_as, Owner::Account("uuid-work"))
                    .await
                    .unwrap();
            assert_eq!(
                outcome.snapshot.session.utilization_pct, 42,
                "{signed_in_as}"
            );
        }
    }

    #[tokio::test]
    async fn a_login_change_shows_no_reading_on_a_card_tied_to_no_account() {
        // The default login's cache follows the slot: its last reading may be
        // the previous login's.
        let error = refresh_interrupted_by_a_sign_in("uuid-personal", Owner::Unchecked)
            .await
            .unwrap_err();
        assert!(error.to_string().contains(LOGIN_CHANGED_MESSAGE), "{error}");
    }

    #[tokio::test]
    async fn a_refresh_of_an_unchanged_login_saves_the_rotated_token() {
        let (_dir, path) = crate::cache::closed_temp_file(
            "creds.json",
            Some(
                r#"{"claudeAiOauth":{"accessToken":"old-at","refreshToken":"old-rt","expiresAt":1,"accountUuid":"uuid-work"}}"#,
            ),
        );
        let mut server = mockito::Server::new_async().await;
        // The first refresh rotates the refresh token; the second, of the
        // login the first one left, returns an access token alone.
        let rotating = server
            .mock("POST", "/token")
            .match_body(mockito::Matcher::Regex("old-rt".into()))
            .with_status(200)
            .with_body(r#"{"access_token":"new-at","refresh_token":"new-rt","expires_in":0}"#)
            .create_async()
            .await;
        let unrotating = server
            .mock("POST", "/token")
            .match_body(mockito::Matcher::Regex("new-rt".into()))
            .with_status(200)
            .with_body(r#"{"access_token":"newer-at","expires_in":3600}"#)
            .create_async()
            .await;
        server
            .mock("GET", "/api/oauth/usage")
            .with_status(200)
            .with_body(r#"{"five_hour":{"utilization":50},"seven_day":{"utilization":25}}"#)
            .expect(2)
            .create_async()
            .await;
        let (_td, cache) = cache_fixture();
        let endpoints = Endpoints {
            usage: format!("{}/api/oauth/usage", server.url()),
            token: format!("{}/token", server.url()),
        };

        for (access_token, refresh_token) in [("new-at", "new-rt"), ("newer-at", "new-rt")] {
            let outcome = fetch_snapshot_as(
                &reqwest::Client::new(),
                &creds::CredsTarget::Explicit(path.clone()),
                Owner::Account("uuid-work"),
                &cache,
                &endpoints,
                Duration::ZERO,
            )
            .await
            .unwrap();

            assert_eq!(outcome.snapshot.session.utilization_pct, 50);
            let saved: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(saved["claudeAiOauth"]["refreshToken"], refresh_token);
            assert_eq!(saved["claudeAiOauth"]["accessToken"], access_token);
            assert_eq!(saved["claudeAiOauth"]["accountUuid"], "uuid-work");
        }
        rotating.assert_async().await;
        unrotating.assert_async().await;
    }

    #[tokio::test]
    async fn an_account_with_no_recorded_identity_reports_no_usage() {
        // The login in its slot is a working one with a fresh reading cached,
        // but nothing says this label is that account.
        let (_dir, path) = crate::cache::closed_temp_file(
            "creds.json",
            Some(
                r#"{"claudeAiOauth":{"accessToken":"at","refreshToken":"rt","expiresAt":99999999999999,"accountUuid":"uuid-work"}}"#,
            ),
        );
        let (_td, cache) = cache_fixture();
        cache
            .write_payload(br#"{"five_hour":{"utilization":42},"seven_day":{"utilization":15}}"#)
            .unwrap();
        let endpoints = Endpoints {
            usage: "http://localhost:1/should-not-be-called".into(),
            token: "http://localhost:1/should-not-be-called".into(),
        };

        let error = fetch_snapshot_as(
            &reqwest::Client::new(),
            &creds::CredsTarget::Explicit(path),
            Owner::Unrecorded,
            &cache,
            &endpoints,
            Duration::from_secs(3600),
        )
        .await
        .unwrap_err();

        assert!(
            error.to_string().contains(UNRECORDED_ACCOUNT_MESSAGE),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_credential_that_names_no_account_reports_no_usage_for_one() {
        let (_td, cache) = cache_fixture();
        cache
            .write_payload(br#"{"five_hour":{"utilization":42},"seven_day":{"utilization":15}}"#)
            .unwrap();
        // `future_creds` carries no account: the shape older builds left.
        let creds = future_creds();
        let target = creds::CredsTarget::Explicit(creds.path().to_path_buf());
        let client = reqwest::Client::new();
        let endpoints = Endpoints {
            usage: "http://localhost:1/should-not-be-called".into(),
            token: "http://localhost:1/should-not-be-called".into(),
        };

        let error = fetch_snapshot_as(
            &client,
            &target,
            Owner::Account("uuid-work"),
            &cache,
            &endpoints,
            Duration::from_secs(3600),
        )
        .await
        .unwrap_err();

        assert!(
            error.to_string().contains(UNIDENTIFIED_ACCOUNT_MESSAGE),
            "{error}"
        );
    }

    #[tokio::test]
    async fn fresh_cache_skips_network() {
        let (_td, cache) = cache_fixture();
        cache
            .write_payload(
                br#"{"five_hour":{"utilization":42,"resets_at":"2026-05-23T17:30:00Z"},
                     "seven_day":{"utilization":15,"resets_at":"2026-05-30T12:00:00Z"}}"#,
            )
            .unwrap();

        let creds = future_creds();
        let client = reqwest::Client::new();
        let endpoints = Endpoints {
            usage: "http://localhost:1/should-not-be-called".into(),
            token: "http://localhost:1/should-not-be-called".into(),
        };
        let outcome = fetch_snapshot(
            &client,
            &creds::CredsTarget::Explicit(creds.path().to_path_buf()),
            &cache,
            &endpoints,
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        assert_eq!(outcome.snapshot.session.utilization_pct, 42);
        assert!(!outcome.stale);
    }

    #[tokio::test]
    async fn live_fetch_writes_cache_and_returns_snapshot() {
        let mut server = mockito::Server::new_async().await;
        let m = server
            .mock("GET", "/api/oauth/usage")
            .with_status(200)
            .with_body(
                r#"{"five_hour":{"utilization":50,"resets_at":"2026-05-23T17:30:00Z"},
                    "seven_day":{"utilization":25,"resets_at":"2026-05-30T12:00:00Z"}}"#,
            )
            .create_async()
            .await;

        let (_td, cache) = cache_fixture();
        let creds = future_creds();
        let client = reqwest::Client::new();
        let endpoints = Endpoints {
            usage: format!("{}/api/oauth/usage", server.url()),
            token: format!("{}/v1/oauth/token", server.url()),
        };
        let outcome = fetch_snapshot(
            &client,
            &creds::CredsTarget::Explicit(creds.path().to_path_buf()),
            &cache,
            &endpoints,
            Duration::from_secs(0),
        )
        .await
        .unwrap();
        assert_eq!(outcome.snapshot.session.utilization_pct, 50);
        assert!(!outcome.stale);
        m.assert_async().await;
        // Cache should now exist.
        assert!(cache.maybe_payload().unwrap().is_some());
    }

    #[tokio::test]
    async fn http_429_falls_back_to_stale_cache() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/api/oauth/usage")
            .with_status(429)
            .with_body(r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#)
            .create_async()
            .await;

        let (_td, cache) = cache_fixture();
        cache
            .write_payload(
                br#"{"five_hour":{"utilization":12,"resets_at":"2026-05-23T17:30:00Z"},
                     "seven_day":{"utilization":5,"resets_at":"2026-05-30T12:00:00Z"}}"#,
            )
            .unwrap();
        // Force the cache to be considered stale by setting TTL = 0.
        let creds = future_creds();
        let client = reqwest::Client::new();
        let endpoints = Endpoints {
            usage: format!("{}/api/oauth/usage", server.url()),
            token: format!("{}/v1/oauth/token", server.url()),
        };
        let outcome = fetch_snapshot(
            &client,
            &creds::CredsTarget::Explicit(creds.path().to_path_buf()),
            &cache,
            &endpoints,
            Duration::from_secs(0),
        )
        .await
        .unwrap();
        assert!(outcome.stale);
        assert_eq!(outcome.snapshot.session.utilization_pct, 12);
        assert_eq!(outcome.last_error.as_ref().map(|(c, _)| *c), Some(429));
        assert_eq!(
            outcome.last_error.as_ref().map(|(_, m)| m.as_str()),
            Some("slow down")
        );
    }

    #[tokio::test]
    async fn empty_refresh_token_skips_refresh_and_fetches_usage() {
        // Expired token, empty refresh token. `.expect(0)` is the assertion: an
        // empty grant must never be POSTed (it would 400 and poison the cache).
        let mut server = mockito::Server::new_async().await;
        let refresh = server
            .mock("POST", "/v1/oauth/token")
            .with_status(400)
            .with_body(
                r#"{"error":{"type":"invalid_request_error","message":"Invalid request format"}}"#,
            )
            .expect(0)
            .create_async()
            .await;
        let usage = server
            .mock("GET", "/api/oauth/usage")
            .match_header("authorization", "Bearer AT")
            .match_header("user-agent", USAGE_USER_AGENT)
            .match_header("anthropic-beta", USAGE_BETA_HEADER)
            .with_status(200)
            .with_body(
                r#"{"five_hour":{"utilization":61,"resets_at":"2026-06-25T17:30:00Z"},
                    "seven_day":{"utilization":31,"resets_at":"2026-06-26T12:00:00Z"}}"#,
            )
            .create_async()
            .await;

        let (_td, cache) = cache_fixture();
        cache
            .write_payload(
                br#"{"five_hour":{"utilization":17,"resets_at":"2026-06-25T17:30:00Z"},
                     "seven_day":{"utilization":77,"resets_at":"2026-06-26T12:00:00Z"}}"#,
            )
            .unwrap();

        let creds = expired_creds_no_refresh();
        let client = reqwest::Client::new();
        let endpoints = Endpoints {
            usage: format!("{}/api/oauth/usage", server.url()),
            token: format!("{}/v1/oauth/token", server.url()),
        };
        let outcome = fetch_snapshot(
            &client,
            &creds::CredsTarget::Explicit(creds.path().to_path_buf()),
            &cache,
            &endpoints,
            Duration::from_secs(0),
        )
        .await
        .unwrap();

        assert!(!outcome.stale);
        assert_eq!(outcome.snapshot.session.utilization_pct, 61);
        assert!(
            outcome.last_error.is_none(),
            "empty-refresh path must not poison .last_error, got {:?}",
            outcome.last_error
        );
        refresh.assert_async().await; // refresh endpoint was never called
        usage.assert_async().await; // usage endpoint was still called
    }

    #[tokio::test]
    async fn empty_refresh_token_clears_old_last_error_on_transient_fallback() {
        let mut server = mockito::Server::new_async().await;
        let refresh = server
            .mock("POST", "/v1/oauth/token")
            .expect(0)
            .create_async()
            .await;

        let (_td, cache) = cache_fixture();
        cache
            .write_payload(
                br#"{"five_hour":{"utilization":17,"resets_at":"2026-06-25T17:30:00Z"},
                     "seven_day":{"utilization":77,"resets_at":"2026-06-26T12:00:00Z"}}"#,
            )
            .unwrap();
        cache.write_last_error(400, "Invalid request format");

        let creds = expired_creds_no_refresh();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        let endpoints = Endpoints {
            usage: "http://127.0.0.1:1/api/oauth/usage".into(),
            token: format!("{}/v1/oauth/token", server.url()),
        };
        let outcome = fetch_snapshot(
            &client,
            &creds::CredsTarget::Explicit(creds.path().to_path_buf()),
            &cache,
            &endpoints,
            Duration::from_secs(0),
        )
        .await
        .unwrap();

        assert!(outcome.stale);
        assert_eq!(outcome.snapshot.session.utilization_pct, 17);
        assert!(outcome.last_error.is_none());
        assert!(cache.read_last_error().is_none());
        refresh.assert_async().await;
    }

    #[tokio::test]
    async fn no_cache_and_no_network_returns_error() {
        // Point at a closed port so we get a transport error.
        let (_td, cache) = cache_fixture();
        let creds = future_creds();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        let endpoints = Endpoints {
            usage: "http://127.0.0.1:1/api/oauth/usage".into(),
            token: "http://127.0.0.1:1/v1/oauth/token".into(),
        };
        let err = fetch_snapshot(
            &client,
            &creds::CredsTarget::Explicit(creds.path().to_path_buf()),
            &cache,
            &endpoints,
            Duration::from_secs(0),
        )
        .await
        .unwrap_err();
        assert!(err.is_transient(), "expected transient error, got {err:?}");
        assert_eq!(err.plan(), Some("Claude Max 5x"));
    }

    #[tokio::test]
    async fn usage_401_without_cache_keeps_oauth_plan_on_the_error() {
        // Frontends that read `usage --json` drop the plan when the tab is
        // an Error with no snapshot. The OAuth blob still knows Max/Pro, so a
        // 401 must carry that label rather than a plan-less error card.
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/api/oauth/usage")
            .with_status(401)
            .with_body(r#"{"error":{"type":"authentication_error","message":"invalid token"}}"#)
            .create_async()
            .await;

        let (_td, cache) = cache_fixture();
        let creds = expired_creds_no_refresh();
        let client = reqwest::Client::new();
        let endpoints = Endpoints {
            usage: format!("{}/api/oauth/usage", server.url()),
            token: format!("{}/v1/oauth/token", server.url()),
        };
        let err = fetch_snapshot(
            &client,
            &creds::CredsTarget::Explicit(creds.path().to_path_buf()),
            &cache,
            &endpoints,
            Duration::from_secs(0),
        )
        .await
        .unwrap_err();
        assert_eq!(err.plan(), Some("Claude Max 5x"));
        let message = err.user_message();
        assert!(message.contains("401"), "{message}");
        assert!(
            message.contains(crate::error::AUTH_FAILURE_MESSAGE),
            "{message}"
        );
        assert!(!message.contains("invalid token"), "{message}");
    }
}
