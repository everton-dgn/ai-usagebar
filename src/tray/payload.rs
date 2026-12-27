//! Wrap `usage --json` for the popover and derive the tray icon severity.
//!
//! Pure JSON in, JSON out — no window handle, no `$HOME`, no clock. The host supplies
//! `now_ms` so tests pin the countdown.

use serde_json::{Value, json};

use super::icon::Severity;
use crate::display::sanitize_untrusted_field;
use crate::identity::AccountEmail;

/// Default poll interval when `[tray] refresh_minutes` is unset. The provider
/// cache TTL stays 60 s; the tray just asks less often. The live value is
/// `HostFacts::refresh_secs`.
pub const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(300);

/// Everything the host knows that is not part of the usage report: its own
/// version, the login-item state and the registered shortcut. One struct so a new fact does not grow `wrap_report`'s arity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostFacts {
    /// Seconds between full reports; `[tray] refresh_minutes` × 60.
    pub refresh_secs: u64,
    /// Canonical "Ctrl+Shift+U" spelling of the registered shortcut, or empty.
    pub shortcut: String,
    /// Why the last `set-shortcut` was refused (already taken, unparsable), or empty.
    pub shortcut_error: String,
    pub startup_enabled: bool,
    pub version: String,
    /// Vendors whose active login the popover can switch. Only the macOS host
    /// fills this; an empty list hides the control everywhere else.
    pub accounts: Vec<AccountSwitchFact>,
    /// Local display identity, kept out of the public report and usage cache.
    /// Of the CLIs' own logins, which are the ones that the host can renew.
    pub account_emails: std::collections::BTreeMap<String, String>,
    /// The same for the entries that show a login of the Claude Desktop app. An
    /// account of Claude Code may go by the same label.
    pub desktop_emails: std::collections::BTreeMap<String, String>,
    /// Who last signed in for each entry whose account is someone else.
    pub other_sign_ins: std::collections::BTreeMap<String, String>,
    /// How often a switch of each vendor's account began or ended: odd while one
    /// goes on. Apart from `accounts`, which a reading can leave empty.
    pub turns: std::collections::BTreeMap<String, u64>,
    /// The report entries that the host can sign in again.
    pub sign_in_ids: std::collections::BTreeSet<String>,
    /// The files that hold the Codex logins, as an error names them.
    pub login_files: std::collections::BTreeSet<String>,
    /// The sign-ins asked for, by report entry. One that ended well leaves with
    /// the entry's next report.
    pub sign_ins: std::collections::BTreeMap<String, SignInFact>,
}

/// Where a sign-in stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignInFact {
    /// The page is on its way or waits for the person.
    Waiting,
    /// The session is saved, and the entry not reported since.
    Done,
    Failed(&'static str),
    /// The browser signed another account in, and nothing was saved: this one,
    /// when the login says.
    WrongAccount(Option<AccountEmail>),
}

pub(crate) const WRONG_ACCOUNT: &str =
    "That was another account. Try again in this one's Chrome profile.";

/// One vendor's switchable logins, as the popover renders them beside each
/// account's card.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountSwitchFact {
    /// Report entry slug: "anthropic" or "openai".
    pub vendor: String,
    /// Label the vendor's default login belongs to; `None` when it is not a
    /// managed account.
    pub active: Option<String>,
    /// Labels that can be made active.
    pub labels: Vec<String>,
    /// Label of the last switch requested, running or finished; empty before
    /// the first one.
    pub target: String,
    /// Whether that switch is still running.
    pub switching: bool,
    /// Why that switch failed, or empty.
    pub error: String,
}

impl HostFacts {
    pub fn new(version: &str, startup_enabled: bool) -> Self {
        Self {
            startup_enabled,
            version: version.into(),
            ..Self::default()
        }
    }

    /// Keep only local identities unchanged over the associated usage fetch.
    pub(crate) fn retain_stable_emails(&mut self, current: &Self) {
        self.account_emails
            .retain(|id, email| current.account_emails.get(id) == Some(email));
        self.desktop_emails
            .retain(|id, email| current.desktop_emails.get(id) == Some(email));
        self.other_sign_ins
            .retain(|id, email| current.other_sign_ins.get(id) == Some(email));
    }

    pub(crate) fn begin_switch(&mut self, vendor: &str, label: &str) {
        *self.turns.entry(vendor.to_owned()).or_default() += 1;
        for fact in self.accounts.iter_mut().filter(|it| it.vendor == vendor) {
            fact.target = label.to_owned();
            fact.switching = true;
            fact.error.clear();
        }
    }

    /// `error` is empty when it went well.
    pub(crate) fn end_switch(&mut self, vendor: &str, error: &str) {
        *self.turns.entry(vendor.to_owned()).or_default() += 1;
        for fact in self.accounts.iter_mut().filter(|it| it.vendor == vendor) {
            fact.switching = false;
            fact.error = error.to_owned();
        }
    }

    /// How often the logins of a vendor's accounts moved, by the id of an entry
    /// or the vendor itself. `None` while they do.
    pub(crate) fn turns(&self, id: &str) -> Option<u64> {
        let vendor = id.split('@').next().unwrap_or(id);
        let turns = self.turns.get(vendor).copied().unwrap_or_default();
        turns.is_multiple_of(2).then_some(turns)
    }
}

impl Default for HostFacts {
    fn default() -> Self {
        Self {
            refresh_secs: POLL_INTERVAL.as_secs(),
            shortcut: String::new(),
            shortcut_error: String::new(),
            startup_enabled: false,
            version: String::new(),
            accounts: Vec::new(),
            account_emails: Default::default(),
            desktop_emails: Default::default(),
            other_sign_ins: Default::default(),
            turns: Default::default(),
            sign_in_ids: Default::default(),
            login_files: Default::default(),
            sign_ins: Default::default(),
        }
    }
}

fn host_os() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

/// Build the object the WebView's `apply` function consumes.
pub fn wrap_report(
    report_json: &str,
    facts: &HostFacts,
    now_ms: i64,
    host_error: Option<&str>,
) -> Value {
    let poll_ms = i64::try_from(facts.refresh_secs)
        .unwrap_or(i64::MAX / 1_000)
        .saturating_mul(1_000);
    let accounts: serde_json::Map<String, Value> = facts
        .accounts
        .iter()
        .map(|fact| {
            (
                fact.vendor.clone(),
                json!({
                    "active": fact.active.as_deref().map(sanitize_untrusted_field),
                    "labels": fact
                        .labels
                        .iter()
                        .map(|label| sanitize_untrusted_field(label))
                        .collect::<Vec<_>>(),
                    "target": sanitize_untrusted_field(&fact.target),
                    "switching": fact.switching,
                    "error": sanitize_untrusted_field(&fact.error),
                }),
            )
        })
        .collect();
    let sign_ins: serde_json::Map<String, Value> = facts
        .sign_ins
        .iter()
        .map(|(id, fact)| {
            let error = match fact {
                SignInFact::Failed(error) => error,
                SignInFact::WrongAccount(_) => WRONG_ACCOUNT,
                SignInFact::Waiting | SignInFact::Done => "",
            };
            let mut state = json!({ "waiting": error.is_empty(), "error": error });
            if let SignInFact::WrongAccount(Some(email)) = fact {
                state["signed_in_as"] = json!(email.as_str());
            }
            (sanitize_untrusted_field(id), state)
        })
        .collect();
    let mut payload = json!({
        "version": facts.version,
        "generated_at": now_ms,
        "next_refresh_at": now_ms.saturating_add(poll_ms),
        "refresh_minutes": facts.refresh_secs / 60,
        "startup_enabled": facts.startup_enabled,
        "os": host_os(),
        "shortcut": facts.shortcut,
        "shortcut_error": sanitize_untrusted_field(&facts.shortcut_error),
        "accounts": accounts,
        "sign_ins": sign_ins,
        "host_error": host_error.map(sanitize_untrusted_field),
        "primary": Value::Null,
        "entries": [],
    });
    if host_error.is_some() {
        return payload;
    }
    match serde_json::from_str::<Value>(report_json) {
        Ok(Value::Object(map)) => {
            if let Some(obj) = payload.as_object_mut() {
                if let Some(primary) = map.get("primary") {
                    obj.insert("primary".into(), primary.clone());
                }
                if let Some(entries) = map.get("entries") {
                    let mut entries = entries.clone();
                    if let Some(list) = entries.as_array_mut() {
                        for entry in list {
                            attach_host_facts(entry, facts);
                        }
                    }
                    obj.insert("entries".into(), entries);
                }
            }
            payload
        }
        _ => {
            payload["host_error"] = json!(sanitize_untrusted_field(
                "The usage report did not contain valid JSON."
            ));
            payload
        }
    }
}

/// Enrich an entry of a full or targeted report with what only the host knows.
pub(crate) fn attach_host_facts(entry: &mut Value, facts: &HostFacts) {
    attach_sign_in_hint(entry);
    attach_account_email(entry, facts);
    attach_other_sign_in(entry, facts);
    // A sign-in to Claude Code does nothing for the Desktop app's login.
    let id = entry["id"].as_str().filter(|_| entry["desktop"] != true);
    if let Some(id) = id.filter(|id| facts.sign_in_ids.contains(*id))
        && session_ended(entry, &facts.login_files)
    {
        let turns = facts.turns(id);
        entry["sign_in_needed"] = json!(true);
        entry["account_turns"] = json!(turns);
        let signed_out = |error| lacks_login(error, &facts.login_files);
        if entry["error"].as_str().is_some_and(signed_out) {
            entry["signed_out"] = json!(true);
        }
    }
}

/// Whether the login that `entry` was read from is still in its place. From the
/// begin of a switch to the report after it, the browser would sign the account
/// of the entry in over the one that took its place.
fn shows_the_login_in_place(entry: &Value, facts: &HostFacts) -> bool {
    let turns = entry["id"].as_str().and_then(|id| facts.turns(id));
    turns.is_some_and(|turns| entry["account_turns"] == turns)
}

/// Whether the menus and a click may start a sign-in for `entry`.
pub(crate) fn offers_sign_in(entry: &Value, facts: &HostFacts) -> bool {
    entry["sign_in_needed"] == true && shows_the_login_in_place(entry, facts)
}

/// What the Claude and Codex fetches, and the servers behind them, say when
/// only a new sign-in helps. The popover titles the same messages.
const SESSION_ENDED: [&str; 15] = [
    "http 401",
    "http 403",
    "authentication rejected",
    "not signed in",
    "token refresh failed",
    "refresh token is lost",
    "refresh token expired",
    "invalid_grant",
    "sign in",
    "sign-in is needed",
    "no saved claude code login",
    ANOTHER_ACCOUNT,
    "no recorded identity",
    "does not say which account",
    "could not be saved",
];

const ANOTHER_ACCOUNT: &str = "belongs to another account";

/// Whether the browser signed another account in to this entry's.
pub(crate) fn holds_another_account(entry: &Value) -> bool {
    entry["error"]
        .as_str()
        .is_some_and(|error| error.contains(ANOTHER_ACCOUNT))
}

/// Whether an entry, or the note under its cached reading, asks for a sign-in.
/// An outage or a rate limit does not, whatever else its page says.
fn session_ended(entry: &Value, login_files: &std::collections::BTreeSet<String>) -> bool {
    let sections = entry["sections"].as_array().into_iter().flatten();
    let notes = sections
        .filter(|section| section["type"] == "text")
        .filter_map(|section| Some((section["label"].as_str()?, section["value"].as_str()?)))
        .filter(|(label, _)| *label == "Warning" || label.starts_with("HTTP "))
        .map(|(label, value)| format!("{label}: {value}"));
    let error = entry["error"].as_str().map(str::to_owned);
    error.into_iter().chain(notes).any(|text| {
        let no_login = lacks_login(&text, login_files);
        let text = text.to_ascii_lowercase();
        let passing = [
            "http 408",
            "http 429",
            "http 5",
            "rate limited",
            "too many requests",
        ];
        !passing.iter().any(|sign| text.contains(sign))
            && (no_login || SESSION_ENDED.iter().any(|sign| text.contains(sign)))
    })
}

/// Whether `error` says that there is no login at all, rather than one that
/// ended: that provider may not be in use.
fn lacks_login(error: &str, login_files: &std::collections::BTreeSet<String>) -> bool {
    let missing = |file: &String| error.contains(&format!("io error at {file}: No such file"));
    let configured = login_files.iter().any(missing);
    let error = error.to_ascii_lowercase();
    configured
        || error.contains("no saved claude code login")
        || (error.contains("no such file")
            && ["auth.json", ".credentials.json"]
                .iter()
                .any(|file| error.contains(file)))
}

fn attach_account_email(entry: &mut Value, facts: &HostFacts) {
    // Authenticated response identity belongs to this exact refresh and wins
    // over a local marker captured before a concurrent account switch.
    if entry
        .get("email")
        .and_then(Value::as_str)
        .and_then(crate::identity::AccountEmail::parse)
        .is_some()
    {
        return;
    }
    let emails = if entry["desktop"] == true {
        &facts.desktop_emails
    } else {
        &facts.account_emails
    };
    let email = entry
        .get("id")
        .and_then(Value::as_str)
        .and_then(|id| emails.get(id));
    if let Some(email) = email
        .map(|email| sanitize_untrusted_field(email))
        .and_then(|email| crate::identity::AccountEmail::parse(&email))
    {
        entry["email"] = json!(email.as_str());
    }
}

/// Name who signed in instead, for an entry that shows no usage because of it.
fn attach_other_sign_in(entry: &mut Value, facts: &HostFacts) {
    if entry["desktop"] == true || !holds_another_account(entry) {
        return;
    }
    let email = entry["id"]
        .as_str()
        .and_then(|id| facts.other_sign_ins.get(id))
        .and_then(|email| AccountEmail::parse(email));
    if let Some(email) = email {
        entry["signed_in_as"] = json!(email.as_str());
    }
}

/// Attach each entry's sign-in sentence from [`VendorId::sign_in_hint`].
///
/// The popover needs a "how do I fix this?" line on an error card. It must not
/// keep its own table for that: a JS object literal silently omits a provider
/// nobody remembered, while the Rust match cannot compile without one. The
/// entry id is `vendor` or `vendor@account`, so the slug is the part before
/// `@`; an id that matches no vendor is left without a hint rather than guessed.
fn attach_sign_in_hint(entry: &mut Value) {
    let slug = entry["id"]
        .as_str()
        .map(|id| id.split('@').next().unwrap_or(id).to_ascii_lowercase());
    let hint = slug.and_then(|slug| {
        crate::vendor::VendorId::all()
            .iter()
            .find(|v| v.slug() == slug)
            .map(|v| v.sign_in_hint())
    });
    if let (Some(hint), Some(obj)) = (hint, entry.as_object_mut()) {
        obj.insert("sign_in".into(), json!(hint));
    }
}

pub fn host_payload(value: &Value) -> String {
    value.to_string()
}

/// Worst severity across every metric, treating fetch/host errors as critical.
pub fn worst_severity(payload: &Value) -> Severity {
    if payload
        .get("host_error")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return Severity::Critical;
    }
    let mut worst = Severity::Low;
    let Some(entries) = payload.get("entries").and_then(Value::as_array) else {
        return worst;
    };
    for entry in entries {
        if entry.get("status").and_then(Value::as_str) == Some("error")
            || entry
                .get("error")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        {
            return Severity::Critical;
        }
        let Some(sections) = entry.get("sections").and_then(Value::as_array) else {
            continue;
        };
        for section in sections {
            if section.get("type").and_then(Value::as_str) != Some("metric") {
                continue;
            }
            if let Some(sev) = section
                .get("severity")
                .and_then(Value::as_str)
                .and_then(Severity::from_report_str)
                && sev.rank() > worst.rank()
            {
                worst = sev;
            }
        }
    }
    worst
}

#[cfg(test)]
mod tests {

    /// The popover renders "how do I fix this?" on an error card. That sentence
    /// must come from the host: the frontend kept its own table first, and it
    /// disagreed with `VendorId` for five of eight providers before shipping.
    #[test]
    fn every_entry_carries_its_sign_in_hint_from_the_vendor() {
        let report = r#"{"primary":"anthropic","entries":[
            {"id":"anthropic","status":"error","error":"not signed in"},
            {"id":"openai@work","status":"error","error":"not signed in"},
            {"id":"cursor","status":"ready"},
            {"id":"custom:mytool","status":"ready"}
        ]}"#;
        let payload = wrap_report(report, &facts("1.0.0", false), 0, None);
        let entries = payload["entries"].as_array().expect("entries");

        assert_eq!(
            entries[0]["sign_in"],
            json!(crate::vendor::VendorId::Anthropic.sign_in_hint())
        );
        // "vendor@account" resolves on the vendor half.
        assert_eq!(
            entries[1]["sign_in"],
            json!(crate::vendor::VendorId::Openai.sign_in_hint())
        );
        // A vendor that has no CLI login still says how to sign in.
        assert_eq!(
            entries[2]["sign_in"],
            json!(crate::vendor::VendorId::Cursor.sign_in_hint())
        );
        // An id that is not a built-in vendor gets no invented hint.
        assert!(entries[3].get("sign_in").is_none(), "{:?}", entries[3]);
    }

    /// Every id `usage --json` can emit must resolve, or the popover shows a
    /// generic line for a provider we do know how to sign in.
    #[test]
    fn every_vendor_slug_resolves_to_a_hint() {
        for vendor in crate::vendor::VendorId::all() {
            let report = format!(
                r#"{{"entries":[{{"id":"{}","status":"error","error":"x"}}]}}"#,
                vendor.slug()
            );
            let payload = wrap_report(&report, &facts("1.0.0", false), 0, None);
            let hint = payload["entries"][0]["sign_in"].as_str().unwrap_or("");
            assert!(!hint.is_empty(), "{} has no sign-in hint", vendor.slug());
        }
    }
    use super::*;

    fn sample_report() -> String {
        json!({
            "primary": "anthropic",
            "entries": [
                {
                    "id": "anthropic",
                    "name": "anthropic",
                    "display_name": "Claude",
                    "short_name": "cld",
                    "plan": "Team 5x",
                    "status": "ready",
                    "error": null,
                    "stale": false,
                    "sections": [
                        {
                            "type": "metric",
                            "label": "Weekly",
                            "percent": 19,
                            "value": "19%",
                            "detail": "Resets in 1d 16h",
                            "severity": "low",
                            "reset_at": null
                        },
                        {
                            "type": "metric",
                            "label": "Session",
                            "percent": 0,
                            "value": "0%",
                            "detail": "",
                            "severity": "low",
                            "reset_at": null
                        }
                    ]
                },
                {
                    "id": "openai",
                    "short_name": "gpt",
                    "status": "ready",
                    "error": null,
                    "sections": [{
                        "type": "metric",
                        "label": "Session",
                        "percent": 91,
                        "value": "91%",
                        "detail": "",
                        "severity": "critical",
                        "reset_at": null
                    }]
                }
            ]
        })
        .to_string()
    }

    fn facts(version: &str, startup_enabled: bool) -> HostFacts {
        HostFacts::new(version, startup_enabled)
    }

    #[test]
    fn wrap_copies_entries_and_stamps_refresh() {
        let payload = wrap_report(&sample_report(), &facts("1.10.0", true), 1_000, None);
        assert_eq!(payload["version"], "1.10.0");
        assert_eq!(payload["generated_at"], 1_000);
        assert_eq!(payload["next_refresh_at"], 301_000);
        assert_eq!(payload["refresh_minutes"], 5);
        assert_eq!(payload["startup_enabled"], true);
        let os = payload["os"].as_str().unwrap_or("");
        assert!(os == "macos" || os == "linux", "unexpected os {os}");
        assert_eq!(payload["shortcut"], "");
        assert_eq!(payload["shortcut_error"], "");
        for retired in ["updates", "update", "update_checked_at", "repository"] {
            assert!(payload.get(retired).is_none(), "{retired}");
        }
        assert!(payload["host_error"].is_null());
        assert_eq!(payload["primary"], "anthropic");
        assert_eq!(payload["entries"][0]["short_name"], "cld");
    }

    #[test]
    fn wrap_carries_shortcut_facts_sanitized() {
        let mut host = facts("1.10.0", false);
        host.shortcut = "Ctrl+Shift+U".into();
        host.shortcut_error = "already taken\u{1b}[31m".into();
        let payload = wrap_report(&sample_report(), &host, 0, None);
        assert_eq!(payload["shortcut"], "Ctrl+Shift+U");
        assert!(
            !payload["shortcut_error"]
                .as_str()
                .unwrap()
                .contains('\u{1b}')
        );
    }

    #[test]
    fn host_error_wins_over_report_body() {
        let payload = wrap_report(
            "not-json",
            &facts("1.0.0", false),
            0,
            Some("no vendors enabled"),
        );
        assert_eq!(payload["host_error"], "no vendors enabled");
        assert_eq!(payload["entries"].as_array().unwrap().len(), 0);
        assert_eq!(worst_severity(&payload), Severity::Critical);
    }

    #[test]
    fn invalid_report_json_becomes_a_host_error() {
        let payload = wrap_report("{", &facts("1.0.0", false), 0, None);
        assert!(
            payload["host_error"]
                .as_str()
                .unwrap()
                .contains("valid JSON")
        );
        assert_eq!(worst_severity(&payload), Severity::Critical);
    }

    #[test]
    fn worst_severity_is_the_hottest_metric_not_the_primary() {
        let payload = wrap_report(&sample_report(), &facts("1.10.0", false), 0, None);
        assert_eq!(worst_severity(&payload), Severity::Critical);
    }

    #[test]
    fn entry_error_is_critical_and_lands_in_the_tooltip() {
        let report = json!({
            "primary": "openai",
            "entries": [{
                "id": "openai",
                "short_name": "gpt",
                "status": "error",
                "error": "not signed in",
                "sections": []
            }]
        })
        .to_string();
        let payload = wrap_report(&report, &facts("1.10.0", false), 0, None);
        assert_eq!(worst_severity(&payload), Severity::Critical);
    }

    #[test]
    fn empty_report_uses_a_generic_tooltip() {
        let payload = wrap_report("{}", &facts("1.0.0", false), 0, None);
        assert_eq!(worst_severity(&payload), Severity::Low);
        assert_eq!(POLL_INTERVAL.as_secs(), 300);
    }

    #[test]
    fn next_refresh_follows_the_configured_interval() {
        let mut host = facts("1.10.0", false);
        host.refresh_secs = 60;
        let payload = wrap_report(&sample_report(), &host, 1_000, None);
        assert_eq!(payload["next_refresh_at"], 61_000);
        assert_eq!(payload["refresh_minutes"], 1);

        host.refresh_secs = 600;
        let payload = wrap_report(&sample_report(), &host, 1_000, None);
        assert_eq!(payload["next_refresh_at"], 601_000);
        assert_eq!(payload["refresh_minutes"], 10);
    }

    #[test]
    fn switchable_accounts_are_keyed_by_vendor() {
        let mut host = facts("1.10.0", false);
        host.accounts = vec![AccountSwitchFact {
            vendor: "openai".into(),
            active: Some("main".into()),
            labels: vec!["main".into(), "work\u{1b}[31m".into()],
            target: "work".into(),
            switching: false,
            error: "no stored Codex login".into(),
        }];
        let payload = wrap_report(&sample_report(), &host, 0, None);
        let openai = &payload["accounts"]["openai"];
        assert_eq!(openai["active"], "main");
        assert_eq!(openai["labels"][0], "main");
        assert!(!openai["labels"][1].as_str().unwrap().contains('\u{1b}'));
        assert_eq!(openai["target"], "work");
        assert_eq!(openai["switching"], false);
        assert_eq!(openai["error"], "no stored Codex login");
        assert!(payload["accounts"].get("anthropic").is_none());
    }

    #[test]
    fn no_switchable_accounts_is_an_empty_object() {
        let payload = wrap_report(&sample_report(), &facts("1.10.0", false), 0, None);
        assert_eq!(payload["accounts"], json!({}));
    }

    #[test]
    fn local_email_is_attached_only_to_its_matching_tray_entry() {
        let report = r#"{"entries":[{"id":"openai@work"},{"id":"openai@home"}]}"#;
        let mut host = facts("1.10.0", false);
        host.account_emails
            .insert("openai@work".into(), "work@example.test\u{7}".into());
        let payload = wrap_report(report, &host, 0, None);
        assert_eq!(payload["entries"][0]["email"], "work@example.test");
        assert!(payload["entries"][1].get("email").is_none());
        assert!(!report.contains("email"));
    }

    #[test]
    fn targeted_refresh_keeps_the_same_sanitized_identity_as_a_full_report() {
        let mut host = facts("1.10.0", false);
        host.account_emails
            .insert("openai@work".into(), "work@example.test\u{7}".into());
        let mut entry = json!({"id": "openai@work", "status": "ready", "sections": []});
        attach_account_email(&mut entry, &host);
        assert_eq!(entry["email"], "work@example.test");

        let mut other = json!({"id": "openai@home", "status": "ready"});
        attach_account_email(&mut other, &host);
        assert!(other.get("email").is_none());
    }

    #[test]
    fn an_account_and_a_desktop_profile_of_the_same_label_keep_their_own_email() {
        let mut host = facts("1", false);
        let id = || "anthropic@work".to_owned();
        host.account_emails.insert(id(), "cli@home.test".into());
        host.desktop_emails.insert(id(), "app@home.test".into());
        let shown = |entry: Value, host: &HostFacts| {
            let report = json!({ "entries": [entry] }).to_string();
            wrap_report(&report, host, 0, None)["entries"][0]["email"].clone()
        };
        assert_eq!(shown(json!({"id": id()}), &host), "cli@home.test");
        let desktop = json!({"id": id(), "desktop": true});
        assert_eq!(shown(desktop.clone(), &host), "app@home.test");
        host.retain_stable_emails(&facts("1", false));
        assert_eq!(shown(desktop, &host), Value::Null);
    }

    #[test]
    fn no_sign_in_begins_between_a_switch_and_the_report_after_it() {
        let mut host = facts("1", false);
        host.accounts = vec![AccountSwitchFact {
            vendor: "anthropic".into(),
            ..Default::default()
        }];
        host.sign_in_ids = ["anthropic".into(), "openai".into()].into();
        let read = |host: &HostFacts| {
            let ended = |id: &str| json!({"id": id, "error": "HTTP 401: x"});
            let entries = json!({ "entries": [ended("anthropic"), ended("openai")] });
            wrap_report(&entries.to_string(), host, 0, None)
        };
        let begins = |payload: &Value, host: &HostFacts| {
            [0, 1].map(|entry| {
                let entry = &payload["entries"][entry];
                assert_eq!(entry["sign_in_needed"], true);
                offers_sign_in(entry, host)
            })
        };
        let before = read(&host);
        assert_eq!(begins(&before, &host), [true, true]);
        host.begin_switch("anthropic", "work");
        assert!(host.accounts[0].switching);
        let during = read(&host);
        assert_eq!(begins(&before, &host), [false, true]);
        assert_eq!(begins(&during, &host), [false, true]);
        host.end_switch("anthropic", "");
        assert!(!host.accounts[0].switching);
        assert_eq!(begins(&before, &host), [false, true]);
        assert_eq!(begins(&during, &host), [false, true]);
        assert_eq!(begins(&read(&host), &host), [true, true]);
        // A look that found no accounts makes no older report valid again.
        host.accounts.clear();
        assert_eq!(begins(&before, &host), [false, true]);
    }

    #[test]
    fn authenticated_identity_survives_full_and_targeted_reports() {
        let mut host = facts("1", false);
        host.account_emails
            .insert("kimi".into(), "older@example.test".into());
        let report =
            r#"{"entries":[{"id":"kimi","email":"current@example.test"},{"id":"minimax"}]}"#;
        let payload = wrap_report(report, &host, 0, None);
        assert_eq!(payload["entries"][0]["email"], "current@example.test");
        assert!(payload["entries"][1].get("email").is_none());
        let mut entry = json!({"id":"kimi","email":"current@example.test"});
        attach_account_email(&mut entry, &host);
        assert_eq!(entry["email"], "current@example.test");
    }

    #[test]
    fn local_identity_must_be_valid_and_stable_over_the_fetch() {
        let mut before = facts("1", false);
        before
            .account_emails
            .insert("openai".into(), "before@example.test".into());
        before
            .account_emails
            .insert("anthropic".into(), "stable@example.test".into());
        let mut after = before.clone();
        after
            .account_emails
            .insert("openai".into(), "after@example.test".into());
        before.retain_stable_emails(&after);
        assert!(!before.account_emails.contains_key("openai"));
        assert!(before.account_emails.contains_key("anthropic"));
        before
            .account_emails
            .insert("kimi".into(), "not an email".into());
        let mut entry = json!({"id":"kimi"});
        attach_account_email(&mut entry, &before);
        assert!(entry.get("email").is_none());
    }

    #[test]
    fn only_a_card_that_holds_another_account_says_who_signed_in() {
        use crate::anthropic::fetch;
        let mut host = facts("1", false);
        let id = "anthropic@work";
        host.other_sign_ins
            .insert(id.into(), "other@example.test".into());
        let said = |entry: Value, host: &HostFacts| {
            let report = json!({ "entries": [entry] }).to_string();
            wrap_report(&report, host, 0, None)["entries"][0]["signed_in_as"].clone()
        };
        let held = json!({"id": id, "error": fetch::WRONG_ACCOUNT_MESSAGE});
        assert_eq!(said(held.clone(), &host), "other@example.test");
        // The account signed in again since, or another entry has the error.
        for other in [
            json!({"id": id, "error": null}),
            json!({"id": id, "error": "HTTP 401: authentication rejected"}),
            json!({"id": "anthropic@home", "error": fetch::WRONG_ACCOUNT_MESSAGE}),
            json!({"id": id, "error": fetch::WRONG_ACCOUNT_MESSAGE, "desktop": true}),
        ] {
            assert!(said(other.clone(), &host).is_null(), "{other}");
        }
        // Nor does it name one that changed while the report was made.
        let mut later = host.clone();
        later
            .other_sign_ins
            .insert(id.into(), "third@example.test".into());
        let mut kept = host.clone();
        kept.retain_stable_emails(&host);
        assert_eq!(said(held.clone(), &kept), "other@example.test");
        kept.retain_stable_emails(&later);
        assert!(said(held.clone(), &kept).is_null());
        host.other_sign_ins.insert(id.into(), "<b>@x".into());
        assert!(said(held, &host).is_null());
    }

    fn needs_sign_in(entry: Value) -> bool {
        let mut host = facts("1", false);
        host.sign_in_ids
            .extend(["anthropic@work".into(), "openai".into()]);
        let report = json!({ "entries": [entry] }).to_string();
        wrap_report(&report, &host, 0, None)["entries"][0]["sign_in_needed"] == true
    }

    #[test]
    fn an_entry_whose_session_ended_asks_for_a_sign_in() {
        use crate::anthropic::{creds, fetch};
        for error in [
            "HTTP 401: authentication rejected",
            "openai: token refresh failed; sign in to Codex again",
            "io error at /Users/x/.codex-work/auth.json: No such file or directory (os error 2)",
            "could not parse Keychain: bad json. A new Claude Code sign-in is needed.",
            creds::NO_SAVED_LOGIN_MESSAGE,
            fetch::WRONG_ACCOUNT_MESSAGE,
            fetch::UNIDENTIFIED_ACCOUNT_MESSAGE,
            fetch::UNRECORDED_ACCOUNT_MESSAGE,
        ] {
            let entry = |id: &str| json!({"id": id, "status": "error", "error": error});
            assert!(needs_sign_in(entry("anthropic@work")), "{error}");
            assert!(needs_sign_in(entry("openai")), "{error}");
            // The host cannot start one for these.
            assert!(!needs_sign_in(entry("anthropic@gone")), "{error}");
            assert!(!needs_sign_in(entry("cursor")), "{error}");
        }
        for error in [
            "HTTP 429: rate limited; sign in",
            "HTTP 503: please sign in again later",
            "network transport error: timed out",
            "io error at /Users/x/.cache/usage.json: No such file or directory (os error 2)",
            fetch::LOGIN_CHANGED_MESSAGE,
            fetch::CREDENTIALS_BUSY_MESSAGE,
        ] {
            let entry = json!({"id": "openai", "status": "error", "error": error});
            assert!(!needs_sign_in(entry), "{error}");
        }
    }

    /// What this app has of a vendor when an expired session is refreshed.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Cached {
        Nothing,
        Reading,
        /// With no way to note beside it why a refresh failed.
        ReadingOnly,
    }

    /// The entry of a vendor whose server gave this answer to the refresh.
    async fn entry_after(vendor: &str, status: usize, answer: &str, cached: Cached) -> Value {
        use crate::core::entries::TabId;
        use crate::vendor::VendorId;
        let mut server = mockito::Server::new_async().await;
        let token = server.mock("POST", "/token").with_status(status);
        let token = token.with_body(answer).create_async().await;
        let dir = tempfile::tempdir().unwrap();
        let login = dir.path().join("login.json");
        let cache = crate::cache::Cache::at(dir.path().join("cache"));
        cache.ensure_dir().unwrap();
        if cached == Cached::ReadingOnly {
            std::fs::create_dir(cache.last_error_path()).unwrap();
        }
        let cached = cached != Cached::Nothing;
        let client = reqwest::Client::new();
        let (usage, endpoint) = (server.url() + "/usage", server.url() + "/token");
        let (id, result) = if vendor == "openai" {
            let tokens = json!({"access_token": "a", "refresh_token": "r", "id_token": "i",
                "expires_at": "2020-01-01T00:00:00Z"});
            std::fs::write(&login, json!({ "tokens": tokens }).to_string()).unwrap();
            if cached {
                let window = json!({"used_percent": 5, "limit_window_seconds": 604_800});
                let usage = json!({"rate_limit": {"primary_window": window}});
                cache.write_payload(usage.to_string().as_bytes()).unwrap();
            }
            let endpoints = crate::openai::fetch::Endpoints {
                usage,
                token: endpoint,
            };
            let fetch = crate::openai::fetch::fetch_snapshot(
                &client,
                &login,
                &cache,
                &endpoints,
                std::time::Duration::ZERO,
            );
            (VendorId::Openai, fetch.await.map(Into::into))
        } else {
            let tokens = json!({"accessToken": "a", "refreshToken": "r", "expiresAt": 1});
            std::fs::write(&login, json!({ "claudeAiOauth": tokens }).to_string()).unwrap();
            if cached {
                let usage = json!({"five_hour": {"utilization": 40, "resets_at": null}});
                cache.write_payload(usage.to_string().as_bytes()).unwrap();
            }
            let endpoints = crate::anthropic::fetch::Endpoints {
                usage,
                token: endpoint,
            };
            let login = crate::anthropic::creds::CredsTarget::Explicit(login);
            let fetch = crate::anthropic::fetch_snapshot(
                &client,
                &login,
                &cache,
                &endpoints,
                std::time::Duration::ZERO,
            );
            let result = fetch.await;
            let snapshot = crate::usage::VendorSnapshot::Anthropic;
            (VendorId::Anthropic, result.map(|out| out.map(snapshot)))
        };
        token.assert_async().await;
        let (config, now) = (crate::config::Config::default(), chrono::Utc::now());
        let tab = TabId::vendor(id);
        let state = crate::core::refresh::tab_state(&config, &tab, result, now);
        let entry = crate::report::json_row(&tab, &state);
        assert_eq!(entry["status"] == "ready", cached, "{entry}");
        let mut host = facts("1", false);
        host.sign_in_ids = ["anthropic".into(), "openai".into()].into();
        let report = json!({ "entries": [entry] }).to_string();
        wrap_report(&report, &host, 0, None)["entries"][0].clone()
    }

    #[tokio::test]
    async fn a_refused_refresh_asks_for_a_sign_in_and_an_outage_does_not() {
        let revoked = r#"{"error":"invalid_grant","error_description":"Token revoked"}"#;
        let reused = r#"{"error":{"message":"Your refresh token was already used."}}"#;
        let please = r#"{"error":{"message":"Busy. Please sign in later."}}"#;
        let busy = r#"{"error":"invalid_grant","error_description":"too many requests"}"#;
        let format = r#"{"error":"invalid_request","error_description":"sign in: bad format"}"#;
        for (status, answer, asks) in [
            (400, revoked, true),
            (400, busy, true),
            (400, format, false),
            (401, reused, true),
            (404, please, false),
            (408, please, false),
            (429, please, false),
            (500, "<html>sign in</html>", false),
            (503, please, false),
        ] {
            for vendor in ["anthropic", "openai"] {
                for cached in [Cached::Nothing, Cached::Reading, Cached::ReadingOnly] {
                    let entry = entry_after(vendor, status, answer, cached).await;
                    assert_eq!(
                        entry["sign_in_needed"] == true,
                        asks,
                        "{vendor} {status} {answer}, {cached:?}: {entry}"
                    );
                    // With nothing else to show, the card says what happened.
                    if !asks && cached == Cached::Nothing {
                        let error = entry["error"].as_str().unwrap();
                        assert!(error.contains(&format!("HTTP {status}")), "{entry}");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn the_prose_of_a_login_server_stays_out_of_the_popover() {
        let prose = "me@home.test, go to https://auth.test/authorize?state=x";
        for error in [
            json!({"error": "invalid_grant", "error_description": prose}),
            json!({"error": {"code": "refresh_token_reused", "message": prose}}),
            json!({"error": {"message": prose}}),
            json!({"error": prose}),
            json!({"access_token": "a", "expires_in": prose}),
        ] {
            for status in [200, 400, 401, 404, 429, 503] {
                for vendor in ["anthropic", "openai"] {
                    for cached in [Cached::Nothing, Cached::Reading] {
                        let entry = entry_after(vendor, status, &error.to_string(), cached).await;
                        let entry = entry.to_string();
                        assert!(!entry.contains(".test"), "{vendor} {status}: {entry}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_login_that_ended_is_told_from_one_that_never_was() {
        let signed_out = |error: &str| {
            let mut entry = json!({"id": "openai", "status": "error", "error": error});
            let mut host = facts("1", false);
            host.sign_in_ids.insert("openai".into());
            host.login_files.insert("/codex/work.json".into());
            attach_host_facts(&mut entry, &host);
            assert_eq!(entry["sign_in_needed"], true, "{error}");
            entry["signed_out"] == true
        };
        let missing = "io error at /Users/x/.codex/auth.json: No such file or directory";
        assert!(signed_out(missing));
        // The configuration may name the file of a login anything.
        assert!(signed_out(
            "io error at /codex/work.json: No such file or directory (os error 2)"
        ));
        assert!(signed_out(crate::anthropic::creds::NO_SAVED_LOGIN_MESSAGE));
        assert!(!signed_out(
            "openai: token refresh failed; sign in to Codex again"
        ));
        assert!(!signed_out("HTTP 401: authentication rejected"));
    }

    #[test]
    fn a_sign_in_to_claude_code_is_not_offered_for_the_login_of_the_desktop_app() {
        use crate::core::entries::{TabId, TabState};
        let ended = TabState::error("HTTP 401: authentication rejected");
        let row = |tab: TabId| crate::report::json_row(&tab, &ended);
        let (cli, desktop) = (TabId::account("work"), TabId::desktop_account("work"));
        assert!(needs_sign_in(row(cli)));
        assert!(!needs_sign_in(row(desktop)));
    }

    #[test]
    fn the_note_under_a_cached_reading_asks_for_a_sign_in_too() {
        let cached = |label: &str, value: &str| {
            json!({"id": "anthropic@work", "stale": true, "sections": [
                {"type": "metric", "label": "Session", "percent": 40},
                {"type": "text", "label": label, "value": value},
            ]})
        };
        assert!(needs_sign_in(cached("HTTP 400", "Refresh token expired")));
        assert!(needs_sign_in(cached("Warning", "invalid_grant")));
        assert!(!needs_sign_in(cached("HTTP 503", "sign in")));
        assert!(!needs_sign_in(cached("Plan", "sign in")));
    }

    #[test]
    fn a_sign_in_waits_until_the_account_is_read_again() {
        let mut host = facts("1", false);
        host.sign_ins.insert("a".into(), SignInFact::Waiting);
        host.sign_ins.insert("b".into(), SignInFact::Done);
        host.sign_ins.insert("c".into(), SignInFact::Failed("No."));
        let other = AccountEmail::parse("other@example.test");
        host.sign_ins
            .insert("d".into(), SignInFact::WrongAccount(other));
        host.sign_ins
            .insert("e".into(), SignInFact::WrongAccount(None));
        let payload = wrap_report("{}", &host, 0, None);
        assert_eq!(
            payload["sign_ins"],
            json!({
                "a": {"waiting": true, "error": ""},
                "b": {"waiting": true, "error": ""},
                "c": {"waiting": false, "error": "No."},
                "d": {"waiting": false, "error": WRONG_ACCOUNT, "signed_in_as": "other@example.test"},
                "e": {"waiting": false, "error": WRONG_ACCOUNT},
            })
        );
    }
}
