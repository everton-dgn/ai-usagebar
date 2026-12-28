//! Which Claude account the `claude` **CLI** is signed into, and moving that
//! login between managed accounts.
//!
//! This is a separate identity from the Claude Desktop app's (see
//! [`crate::claude_desktop`]) — the two drift apart constantly, which is most
//! of why they are both worth reporting.
//!
//! The CLI keeps exactly **one** default login: `~/.claude/.credentials.json`
//! on Linux, the login-Keychain item `Claude Code-credentials` on macOS. A
//! named account instead lives under its own `CLAUDE_CONFIG_DIR`, in the
//! per-directory Keychain item [`crate::anthropic::keychain`] resolves. Making
//! a named account "the one plain `claude` uses" therefore means moving its
//! credential into that single default slot.
//!
//! Copying would leave both slots holding the same *rotating* refresh token,
//! and whichever client refreshed first would invalidate the other — the
//! failure [`crate::anthropic::creds`] documents. The switch therefore moves
//! the credential: it captures the outgoing default credential back into its
//! named slot first, installs the target in the default slot, and removes the
//! target's named copy. What a slot keeps for its directory, such as the
//! sign-ins of MCP servers, stays in it. In addition,
//! [`crate::config::AnthropicConfig::account_target_with`] routes reads for
//! whichever label is *currently* active to the default slot, so only one copy
//! is ever live.
//!
//! Who a credential belongs to is read from the credential: Claude Code keeps
//! the account uuid beside the tokens. The `oauthAccount` marker in
//! `~/.claude.json` is written here but never trusted, because every running
//! Claude Code session rewrites that file. Which account a *label* is comes
//! from this app's own record ([`IDENTITY_FILE`]); see `docs/accounts.md`.
//!
//! Everything except [`KeychainStore`] is platform-agnostic and unit-tested
//! against a fake store, so the logic stays under CI's linter on Linux.

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use super::creds::{CredentialsFile, CredsTarget, read_default_with};
use crate::cache::{LockGuard, acquire_lock};
use crate::config::{AnthropicAccount, AnthropicConfig};
use crate::error::{AccountFailure, AppError, Result};

/// The `claude` CLI's per-config-dir state file. Holds a plaintext
/// `oauthAccount` identity marker (uuid, email, org) — never a token.
const CLAUDE_JSON: &str = ".claude.json";

/// What a credential document keeps for the configuration directory: the
/// sign-ins of MCP servers and the secrets of plugins. Everything else in it,
/// like the trusted device token, was issued to the account and goes with it.
///
/// WHY: a field missing here costs a new sign-in to a server. In a list of what
/// is the account's, a missing one would end up in another account.
const OF_THE_DIRECTORY: [&str; 5] = [
    "mcpOAuth",
    "mcpOAuthClientConfig",
    "mcpXaaIdp",
    "mcpXaaIdpConfig",
    "pluginSecrets",
];

/// How long a switch or a sign-in waits for the credential lock, queue included.
///
/// WHY: a usage fetch holds that lock while it refreshes a token. A shorter
/// wait refused every switch asked for during a refresh.
const SWITCH_LOCK_WAIT: Duration = Duration::from_secs(30);
const _: () = assert!(SWITCH_LOCK_WAIT.as_secs() > super::fetch::REFRESH_TIMEOUT.as_secs());

/// The lock every mutation of the CLI's credential slots holds: a switch, a
/// sign-in, and a fetch from reading a credential until its refreshed tokens
/// are written back.
pub fn switch_lock_path(home_claude_json: &Path) -> std::path::PathBuf {
    home_claude_json
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(".ai-usagebar-account-switch.lock")
}

/// Where usage fetches line up behind a switch that is waiting for the lock.
fn switch_queue_path(lock_path: &Path) -> std::path::PathBuf {
    lock_path.with_extension("queue")
}

/// The locks a credential mutation holds until it ends: the queue, then the
/// credential lock, both within one [`SWITCH_LOCK_WAIT`].
///
/// WHY: the credential lock is retried every 50 ms, and a fetch that refreshes
/// one account after another takes it back within microseconds, so a switch
/// could wait out every refresh in a row. While the switch holds the queue the
/// next fetch lines up behind it, and the switch waits for one refresh at most.
fn lock_for_mutation(home_claude_json: &Path) -> Result<(LockGuard, LockGuard)> {
    let lock_path = switch_lock_path(home_claude_json);
    let deadline = Instant::now() + SWITCH_LOCK_WAIT;
    let queue = acquire_lock(&switch_queue_path(&lock_path), SWITCH_LOCK_WAIT)?;
    let lock = acquire_lock(
        &lock_path,
        deadline.saturating_duration_since(Instant::now()),
    )?;
    Ok((queue, lock))
}

/// The lock a usage fetch holds on the CLI's credential slots, from reading a
/// credential until its refreshed tokens are written back. The fetch passes
/// through the queue first and never holds both: see [`lock_for_mutation`].
pub fn lock_for_fetch(lock_path: &Path, timeout: Duration) -> Result<LockGuard> {
    let deadline = Instant::now() + timeout;
    drop(acquire_lock(&switch_queue_path(lock_path), timeout)?);
    acquire_lock(
        lock_path,
        deadline.saturating_duration_since(Instant::now()),
    )
}

/// Read/write access to the credential slots. Abstracted so the switch logic
/// can be tested without a macOS Keychain.
pub trait CredentialStore {
    fn read_default(&self) -> Result<Option<String>>;
    fn write_default(&self, blob: &str) -> Result<()>;
    fn delete_default(&self) -> Result<()>;
    fn read_named(&self, config_dir: &Path) -> Result<Option<String>>;
    fn write_named(&self, config_dir: &Path, blob: &str) -> Result<()>;
    fn delete_named(&self, config_dir: &Path) -> Result<()>;
}

/// The real store. The `#[cfg]` pairs are confined here so no other logic in
/// this module is invisible to a Linux build — the same shape
/// [`crate::anthropic::creds::resolve`] uses.
pub struct KeychainStore;

/// Path to the home `.claude.json` that records the live CLI identity.
pub fn home_claude_json() -> Result<std::path::PathBuf> {
    Ok(crate::cache::home_dir()?.join(CLAUDE_JSON))
}

/// The identity marker inside an account's own `CLAUDE_CONFIG_DIR`.
pub fn marker_path(config_dir: &Path) -> std::path::PathBuf {
    config_dir.join(CLAUDE_JSON)
}

/// The account UUID recorded in a `.claude.json`, if any.
pub fn account_uuid_in(claude_json: &Path) -> Option<String> {
    oauth_account_in(claude_json)?
        .get("accountUuid")?
        .as_str()
        .filter(|uuid| !uuid.is_empty())
        .map(str::to_string)
}

/// The e-mail recorded alongside it, for display only.
pub fn account_email_in(claude_json: &Path) -> Option<String> {
    email_of(&oauth_account_in(claude_json)?)
}

fn email_of(marker: &Value) -> Option<String> {
    let email = marker.get("emailAddress")?.as_str()?;
    (!email.is_empty()).then(|| email.to_owned())
}

/// This app's record of which account a label is, beside the account's
/// `.claude.json`.
const IDENTITY_FILE: &str = ".ai-usagebar-identity.json";

/// Where the identity record of the account in `config_dir` lives.
pub fn identity_path(config_dir: &Path) -> std::path::PathBuf {
    config_dir.join(IDENTITY_FILE)
}

/// The account a stored credential was issued to. `None` for a blob that does
/// not say: such a credential names nobody, and is never assumed to be the
/// slot's.
pub fn blob_account_uuid(blob: &str) -> Option<String> {
    let document: Value = serde_json::from_str(blob).ok()?;
    document
        .get("claudeAiOauth")?
        .get("accountUuid")?
        .as_str()
        .filter(|uuid| !uuid.is_empty())
        .map(str::to_string)
}

/// The recorded `oauthAccount` of the account in `config_dir`.
fn recorded_identity(config_dir: &Path) -> Option<Value> {
    let bytes = std::fs::read(identity_path(config_dir)).ok()?;
    let record: Value = serde_json::from_slice(&bytes).ok()?;
    let oauth_account = record.get("oauth_account")?;
    uuid_of(oauth_account)
        .is_some()
        .then(|| oauth_account.clone())
}

fn uuid_of(oauth_account: &Value) -> Option<&str> {
    oauth_account
        .get("accountUuid")?
        .as_str()
        .filter(|uuid| !uuid.is_empty())
}

/// The `oauthAccount` that describes `account`: this app's record, or, until
/// one is written, the marker Claude Code left in the account's directory.
fn account_marker(account: &AnthropicAccount) -> Option<Value> {
    let dir = account.config_dir();
    recorded_identity(&dir)
        .or_else(|| oauth_account_in(&marker_path(&dir)).filter(|marker| uuid_of(marker).is_some()))
}

/// Which account `account` is.
pub fn account_identity(account: &AnthropicAccount) -> Option<String> {
    uuid_of(&account_marker(account)?).map(str::to_string)
}

/// The e-mail of the account `account` is, for display only.
pub fn account_email(account: &AnthropicAccount) -> Option<String> {
    email_of(&account_marker(account)?)
}

/// Who last signed in for `account`, when that was someone else: the account id
/// and the e-mail. Whose the saved login is, only its credential says.
pub fn other_sign_in(account: &AnthropicAccount) -> Option<(String, String)> {
    let marker = oauth_account_in(&marker_path(&account.config_dir()))?;
    let signed_in = uuid_of(&marker)?;
    if account_identity(account)? == signed_in {
        return None;
    }
    Some((signed_in.to_owned(), email_of(&marker)?))
}

/// Record the identity of every account that has none yet, from the marker in
/// its directory.
///
/// WHY: a later sign-in in that directory rewrites the marker to whichever
/// account the browser authorized. The record keeps the label on the account
/// it was set up for, so a credential issued to anyone else is recognised as
/// foreign. Best-effort: an unrecorded account keeps resolving through its
/// marker.
pub fn record_identities(accounts: &[AnthropicAccount]) {
    for account in accounts {
        let dir = account.config_dir();
        if recorded_identity(&dir).is_some() {
            continue;
        }
        let Some(marker) = account_marker(account) else {
            continue;
        };
        // Two labels on one account: recording either would settle an
        // ambiguity nobody has resolved.
        if owner_of(uuid_of(&marker).unwrap_or_default(), accounts).is_none() {
            continue;
        }
        if let Ok(bytes) =
            serde_json::to_vec_pretty(&serde_json::json!({ "oauth_account": marker }))
        {
            let _ = crate::cache::atomic_write(&identity_path(&dir), &bytes);
        }
    }
}

/// The managed account `uuid` belongs to. `None` when no label or more than
/// one claims it, since either answer could be wrong.
pub fn owner_of<'a>(uuid: &str, accounts: &'a [AnthropicAccount]) -> Option<&'a AnthropicAccount> {
    let mut owners = accounts
        .iter()
        .filter(|account| account_identity(account).as_deref() == Some(uuid));
    let owner = owners.next()?;
    owners.next().is_none().then_some(owner)
}

/// Which managed label the login in the default slot belongs to, given that
/// slot's credential.
///
/// `None` when the CLI is signed into something we do not manage — a plain
/// `claude` login done by hand, say — or into a credential that does not say
/// whose it is. Callers surface that as "unknown" rather than guessing: it is
/// exactly the case where the named copies may have gone stale behind our back.
pub fn resolve_active_label(
    default_blob: Option<&str>,
    accounts: &[AnthropicAccount],
) -> Option<String> {
    let live = blob_account_uuid(default_blob?)?;
    owner_of(&live, accounts).map(|account| account.label.clone())
}

/// The managed label that reads its login from the real default slot. An
/// unreadable Keychain is "unknown", like a login nobody manages.
pub fn active_label(accounts: &[AnthropicAccount]) -> Option<String> {
    let blob = KeychainStore.read_default().ok().flatten();
    label_in_default(blob.as_deref(), accounts, &KeychainStore)
}

/// [`resolve_active_label`] for the credential `live` of the default slot, but
/// for an account that signed out there and has a good login in its own slot:
/// that one is read instead.
fn label_in_default(
    live: Option<&str>,
    accounts: &[AnthropicAccount],
    store: &dyn CredentialStore,
) -> Option<String> {
    let label = resolve_active_label(live, accounts)?;
    let own = || {
        let account = accounts.iter().find(|account| account.label == label)?;
        signed_in_as(&store.read_named(&account.config_dir()).ok()??)
    };
    let apart = live.is_some_and(has_ended) && own() == live.and_then(blob_account_uuid);
    (!apart).then_some(label)
}

/// The account whose login the default slot shows, `live` being its Keychain
/// item: Claude Code may keep the login only in the file beside it.
fn default_account(home_claude_json: &Path, live: Option<&str>) -> Result<Option<String>> {
    let file = home_claude_json.with_file_name(".claude/.credentials.json");
    match read_default_with(&file, || Ok(live.map(str::to_owned))) {
        Ok((login, _)) => {
            let id = login.claude_ai_oauth.account_uuid;
            Ok(id.filter(|id| !id.is_empty()))
        }
        Err(AppError::Io { path, source }) if source.kind() != std::io::ErrorKind::NotFound => {
            Err(AppError::Io { path, source })
        }
        Err(_) => Ok(live.and_then(blob_account_uuid)),
    }
}

/// The managed account whose login the default slot shows.
pub fn account_in_use(
    home_claude_json: &Path,
    accounts: &[AnthropicAccount],
    store: &dyn CredentialStore,
) -> Option<String> {
    let live = store.read_default().ok()?;
    let id = default_account(home_claude_json, live.as_deref()).ok()??;
    owner_of(&id, accounts).map(|account| account.label.clone())
}

/// Set (or clear) the `oauthAccount` marker in a `.claude.json`, preserving
/// every other key. That document is tens of kilobytes of unrelated CLI state,
/// so it is merged into, never replaced.
pub fn merge_oauth_account(existing: &[u8], oauth_account: Option<&Value>) -> Result<Vec<u8>> {
    let mut document: Value = if existing.iter().all(u8::is_ascii_whitespace) {
        Value::Object(Map::new())
    } else {
        serde_json::from_slice(existing)?
    };
    let object = document
        .as_object_mut()
        .ok_or_else(|| AppError::Other(format!("{CLAUDE_JSON} is not a JSON object")))?;
    match oauth_account {
        Some(account) => {
            object.insert("oauthAccount".into(), account.clone());
        }
        // Better an absent marker than one that names the previous account.
        None => {
            object.remove("oauthAccount");
        }
    }
    Ok(serde_json::to_vec(&document)?)
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CliSwitchOpts {
    /// Overwrite the default slot even though the live login belongs to no
    /// managed account. That login cannot be captured anywhere first, so this
    /// genuinely destroys it.
    pub force: bool,
    /// Validate everything and report, without writing.
    pub dry_run: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CliSwitchOutcome {
    AlreadyActive,
    /// The account was already active, and a redundant named Keychain copy was
    /// removed so the rotating token again has one live lineage.
    RemovedDuplicate,
    /// Dry-run counterpart of [`Self::RemovedDuplicate`].
    WouldRemoveDuplicate,
    /// The identity marker named this account but the default credential slot
    /// was empty; its named credential was moved into the default slot.
    RepairedActive,
    /// `outgoing` is the label whose credential was captured back first, when
    /// there was one.
    Switched {
        outgoing: Option<String>,
    },
    /// `dry_run` was set; nothing was written.
    WouldSwitch {
        outgoing: Option<String>,
    },
}

/// Make `label` the account plain `claude` uses.
///
/// Ordering is deliberate. The outgoing credential is captured back **before**
/// anything is overwritten — that is the only irreversible step, and a failure
/// there aborts. The default slot is then written **before** the identity
/// marker, because the credential is the source of truth: a marker claiming an
/// account whose token is not there is worse than the reverse.
pub fn switch_cli_account(
    home_claude_json: &Path,
    accounts: &[AnthropicAccount],
    label: &str,
    opts: CliSwitchOpts,
    store: &dyn CredentialStore,
) -> Result<CliSwitchOutcome> {
    let _locks = lock_for_mutation(home_claude_json)
        .map_err(|error| error.for_account(AccountFailure::LockUnavailable))?;

    let target = accounts
        .iter()
        .find(|account| account.label == label)
        .ok_or_else(|| {
            let known: Vec<&str> = accounts.iter().map(|a| a.label.as_str()).collect();
            AppError::Credentials(format!(
                "no Claude CLI account {label:?} in [[anthropic.accounts]] or accounts_dir; \
                 known: {known:?}"
            ))
        })?;

    let storage = |error: AppError| error.for_account(AccountFailure::StorageUnavailable);

    // Who the target is must be known, and known to be one label only, before
    // any credential can be matched against it.
    let oauth_account = account_marker(target)
        .filter(|marker| {
            uuid_of(marker)
                .and_then(|uuid| owner_of(uuid, accounts))
                .is_some()
        })
        .ok_or_else(|| {
            AppError::Credentials(format!(
                "the identity marker for {label:?} is missing, invalid or shared with another \
                 account; that account needs a new sign-in before switching"
            ))
            .for_account(AccountFailure::InvalidState)
        })?;
    let target_uuid = uuid_of(&oauth_account).unwrap_or_default().to_string();

    // Stray credentials go home first, so the checks below see every account's
    // own slot. This is the one write a refused switch can leave behind.
    let mut every_slot_was_read = true;
    if !opts.dry_run {
        every_slot_was_read = rehome_misfiled(accounts, store).map_err(storage)?;
    }

    // Read every login needed for both the move and its rollback before the
    // first write of the switch itself, and after the reads above: Claude Code
    // may rotate the live token at any moment, and an older copy saved here
    // would be a dead one. An empty default slot is safe to populate without
    // --force; an unrecognised *existing* login is the destructive case.
    let original_default = store.read_default().map_err(storage)?;
    // The login being replaced is whoever its credential says it is. The home
    // marker is not asked: it named one account while this slot held another,
    // and the outgoing login was saved under the wrong label.
    let default_uuid = original_default.as_deref().and_then(blob_account_uuid);
    let outgoing_account = default_uuid
        .as_deref()
        .and_then(|uuid| owner_of(uuid, accounts));
    // A login that ended is nothing to save: the slot is as good as empty.
    let signed_out = original_default.as_deref().is_some_and(has_ended);
    let active = outgoing_account
        .filter(|_| !signed_out)
        .map(|account| account.label.clone());

    if active.as_deref() == Some(label) {
        let Some(named) = store.read_named(&target.config_dir()).map_err(storage)? else {
            return Ok(CliSwitchOutcome::AlreadyActive);
        };
        // Only a proven copy of this same login is redundant. A credential
        // issued to someone else, or one that does not say, stays where it is;
        // the account's card reports it.
        if blob_account_uuid(&named).as_deref() != Some(target_uuid.as_str()) {
            return Ok(CliSwitchOutcome::AlreadyActive);
        }
        if opts.dry_run {
            return Ok(CliSwitchOutcome::WouldRemoveDuplicate);
        }
        remove_session(store, &target.config_dir(), &named).map_err(storage)?;
        return Ok(CliSwitchOutcome::RemovedDuplicate);
    }
    if active.is_none() && original_default.is_some() && !signed_out && !opts.force {
        return Err(match default_uuid {
            Some(_) => AppError::Credentials(format!(
                "Claude Code is signed into an account that is not managed here, so \
                 switching to {label:?} would overwrite a login that cannot be saved first."
            ))
            .for_account(AccountFailure::UnmanagedLogin),
            None => AppError::Credentials(format!(
                "the live Claude Code login does not say which account it belongs to, so \
                 switching to {label:?} could not save it under the right account first."
            ))
            .for_account(AccountFailure::UnidentifiedLogin),
        });
    }

    // Fail before the switch writes anything if the target has never been
    // signed in.
    let target_blob = store
        .read_named(&target.config_dir())
        .map_err(storage)?
        .filter(|blob| !has_ended(blob))
        .ok_or_else(|| {
            if every_slot_was_read {
                AppError::Credentials(format!(
                    "no stored credential for {label:?}; that account has never been signed \
                     in here"
                ))
                .for_account(AccountFailure::MissingLogin)
            } else {
                // Its login may be the one filed in a slot that was skipped.
                AppError::Credentials(format!(
                    "no stored credential for {label:?}, and a saved login could not be read"
                ))
                .for_account(AccountFailure::StorageUnavailable)
            }
        })?;
    // Installing it makes it the live login, so it must be proven the
    // target's: a blob that does not say would leave the default slot naming
    // nobody, and every later switch refused.
    match blob_account_uuid(&target_blob) {
        Some(uuid) if uuid == target_uuid => {}
        Some(_) => {
            return Err(AppError::Credentials(format!(
                "the credential saved for {label:?} was issued to another account; that \
                 account needs a new sign-in before switching"
            ))
            .for_account(AccountFailure::WrongAccount));
        }
        None => {
            return Err(AppError::Credentials(format!(
                "the credential saved for {label:?} does not say which account it belongs \
                 to; that account needs a new sign-in before switching"
            ))
            .for_account(AccountFailure::UnidentifiedLogin));
        }
    }
    // Only names the outcome: with an empty default slot there is no login to
    // misattribute.
    let marker_named_target = original_default.is_none()
        && account_uuid_in(home_claude_json).as_deref() == Some(target_uuid.as_str());
    // Checked now so an unreadable home file fails before any write; the
    // content that is written is read again right before the write.
    merge_oauth_account(
        read_optional(home_claude_json)?
            .as_deref()
            .unwrap_or_default(),
        Some(&oauth_account),
    )?;

    // A login of the target that ended is replaced, not saved.
    let outgoing_account = outgoing_account.filter(|account| account.label != label);
    let original_outgoing_named = match outgoing_account {
        Some(account) => store.read_named(&account.config_dir()).map_err(storage)?,
        None => None,
    };

    if opts.dry_run {
        return Ok(CliSwitchOutcome::WouldSwitch { outgoing: active });
    }

    // WHY: saving the outgoing login overwrites the one in its named slot. A
    // login of another account still there, which the repair above could not
    // move, is the only copy unless its owner holds one of its own.
    if let Some(outgoing) = outgoing_account
        && !signed_out
        && let Some(owner) = only_login_of_another(
            original_outgoing_named.as_deref(),
            &outgoing.label,
            accounts,
            active.as_deref(),
            store,
        )
    {
        return Err(AppError::Credentials(format!(
            "the slot of {:?} holds a login of {:?} that could not be moved to its own slot; \
             switching to {label:?} would overwrite it",
            outgoing.label, owner.label
        ))
        .for_account(AccountFailure::StorageUnavailable));
    }

    let saved = match (outgoing_account, original_default.as_deref()) {
        (Some(account), Some(live)) => {
            let own = original_outgoing_named.as_deref();
            // Its own login is the good one after it signed out in the terminals,
            // unless it is the copy of the target's that the repair could not delete.
            let own_stays = signed_out
                && own.is_some_and(|own| {
                    !has_ended(own) && session_of(own) != session_of(&target_blob)
                });
            let saved = (!own_stays).then(|| with_login_of(live, own));
            saved.transpose()?.map(|saved| (account, saved))
        }
        _ => None,
    };
    let credentials = RollbackState {
        target,
        target_blob: &target_blob,
        outgoing: saved.as_ref().map(|(account, _)| *account),
        original_outgoing_named: original_outgoing_named.as_deref(),
        original_default: original_default.as_deref(),
        marker: None,
    };

    if let Some((account, saved)) = &saved
        && let Err(error) = store.write_named(&account.config_dir(), saved)
    {
        return Err(with_rollback(error, rollback_switch(store, &credentials)));
    }
    let installed = in_default_slot(store, &target_blob, original_default.as_deref());
    if let Err(error) = installed.and_then(|installed| store.write_default(&installed)) {
        return Err(with_rollback(error, rollback_switch(store, &credentials)));
    }

    // WHY: every running Claude Code session rewrites this file. Reading it
    // only now keeps what they wrote during the Keychain work above.
    let original_marker = match read_optional(home_claude_json) {
        Ok(marker) => marker,
        Err(error) => return Err(with_rollback(error, rollback_switch(store, &credentials))),
    };
    let merged_marker = match merge_oauth_account(
        original_marker.as_deref().unwrap_or_default(),
        Some(&oauth_account),
    ) {
        Ok(marker) => marker,
        Err(error) => return Err(with_rollback(error, rollback_switch(store, &credentials))),
    };
    if let Err(error) = crate::cache::atomic_write(home_claude_json, &merged_marker) {
        // A failed atomic write left the file as it was: restoring it would
        // fail the same way and report a recovery that is not needed.
        return Err(with_rollback(error, rollback_switch(store, &credentials)));
    }
    let rollback = RollbackState {
        marker: Some(MarkerWrite {
            path: home_claude_json,
            before: original_marker.as_deref(),
            written: &merged_marker,
        }),
        ..credentials
    };
    if let Err(error) = remove_session(store, &target.config_dir(), &target_blob) {
        return Err(with_rollback(error, rollback_switch(store, &rollback)));
    }

    if marker_named_target {
        Ok(CliSwitchOutcome::RepairedActive)
    } else {
        Ok(CliSwitchOutcome::Switched { outgoing: active })
    }
}

/// Move each saved session that sits in another account's slot to the slot of
/// the account it was issued to. What is beside it stays with the directory.
///
/// The owner must have no login anywhere, saved or in the default slot: a second
/// copy would put one rotating refresh token in two places. An old login of the
/// account in use, in the owner's slot, is no login of the owner. Anything else
/// stays put and the holder's card reports it.
///
/// Best-effort throughout: this is a repair of slots the requested switch may
/// not touch, and a slot that cannot be read, written or cleared must not
/// refuse a switch between other accounts. The switch reads the slots it
/// needs itself and fails on those. A copy that could not be deleted is
/// removed by a later switch while the owner's copy is still the same.
///
/// Returns whether every slot could be read and every move made. Only the default
/// slot, which the switch cannot do without, is an error.
fn rehome_misfiled(accounts: &[AnthropicAccount], store: &dyn CredentialStore) -> Result<bool> {
    let mut complete = true;
    for holder in accounts {
        let holder_dir = holder.config_dir();
        let blob = match store.read_named(&holder_dir) {
            Ok(Some(blob)) => blob,
            Ok(None) => continue,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        let Some((id, owner)) =
            signed_in_as(&blob).and_then(|id| owner_of(&id, accounts).map(|owner| (id, owner)))
        else {
            continue;
        };
        if owner.label == holder.label {
            continue;
        }
        let owner_dir = owner.config_dir();
        // The owner may have a login of its own: a slot that cannot be read is
        // never written.
        let Ok(there) = store.read_named(&owner_dir) else {
            complete = false;
            continue;
        };
        // Read for each move: Claude Code may sign in to another account meanwhile.
        let live = store.read_default()?;
        let live = live.as_deref();
        let in_default = live.and_then(blob_account_uuid);
        let in_use = live.and_then(signed_in_as);
        // The copy an earlier move could not delete.
        let mut owned = [there.as_deref(), live].into_iter().flatten();
        if owned.any(|owned| session_of(owned) == session_of(&blob)) {
            let _ = remove_session(store, &holder_dir, &blob);
            continue;
        }
        if in_use.as_ref() == Some(&id) {
            continue;
        }
        let Some(document) = back_home(&blob, there.as_deref(), in_use.as_deref()) else {
            continue;
        };
        if store.write_named(&owner_dir, &document).is_err() {
            complete = false;
            continue;
        }
        // A slot that held something without a login, or whose account signed out
        // in the terminals, is as it was when the session is still in both. The
        // error alone does not say that it is.
        if remove_session(store, &holder_dir, &blob).is_err()
            && (there.is_some() || in_default.as_ref() == Some(&id))
            && let Ok(Some(left)) = store.read_named(&holder_dir)
            && session_of(&left) == session_of(&blob)
        {
            let _ = restore_named(store, &owner_dir, there.as_deref());
            complete = false;
        }
    }
    Ok(complete)
}

/// Store the login that Claude Code has just made in `made_in`, a configuration
/// directory of its own, where this app reads the account `label`, or in the
/// default slot without one. That one is for the account `in_use` when the
/// sign-in began, and goes to the account's own slot if a switch took it there.
///
/// The browser decides which account signs in, so a login of another account
/// is refused before anything is written. The slot is looked up under the
/// lock: a switch may have moved it while the person was in the browser.
pub fn store_sign_in(
    config: &AnthropicConfig,
    home_claude_json: &Path,
    label: Option<&str>,
    in_use: Option<&str>,
    made_in: &Path,
    store: &dyn CredentialStore,
) -> Result<()> {
    let storage = |error: AppError| error.for_account(AccountFailure::StorageUnavailable);
    let incomplete = || {
        AppError::Credentials("the new Claude Code login is not complete".into())
            .for_account(AccountFailure::MissingLogin)
    };
    let login = store
        .read_named(made_in)
        .map_err(storage)?
        .ok_or_else(incomplete)?;
    // Only a login that this app can read back may replace one.
    let readable: CredentialsFile = serde_json::from_str(&login).map_err(|_| incomplete())?;
    if readable.claude_ai_oauth.access_token.trim().is_empty() {
        return Err(incomplete());
    }
    // Nothing else signs in there, so its marker is as good as the credential.
    let marker = oauth_account_in(&marker_path(made_in));
    let id = blob_account_uuid(&login)
        .or_else(|| marker.as_ref().and_then(uuid_of).map(str::to_string))
        .ok_or_else(|| {
            AppError::Credentials("the new Claude Code login names no account".into())
                .for_account(AccountFailure::UnidentifiedLogin)
        })?;
    let of_the_account = |marker: &Value| uuid_of(marker) == Some(id.as_str());
    let marker = marker.filter(of_the_account);

    let _locks = lock_for_mutation(home_claude_json)
        .map_err(|error| error.for_account(AccountFailure::LockUnavailable))?;
    let accounts = config.all_accounts();
    let live = store.read_default().map_err(storage)?;
    let live_id = live.as_deref().and_then(blob_account_uuid);
    let label_of = |id: &str| owner_of(id, &accounts).map(|account| account.label.as_str());
    let in_default = match label {
        Some(_) => None,
        None => default_account(home_claude_json, live.as_deref()).map_err(storage)?,
    };
    let default_owner = in_default.as_deref().and_then(label_of);
    let moved = in_default.is_some() && default_owner != in_use;
    let label = label.or(in_use.filter(|_| moved));
    let account = label.map(|label| config.account(label)).transpose()?;
    let known = match &account {
        Some(account) => account_identity(account),
        // Signing out in a terminal meanwhile does not make the slot anybody's.
        None => in_default.or_else(|| {
            let mut accounts = accounts.iter();
            account_identity(accounts.find(|account| Some(account.label.as_str()) == in_use)?)
        }),
    };
    // A record that cannot be read does not make its account anybody's, and a
    // label without an account must not take the login of that one.
    let unread = accounts.iter().find(|other| {
        let dir = other.config_dir();
        label.is_some_and(|label| other.label == label || known.is_none())
            && recorded_identity(&dir).is_none()
            && (!matches!(read_optional(&identity_path(&dir)), Ok(None))
                || is_unreadable(&marker_path(&dir)))
    });
    if let Some(account) = unread {
        let unread = format!("could not read the identity record of {:?}", account.label);
        return Err(storage(AppError::Other(unread)));
    }
    let is_managed = |id: &str| {
        let mut others = accounts.iter();
        others.any(|account| account_identity(account).as_deref() == Some(id))
    };
    let allowed = match &known {
        Some(known) => *known == id,
        // A label that is no account yet must not become a second one of another.
        None => label.is_none() || !is_managed(&id),
    };
    if !allowed {
        return Err(
            AppError::Credentials("this Claude Code login is another account's".into())
                .for_account(AccountFailure::WrongAccount),
        );
    }

    let active = match (label, &known) {
        // This login makes the label the account that is in use already.
        (Some(label), None) if live_id.as_deref() == Some(id.as_str()) => Some(label.to_owned()),
        // The item can still name an account that signed out.
        _ if moved => default_owner.map(str::to_owned),
        _ => label_in_default(live.as_deref(), &accounts, store),
    };
    let own_dir = match label {
        Some(label) => match config.account_target_with(label, active.as_deref())? {
            (CredsTarget::Named { config_dir, .. }, _) => Some(config_dir),
            _ => None,
        },
        None => None,
    };
    // The home file goes first: alone, it only says who is signed in already.
    let own_marker = account.map(|account| marker_path(&account.config_dir()));
    let home = own_dir.is_none().then(|| home_claude_json.to_path_buf());
    let files: Vec<_> = home.into_iter().chain(own_marker).collect();
    let marked = |file: &Path| {
        let existing = read_optional(file)?;
        // The new marker can say less than the one there, such as no e-mail.
        let mut account = oauth_account_in(file)
            .filter(of_the_account)
            .unwrap_or_else(|| serde_json::json!({ "accountUuid": id }));
        if let (Some(account), Some(Value::Object(new))) = (account.as_object_mut(), &marker) {
            account.extend(new.clone());
        }
        merge_oauth_account(existing.as_deref().unwrap_or_default(), Some(&account))
    };
    // A file that cannot be read fails before any write.
    for file in &files {
        marked(file)?;
    }

    // Whose session the terminals use: nobody's once it signed out there.
    let in_terminals = live.as_deref().and_then(signed_in_as);
    // The slot that got a session back, and what it held before.
    let mut sent_home = None;
    let held = match (&own_dir, label) {
        (Some(dir), Some(label)) => {
            let held = store.read_named(dir).map_err(storage)?;
            // Another account can have its only session here. It goes home, and
            // what is beside it stays with the directory.
            if let Some(session) = held.as_deref()
                && let Some(theirs) = blob_account_uuid(session)
                && let Some(owner) = owner_of(&theirs, &accounts)
                && owner.label != label
                && in_terminals.as_deref() != Some(theirs.as_str())
            {
                let home = owner.config_dir();
                let there = store.read_named(&home).map_err(storage)?;
                if let Some(document) = back_home(session, there.as_deref(), Some(id.as_str())) {
                    store.write_named(&home, &document).map_err(storage)?;
                    sent_home = Some((home, there));
                }
            }
            held
        }
        _ => live,
    };
    let put = |login: Option<&str>| match &own_dir {
        Some(dir) => restore_named(store, dir, login),
        None => restore_default(store, login),
    };
    let login = new_document(&login, &id, held.as_deref())?;
    put(Some(&login))
        .and_then(|()| {
            let mut files = files.iter();
            files.try_for_each(|file| crate::cache::atomic_write(file, &marked(file)?))
        })
        .map_err(|error| {
            let now = match &own_dir {
                Some(dir) => store.read_named(dir),
                None => store.read_default(),
            };
            // A slot that refused the login has nothing to take back.
            let back = match now {
                Ok(now) if now == held => Ok(()),
                _ => put(held.as_deref()),
            };
            // The other session leaves its own slot only once it is back here.
            let undone = back.and_then(|()| match &sent_home {
                Some((home, there)) => restore_named(store, home, there.as_deref()),
                None => Ok(()),
            });
            with_rollback(error, undone)
        })
}

/// The document of a slot that holds `there`, once the `session` of its own
/// account is back in it. None while a login is there, unless nobody can use it
/// or it is an old one of the account `id`, which has its login elsewhere.
fn back_home(session: &str, there: Option<&str>, id: Option<&str>) -> Option<String> {
    let login = there.filter(|there| !has_ended(there));
    if login.is_some_and(|login| id.is_none() || blob_account_uuid(login).as_deref() != id) {
        return None;
    }
    with_login_of(session, there).ok()
}

/// The document of a slot that holds `there`, with the login of `from`, and all
/// that was issued to its account, in place of the one there.
fn with_login_of(from: &str, there: Option<&str>) -> Result<String> {
    let mut document: Map<String, Value> = serde_json::from_str(from)?;
    let stays = there.map_or_else(Map::new, of_the_directory);
    let whole = document.len();
    document.retain(|key, _| !OF_THE_DIRECTORY.contains(&key.as_str()));
    if document.len() == whole && stays.is_empty() {
        return Ok(from.to_owned());
    }
    document.extend(stays);
    Ok(serde_json::to_string(&document)?)
}

/// The document of the default slot with `login` in it. Read again because Claude
/// Code renews the sign-ins of MCP servers at any moment; what the slot held
/// `before` counts when nothing can be read there now.
fn in_default_slot(
    store: &dyn CredentialStore,
    login: &str,
    before: Option<&str>,
) -> Result<String> {
    let now = store.read_default().ok().flatten();
    let now = now.filter(|now| serde_json::from_str::<Map<String, Value>>(now).is_ok());
    with_login_of(login, now.as_deref().or(before))
}

/// What `blob` keeps for its directory. Nothing can be told of one that is not a
/// credential document.
fn of_the_directory(blob: &str) -> Map<String, Value> {
    let mut document: Map<String, Value> = serde_json::from_str(blob).unwrap_or_default();
    document.retain(|key, _| OF_THE_DIRECTORY.contains(&key.as_str()));
    document
}

fn session_of(blob: &str) -> Option<Value> {
    let mut document: Map<String, Value> = serde_json::from_str(blob).ok()?;
    document.remove("claudeAiOauth")
}

/// Take the login out of the slot of `dir`, which holds `blob`.
fn remove_session(store: &dyn CredentialStore, dir: &Path, blob: &str) -> Result<()> {
    let stays = of_the_directory(blob);
    let stays = (!stays.is_empty()).then(|| serde_json::to_string(&stays));
    restore_named(store, dir, stays.transpose()?.as_deref())
}

/// Whether `blob` can sign nobody in: signing out can leave a login with
/// nothing in it but the account, or none beside the sign-ins of MCP servers.
fn has_ended(blob: &str) -> bool {
    let Ok(document) = serde_json::from_str::<Map<String, Value>>(blob) else {
        return false;
    };
    let blank = |token: Option<&Value>| match token {
        None | Some(Value::Null) => true,
        Some(token) => token.as_str().is_some_and(|token| token.trim().is_empty()),
    };
    match document.get("claudeAiOauth") {
        None | Some(Value::Null) => true,
        Some(Value::Object(login)) => {
            blank(login.get("accessToken")) && blank(login.get("refreshToken"))
        }
        Some(_) => false,
    }
}

/// The account that `blob` signs in, unless its login ended.
fn signed_in_as(blob: &str) -> Option<String> {
    blob_account_uuid(blob).filter(|_| !has_ended(blob))
}

/// The document of a new `login` of the account `id`, with what the one `held`
/// until now keeps for the directory, and for that same account.
fn new_document(login: &str, id: &str, held: Option<&str>) -> Result<String> {
    let mut document: Map<String, Value> = serde_json::from_str(&with_login_of(login, held)?)?;
    document["claudeAiOauth"]["accountUuid"] = id.into();
    if let Some(held) = held.filter(|held| blob_account_uuid(held).as_deref() == Some(id)) {
        for (key, value) in serde_json::from_str::<Map<String, Value>>(held)? {
            document.entry(key).or_insert(value);
        }
    }
    Ok(serde_json::to_string(&document)?)
}

/// The account whose only login is `held`, the one in the slot of the account
/// `holder`: its own slot has none, or nobody can tell, and it is not in use.
fn only_login_of_another<'a>(
    held: Option<&str>,
    holder: &str,
    accounts: &'a [AnthropicAccount],
    live_owner: Option<&str>,
    store: &dyn CredentialStore,
) -> Option<&'a AnthropicAccount> {
    let id = signed_in_as(held?)?;
    let owner = owner_of(&id, accounts)?;
    let there = || store.read_named(&owner.config_dir()).ok().flatten();
    let elsewhere = owner.label == holder
        || live_owner == Some(owner.label.as_str())
        || there().and_then(|there| signed_in_as(&there)).as_ref() == Some(&id);
    (!elsewhere).then_some(owner)
}

#[derive(Clone, Copy)]
struct RollbackState<'a> {
    target: &'a AnthropicAccount,
    target_blob: &'a str,
    /// The account whose slot the switch writes the outgoing login to.
    outgoing: Option<&'a AnthropicAccount>,
    original_outgoing_named: Option<&'a str>,
    original_default: Option<&'a str>,
    /// The home file, once the switch has rewritten it.
    marker: Option<MarkerWrite<'a>>,
}

/// What a switch did to the home file: what it held before and what the
/// switch left in it.
#[derive(Clone, Copy)]
struct MarkerWrite<'a> {
    path: &'a Path,
    before: Option<&'a [u8]>,
    written: &'a [u8],
}

fn rollback_switch(store: &dyn CredentialStore, state: &RollbackState<'_>) -> Result<()> {
    let mut failures = Vec::new();
    // A slot that refuses to be restored can be one that this switch never
    // changed, even if a sign-in of an MCP server has just been renewed in it.
    let session = |blob: Option<&str>| blob.and_then(session_of);
    let original_default = state.original_default.map(|original| {
        let current = in_default_slot(store, original, Some(original));
        current.unwrap_or_else(|_| original.to_owned())
    });
    if let Err(error) = restore_default(store, original_default.as_deref())
        && !store
            .read_default()
            .is_ok_and(|now| session(now.as_deref()) == session(state.original_default))
    {
        failures.push(format!("default credential: {error}"));
    }
    let default_is_back = failures.is_empty();
    // Recreate it unconditionally: a failed Keychain delete can still have
    // removed the item before returning its error.
    let target = state.target.config_dir();
    if let Err(error) = store.write_named(&target, state.target_blob)
        && store.read_named(&target).ok().flatten().as_deref() != Some(state.target_blob)
    {
        failures.push(format!("target credential: {error}"));
    }
    // The outgoing login leaves the slot it was saved to only once it is back in
    // the default one.
    if default_is_back
        && let Some(account) = state.outgoing
        && let Err(error) =
            restore_named(store, &account.config_dir(), state.original_outgoing_named)
    {
        failures.push(format!("outgoing credential: {error}"));
    }
    if let Some(write) = state.marker
        && let Err(error) = restore_marker(&write)
    {
        failures.push(format!("identity marker: {error}"));
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(AppError::Other(failures.join("; ")))
    }
}

fn restore_default(store: &dyn CredentialStore, original: Option<&str>) -> Result<()> {
    match original {
        Some(blob) => store.write_default(blob),
        None => store.delete_default(),
    }
}

fn restore_named(store: &dyn CredentialStore, path: &Path, original: Option<&str>) -> Result<()> {
    match original {
        Some(blob) => store.write_named(path, blob),
        None => store.delete_named(path),
    }
}

/// Undo the home-file write of a failed switch.
///
/// WHY: every running Claude Code session rewrites this file. Only the
/// `oauthAccount` the switch installed is the switch's to take back, and only
/// while it is still there: a sign-in may have replaced it since.
fn restore_marker(write: &MarkerWrite<'_>) -> Result<()> {
    let path = write.path;
    let Some(current) = read_optional(path)? else {
        return Ok(());
    };
    if current == write.written {
        return match write.before {
            Some(bytes) => crate::cache::atomic_write(path, bytes),
            None => match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(AppError::io_at(path, error)),
            },
        };
    }
    // By account, not by content: a session may have refreshed the profile
    // fields of the marker the switch wrote.
    let account = |claude_json: &[u8]| {
        let marker = oauth_account_of(claude_json)?;
        uuid_of(&marker).map(str::to_string)
    };
    if account(&current) != account(write.written) {
        return Ok(());
    }
    let before = write.before.and_then(oauth_account_of);
    crate::cache::atomic_write(path, &merge_oauth_account(&current, before.as_ref())?)
}

fn oauth_account_of(claude_json: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Value>(claude_json)
        .ok()?
        .get("oauthAccount")
        .cloned()
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(AppError::io_at(path, error)),
    }
}

/// Whether something is at `path` and what it says cannot be known.
fn is_unreadable(path: &Path) -> bool {
    match read_optional(path) {
        Ok(Some(bytes)) => {
            !bytes.trim_ascii().is_empty() && serde_json::from_slice::<Value>(&bytes).is_err()
        }
        Ok(None) => false,
        Err(_) => true,
    }
}

fn with_rollback(error: AppError, rollback: Result<()>) -> AppError {
    match rollback {
        Ok(()) => error,
        Err(rollback) => AppError::Other(format!(
            "{error}; automatic rollback was incomplete: {rollback}"
        ))
        .for_account(AccountFailure::RecoveryRequired),
    }
}

fn oauth_account_in(claude_json: &Path) -> Option<Value> {
    let bytes = std::fs::read(claude_json).ok()?;
    let document: Value = serde_json::from_slice(&bytes).ok()?;
    document
        .get("oauthAccount")
        .filter(|v| v.is_object())
        .cloned()
}

impl CredentialStore for KeychainStore {
    fn read_default(&self) -> Result<Option<String>> {
        super::keychain::read_raw()
    }

    fn write_default(&self, blob: &str) -> Result<()> {
        super::keychain::write_raw(blob)
    }

    fn delete_default(&self) -> Result<()> {
        super::keychain::delete_raw()
    }

    fn read_named(&self, config_dir: &Path) -> Result<Option<String>> {
        super::keychain::read_raw_for(config_dir)
    }

    fn write_named(&self, config_dir: &Path, blob: &str) -> Result<()> {
        super::keychain::write_raw_for(config_dir, blob)
    }

    fn delete_named(&self, config_dir: &Path) -> Result<()> {
        super::keychain::delete_raw_for(config_dir)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    const WORK_SAVED: &str =
        r#"{"claudeAiOauth":{"accessToken":"work-saved","accountUuid":"uuid-work"}}"#;
    const PERSONAL_LIVE: &str =
        r#"{"claudeAiOauth":{"accessToken":"personal-live","accountUuid":"uuid-personal"}}"#;
    const PERSONAL_STALE: &str =
        r#"{"claudeAiOauth":{"accessToken":"personal-stale","accountUuid":"uuid-personal"}}"#;

    #[derive(Default)]
    pub(crate) struct FakeStore {
        default: RefCell<Option<String>>,
        named: RefCell<BTreeMap<PathBuf, String>>,
        /// Deleting this slot removes the item and still reports an error.
        fail_delete_named: RefCell<Option<PathBuf>>,
        /// Deleting this slot reports an error and removes nothing.
        pub(crate) refuse_delete_named: RefCell<Option<PathBuf>>,
        /// Reading this slot reports an error.
        fail_read_named: RefCell<Option<PathBuf>>,
        /// Writing to this slot reports an error and changes nothing.
        refuse_write_named: RefCell<Option<PathBuf>>,
        /// How many writes the default slot takes before it refuses the rest.
        default_writes_left: RefCell<Option<u32>>,
        /// How many reads the default slot takes before one that fails.
        fail_read_default_after: RefCell<Option<u32>>,
        /// What Claude Code leaves in the default slot right before the first
        /// `read`, `write` or `delete` of the slot of this directory.
        default_rewritten_at: RefCell<Option<(&'static str, PathBuf, String)>>,
    }

    impl FakeStore {
        fn happens(&self, what: &str, config_dir: &Path) {
            let mut rewritten = self.default_rewritten_at.borrow_mut();
            if let Some((_, _, blob)) =
                rewritten.take_if(|(when, dir, _)| *when == what && dir == config_dir)
            {
                *self.default.borrow_mut() = Some(blob);
            }
        }
    }

    impl CredentialStore for FakeStore {
        fn read_default(&self) -> Result<Option<String>> {
            let mut left = self.fail_read_default_after.borrow_mut();
            if left.take_if(|left| *left == 0).is_some() {
                return Err(AppError::Other("injected read failure".into()));
            }
            *left = left.map(|left| left - 1);
            Ok(self.default.borrow().clone())
        }
        fn write_default(&self, blob: &str) -> Result<()> {
            if let Some(left) = self.default_writes_left.borrow_mut().as_mut() {
                *left = left
                    .checked_sub(1)
                    .ok_or_else(|| AppError::Other("injected write refusal".into()))?;
            }
            *self.default.borrow_mut() = Some(blob.to_string());
            Ok(())
        }
        fn delete_default(&self) -> Result<()> {
            *self.default.borrow_mut() = None;
            Ok(())
        }
        fn read_named(&self, config_dir: &Path) -> Result<Option<String>> {
            self.happens("read", config_dir);
            if self.fail_read_named.borrow().as_deref() == Some(config_dir) {
                return Err(AppError::Other("injected read failure".into()));
            }
            Ok(self.named.borrow().get(config_dir).cloned())
        }
        fn write_named(&self, config_dir: &Path, blob: &str) -> Result<()> {
            self.happens("write", config_dir);
            if self.refuse_write_named.borrow().as_deref() == Some(config_dir) {
                return Err(AppError::Other("injected write refusal".into()));
            }
            self.named
                .borrow_mut()
                .insert(config_dir.to_path_buf(), blob.to_string());
            Ok(())
        }
        fn delete_named(&self, config_dir: &Path) -> Result<()> {
            self.happens("delete", config_dir);
            if self.refuse_delete_named.borrow().as_deref() == Some(config_dir) {
                return Err(AppError::Other("injected delete refusal".into()));
            }
            self.named.borrow_mut().remove(config_dir);
            if self.fail_delete_named.borrow().as_deref() == Some(config_dir) {
                Err(AppError::Other("injected delete failure".into()))
            } else {
                Ok(())
            }
        }
    }

    fn write(path: &Path, contents: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    fn marker(uuid: &str, email: &str) -> String {
        format!(r#"{{"oauthAccount":{{"accountUuid":"{uuid}","emailAddress":"{email}"}}}}"#)
    }

    struct Fixture {
        _root: tempfile::TempDir,
        home: PathBuf,
        accounts: Vec<AnthropicAccount>,
        store: FakeStore,
    }

    /// Two accounts, `work` and `personal`; the CLI is signed into `personal`.
    fn fixture() -> Fixture {
        let root = tempfile::TempDir::new().unwrap();
        let home = root.path().join("home").join(CLAUDE_JSON);
        write(&home, &marker("uuid-personal", "me@personal.test"));

        let accounts: Vec<AnthropicAccount> = ["work", "personal"]
            .iter()
            .map(|label| AnthropicAccount {
                label: (*label).to_string(),
                credentials_path: root
                    .path()
                    .join("accounts")
                    .join(label)
                    .join(".credentials.json"),
            })
            .collect();
        write(
            &accounts[0].config_dir().join(CLAUDE_JSON),
            &marker("uuid-work", "me@work.test"),
        );
        write(
            &accounts[1].config_dir().join(CLAUDE_JSON),
            &marker("uuid-personal", "me@personal.test"),
        );

        let store = FakeStore::default();
        *store.default.borrow_mut() = Some(PERSONAL_LIVE.into());
        store
            .named
            .borrow_mut()
            .insert(accounts[0].config_dir(), WORK_SAVED.into());
        store
            .named
            .borrow_mut()
            .insert(accounts[1].config_dir(), PERSONAL_STALE.into());

        Fixture {
            _root: root,
            home,
            accounts,
            store,
        }
    }

    /// What signing out can leave of a login.
    fn ended(uuid: &str) -> String {
        format!(
            r#"{{"claudeAiOauth":{{"accessToken":"","refreshToken":"","expiresAt":0,"accountUuid":"{uuid}"}}}}"#
        )
    }

    /// A credential as Claude Code stores it: the account it was issued to
    /// sits beside the tokens.
    fn blob(uuid: &str, secret: &str) -> String {
        format!(
            r#"{{"claudeAiOauth":{{"accessToken":"{secret}","refreshToken":"{secret}-refresh","expiresAt":1,"accountUuid":"{uuid}"}}}}"#
        )
    }

    #[test]
    fn a_stale_marker_does_not_decide_whose_login_the_default_slot_holds() {
        // The home marker still names `personal`, but the default slot holds
        // `work`'s login and `personal`'s own credential is its saved one.
        let f = fixture();
        let work_live = blob("uuid-work", "work-live");
        let personal_saved = blob("uuid-personal", "personal-saved");
        *f.store.default.borrow_mut() = Some(work_live.clone());
        f.store
            .named
            .borrow_mut()
            .remove(&f.accounts[0].config_dir());
        f.store
            .named
            .borrow_mut()
            .insert(f.accounts[1].config_dir(), personal_saved.clone());

        let outcome = switch_cli_account(
            &f.home,
            &f.accounts,
            "personal",
            CliSwitchOpts::default(),
            &f.store,
        )
        .unwrap();

        assert_eq!(
            outcome,
            CliSwitchOutcome::Switched {
                outgoing: Some("work".into())
            }
        );
        assert_eq!(f.store.default.borrow().as_deref(), Some(&*personal_saved));
        assert_eq!(
            f.store.named.borrow().get(&f.accounts[0].config_dir()),
            Some(&work_live)
        );
        assert!(
            !f.store
                .named
                .borrow()
                .contains_key(&f.accounts[1].config_dir())
        );
    }

    /// A third account beside the fixture's two, with its own saved login.
    fn with_spare(f: &mut Fixture) -> AnthropicAccount {
        let spare = AnthropicAccount {
            label: "spare".into(),
            credentials_path: f
                .home
                .parent()
                .unwrap()
                .join("spare")
                .join(".credentials.json"),
        };
        write(
            &spare.config_dir().join(CLAUDE_JSON),
            &marker("uuid-spare", "me@spare.test"),
        );
        f.store
            .named
            .borrow_mut()
            .insert(spare.config_dir(), blob("uuid-spare", "spare-saved"));
        f.accounts.push(spare.clone());
        spare
    }

    fn switch(f: &Fixture, label: &str) -> Result<CliSwitchOutcome> {
        switch_cli_account(
            &f.home,
            &f.accounts,
            label,
            CliSwitchOpts::default(),
            &f.store,
        )
    }

    fn failure(error: &AppError) -> Option<AccountFailure> {
        match error {
            AppError::Account { kind, .. } => Some(*kind),
            _ => None,
        }
    }

    #[test]
    fn the_outgoing_login_is_saved_under_the_account_it_was_issued_to() {
        // The marker names `personal` while the default slot holds `work`'s
        // login. Leaving for a third account must not file it under `personal`.
        let mut f = fixture();
        let spare = with_spare(&mut f);
        let work_live = blob("uuid-work", "work-live");
        *f.store.default.borrow_mut() = Some(work_live.clone());
        f.store
            .named
            .borrow_mut()
            .remove(&f.accounts[0].config_dir());

        let outcome = switch(&f, "spare").unwrap();

        assert_eq!(
            outcome,
            CliSwitchOutcome::Switched {
                outgoing: Some("work".into())
            }
        );
        let named = f.store.named.borrow();
        assert_eq!(named.get(&f.accounts[0].config_dir()), Some(&work_live));
        assert_eq!(named[&f.accounts[1].config_dir()], PERSONAL_STALE);
        assert!(!named.contains_key(&spare.config_dir()));
    }

    #[test]
    fn a_login_that_names_no_account_is_never_saved_under_a_guess() {
        let f = fixture();
        *f.store.default.borrow_mut() = Some("opaque-live".into());
        let before = std::fs::read(&f.home).unwrap();

        let error = switch(&f, "work").unwrap_err();

        assert_eq!(
            failure(&error),
            Some(AccountFailure::UnidentifiedLogin),
            "{error}"
        );
        assert_eq!(f.store.default.borrow().as_deref(), Some("opaque-live"));
        let named = f.store.named.borrow();
        assert_eq!(named[&f.accounts[0].config_dir()], WORK_SAVED);
        assert_eq!(named[&f.accounts[1].config_dir()], PERSONAL_STALE);
        assert_eq!(std::fs::read(&f.home).unwrap(), before);
    }

    /// `personal`'s slot holds `work`'s login and `work` has none, with `spare`
    /// live: what a switch that believed a stale marker left behind.
    fn stray_work_login(f: &mut Fixture) -> String {
        with_spare(f);
        let work_login = blob("uuid-work", "work-login");
        *f.store.default.borrow_mut() = Some(blob("uuid-spare", "spare-live"));
        let mut named = f.store.named.borrow_mut();
        named.remove(&f.accounts[0].config_dir());
        named.remove(&f.accounts[2].config_dir());
        named.insert(f.accounts[1].config_dir(), work_login.clone());
        work_login
    }

    #[test]
    fn a_credential_saved_in_another_accounts_slot_goes_back_to_its_owner() {
        let mut f = fixture();
        let work_login = stray_work_login(&mut f);

        // Asking for the account already in use changes no login, and still
        // puts the stray credential back.
        assert_eq!(
            switch(&f, "spare").unwrap(),
            CliSwitchOutcome::AlreadyActive
        );
        {
            let named = f.store.named.borrow();
            assert_eq!(named.get(&f.accounts[0].config_dir()), Some(&work_login));
            assert!(!named.contains_key(&f.accounts[1].config_dir()));
        }

        assert_eq!(
            switch(&f, "work").unwrap(),
            CliSwitchOutcome::Switched {
                outgoing: Some("spare".into())
            }
        );
        assert_eq!(f.store.default.borrow().as_deref(), Some(&*work_login));
    }

    #[test]
    fn a_copy_that_cannot_be_deleted_does_not_block_the_switch() {
        let mut f = fixture();
        let work_login = stray_work_login(&mut f);
        let holder = f.accounts[1].config_dir();
        *f.store.refuse_delete_named.borrow_mut() = Some(holder.clone());

        // The credential reaches its owner and the switch goes on, with the
        // undeletable copy left in the holder's slot.
        assert_eq!(
            switch(&f, "spare").unwrap(),
            CliSwitchOutcome::AlreadyActive
        );
        {
            let named = f.store.named.borrow();
            assert_eq!(named.get(&f.accounts[0].config_dir()), Some(&work_login));
            assert_eq!(named.get(&holder), Some(&work_login));
        }

        // Once the slot can be deleted again, the next switch removes the copy.
        *f.store.refuse_delete_named.borrow_mut() = None;
        assert_eq!(
            switch(&f, "spare").unwrap(),
            CliSwitchOutcome::AlreadyActive
        );
        let named = f.store.named.borrow();
        assert_eq!(named.get(&f.accounts[0].config_dir()), Some(&work_login));
        assert!(!named.contains_key(&holder));
    }

    #[cfg(unix)]
    #[test]
    fn a_home_file_that_cannot_be_written_restores_the_credentials_only() {
        use std::os::unix::fs::PermissionsExt;

        let f = fixture();
        let home_dir = f.home.parent().unwrap();
        let before = std::fs::read(&f.home).unwrap();
        // Both lock files must exist before the directory stops taking new
        // files, so the switch gets as far as writing the home file.
        let lock_path = switch_lock_path(&f.home);
        std::fs::write(switch_queue_path(&lock_path), b"").unwrap();
        std::fs::write(&lock_path, b"").unwrap();
        std::fs::set_permissions(home_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let result = switch(&f, "work");

        std::fs::set_permissions(home_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let error = result.unwrap_err();
        // The write itself failed. Every slot is back and the file was never
        // replaced, so there is nothing left to recover.
        assert!(matches!(error, AppError::Io { .. }), "{error}");
        assert_eq!(f.store.default.borrow().as_deref(), Some(PERSONAL_LIVE));
        let named = f.store.named.borrow();
        assert_eq!(named[&f.accounts[0].config_dir()], WORK_SAVED);
        assert_eq!(named[&f.accounts[1].config_dir()], PERSONAL_STALE);
        assert_eq!(std::fs::read(&f.home).unwrap(), before);
    }

    #[test]
    fn a_copy_left_by_a_failed_move_is_removed_by_the_next_switch() {
        let mut f = fixture();
        let work_login = stray_work_login(&mut f);
        f.store
            .named
            .borrow_mut()
            .insert(f.accounts[0].config_dir(), work_login.clone());

        assert_eq!(
            switch(&f, "spare").unwrap(),
            CliSwitchOutcome::AlreadyActive
        );
        let named = f.store.named.borrow();
        assert_eq!(named.get(&f.accounts[0].config_dir()), Some(&work_login));
        assert!(!named.contains_key(&f.accounts[1].config_dir()));
    }

    #[test]
    fn a_saved_credential_that_names_no_account_is_never_installed() {
        let f = fixture();
        f.store
            .named
            .borrow_mut()
            .insert(f.accounts[0].config_dir(), "opaque-saved".into());
        let before = std::fs::read(&f.home).unwrap();

        let error = switch(&f, "work").unwrap_err();

        assert_eq!(
            failure(&error),
            Some(AccountFailure::UnidentifiedLogin),
            "{error}"
        );
        assert_eq!(f.store.default.borrow().as_deref(), Some(PERSONAL_LIVE));
        let named = f.store.named.borrow();
        assert_eq!(named[&f.accounts[0].config_dir()], "opaque-saved");
        assert_eq!(named[&f.accounts[1].config_dir()], PERSONAL_STALE);
        assert_eq!(std::fs::read(&f.home).unwrap(), before);
    }

    #[test]
    fn a_saved_credential_that_names_no_account_is_not_deleted_as_a_duplicate() {
        let f = fixture();
        f.store
            .named
            .borrow_mut()
            .insert(f.accounts[1].config_dir(), "opaque-saved".into());

        assert_eq!(
            switch(&f, "personal").unwrap(),
            CliSwitchOutcome::AlreadyActive
        );
        assert_eq!(
            f.store.named.borrow()[&f.accounts[1].config_dir()],
            "opaque-saved"
        );
    }

    #[test]
    fn a_refused_switch_still_returns_a_stray_credential_to_its_owner() {
        // `spare` has no saved login, so asking for it is refused. The stray
        // `work` login is put back all the same.
        let mut f = fixture();
        let work_login = stray_work_login(&mut f);
        *f.store.default.borrow_mut() = Some(PERSONAL_LIVE.into());

        let error = switch(&f, "spare").unwrap_err();

        assert_eq!(
            failure(&error),
            Some(AccountFailure::MissingLogin),
            "{error}"
        );
        assert_eq!(f.store.default.borrow().as_deref(), Some(PERSONAL_LIVE));
        let named = f.store.named.borrow();
        assert_eq!(named.get(&f.accounts[0].config_dir()), Some(&work_login));
        assert!(!named.contains_key(&f.accounts[1].config_dir()));
    }

    /// `login` with the sign-ins of MCP `servers` beside it.
    fn beside(login: &str, servers: &[&str]) -> String {
        let mut document: Value = serde_json::from_str(login).unwrap();
        for server in servers {
            document["mcpOAuth"][server] = 1.into();
        }
        document.to_string()
    }

    fn mcp_servers(blob: &str) -> Vec<String> {
        let document: Value = serde_json::from_str(blob).unwrap();
        let servers = document["mcpOAuth"].as_object();
        servers.map_or_else(Vec::new, |servers| servers.keys().cloned().collect())
    }

    /// `login` with what Claude Code keeps beside it: `place` in every field of
    /// the directory, and `account` in those of the account, known or not.
    fn full(login: &str, place: &str, account: &str) -> Value {
        let mut document: Value = serde_json::from_str(login).unwrap();
        for field in [
            "mcpOAuth",
            "mcpOAuthClientConfig",
            "mcpXaaIdp",
            "mcpXaaIdpConfig",
            "pluginSecrets",
        ] {
            document[field] = serde_json::json!({ "same": place, place: 1 });
        }
        for field in ["trustedDeviceToken", "somethingNew"] {
            document[field] = account.into();
        }
        document
    }

    fn json(blob: Option<String>) -> Value {
        serde_json::from_str(&blob.unwrap()).unwrap()
    }

    /// What `full` leaves in a slot once its login is gone.
    fn emptied(mut document: Value) -> Value {
        let fields = document.as_object_mut().unwrap();
        for field in ["claudeAiOauth", "trustedDeviceToken", "somethingNew"] {
            fields.remove(field);
        }
        document
    }

    #[test]
    fn a_switch_moves_what_is_of_the_account_and_leaves_what_is_of_the_directory() {
        let f = fixture();
        let [work, personal] = [0, 1].map(|at| f.accounts[at].config_dir());
        let in_work = full(WORK_SAVED, "work", "work");
        let in_personal = full(PERSONAL_STALE, "personal", "stale");
        let live = full(PERSONAL_LIVE, "terminals", "personal");
        f.store.write_named(&work, &in_work.to_string()).unwrap();
        f.store
            .write_named(&personal, &in_personal.to_string())
            .unwrap();
        *f.store.default.borrow_mut() = Some(live.to_string());

        // A switch that fails late leaves the three as they were, and says so.
        *f.store.refuse_write_named.borrow_mut() = Some(work.clone());
        let failed = switch(&f, "work").unwrap_err();
        assert!(matches!(failed, AppError::Other(_)), "{failed:?}");
        assert_eq!(json(f.store.read_default().unwrap()), live);
        assert_eq!(json(f.store.read_named(&work).unwrap()), in_work);
        assert_eq!(json(f.store.read_named(&personal).unwrap()), in_personal);
        *f.store.refuse_write_named.borrow_mut() = None;

        switch(&f, "work").unwrap();
        let expected = full(WORK_SAVED, "terminals", "work");
        assert_eq!(json(f.store.read_default().unwrap()), expected);
        let left = json(f.store.read_named(&work).unwrap());
        assert_eq!(left, emptied(in_work.clone()));
        let saved = json(f.store.read_named(&personal).unwrap());
        assert_eq!(saved, full(PERSONAL_LIVE, "personal", "personal"));

        // And back: nothing was lost on the way.
        switch(&f, "personal").unwrap();
        assert_eq!(json(f.store.read_default().unwrap()), live);
        assert_eq!(json(f.store.read_named(&work).unwrap()), in_work);
        let left = json(f.store.read_named(&personal).unwrap());
        assert_eq!(left, emptied(in_personal));
    }

    #[test]
    fn an_empty_default_slot_gets_only_what_is_of_the_account() {
        let f = fixture();
        let work = f.accounts[0].config_dir();
        let saved = full(WORK_SAVED, "work", "work");
        f.store.write_named(&work, &saved.to_string()).unwrap();
        *f.store.default.borrow_mut() = None;
        switch(&f, "work").unwrap();
        let mut expected = saved.clone();
        for field in OF_THE_DIRECTORY {
            expected.as_object_mut().unwrap().remove(field);
        }
        assert_eq!(json(f.store.read_default().unwrap()), expected);
        assert_eq!(json(f.store.read_named(&work).unwrap()), emptied(saved));
    }

    #[test]
    fn what_a_signed_out_account_left_goes_to_a_slot_without_a_login() {
        let f = fixture();
        let personal = f.accounts[1].config_dir();
        let own = emptied(full("{}", "personal", "personal"));
        f.store.write_named(&personal, &own.to_string()).unwrap();
        let left = full(&ended("uuid-personal"), "terminals", "personal");
        *f.store.default.borrow_mut() = Some(left.to_string());
        switch(&f, "work").unwrap();
        let saved = json(f.store.read_named(&personal).unwrap());
        let expected = full(&ended("uuid-personal"), "personal", "personal");
        assert_eq!(saved, expected);
    }

    #[test]
    fn a_switch_that_cannot_be_undone_keeps_the_outgoing_login() {
        let f = fixture();
        let [work, personal] = [0, 1].map(|at| f.accounts[at].config_dir());
        *f.store.fail_delete_named.borrow_mut() = Some(work);
        *f.store.default_writes_left.borrow_mut() = Some(1);
        let failed = switch(&f, "work").unwrap_err();
        assert_eq!(failure(&failed), Some(AccountFailure::RecoveryRequired));
        assert_eq!(f.store.read_default().unwrap().unwrap(), WORK_SAVED);
        let saved = f.store.read_named(&personal).unwrap();
        assert_eq!(saved.as_deref(), Some(PERSONAL_LIVE), "its only copy");
    }

    #[test]
    fn a_default_slot_that_takes_nothing_leaves_its_login_in_one_place() {
        let f = fixture();
        let [work, personal] = [0, 1].map(|at| f.accounts[at].config_dir());
        *f.store.default_writes_left.borrow_mut() = Some(0);
        let failed = switch(&f, "work").unwrap_err();
        assert!(matches!(failed, AppError::Other(_)), "{failed:?}");
        assert_eq!(f.store.read_default().unwrap().unwrap(), PERSONAL_LIVE);
        assert_eq!(f.store.read_named(&work).unwrap().unwrap(), WORK_SAVED);
        let own = f.store.read_named(&personal).unwrap();
        assert_eq!(own.as_deref(), Some(PERSONAL_STALE));

        // Claude Code can renew the sign-in of a server there meanwhile.
        let renewed = beside(PERSONAL_LIVE, &["renewed"]);
        *f.store.default.borrow_mut() = Some(renewed.clone());
        f.store.write_named(&personal, PERSONAL_LIVE).unwrap();
        let state = RollbackState {
            target: &f.accounts[0],
            target_blob: WORK_SAVED,
            outgoing: Some(&f.accounts[1]),
            original_outgoing_named: Some(PERSONAL_STALE),
            original_default: Some(PERSONAL_LIVE),
            marker: None,
        };
        rollback_switch(&f.store, &state).unwrap();
        assert_eq!(f.store.read_default().unwrap(), Some(renewed));
        let own = f.store.read_named(&personal).unwrap();
        assert_eq!(own.as_deref(), Some(PERSONAL_STALE));
    }

    #[test]
    fn undoing_a_switch_leaves_a_slot_it_did_not_write() {
        let f = fixture();
        let [work, personal] = [0, 1].map(|at| f.accounts[at].config_dir());
        let good = blob("uuid-personal", "good");
        f.store.write_named(&personal, &good).unwrap();
        *f.store.default.borrow_mut() = Some(ended("uuid-personal"));
        *f.store.fail_delete_named.borrow_mut() = Some(work);
        *f.store.refuse_write_named.borrow_mut() = Some(personal.clone());
        let failed = switch(&f, "work").unwrap_err();
        assert!(matches!(failed, AppError::Other(_)), "{failed:?}");
        assert_eq!(f.store.read_named(&personal).unwrap(), Some(good));
    }

    #[test]
    fn a_login_nobody_saves_leaves_only_what_is_of_the_directory() {
        let stranger = blob("uuid-stranger", "stranger-live");
        for (left, force) in [(stranger, true), (ended("uuid-stranger"), false)] {
            let f = fixture();
            let live = full(&left, "terminals", "stranger");
            *f.store.default.borrow_mut() = Some(live.to_string());
            let opts = CliSwitchOpts {
                force,
                ..CliSwitchOpts::default()
            };
            switch_cli_account(&f.home, &f.accounts, "work", opts, &f.store).unwrap();
            let mut expected = emptied(live);
            let login: Value = serde_json::from_str(WORK_SAVED).unwrap();
            expected["claudeAiOauth"] = login["claudeAiOauth"].clone();
            assert_eq!(json(f.store.read_default().unwrap()), expected);
        }
    }

    #[test]
    fn a_new_login_takes_nothing_of_another_account() {
        let f = fixture();
        let work = f.accounts[0].config_dir();
        for (held, account) in [
            (blob("uuid-work", "old"), Value::from("held")),
            (blob("uuid-stranger", "old"), Value::Null),
        ] {
            let held = full(&held, "work", "held");
            f.store.write_named(&work, &held.to_string()).unwrap();
            signs_in(&f, Some("work"), "uuid-work").unwrap();
            let kept = json(f.store.read_named(&work).unwrap());
            assert_eq!(kept["claudeAiOauth"]["accessToken"], "new");
            assert_eq!(kept["mcpOAuth"], held["mcpOAuth"]);
            assert_eq!(kept["pluginSecrets"], held["pluginSecrets"]);
            assert_eq!(kept["trustedDeviceToken"], account);
            assert_eq!(kept["somethingNew"], account);
        }
        // What came with the new login is newer than what was there, and the
        // directory it was made in is not this one.
        let login = blob("uuid-work", "new");
        let new = full(&login, "sign-in", "new");
        let held = full(&blob("uuid-work", "old"), "work", "held").to_string();
        let document = |held| new_document(&new.to_string(), "uuid-work", held).unwrap();
        assert_eq!(
            json(Some(document(Some(&held)))),
            full(&login, "work", "new")
        );
        let mut alone = new.clone();
        for field in OF_THE_DIRECTORY {
            alone.as_object_mut().unwrap().remove(field);
        }
        assert_eq!(json(Some(document(None))), alone);
    }

    #[test]
    fn a_session_goes_home_with_what_is_of_its_account() {
        let mut f = fixture();
        let login = stray_work_login(&mut f);
        let stray = full(&login, "personal", "work");
        let [work, personal] = [0, 1].map(|at| f.accounts[at].config_dir());
        f.store.write_named(&personal, &stray.to_string()).unwrap();
        let there = full(&ended("uuid-work"), "work", "old");
        f.store.write_named(&work, &there.to_string()).unwrap();

        switch(&f, "spare").unwrap();
        let home = json(f.store.read_named(&work).unwrap());
        assert_eq!(home, full(&login, "work", "work"));
        let left = json(f.store.read_named(&personal).unwrap());
        assert_eq!(left, emptied(stray));
    }

    #[test]
    fn a_login_that_ended_is_not_saved_over_a_good_one() {
        let f = fixture();
        let [work, personal] = [0, 1].map(|at| f.accounts[at].config_dir());
        let good = beside(&blob("uuid-personal", "good"), &["own"]);
        f.store.write_named(&personal, &good).unwrap();
        let left = beside(&ended("uuid-personal"), &["live"]);
        *f.store.default.borrow_mut() = Some(left.clone());

        // A switch that fails leaves both as they were.
        *f.store.fail_delete_named.borrow_mut() = Some(work.clone());
        switch(&f, "work").unwrap_err();
        assert_eq!(f.store.read_default().unwrap(), Some(left));
        assert_eq!(f.store.read_named(&personal).unwrap().unwrap(), good);
        *f.store.fail_delete_named.borrow_mut() = None;

        let switched = switch(&f, "work").unwrap();
        assert_eq!(switched, CliSwitchOutcome::Switched { outgoing: None });
        let live = f.store.read_default().unwrap().unwrap();
        assert_eq!(mcp_servers(&live), ["live"]);
        assert_eq!(secret(Some(live)), "work-saved");
        assert_eq!(f.store.read_named(&personal).unwrap(), Some(good));
    }

    #[test]
    fn an_account_that_signed_out_in_the_terminals_can_go_back_to_them() {
        let f = fixture();
        let personal = f.accounts[1].config_dir();
        let good = blob("uuid-personal", "good");
        f.store.write_named(&personal, &good).unwrap();
        let left = beside(&ended("uuid-personal"), &["live"]);
        *f.store.default.borrow_mut() = Some(left.clone());

        *f.store.fail_delete_named.borrow_mut() = Some(personal.clone());
        switch(&f, "personal").unwrap_err();
        assert_eq!(f.store.read_default().unwrap(), Some(left));
        assert_eq!(f.store.read_named(&personal).unwrap().unwrap(), good);
        *f.store.fail_delete_named.borrow_mut() = None;

        let good = beside(&good, &["own"]);
        f.store.write_named(&personal, &good).unwrap();
        let switched = switch(&f, "personal").unwrap();
        assert_eq!(switched, CliSwitchOutcome::Switched { outgoing: None });
        let live = f.store.read_default().unwrap().unwrap();
        assert_eq!(mcp_servers(&live), ["live"]);
        assert_eq!(secret(Some(live)), "good");
        let own = f.store.read_named(&personal).unwrap();
        assert_eq!(own, Some(beside("{}", &["own"])));
    }

    #[test]
    fn a_default_slot_that_signs_nobody_in_does_not_stop_a_switch() {
        let nothing_but = |account: &str| format!(r#"{{"claudeAiOauth":{account}}}"#);
        for left in [
            ended("uuid-stranger"),
            nothing_but(r#"{"accountUuid":"uuid-stranger"}"#),
            nothing_but(r#"{"accessToken":"","refreshToken":null,"expiresAt":null}"#),
            "{}".to_owned(),
        ] {
            let f = fixture();
            // The marker can name the target before it is the one in use.
            write(&f.home, &marker("uuid-work", "me@work.test"));
            *f.store.default.borrow_mut() = Some(beside(&left, &["live"]));
            let switched = switch(&f, "work").unwrap();
            assert_eq!(switched, CliSwitchOutcome::Switched { outgoing: None });
            let live = f.store.read_default().unwrap().unwrap();
            assert_eq!(mcp_servers(&live), ["live"]);
            assert_eq!(secret(Some(live)), "work-saved");
        }
    }

    #[test]
    fn a_target_whose_login_ended_is_not_installed() {
        for left in [ended("uuid-work"), beside("{}", &["own"])] {
            let f = fixture();
            let work = f.accounts[0].config_dir();
            f.store.write_named(&work, &left).unwrap();
            let refused = switch(&f, "work").unwrap_err();
            assert_eq!(failure(&refused), Some(AccountFailure::MissingLogin));
            assert_eq!(f.store.read_default().unwrap().unwrap(), PERSONAL_LIVE);
            assert_eq!(f.store.read_named(&work).unwrap(), Some(left));
        }
    }

    #[test]
    fn a_session_that_goes_home_leaves_what_is_beside_it() {
        for (there, servers) in [
            (None, vec![]),
            (Some(beside("{}", &["own"])), vec!["own"]),
            (Some(beside(&ended("uuid-work"), &["own"])), vec!["own"]),
        ] {
            let mut f = fixture();
            let stray = beside(&stray_work_login(&mut f), &["left"]);
            let [work, personal] = [0, 1].map(|at| f.accounts[at].config_dir());
            f.store.write_named(&personal, &stray).unwrap();
            restore_named(&f.store, &work, there.as_deref()).unwrap();

            switch(&f, "spare").unwrap();
            let home = f.store.read_named(&work).unwrap().unwrap();
            assert_eq!(mcp_servers(&home), servers);
            assert_eq!(secret(Some(home)), "work-login");
            let left = f.store.read_named(&personal).unwrap();
            assert_eq!(left, Some(beside("{}", &["left"])));

            // The same session beside something else is still a copy of it.
            f.store.write_named(&personal, &stray).unwrap();
            switch(&f, "spare").unwrap();
            assert_eq!(f.store.read_named(&personal).unwrap(), left);
        }
    }

    #[test]
    fn what_a_stray_session_leaves_in_the_outgoing_slot_stays_there() {
        let f = fixture();
        let [work, personal] = [0, 1].map(|at| f.accounts[at].config_dir());
        let stray = beside(&blob("uuid-work", "work-login"), &["left"]);
        f.store.write_named(&personal, &stray).unwrap();
        f.store.delete_named(&work).unwrap();
        *f.store.default.borrow_mut() = Some(beside(PERSONAL_LIVE, &["live"]));

        switch(&f, "work").unwrap();
        let live = f.store.read_default().unwrap().unwrap();
        assert_eq!(mcp_servers(&live), ["live"]);
        assert_eq!(secret(Some(live)), "work-login");
        let saved = f.store.read_named(&personal).unwrap().unwrap();
        assert_eq!(mcp_servers(&saved), ["left"]);
        assert_eq!(secret(Some(saved)), "personal-live");
    }

    #[test]
    fn a_copy_of_the_login_in_use_is_removed_from_the_slot_of_another() {
        let mut f = fixture();
        let stray = beside(&stray_work_login(&mut f), &["left"]);
        let personal = f.accounts[1].config_dir();
        f.store.write_named(&personal, &stray).unwrap();
        *f.store.refuse_write_named.borrow_mut() = Some(personal.clone());
        switch(&f, "work").unwrap();
        assert_eq!(f.store.read_named(&personal).unwrap(), Some(stray));

        *f.store.refuse_write_named.borrow_mut() = None;
        assert_eq!(switch(&f, "work").unwrap(), CliSwitchOutcome::AlreadyActive);
        let left = Some(beside("{}", &["left"]));
        assert_eq!(f.store.read_named(&personal).unwrap(), left);

        // Nor does the account's own copy take what is beside it along.
        let copy = beside(&blob("uuid-work", "older"), &["own"]);
        let work = f.accounts[0].config_dir();
        f.store.write_named(&work, &copy).unwrap();
        let removed = switch(&f, "work").unwrap();
        assert_eq!(removed, CliSwitchOutcome::RemovedDuplicate);
        let own = Some(beside("{}", &["own"]));
        assert_eq!(f.store.read_named(&work).unwrap(), own);
    }

    /// `work` is in use, and a copy of its login is in the slot of `personal`.
    fn copy_of_the_login_in_use() -> (Fixture, String) {
        let f = fixture();
        let work_live = blob("uuid-work", "work-live");
        *f.store.default.borrow_mut() = Some(work_live.clone());
        f.store
            .named
            .borrow_mut()
            .remove(&f.accounts[0].config_dir());
        let personal = f.accounts[1].config_dir();
        f.store.write_named(&personal, &work_live).unwrap();
        (f, work_live)
    }

    #[test]
    fn a_copy_goes_home_when_its_login_leaves_the_default_slot_meanwhile() {
        let (f, _) = copy_of_the_login_in_use();
        let [work, personal] = [0, 1].map(|at| f.accounts[at].config_dir());
        let signed_in = blob("uuid-personal", "personal-new");
        *f.store.default_rewritten_at.borrow_mut() = Some(("read", personal.clone(), signed_in));

        switch(&f, "personal").unwrap();
        let saved = |dir: &Path| f.store.read_named(dir).unwrap();
        assert_eq!(secret(saved(&work)), "work-live");
        assert_eq!(saved(&personal), None);
        assert_eq!(secret(f.store.read_default().unwrap()), "personal-new");
    }

    #[test]
    fn a_stray_login_does_not_replace_the_copy_whose_login_left_meanwhile() {
        // `spare` holds a login of `personal`, whose own slot has the copy.
        for spare_comes_first in [false, true] {
            let (mut f, work_live) = copy_of_the_login_in_use();
            with_spare(&mut f);
            let spare = f.accounts[2].config_dir();
            let stray = blob("uuid-personal", "personal-stray");
            f.store.write_named(&spare, &stray).unwrap();
            let personal = f.accounts[1].config_dir();
            let first = if spare_comes_first {
                f.accounts.reverse();
                spare
            } else {
                personal
            };
            *f.store.default_rewritten_at.borrow_mut() =
                Some(("read", first, blob("uuid-personal", "personal-new")));

            switch(&f, "personal").unwrap();
            let named = f.store.named.borrow();
            assert!(
                named
                    .values()
                    .any(|saved| session_of(saved) == session_of(&work_live)),
                "spare first: {spare_comes_first}, {named:?}"
            );
        }
    }

    #[test]
    fn a_default_slot_that_cannot_be_read_refuses_the_switch() {
        let (f, work_live) = copy_of_the_login_in_use();
        let personal = f.accounts[1].config_dir();
        *f.store.fail_read_default_after.borrow_mut() = Some(0);
        let refused = switch(&f, "work").unwrap_err();
        assert_eq!(failure(&refused), Some(AccountFailure::StorageUnavailable));
        assert_eq!(f.store.read_named(&personal).unwrap(), Some(work_live));
        assert_eq!(switch(&f, "work").unwrap(), CliSwitchOutcome::AlreadyActive);
        assert_eq!(f.store.read_named(&personal).unwrap(), None);
    }

    #[test]
    fn a_login_of_another_account_is_no_login_of_the_owner() {
        // The only login of `work` cannot go home, where an old one of
        // `personal`, the account in use, is.
        let mut f = fixture();
        with_spare(&mut f);
        let [work, personal] = [0, 1].map(|at| f.accounts[at].config_dir());
        f.store.write_named(&personal, WORK_SAVED).unwrap();
        f.store.write_named(&work, PERSONAL_STALE).unwrap();
        *f.store.refuse_write_named.borrow_mut() = Some(work);
        let refused = switch(&f, "spare").unwrap_err();
        assert_eq!(failure(&refused), Some(AccountFailure::StorageUnavailable));
        assert_eq!(
            f.store.read_named(&personal).unwrap().as_deref(),
            Some(WORK_SAVED)
        );
    }

    #[test]
    fn a_switch_keeps_the_mcp_sign_ins_that_the_default_slot_has_when_it_writes() {
        // What a switch to `work` leaves there, done or undone, with the slot
        // rewritten to `now` on the way.
        let left = |undone: bool, now: &str| {
            let f = fixture();
            let [work, personal] = [0, 1].map(|at| f.accounts[at].config_dir());
            *f.store.default.borrow_mut() = Some(beside(PERSONAL_LIVE, &["old"]));
            let at = if undone {
                *f.store.refuse_delete_named.borrow_mut() = Some(work.clone());
                ("delete", work, now.to_owned())
            } else {
                ("write", personal, now.to_owned())
            };
            *f.store.default_rewritten_at.borrow_mut() = Some(at);
            assert_eq!(switch(&f, "work").is_err(), undone);
            let live = f.store.read_default().unwrap().unwrap();
            let login = if undone { PERSONAL_LIVE } else { WORK_SAVED };
            assert_eq!(session_of(&live), session_of(login));
            mcp_servers(&live)
        };
        for (undone, login) in [(false, PERSONAL_LIVE), (true, WORK_SAVED)] {
            let renewed = beside(login, &["old", "renewed"]);
            assert_eq!(left(undone, &renewed), ["old", "renewed"]);
            assert_eq!(left(undone, "not a document"), ["old"]);
        }

        let f = fixture();
        *f.store.default.borrow_mut() = Some(beside(PERSONAL_LIVE, &["old"]));
        *f.store.fail_read_default_after.borrow_mut() = Some(1);
        switch(&f, "work").unwrap();
        assert_eq!(*f.store.fail_read_default_after.borrow(), None);
        assert_eq!(
            mcp_servers(&f.store.read_default().unwrap().unwrap()),
            ["old"]
        );
    }

    #[test]
    fn a_session_that_stays_where_it_was_is_not_left_in_two_slots() {
        let mut f = fixture();
        let stray = stray_work_login(&mut f);
        let [work, personal] = [0, 1].map(|at| f.accounts[at].config_dir());
        let own = beside("{}", &["own"]);
        f.store.write_named(&work, &own).unwrap();
        *f.store.refuse_delete_named.borrow_mut() = Some(personal.clone());
        switch(&f, "spare").unwrap();
        assert_eq!(f.store.read_named(&personal).unwrap(), Some(stray));
        assert_eq!(f.store.read_named(&work).unwrap(), Some(own));

        // One that was deleted all the same is only at home.
        *f.store.refuse_delete_named.borrow_mut() = None;
        *f.store.fail_delete_named.borrow_mut() = Some(personal.clone());
        switch(&f, "spare").unwrap();
        assert_eq!(f.store.read_named(&personal).unwrap(), None);
        assert_eq!(secret(f.store.read_named(&work).unwrap()), "work-login");
    }

    #[test]
    fn a_copy_of_the_login_that_is_installed_is_not_saved_again() {
        let mut f = fixture();
        let stray = stray_work_login(&mut f);
        let personal = f.accounts[1].config_dir();
        *f.store.default.borrow_mut() = Some(ended("uuid-personal"));
        *f.store.refuse_delete_named.borrow_mut() = Some(personal.clone());
        switch(&f, "work").unwrap();
        assert_eq!(f.store.read_default().unwrap(), Some(stray));
        let saved = f.store.read_named(&personal).unwrap();
        assert_eq!(saved, Some(ended("uuid-personal")));
    }

    #[test]
    fn a_session_goes_home_when_its_account_signed_out_in_the_terminals() {
        let mut f = fixture();
        let spare = with_spare(&mut f).config_dir();
        let personal = f.accounts[1].config_dir();
        f.store
            .write_named(&spare, &blob("uuid-personal", "only one"))
            .unwrap();
        f.store.delete_named(&personal).unwrap();
        *f.store.default.borrow_mut() = Some(ended("uuid-personal"));

        // It is not left in two slots.
        *f.store.refuse_delete_named.borrow_mut() = Some(spare.clone());
        switch(&f, "work").unwrap();
        assert_eq!(secret(f.store.read_named(&spare).unwrap()), "only one");
        let home = f.store.read_named(&personal).unwrap();
        assert_eq!(home, Some(ended("uuid-personal")));

        *f.store.refuse_delete_named.borrow_mut() = None;
        switch(&f, "work").unwrap();
        assert_eq!(f.store.read_named(&spare).unwrap(), None);
        let home = f.store.read_named(&personal).unwrap();
        assert_eq!(secret(home), "only one");
    }

    #[test]
    fn a_session_goes_home_over_an_old_one_of_the_account_in_use() {
        let mut f = fixture();
        with_spare(&mut f);
        let [work, personal] = [0, 1].map(|at| f.accounts[at].config_dir());
        // Two accounts signed in to each other's slot, and one is in use.
        for (slot, uuid) in [(&personal, "uuid-work"), (&work, "uuid-personal")] {
            f.store.write_named(slot, &blob(uuid, "swapped")).unwrap();
        }
        switch(&f, "spare").unwrap();
        let home = f.store.read_named(&work).unwrap();
        assert_eq!(home, Some(blob("uuid-work", "swapped")));
        let saved = f.store.read_named(&personal).unwrap();
        assert_eq!(saved.as_deref(), Some(PERSONAL_LIVE));
    }

    #[test]
    fn a_session_that_cannot_go_home_is_not_overwritten() {
        // Its account has a slot, with no login in it.
        let f = fixture();
        let [work, personal] = [0, 1].map(|at| f.accounts[at].config_dir());
        let mut accounts = with_an_unreadable_spare(&f);
        *f.store.fail_read_named.borrow_mut() = None;
        accounts.swap(0, 2);
        let stray = blob("uuid-work", "only one");
        f.store.write_named(&personal, &stray).unwrap();
        f.store.write_named(&work, &beside("{}", &["own"])).unwrap();
        let spare = accounts[0].config_dir();
        f.store
            .write_named(&spare, &blob("uuid-spare", "spare-saved"))
            .unwrap();
        *f.store.refuse_write_named.borrow_mut() = Some(work);

        let opts = CliSwitchOpts::default();
        let to_spare = || switch_cli_account(&f.home, &accounts, "spare", opts, &f.store);
        let refused = to_spare().unwrap_err();
        assert_eq!(failure(&refused), Some(AccountFailure::StorageUnavailable));
        assert_eq!(f.store.read_named(&personal).unwrap().unwrap(), stray);
        assert_eq!(f.store.read_default().unwrap().unwrap(), PERSONAL_LIVE);

        // Nothing takes its place when there is no login to save.
        *f.store.default.borrow_mut() = Some(ended("uuid-personal"));
        to_spare().unwrap();
        assert_eq!(f.store.read_named(&personal).unwrap(), Some(stray));
        assert_eq!(secret(f.store.read_default().unwrap()), "spare-saved");
    }

    #[test]
    fn an_account_that_signed_out_in_the_terminals_reads_its_own_login() {
        let f = fixture();
        let work = f.accounts[0].config_dir();
        let read_from_default = || {
            let live = f.store.read_default().unwrap();
            label_in_default(live.as_deref(), &f.accounts, &f.store)
        };
        *f.store.default.borrow_mut() = Some(ended("uuid-work"));
        f.store
            .write_named(&work, &blob("uuid-work", "good"))
            .unwrap();
        assert_eq!(read_from_default(), None);
        signs_in(&f, Some("work"), "uuid-work").unwrap();
        assert_eq!(secret(f.store.read_named(&work).unwrap()), "new");
        assert_eq!(f.store.read_default().unwrap(), Some(ended("uuid-work")));

        // Without one, it signs in to the terminals again.
        for own in [None, Some(ended("uuid-work"))] {
            *f.store.default.borrow_mut() = Some(ended("uuid-work"));
            restore_named(&f.store, &work, own.as_deref()).unwrap();
            assert_eq!(read_from_default().as_deref(), Some("work"));
            signs_in(&f, Some("work"), "uuid-work").unwrap();
            assert_eq!(secret(f.store.read_default().unwrap()), "new");
            assert_eq!(f.store.read_named(&work).unwrap(), own);
        }
    }

    #[test]
    fn a_switch_waits_for_a_token_refresh_holding_the_lock() {
        // A usage fetch holds this lock while it refreshes a token. 2.2 s is
        // longer than a switch used to wait before giving up.
        let f = fixture();
        let lock_path = switch_lock_path(&f.home);
        let (held, ready) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let guard = crate::cache::acquire_lock(&lock_path, Duration::from_secs(1)).unwrap();
            held.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(2200));
            drop(guard);
        });
        ready.recv().unwrap();
        let started = std::time::Instant::now();

        let outcome = switch(&f, "work");

        holder.join().unwrap();
        assert_eq!(
            outcome.unwrap(),
            CliSwitchOutcome::Switched {
                outgoing: Some("personal".into())
            }
        );
        assert!(
            started.elapsed() >= Duration::from_secs(2),
            "the switch did not wait for the lock"
        );
    }

    #[test]
    fn a_switch_is_not_starved_by_refreshes_taking_the_lock_back_to_back() {
        // Two usage fetches refresh one after the other: the second takes the
        // lock the instant the first lets go, long before a waiting switch
        // looks again.
        let f = fixture();
        let lock_path = switch_lock_path(&f.home);
        let (first_held, ready) = std::sync::mpsc::channel();
        let fetches = std::thread::spawn(move || {
            let first = lock_for_fetch(&lock_path, Duration::from_secs(1)).unwrap();
            first_held.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(400));
            drop(first);
            let second = lock_for_fetch(&lock_path, Duration::from_secs(10)).unwrap();
            std::thread::sleep(Duration::from_millis(1500));
            drop(second);
        });
        ready.recv().unwrap();
        let started = std::time::Instant::now();

        let outcome = switch(&f, "work");
        let waited = started.elapsed();

        fetches.join().unwrap();
        assert_eq!(
            outcome.unwrap(),
            CliSwitchOutcome::Switched {
                outgoing: Some("personal".into())
            }
        );
        // It waited for the first refresh and went ahead of the second.
        assert!(waited >= Duration::from_millis(300), "{waited:?}");
        assert!(
            waited < Duration::from_millis(1200),
            "the switch waited for both refreshes: {waited:?}"
        );
    }

    /// The fixture's accounts plus `spare`, whose Keychain item cannot be read.
    fn with_an_unreadable_spare(f: &Fixture) -> Vec<AnthropicAccount> {
        let accounts_dir = f.accounts[0].config_dir().parent().unwrap().to_path_buf();
        let spare = AnthropicAccount {
            label: "spare".into(),
            credentials_path: accounts_dir.join("spare").join(".credentials.json"),
        };
        write(
            &spare.config_dir().join(CLAUDE_JSON),
            &marker("uuid-spare", "me@spare.test"),
        );
        *f.store.fail_read_named.borrow_mut() = Some(spare.config_dir());
        let mut accounts = f.accounts.clone();
        accounts.push(spare);
        accounts
    }

    #[test]
    fn a_slot_that_cannot_be_read_does_not_stop_a_switch_between_other_accounts() {
        let f = fixture();
        let accounts = with_an_unreadable_spare(&f);

        let outcome = switch_cli_account(
            &f.home,
            &accounts,
            "work",
            CliSwitchOpts::default(),
            &f.store,
        )
        .unwrap();

        assert_eq!(
            outcome,
            CliSwitchOutcome::Switched {
                outgoing: Some("personal".into())
            }
        );
        assert_eq!(f.store.default.borrow().as_deref(), Some(WORK_SAVED));
    }

    #[test]
    fn a_stray_login_with_nowhere_to_go_is_not_overwritten_by_the_switch() {
        // The live account's slot holds a login issued to `spare`. Whether
        // `spare` has one of its own is unknown, so nothing is written there,
        // and saving the live login over the stray one could destroy the only
        // copy.
        let f = fixture();
        let accounts = with_an_unreadable_spare(&f);
        let stray = blob("uuid-spare", "stray");
        f.store
            .named
            .borrow_mut()
            .insert(accounts[1].config_dir(), stray.clone());

        let error = switch_cli_account(
            &f.home,
            &accounts,
            "work",
            CliSwitchOpts::default(),
            &f.store,
        )
        .unwrap_err();

        assert_eq!(failure(&error), Some(AccountFailure::StorageUnavailable));
        let named = f.store.named.borrow();
        assert_eq!(named.get(&accounts[1].config_dir()), Some(&stray));
        assert!(!named.contains_key(&accounts[2].config_dir()));
        assert_eq!(f.store.default.borrow().as_deref(), Some(PERSONAL_LIVE));
    }

    #[test]
    fn a_target_whose_login_may_be_in_an_unreadable_slot_is_not_called_never_signed_in() {
        // `work` has nothing in its own slot, and one slot could not be read:
        // its login may be the one sitting there.
        let f = fixture();
        let accounts = with_an_unreadable_spare(&f);
        f.store.named.borrow_mut().remove(&accounts[0].config_dir());

        let error = switch_cli_account(
            &f.home,
            &accounts,
            "work",
            CliSwitchOpts::default(),
            &f.store,
        )
        .unwrap_err();

        assert_eq!(failure(&error), Some(AccountFailure::StorageUnavailable));
        assert_eq!(f.store.default.borrow().as_deref(), Some(PERSONAL_LIVE));
    }

    /// A store whose delete of the target's slot fails, after something else
    /// has rewritten the home file to `written`.
    struct HomeRewrittenBeforeTheLastStepFails<'a> {
        inner: &'a FakeStore,
        home: &'a Path,
        written: &'a str,
    }
    impl CredentialStore for HomeRewrittenBeforeTheLastStepFails<'_> {
        fn read_default(&self) -> Result<Option<String>> {
            self.inner.read_default()
        }
        fn write_default(&self, blob: &str) -> Result<()> {
            self.inner.write_default(blob)
        }
        fn delete_default(&self) -> Result<()> {
            self.inner.delete_default()
        }
        fn read_named(&self, dir: &Path) -> Result<Option<String>> {
            self.inner.read_named(dir)
        }
        fn write_named(&self, dir: &Path, blob: &str) -> Result<()> {
            self.inner.write_named(dir, blob)
        }
        fn delete_named(&self, _dir: &Path) -> Result<()> {
            std::fs::write(self.home, self.written).unwrap();
            Err(AppError::Other("injected delete refusal".into()))
        }
    }

    /// The home file after a switch to `work` that fails at its last step,
    /// with the file rewritten to `written` just before.
    fn home_after_a_failed_switch(written: &str) -> Value {
        let f = fixture();
        let store = HomeRewrittenBeforeTheLastStepFails {
            inner: &f.store,
            home: &f.home,
            written,
        };
        switch_cli_account(
            &f.home,
            &f.accounts,
            "work",
            CliSwitchOpts::default(),
            &store,
        )
        .unwrap_err();
        // The credentials are back where they were either way.
        assert_eq!(f.store.default.borrow().as_deref(), Some(PERSONAL_LIVE));
        serde_json::from_slice(&std::fs::read(&f.home).unwrap()).unwrap()
    }

    #[test]
    fn undoing_a_switch_keeps_what_was_written_to_the_home_file_since() {
        // Claude Code saved a counter after the switch wrote its marker.
        let home = home_after_a_failed_switch(
            r#"{"oauthAccount":{"accountUuid":"uuid-work","emailAddress":"me@work.test"},"numStartups":7}"#,
        );

        assert_eq!(home["oauthAccount"]["accountUuid"], "uuid-personal");
        assert_eq!(home["oauthAccount"]["emailAddress"], "me@personal.test");
        assert_eq!(home["numStartups"], 7);
    }

    #[test]
    fn undoing_a_switch_takes_back_its_marker_even_after_a_session_added_to_it() {
        // A session refreshed the profile fields of the account the switch
        // had just written. It is still the switch's marker.
        let home = home_after_a_failed_switch(
            r#"{"oauthAccount":{"accountUuid":"uuid-work","emailAddress":"me@work.test","displayName":"Work"}}"#,
        );

        assert_eq!(home["oauthAccount"]["accountUuid"], "uuid-personal");
    }

    #[test]
    fn undoing_a_switch_leaves_a_marker_someone_else_installed() {
        // A sign-in replaced the marker the switch had written.
        let home = home_after_a_failed_switch(
            r#"{"oauthAccount":{"accountUuid":"uuid-other","emailAddress":"me@other.test"}}"#,
        );

        assert_eq!(home["oauthAccount"]["accountUuid"], "uuid-other");
    }

    #[test]
    fn the_home_file_keeps_what_was_written_to_it_during_the_switch() {
        // A Claude Code session saves its own state while the Keychain work
        // is under way: the store's first write stands in for that moment.
        struct Racing<'a> {
            inner: &'a FakeStore,
            home: &'a Path,
        }
        impl CredentialStore for Racing<'_> {
            fn read_default(&self) -> Result<Option<String>> {
                self.inner.read_default()
            }
            fn write_default(&self, blob: &str) -> Result<()> {
                let mut document: Value =
                    serde_json::from_slice(&std::fs::read(self.home).unwrap()).unwrap();
                document["numStartups"] = 7.into();
                std::fs::write(self.home, serde_json::to_vec(&document).unwrap()).unwrap();
                self.inner.write_default(blob)
            }
            fn delete_default(&self) -> Result<()> {
                self.inner.delete_default()
            }
            fn read_named(&self, dir: &Path) -> Result<Option<String>> {
                self.inner.read_named(dir)
            }
            fn write_named(&self, dir: &Path, blob: &str) -> Result<()> {
                self.inner.write_named(dir, blob)
            }
            fn delete_named(&self, dir: &Path) -> Result<()> {
                self.inner.delete_named(dir)
            }
        }
        let f = fixture();
        let store = Racing {
            inner: &f.store,
            home: &f.home,
        };

        switch_cli_account(
            &f.home,
            &f.accounts,
            "work",
            CliSwitchOpts::default(),
            &store,
        )
        .unwrap();

        let document: Value = serde_json::from_slice(&std::fs::read(&f.home).unwrap()).unwrap();
        assert_eq!(document["numStartups"], 7);
        assert_eq!(document["oauthAccount"]["accountUuid"], "uuid-work");
    }

    #[test]
    fn a_target_slot_holding_another_accounts_login_is_refused() {
        // `personal` is live, so its copy in `work`'s slot has nowhere to go.
        let f = fixture();
        let stray = blob("uuid-personal", "personal-copy");
        f.store
            .named
            .borrow_mut()
            .insert(f.accounts[0].config_dir(), stray.clone());
        let before = std::fs::read(&f.home).unwrap();

        let error = switch(&f, "work").unwrap_err();

        assert_eq!(
            failure(&error),
            Some(AccountFailure::WrongAccount),
            "{error}"
        );
        assert_eq!(f.store.default.borrow().as_deref(), Some(PERSONAL_LIVE));
        let named = f.store.named.borrow();
        assert_eq!(named[&f.accounts[0].config_dir()], stray);
        assert_eq!(named[&f.accounts[1].config_dir()], PERSONAL_STALE);
        assert_eq!(std::fs::read(&f.home).unwrap(), before);
    }

    #[test]
    fn a_foreign_credential_in_the_active_accounts_slot_is_not_a_duplicate() {
        let f = fixture();
        let stranger = blob("uuid-stranger", "stranger-saved");
        f.store
            .named
            .borrow_mut()
            .insert(f.accounts[1].config_dir(), stranger.clone());

        assert_eq!(
            switch(&f, "personal").unwrap(),
            CliSwitchOutcome::AlreadyActive
        );
        assert_eq!(
            f.store.named.borrow()[&f.accounts[1].config_dir()],
            stranger
        );
    }

    #[test]
    fn a_label_keeps_its_account_after_a_sign_in_rewrites_its_marker() {
        let f = fixture();
        record_identities(&f.accounts);
        assert_eq!(other_sign_in(&f.accounts[0]), None);
        // A sign-in in `work`'s directory that the browser authorized as
        // `personal`.
        write(
            &f.accounts[0].config_dir().join(CLAUDE_JSON),
            &marker("uuid-personal", "me@personal.test"),
        );
        assert_eq!(
            other_sign_in(&f.accounts[0]),
            Some(("uuid-personal".into(), "me@personal.test".into()))
        );

        assert_eq!(
            account_identity(&f.accounts[0]).as_deref(),
            Some("uuid-work")
        );
        assert_eq!(
            account_email(&f.accounts[0]).as_deref(),
            Some("me@work.test")
        );
        assert_eq!(
            resolve_active_label(Some(PERSONAL_LIVE), &f.accounts).as_deref(),
            Some("personal")
        );
        // The home marker written by a switch names the recorded account too.
        assert_eq!(
            switch(&f, "work").unwrap(),
            CliSwitchOutcome::Switched {
                outgoing: Some("personal".into())
            }
        );
        assert_eq!(account_uuid_in(&f.home).as_deref(), Some("uuid-work"));
    }

    #[test]
    fn two_labels_on_one_account_resolve_to_neither() {
        let f = fixture();
        write(
            &f.accounts[0].config_dir().join(CLAUDE_JSON),
            &marker("uuid-personal", "me@personal.test"),
        );

        assert_eq!(resolve_active_label(Some(PERSONAL_LIVE), &f.accounts), None);
        record_identities(&f.accounts);
        assert!(!identity_path(&f.accounts[0].config_dir()).exists());
        assert!(!identity_path(&f.accounts[1].config_dir()).exists());
        assert_eq!(
            failure(&switch(&f, "work").unwrap_err()),
            Some(AccountFailure::InvalidState)
        );
    }

    #[test]
    fn the_live_login_resolves_to_its_label() {
        let f = fixture();
        assert_eq!(
            resolve_active_label(Some(PERSONAL_LIVE), &f.accounts).as_deref(),
            Some("personal")
        );
        assert_eq!(
            account_email(&f.accounts[1]).as_deref(),
            Some("me@personal.test")
        );
    }

    /// Sign in as `uuid`, for the account `label` or the default login. What
    /// the slots held is still there when the login is refused.
    fn signs_in(f: &Fixture, label: Option<&str>, uuid: &str) -> Result<()> {
        signs_in_since(f, label, None, uuid)
    }

    /// The same, begun while the account `in_use` was so.
    fn signs_in_since(
        f: &Fixture,
        label: Option<&str>,
        in_use: Option<&str>,
        uuid: &str,
    ) -> Result<()> {
        let made_in = f.home.with_file_name("sign-in");
        let email = format!("{uuid}@new.test");
        write(&made_in.join(CLAUDE_JSON), &marker(uuid, &email));
        f.store.write_named(&made_in, &blob(uuid, "new")).unwrap();
        let config = AnthropicConfig {
            accounts: f.accounts.clone(),
            accounts_dir: None,
            ..Default::default()
        };
        let slots = || {
            let dirs = f.accounts.iter().map(AnthropicAccount::config_dir);
            let files = dirs.map(|dir| marker_path(&dir)).chain([f.home.clone()]);
            let files: Vec<_> = files.map(|file| read_optional(&file).unwrap()).collect();
            let (default, named) = (f.store.default.borrow(), f.store.named.borrow());
            (default.clone(), named.clone(), files)
        };
        let before = slots();
        let stored = store_sign_in(&config, &f.home, label, in_use, &made_in, &f.store);
        if stored.is_err() {
            assert_eq!(slots(), before, "a refused login changes nothing");
        }
        stored
    }

    fn refusal(stored: Result<()>) -> AccountFailure {
        match stored {
            Err(AppError::Account { kind, .. }) => kind,
            other => panic!("{other:?}"),
        }
    }

    fn secret(blob: Option<String>) -> String {
        let document: Value = serde_json::from_str(&blob.unwrap()).unwrap();
        let secret = document["claudeAiOauth"]["accessToken"].as_str();
        secret.unwrap().to_owned()
    }

    #[test]
    fn a_new_login_goes_where_its_account_is_read() {
        // `work` keeps its login beside it.
        let f = fixture();
        let own = f.accounts[0].config_dir();
        signs_in(&f, Some("work"), "uuid-work").unwrap();
        assert_eq!(secret(f.store.read_named(&own).unwrap()), "new");
        assert_eq!(f.store.default.borrow().as_deref(), Some(PERSONAL_LIVE));
        let email = |file: &Path| account_email_in(file).unwrap();
        assert_eq!(email(&marker_path(&own)), "uuid-work@new.test");
        assert_eq!(email(&f.home), "me@personal.test");

        // `personal` is in use, so its login is the one of the terminals.
        for label in [Some("personal"), None] {
            let f = fixture();
            signs_in(&f, label, "uuid-personal").unwrap();
            assert_eq!(secret(f.store.read_default().unwrap()), "new");
            assert_eq!(email(&f.home), "uuid-personal@new.test");
            let own = f.store.read_named(&f.accounts[1].config_dir()).unwrap();
            assert_eq!(own.as_deref(), Some(PERSONAL_STALE));
        }
    }

    #[test]
    fn a_login_for_the_default_slot_follows_its_account_through_a_switch() {
        let f = fixture();
        let own = f.accounts[1].config_dir();
        let signs_in = |uuid| signs_in_since(&f, None, Some("personal"), uuid);
        // The login beside the account is not the one that ended.
        signs_in("uuid-personal").unwrap();
        assert_eq!(secret(f.store.read_default().unwrap()), "new");
        let beside = f.store.read_named(&own).unwrap();
        assert_eq!(beside.as_deref(), Some(PERSONAL_STALE));

        *f.store.default.borrow_mut() = Some(PERSONAL_LIVE.into());
        let opts = CliSwitchOpts::default();
        switch_cli_account(&f.home, &f.accounts, "work", opts, &f.store).unwrap();
        let refused = refusal(signs_in("uuid-work"));
        assert_eq!(refused, AccountFailure::WrongAccount);
        signs_in("uuid-personal").unwrap();
        assert_eq!(secret(f.store.read_named(&own).unwrap()), "new");
        assert_eq!(f.store.default.borrow().as_deref(), Some(WORK_SAVED));

        // Signed out meanwhile, it is still the one of that account.
        *f.store.default.borrow_mut() = None;
        let refused = refusal(signs_in("uuid-stranger"));
        assert_eq!(refused, AccountFailure::WrongAccount);
        signs_in("uuid-personal").unwrap();
        assert_eq!(secret(f.store.read_default().unwrap()), "new");
    }

    #[test]
    fn the_account_in_use_can_have_its_login_in_the_file_only() {
        let f = fixture();
        let in_use = || account_in_use(&f.home, &f.accounts, &f.store);
        assert_eq!(in_use().as_deref(), Some("personal"));
        *f.store.default.borrow_mut() = Some(ended("uuid-work"));
        assert_eq!(in_use().as_deref(), Some("work"));
        let file = f.home.with_file_name(".claude/.credentials.json");
        write(&file, &blob("uuid-personal", "old"));
        assert_eq!(in_use().as_deref(), Some("personal"));
        // What the item still says does not send the login elsewhere, nor over
        // the one that took the place of its account's.
        let [own, other] = [0, 1].map(|at| f.accounts[at].config_dir());
        let stray = blob("uuid-personal", "only one");
        f.store.write_named(&own, &stray).unwrap();
        f.store.delete_named(&other).unwrap();
        signs_in_since(&f, None, Some("work"), "uuid-work").unwrap();
        assert_eq!(secret(f.store.read_named(&own).unwrap()), "new");
        let sent = f.store.read_named(&other).unwrap().unwrap();
        assert_eq!(blob_account_uuid(&sent).as_deref(), Some("uuid-personal"));
        assert_eq!(secret(Some(sent)), "only one");
        assert_eq!(f.store.read_default().unwrap(), Some(ended("uuid-work")));
        signs_in_since(&f, None, Some("personal"), "uuid-personal").unwrap();
        assert_eq!(secret(f.store.read_default().unwrap()), "new");
    }

    #[test]
    fn a_login_of_another_account_is_refused_before_it_is_kept() {
        let f = fixture();
        for (label, uuid) in [
            (Some("work"), "uuid-personal"),
            (Some("work"), "uuid-stranger"),
            (Some("personal"), "uuid-work"),
            (Some("personal"), "uuid-stranger"),
            (None, "uuid-work"),
            (None, "uuid-stranger"),
        ] {
            let refused = refusal(signs_in(&f, label, uuid));
            assert_eq!(refused, AccountFailure::WrongAccount, "{label:?} {uuid}");
        }
    }

    #[test]
    fn a_login_for_nobody_yet_is_kept_unless_it_would_double_an_account() {
        // The default slot takes any account when it does not say whose it is.
        for live in [None, Some(r#"{"claudeAiOauth":{"accessToken":"old"}}"#)] {
            let f = fixture();
            *f.store.default.borrow_mut() = live.map(str::to_string);
            signs_in(&f, None, "uuid-stranger").unwrap();
            assert_eq!(secret(f.store.read_default().unwrap()), "new");
        }
        // A label without an identity becomes the account that signed in.
        let f = fixture();
        std::fs::remove_file(marker_path(&f.accounts[0].config_dir())).unwrap();
        let doubled = refusal(signs_in(&f, Some("work"), "uuid-personal"));
        assert_eq!(doubled, AccountFailure::WrongAccount);
        // Nobody can tell that it is not the other's.
        let other = f.accounts[1].config_dir();
        for file in [identity_path(&other), marker_path(&other)] {
            let good = read_optional(&file).unwrap();
            write(&file, "no");
            let refused = refusal(signs_in(&f, Some("work"), "uuid-stranger"));
            assert_eq!(refused, AccountFailure::StorageUnavailable);
            match good {
                Some(good) => std::fs::write(&file, good).unwrap(),
                None => std::fs::rename(&file, file.with_extension("old")).unwrap(),
            }
        }
        // An empty file says that there is nothing to know.
        write(&marker_path(&other), "");
        signs_in(&f, Some("work"), "uuid-stranger").unwrap();
        let identity = account_identity(&f.accounts[0]);
        assert_eq!(identity.as_deref(), Some("uuid-stranger"));
    }

    #[test]
    fn a_new_login_keeps_the_rest_of_the_slot_and_of_the_home_file() {
        let f = fixture();
        let mut held: Value = serde_json::from_str(PERSONAL_LIVE).unwrap();
        held["mcpOAuth"] = serde_json::json!({"server": 1});
        held["claudeAiOauth"]["left"] = 1.into();
        *f.store.default.borrow_mut() = Some(held.to_string());
        write(&f.home, r#"{"projects":{"a":1}}"#);
        signs_in(&f, None, "uuid-personal").unwrap();
        let kept: Value = serde_json::from_str(&f.store.read_default().unwrap().unwrap()).unwrap();
        assert_eq!(kept["mcpOAuth"]["server"], 1);
        assert_eq!(kept["claudeAiOauth"]["left"], Value::Null, "of the old one");
        let home: Value = serde_json::from_slice(&std::fs::read(&f.home).unwrap()).unwrap();
        assert_eq!(home["projects"]["a"], 1);
        assert_eq!(home["oauthAccount"]["accountUuid"], "uuid-personal");
    }

    #[test]
    fn a_label_that_becomes_the_account_in_use_shares_its_login() {
        let f = fixture();
        let own = f.accounts[0].config_dir();
        std::fs::remove_file(marker_path(&own)).unwrap();
        f.store.delete_named(&own).unwrap();
        *f.store.default.borrow_mut() = Some(blob("uuid-stranger", "old"));
        signs_in(&f, Some("work"), "uuid-stranger").unwrap();
        let live = f.store.read_default().unwrap();
        assert_eq!(
            resolve_active_label(live.as_deref(), &f.accounts).as_deref(),
            Some("work")
        );
        assert_eq!(secret(live), "new");
        assert_eq!(f.store.read_named(&own).unwrap(), None);
    }

    #[test]
    fn the_default_login_can_be_known_from_its_file_only() {
        let f = fixture();
        *f.store.default.borrow_mut() = None;
        let file = f.home.with_file_name(".claude/.credentials.json");
        write(&file, &blob("uuid-personal", "old"));
        // Signing out can leave the item with no session in it, and the report
        // reads the file then.
        let unusable = r#"{"claudeAiOauth":{"accessToken":"","refreshToken":"",
            "expiresAt":0,"accountUuid":"uuid-stranger"}}"#;
        for live in [None, Some(r#"{"mcpOAuth":{}}"#), Some(unusable)] {
            *f.store.default.borrow_mut() = live.map(str::to_string);
            let refused = refusal(signs_in(&f, None, "uuid-stranger"));
            assert_eq!(refused, AccountFailure::WrongAccount);
        }
        signs_in(&f, None, "uuid-personal").unwrap();
        assert_eq!(secret(f.store.read_default().unwrap()), "new");

        // Not the same as no file.
        *f.store.default.borrow_mut() = None;
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        let unread = refusal(signs_in(&f, None, "uuid-stranger"));
        assert_eq!(unread, AccountFailure::StorageUnavailable);
    }

    #[test]
    fn a_new_login_sends_the_one_of_another_account_home_first() {
        let mut f = fixture();
        let accounts = f.home.parent().unwrap().with_file_name("accounts");
        f.accounts.push(AnthropicAccount {
            label: "home".into(),
            credentials_path: accounts.join("home/.credentials.json"),
        });
        let [own, home] = [0, 2].map(|at| f.accounts[at].config_dir());
        write(&marker_path(&home), &marker("uuid-home", "me@home.test"));
        let mut strays: Value = serde_json::from_str(&blob("uuid-home", "only one")).unwrap();
        strays["mcpOAuth"] = serde_json::json!({"server": 1});
        let strays = strays.to_string();
        f.store.write_named(&own, &strays).unwrap();

        let good = std::fs::read(marker_path(&own)).unwrap();
        write(&marker_path(&own), "no");
        assert!(signs_in(&f, Some("work"), "uuid-work").is_err());
        assert_eq!(f.store.read_named(&home).unwrap(), None, "nothing moved");
        std::fs::write(marker_path(&own), good).unwrap();

        *f.store.fail_read_named.borrow_mut() = Some(home.clone());
        let refused = refusal(signs_in(&f, Some("work"), "uuid-work"));
        assert_eq!(refused, AccountFailure::StorageUnavailable);

        *f.store.fail_read_named.borrow_mut() = None;
        signs_in(&f, Some("work"), "uuid-work").unwrap();
        let kept = f.store.read_named(&own).unwrap().unwrap();
        assert!(kept.contains(r#""mcpOAuth":{"server":1}"#), "{kept}");
        assert_eq!(secret(Some(kept)), "new");
        let sent = f.store.read_named(&home).unwrap().unwrap();
        assert!(!sent.contains("mcpOAuth"), "{sent}");
        assert_eq!(blob_account_uuid(&sent).as_deref(), Some("uuid-home"));
        assert_eq!(secret(Some(sent)), "only one");

        // What its slot holds already decides.
        let with_mcp = |login: &str| {
            let mut document: Value = serde_json::from_str(login).unwrap();
            document["mcpOAuth"] = serde_json::json!({"own": 2});
            document.to_string()
        };
        for (there, after) in [
            (with_mcp("{}"), "only one"),
            (with_mcp(&ended("uuid-home")), "only one"),
            // Two accounts that signed in to each other's.
            (with_mcp(&blob("uuid-work", "old")), "only one"),
            (with_mcp(&blob("uuid-home", "theirs")), "theirs"),
            (with_mcp(&blob("uuid-personal", "third")), "third"),
        ] {
            f.store.write_named(&own, &strays).unwrap();
            f.store.write_named(&home, &there).unwrap();
            signs_in(&f, Some("work"), "uuid-work").unwrap();
            assert_eq!(secret(f.store.read_named(&own).unwrap()), "new");
            let home = f.store.read_named(&home).unwrap().unwrap();
            assert!(home.contains(r#""mcpOAuth":{"own":2}"#), "{home}");
            assert_eq!(secret(Some(home)), after, "{there}");
        }

        // An account that signed out in the terminals is not in use there.
        f.store.write_named(&own, &strays).unwrap();
        f.store.delete_named(&home).unwrap();
        *f.store.default.borrow_mut() = Some(ended("uuid-home"));
        signs_in(&f, Some("work"), "uuid-work").unwrap();
        assert_eq!(secret(f.store.read_named(&home).unwrap()), "only one");

        // A slot that takes nothing still has the session that was in it.
        f.store.write_named(&own, &strays).unwrap();
        f.store.delete_named(&home).unwrap();
        *f.store.refuse_write_named.borrow_mut() = Some(own.clone());
        let refused = signs_in(&f, Some("work"), "uuid-work");
        assert!(matches!(refused, Err(AppError::Other(_))), "{refused:?}");
        *f.store.refuse_write_named.borrow_mut() = None;

        // The slots of the others are not this login's to repair.
        f.store.delete_named(&own).unwrap();
        let strays = strays.replace("uuid-home", "uuid-work");
        f.store.write_named(&home, &strays).unwrap();
        signs_in(&f, Some("work"), "uuid-work").unwrap();
        assert_eq!(f.store.read_named(&home).unwrap(), Some(strays));
    }

    #[cfg(unix)]
    #[test]
    fn a_login_whose_identity_cannot_be_written_is_taken_back() {
        use std::os::unix::fs::PermissionsExt;
        let f = fixture();
        let own = f.accounts[0].config_dir();
        let allow = |mode| {
            std::fs::set_permissions(&own, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        allow(0o500);
        assert!(signs_in(&f, Some("work"), "uuid-work").is_err());
        // So is the session of another account that went home before it.
        let home = f.accounts[1].config_dir();
        *f.store.default.borrow_mut() = None;
        let old = blob("uuid-work", "old");
        for there in [None, Some(old.as_str())] {
            let stray = blob("uuid-personal", "only one");
            f.store.write_named(&own, &stray).unwrap();
            restore_named(&f.store, &home, there).unwrap();
            assert!(signs_in(&f, Some("work"), "uuid-work").is_err());
        }
        allow(0o700);
        write(&marker_path(&own), "no");
        assert!(signs_in(&f, Some("work"), "uuid-work").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_label_is_not_tied_to_the_account_in_use_when_its_login_fails() {
        use std::os::unix::fs::PermissionsExt;
        let f = fixture();
        std::fs::remove_file(marker_path(&f.accounts[0].config_dir())).unwrap();
        *f.store.default.borrow_mut() = Some(blob("uuid-stranger", "old"));
        // The locks and the place of the login are there from an earlier one.
        assert!(signs_in(&f, Some("work"), "uuid-personal").is_err());
        let home = f.home.parent().unwrap();
        let allow = |mode| {
            std::fs::set_permissions(home, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        allow(0o500);
        let failed = signs_in(&f, Some("work"), "uuid-stranger");
        allow(0o700);
        assert!(matches!(failed, Err(AppError::Io { .. })), "{failed:?}");
        assert_eq!(account_identity(&f.accounts[0]), None);
    }

    #[test]
    fn a_login_without_a_marker_still_says_whose_the_label_is() {
        let f = fixture();
        std::fs::remove_file(marker_path(&f.accounts[0].config_dir())).unwrap();
        let made_in = f.home.with_file_name("sign-in");
        let login = blob("uuid-stranger", "new");
        f.store.write_named(&made_in, &login).unwrap();
        let config = AnthropicConfig {
            accounts: f.accounts.clone(),
            accounts_dir: None,
            ..Default::default()
        };
        let store = || store_sign_in(&config, &f.home, Some("work"), None, &made_in, &f.store);
        store().unwrap();
        let identity = account_identity(&f.accounts[0]);
        assert_eq!(identity.as_deref(), Some("uuid-stranger"));

        // Nor does one that says less take anything from the marker there.
        let own = marker_path(&f.accounts[0].config_dir());
        write(&own, &marker("uuid-stranger", "me@stranger.test"));
        for less in ["{}", r#"{"oauthAccount":{"accountUuid":"uuid-stranger"}}"#] {
            write(&made_in.join(CLAUDE_JSON), less);
            store().unwrap();
            let email = account_email_in(&own);
            assert_eq!(email.as_deref(), Some("me@stranger.test"));
        }
    }

    #[test]
    fn a_login_that_cannot_be_told_or_read_replaces_nothing() {
        let f = fixture();
        let made_in = f.home.with_file_name("sign-in");
        let config = AnthropicConfig {
            accounts: f.accounts.clone(),
            accounts_dir: None,
            ..Default::default()
        };
        let store = |login: Option<&str>| {
            match login {
                Some(login) => f.store.write_named(&made_in, login).unwrap(),
                None => f.store.delete_named(&made_in).unwrap(),
            }
            store_sign_in(&config, &f.home, Some("work"), None, &made_in, &f.store)
        };
        let empty = r#"{"claudeAiOauth":{"accessToken":"","refreshToken":"","expiresAt":9}}"#;
        for login in [None, Some("{}"), Some("no"), Some(empty)] {
            assert_eq!(refusal(store(login)), AccountFailure::MissingLogin);
        }
        let nameless =
            r#"{"claudeAiOauth":{"accessToken":"new","refreshToken":"r","expiresAt":1}}"#;
        assert_eq!(
            refusal(store(Some(nameless))),
            AccountFailure::UnidentifiedLogin
        );
        let own = f.accounts[0].config_dir();
        assert_eq!(
            f.store.read_named(&own).unwrap().as_deref(),
            Some(WORK_SAVED)
        );
        // An older Claude Code names the account beside the login only. The app
        // reads no login that does not name it.
        write(&made_in.join(CLAUDE_JSON), &marker("uuid-work", "x@x.test"));
        store(Some(nameless)).unwrap();
        let kept = f.store.read_named(&own).unwrap().unwrap();
        assert_eq!(blob_account_uuid(&kept).as_deref(), Some("uuid-work"));
        assert_eq!(secret(Some(kept)), "new");

        // A record that cannot be read is not the lack of one.
        write(&identity_path(&own), "no");
        let unread = refusal(store(Some(&blob("uuid-work", "newer"))));
        assert_eq!(unread, AccountFailure::StorageUnavailable);
        std::fs::remove_file(identity_path(&own)).unwrap();

        *f.store.fail_read_named.borrow_mut() = Some(own);
        let unread = refusal(store(Some(&blob("uuid-work", "newer"))));
        assert_eq!(unread, AccountFailure::StorageUnavailable);
    }

    #[test]
    fn an_unmanaged_login_resolves_to_nothing() {
        let f = fixture();
        let stranger = blob("uuid-stranger", "stranger-live");
        assert_eq!(resolve_active_label(Some(&stranger), &f.accounts), None);
    }

    #[test]
    fn an_empty_or_unidentified_default_slot_resolves_to_nothing() {
        let f = fixture();
        assert_eq!(resolve_active_label(None, &f.accounts), None);
        assert_eq!(resolve_active_label(Some("opaque"), &f.accounts), None);
        let unnamed = r#"{"claudeAiOauth":{"accessToken":"x"}}"#;
        assert_eq!(resolve_active_label(Some(unnamed), &f.accounts), None);
    }

    #[test]
    fn a_missing_marker_file_is_not_an_error() {
        let f = fixture();
        std::fs::remove_file(&f.home).unwrap();
        assert_eq!(account_uuid_in(&f.home), None);
    }

    #[test]
    fn switching_captures_the_outgoing_credential_first() {
        let f = fixture();

        let outcome = switch_cli_account(
            &f.home,
            &f.accounts,
            "work",
            CliSwitchOpts::default(),
            &f.store,
        )
        .unwrap();

        assert_eq!(
            outcome,
            CliSwitchOutcome::Switched {
                outgoing: Some("personal".into())
            }
        );
        // The freshest lineage was written back into personal's own slot before
        // the default slot was overwritten.
        assert_eq!(
            f.store.named.borrow()[&f.accounts[1].config_dir()],
            PERSONAL_LIVE
        );
        assert_eq!(f.store.default.borrow().as_deref(), Some(WORK_SAVED));
        assert!(
            !f.store
                .named
                .borrow()
                .contains_key(&f.accounts[0].config_dir()),
            "the active credential must be moved, not left as a rotating-token copy"
        );
        assert_eq!(
            resolve_active_label(f.store.default.borrow().as_deref(), &f.accounts).as_deref(),
            Some("work")
        );
        assert_eq!(account_uuid_in(&f.home).as_deref(), Some("uuid-work"));
    }

    #[test]
    fn switching_is_idempotent() {
        let f = fixture();
        let outcome = switch_cli_account(
            &f.home,
            &f.accounts,
            "personal",
            CliSwitchOpts::default(),
            &f.store,
        )
        .unwrap();
        assert_eq!(outcome, CliSwitchOutcome::RemovedDuplicate);
        assert_eq!(f.store.default.borrow().as_deref(), Some(PERSONAL_LIVE));
        assert!(
            !f.store
                .named
                .borrow()
                .contains_key(&f.accounts[1].config_dir())
        );

        let second = switch_cli_account(
            &f.home,
            &f.accounts,
            "personal",
            CliSwitchOpts::default(),
            &f.store,
        )
        .unwrap();
        assert_eq!(second, CliSwitchOutcome::AlreadyActive);
    }

    #[test]
    fn an_active_marker_with_an_empty_default_slot_is_repaired() {
        let f = fixture();
        *f.store.default.borrow_mut() = None;

        let outcome = switch_cli_account(
            &f.home,
            &f.accounts,
            "personal",
            CliSwitchOpts::default(),
            &f.store,
        )
        .unwrap();

        assert_eq!(outcome, CliSwitchOutcome::RepairedActive);
        assert_eq!(f.store.default.borrow().as_deref(), Some(PERSONAL_STALE));
        assert!(
            !f.store
                .named
                .borrow()
                .contains_key(&f.accounts[1].config_dir())
        );
    }

    #[test]
    fn a_dry_run_validates_without_writing() {
        let f = fixture();
        let before = std::fs::read(&f.home).unwrap();

        let outcome = switch_cli_account(
            &f.home,
            &f.accounts,
            "work",
            CliSwitchOpts {
                dry_run: true,
                ..CliSwitchOpts::default()
            },
            &f.store,
        )
        .unwrap();

        assert_eq!(
            outcome,
            CliSwitchOutcome::WouldSwitch {
                outgoing: Some("personal".into())
            }
        );
        assert_eq!(f.store.default.borrow().as_deref(), Some(PERSONAL_LIVE));
        assert_eq!(std::fs::read(&f.home).unwrap(), before);
    }

    #[test]
    fn an_unmanaged_live_login_is_refused_without_force() {
        let f = fixture();
        let stranger = blob("uuid-stranger", "stranger-live");
        *f.store.default.borrow_mut() = Some(stranger.clone());

        let error = switch_cli_account(
            &f.home,
            &f.accounts,
            "work",
            CliSwitchOpts::default(),
            &f.store,
        )
        .unwrap_err();
        assert!(error.to_string().contains("not managed here"), "{error}");
        assert_eq!(f.store.default.borrow().as_deref(), Some(&*stranger));

        switch_cli_account(
            &f.home,
            &f.accounts,
            "work",
            CliSwitchOpts {
                force: true,
                ..CliSwitchOpts::default()
            },
            &f.store,
        )
        .unwrap();
        assert_eq!(f.store.default.borrow().as_deref(), Some(WORK_SAVED));
        assert!(
            !f.store
                .named
                .borrow()
                .contains_key(&f.accounts[0].config_dir())
        );
    }

    #[test]
    fn an_empty_default_slot_does_not_require_force() {
        let f = fixture();
        *f.store.default.borrow_mut() = None;
        std::fs::remove_file(&f.home).unwrap();

        switch_cli_account(
            &f.home,
            &f.accounts,
            "work",
            CliSwitchOpts::default(),
            &f.store,
        )
        .unwrap();

        assert_eq!(f.store.default.borrow().as_deref(), Some(WORK_SAVED));
        assert_eq!(account_uuid_in(&f.home).as_deref(), Some("uuid-work"));
    }

    #[test]
    fn a_target_without_an_identity_marker_changes_nothing() {
        let f = fixture();
        std::fs::remove_file(f.accounts[0].config_dir().join(CLAUDE_JSON)).unwrap();
        let before = std::fs::read(&f.home).unwrap();

        let error = switch_cli_account(
            &f.home,
            &f.accounts,
            "work",
            CliSwitchOpts::default(),
            &f.store,
        )
        .unwrap_err();

        assert!(error.to_string().contains("identity marker"), "{error}");
        assert_eq!(f.store.default.borrow().as_deref(), Some(PERSONAL_LIVE));
        assert_eq!(std::fs::read(&f.home).unwrap(), before);
    }

    #[test]
    fn a_late_failure_restores_every_credential_slot_and_marker() {
        let f = fixture();
        let before_marker = std::fs::read(&f.home).unwrap();
        *f.store.fail_delete_named.borrow_mut() = Some(f.accounts[0].config_dir());

        let error = switch_cli_account(
            &f.home,
            &f.accounts,
            "work",
            CliSwitchOpts::default(),
            &f.store,
        )
        .unwrap_err();

        assert!(
            error.to_string().contains("injected delete failure"),
            "{error}"
        );
        assert_eq!(f.store.default.borrow().as_deref(), Some(PERSONAL_LIVE));
        assert_eq!(
            f.store.named.borrow()[&f.accounts[0].config_dir()],
            WORK_SAVED
        );
        assert_eq!(
            f.store.named.borrow()[&f.accounts[1].config_dir()],
            PERSONAL_STALE
        );
        assert_eq!(std::fs::read(&f.home).unwrap(), before_marker);
    }

    #[test]
    fn switching_to_an_account_that_never_signed_in_changes_nothing() {
        let f = fixture();
        f.store
            .named
            .borrow_mut()
            .remove(&f.accounts[0].config_dir());

        let error = switch_cli_account(
            &f.home,
            &f.accounts,
            "work",
            CliSwitchOpts::default(),
            &f.store,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("never been signed in"),
            "{error}"
        );
        assert_eq!(f.store.default.borrow().as_deref(), Some(PERSONAL_LIVE));
    }

    #[test]
    fn merging_the_marker_preserves_unrelated_state() {
        let existing = br#"{"firstStartTime":"2026-01-01","oauthAccount":{"accountUuid":"old"},
            "projects":{"/tmp/x":{"allowedTools":[]}}}"#;
        let replacement = serde_json::json!({"accountUuid": "new", "emailAddress": "a@b.test"});

        let bytes = merge_oauth_account(existing, Some(&replacement)).unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["oauthAccount"]["accountUuid"], "new");
        assert_eq!(value["firstStartTime"], "2026-01-01");
        assert!(value["projects"]["/tmp/x"].is_object());
    }

    #[test]
    fn merging_no_marker_clears_a_stale_one() {
        let existing = br#"{"oauthAccount":{"accountUuid":"old"},"autoUpdates":true}"#;
        let bytes = merge_oauth_account(existing, None).unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(value.get("oauthAccount").is_none());
        assert_eq!(value["autoUpdates"], true);
    }

    #[test]
    fn merging_into_an_absent_file_starts_a_fresh_document() {
        let replacement = serde_json::json!({"accountUuid": "new"});
        let bytes = merge_oauth_account(b"", Some(&replacement)).unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["oauthAccount"]["accountUuid"], "new");
    }
}
